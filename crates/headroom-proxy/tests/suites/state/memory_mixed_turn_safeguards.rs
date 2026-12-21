//! Auto mode's server-side check survives a mixed memory turn.
//!
//! On 2026-12-20 a session's first tool call went out in the same turn as a
//! proxy-run `memory_search`. The proxy held the memory answer and rewrote
//! the turn without that call (`memory_answer_deferred`), and Claude Code then
//! reported that "the server-side check isn't getting through" and fell back
//! to its own classifier. From 2027-02-16 that fallback ends, and auto mode
//! asks before every checked action.
//!
//! The verdict rides in `message_delta.delta.safeguard_results`, one entry per
//! `tool_use` id (shape captured from api.anthropic.com the same day). The
//! client must get it back for its own call, and must not see an id for the
//! call the proxy ran and hid.

use super::common::start_proxy_with;

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::StreamBody;
use hyper::body::Frame;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tempfile::TempDir;

const MODEL: &str = "safeguard-mixed-test-model";
const MEMORY_ID: &str = "toolu_memsafeguard1";
const BASH_ID: &str = "toolu_bashsafeguard2";

fn verdicts() -> Value {
    json!([{
        "type": "dangerous_tool_use",
        "status": {"type": "available", "tool_uses": {
            MEMORY_ID: {"type": "evaluated", "outcome": "not_flagged"},
            BASH_ID: {"type": "evaluated", "outcome": "not_flagged"},
        }}
    }])
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

fn mixed_turn_stream() -> String {
    sse(&[
        json!({"type":"message_start","message":{"id":"msg_sg1","type":"message","role":"assistant",
               "model":MODEL,"content":[],"stop_reason":null,"usage":{"input_tokens":30,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":MEMORY_ID,"name":"memory_search","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"setup\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":BASH_ID,"name":"Bash","input":{}}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ls\"}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null,
               "safeguard_results":verdicts()},"usage":{"output_tokens":20}}),
        json!({"type":"message_stop"}),
    ])
}

fn mixed_turn_json() -> String {
    json!({
        "id": "msg_sg1", "type": "message", "role": "assistant", "model": MODEL,
        "content": [
            {"type": "tool_use", "id": MEMORY_ID, "name": "memory_search", "input": {"query": "setup"}},
            {"type": "tool_use", "id": BASH_ID, "name": "Bash", "input": {"command": "ls"}},
        ],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 30, "output_tokens": 20},
        "safeguard_results": verdicts(),
    })
    .to_string()
}

/// Every request gets the mixed turn, streamed or as JSON to match the ask.
async fn upstream() -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let service = service_fn(move |req: Request<hyper::body::Incoming>| async move {
                    use http_body_util::BodyExt;
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let streaming = serde_json::from_slice::<Value>(&body)
                        .ok()
                        .and_then(|b| b.get("stream").and_then(Value::as_bool))
                        .unwrap_or(false);
                    let (payload, kind) = if streaming {
                        (mixed_turn_stream(), "text/event-stream")
                    } else {
                        (mixed_turn_json(), "application/json")
                    };
                    let frames = futures_util::stream::iter(vec![Ok::<_, Infallible>(
                        Frame::data(Bytes::from(payload)),
                    )]);
                    Ok::<_, Infallible>(
                        Response::builder()
                            .header("content-type", kind)
                            .body(StreamBody::new(frames))
                            .unwrap(),
                    )
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, task)
}

async fn client_turn(stream: bool) -> String {
    let dir = TempDir::new().unwrap();
    let (addr, _task) = upstream().await;
    let store = dir.path().to_path_buf();
    let proxy = start_proxy_with(&format!("http://{addr}"), move |config| {
        config.memory_enabled = true;
        config.memory_inject_tools = true;
        config.memory_mode = "tool".to_string();
        config.ctx_store_dir = Some(store.clone());
        config.compression = true;
        config.ctx_offload = true;
    })
    .await;
    let body = reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("anthropic-beta", "dangerous-tool-use-2026-09-03")
        .json(&json!({
            "model": MODEL,
            "max_tokens": 64,
            "stream": stream,
            "safeguards": [{"type": "dangerous_tool_use"}],
            "messages": [{"role": "user", "content": "safeguard-mixed-probe: list files"}],
            "tools": [{"name": "Bash", "description": "run a command",
                       "input_schema": {"type": "object"}}],
        }))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .expect("proxy answers")
        .text()
        .await
        .unwrap();
    proxy.shutdown().await;
    body
}

/// The `tool_uses` map of every `safeguard_results` entry in a client body,
/// JSON or SSE.
fn verdict_ids(body: &str) -> Vec<String> {
    let mut docs: Vec<Value> = Vec::new();
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        docs.push(v);
    }
    docs.extend(
        body.lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str::<Value>(d).ok()),
    );
    let mut ids = Vec::new();
    for doc in docs {
        for results in [
            doc.get("safeguard_results"),
            doc.pointer("/delta/safeguard_results"),
        ]
        .into_iter()
        .flatten()
        {
            for entry in results.as_array().into_iter().flatten() {
                if let Some(map) = entry
                    .pointer("/status/tool_uses")
                    .and_then(Value::as_object)
                {
                    ids.extend(map.keys().cloned());
                }
            }
        }
    }
    ids
}

fn assert_client_verdicts(body: &str) {
    assert!(
        body.contains(BASH_ID),
        "the client call must survive: {body}"
    );
    assert!(
        !body.contains("\"name\":\"memory_search\""),
        "the proxy call must not reach the client: {body}"
    );
    let ids = verdict_ids(body);
    assert!(
        ids.iter().any(|id| id == BASH_ID),
        "the client call's verdict must reach the client, got {ids:?}: {body}"
    );
    assert!(
        !ids.iter().any(|id| id == MEMORY_ID),
        "no verdict for a call the client never saw, got {ids:?}"
    );
}

#[tokio::test]
async fn streamed_mixed_turn_keeps_the_client_calls_verdict() {
    assert_client_verdicts(&client_turn(true).await);
}

#[tokio::test]
async fn buffered_mixed_turn_keeps_the_client_calls_verdict() {
    assert_client_verdicts(&client_turn(false).await);
}
