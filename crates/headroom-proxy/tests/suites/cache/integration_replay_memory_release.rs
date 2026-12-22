//! The replay store gives its memory back without losing anything a session
//! can still use.
//!
//! Each test boots a real proxy in front of a wiremock upstream, drives turns
//! over HTTP, runs one release pass, and reads the outcome both from what the
//! next turn forwards upstream and from `/debug/memory`:
//!
//! - an idle tracker is released, and the next turn forwards exactly what a
//!   proxy that never released forwards;
//! - a live tracker dropped under the byte cap loads back from disk, and the
//!   next turn still replays the prefix the provider holds;
//! - a parked turn whose response never came is dropped after the TTL.

use super::common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{ProxyHandle, start_proxy_with_state};
use headroom_proxy::cache_stabilization::prefix_replay::{ReleaseOutcome, SessionReplayStore};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Clean SSE session: the store commits a turn only on `message_stop`.
fn sse_body() -> String {
    concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_release\",\"model\":\"claude-sonnet-4-6\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0,\"cache_creation_input_tokens\":2048,\"cache_read_input_tokens\":0}}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    )
    .to_string()
}

async fn mount_capture(upstream: &MockServer, status: u16) -> Arc<Mutex<Vec<Vec<u8>>>> {
    let captured: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = captured.clone();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &wiremock::Request| {
            sink.lock().unwrap().push(req.body.clone());
            if status == 200 {
                ResponseTemplate::new(200).set_body_raw(sse_body(), "text/event-stream")
            } else {
                ResponseTemplate::new(status).set_body_string("{\"type\":\"error\"}")
            }
        })
        .mount(upstream)
        .await;
    captured
}

/// Index of the big tool result, after the ask and the call it answers.
const LEAD: usize = 2;

/// Compresses in the live zone (200 homogeneous dicts), so the forwarded bytes
/// differ from the client's and only a replay can reproduce them later.
fn big_tool_result() -> Value {
    let rows: Vec<Value> = (0..200)
        .map(|i| json!({"id": i, "status": "ok", "value": format!("repeat-pattern-{}", i % 3)}))
        .collect();
    json!({
        "role": "user",
        "content": [{
            "type": "tool_result",
            "tool_use_id": "toolu_release_test",
            "content": serde_json::to_string(&rows).unwrap(),
        }],
    })
}

fn turn1() -> Value {
    json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 64,
        "system": "you are a helpful assistant",
        "messages": [
            {"role": "user", "content": "read the report"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "toolu_release_test", "name": "Read", "input": {}}
            ]},
            big_tool_result(),
        ],
    })
}

fn turn2() -> Value {
    let mut body = turn1();
    let messages = body["messages"].as_array_mut().unwrap();
    messages.push(json!({"role": "assistant", "content": "done."}));
    messages.push(json!({"role": "user", "content": "next step please"}));
    body
}

fn messages_of(body: &[u8]) -> Vec<Value> {
    let v: Value = serde_json::from_slice(body).expect("upstream body is JSON");
    v["messages"].as_array().expect("messages").clone()
}

fn without_cache_control(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| k.as_str() != "cache_control")
                .map(|(k, v)| (k.clone(), without_cache_control(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_cache_control).collect()),
        _ => value.clone(),
    }
}

async fn post_turn(proxy: &ProxyHandle, body: &Value) -> u16 {
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "sk-ant-memory-release-test")
        .body(serde_json::to_vec(body).unwrap())
        .send()
        .await
        .expect("proxy reachable");
    let status = resp.status().as_u16();
    let _ = resp.bytes().await;
    status
}

async fn debug_memory(proxy: &ProxyHandle) -> Value {
    let body: Value = reqwest::get(format!("{}/debug/memory", proxy.url()))
        .await
        .expect("debug endpoint reachable")
        .json()
        .await
        .expect("debug endpoint answers JSON");
    body["replay_store"].clone()
}

/// A proxy with compression and replay on, persisting under `dir`, plus a
/// handle on its replay store so the test can run the release pass the
/// binary runs on a timer.
async fn start(
    upstream: &MockServer,
    dir: &std::path::Path,
    ttl: Duration,
) -> (ProxyHandle, SessionReplayStore) {
    let slot: Arc<Mutex<Option<SessionReplayStore>>> = Arc::new(Mutex::new(None));
    let grab = slot.clone();
    let dir = dir.to_string_lossy().into_owned();
    let proxy = start_proxy_with_state(
        &upstream.uri(),
        |c| {
            c.compression = true;
            c.compression_mode = headroom_proxy::config::CompressionMode::LiveZone;
            c.prefix_replay = true;
            c.replay_store_dir = dir;
            c.replay_session_ttl = ttl;
        },
        move |state| {
            *grab.lock().unwrap() = Some(state.replay_store.clone());
            state
        },
    )
    .await;
    let store = slot.lock().unwrap().take().expect("state was built");
    (proxy, store)
}

/// Wait until turn 1 is committed in memory and written to disk.
async fn wait_for_commit(proxy: &ProxyHandle, dir: &std::path::Path) {
    for _ in 0..200 {
        let on_disk = std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .count()
            })
            .unwrap_or(0);
        if debug_memory(proxy).await["trackers"] == 1 && on_disk == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("turn 1 never committed to the replay store and its directory");
}

/// Runs turn 1, lets the session go idle past the TTL, then turn 2. With
/// `release`, a release pass runs while it is idle. Returns turn 2's
/// forwarded body and the pass outcome.
async fn idle_session(release: bool) -> (Vec<u8>, Option<ReleaseOutcome>, Value) {
    let upstream = MockServer::start().await;
    let captured = mount_capture(&upstream, 200).await;
    let dir = tempfile::tempdir().unwrap();
    let ttl = Duration::from_millis(300);
    let (proxy, store) = start(&upstream, dir.path(), ttl).await;

    post_turn(&proxy, &turn1()).await;
    wait_for_commit(&proxy, dir.path()).await;
    tokio::time::sleep(ttl + Duration::from_millis(100)).await;
    let outcome = release.then(|| store.release_idle(0));
    let stats = debug_memory(&proxy).await;
    post_turn(&proxy, &turn2()).await;
    let forwarded = captured.lock().unwrap().last().unwrap().clone();
    proxy.shutdown().await;
    (forwarded, outcome, stats)
}

#[tokio::test]
async fn an_idle_tracker_is_released_and_the_next_turn_is_unchanged() {
    let (kept, _, kept_stats) = idle_session(false).await;
    let (released, outcome, stats) = idle_session(true).await;

    let outcome = outcome.unwrap();
    assert_eq!(outcome.idle_trackers_hollowed, 1, "{outcome:?}");
    assert!(outcome.approx_bytes_released > 0, "{outcome:?}");
    assert!(
        kept_stats["tracker_approx_bytes"].as_u64().unwrap() > 0,
        "control: without a release the idle tracker still holds its messages"
    );
    assert_eq!(stats["tracker_approx_bytes"], 0, "{stats}");
    assert_eq!(stats["live_trackers"], 0, "{stats}");
    // The entry stays, so `idle_seconds` still answers for the cold-prefix gate.
    assert_eq!(stats["trackers"], 1, "{stats}");
    assert_eq!(
        released, kept,
        "releasing an idle tracker changed what the next turn forwarded"
    );
}

#[tokio::test]
async fn a_tracker_over_the_cap_loads_back_from_disk_and_still_replays() {
    let upstream = MockServer::start().await;
    let captured = mount_capture(&upstream, 200).await;
    let dir = tempfile::tempdir().unwrap();
    let (proxy, store) = start(&upstream, dir.path(), Duration::from_secs(3600)).await;

    post_turn(&proxy, &turn1()).await;
    wait_for_commit(&proxy, dir.path()).await;
    let fwd1 = messages_of(&captured.lock().unwrap()[0]);
    assert_ne!(
        fwd1[LEAD],
        big_tool_result(),
        "precondition: turn 1 must compress the tool result, or replay proves nothing"
    );

    let outcome = store.release_idle(1);
    assert_eq!(outcome.trackers_spilled, 1, "{outcome:?}");
    assert_eq!(outcome.idle_trackers_hollowed, 0, "{outcome:?}");
    let stats = debug_memory(&proxy).await;
    assert_eq!(stats["trackers"], 0, "{stats}");
    assert_eq!(stats["tracker_approx_bytes"], 0, "{stats}");

    post_turn(&proxy, &turn2()).await;
    let fwd2 = messages_of(captured.lock().unwrap().last().unwrap());
    assert_eq!(
        without_cache_control(&fwd2[LEAD]),
        without_cache_control(&fwd1[LEAD]),
        "after the spill, turn 2 must replay turn 1's forwarded bytes from disk"
    );
    assert_eq!(debug_memory(&proxy).await["live_trackers"], 1);
    proxy.shutdown().await;
}

#[tokio::test]
async fn a_parked_turn_that_never_completes_is_dropped_after_the_ttl() {
    let upstream = MockServer::start().await;
    let _captured = mount_capture(&upstream, 400).await;
    let dir = tempfile::tempdir().unwrap();
    // Longer than a debug build takes to compress and forward the turn, so
    // the first pass below runs while the parked turn is still young.
    let ttl = Duration::from_secs(2);
    let (proxy, store) = start(&upstream, dir.path(), ttl).await;

    post_turn(&proxy, &turn1()).await;
    assert_eq!(
        debug_memory(&proxy).await["pending_turns"],
        1,
        "precondition: a failed turn stays parked, waiting for a completion"
    );
    assert_eq!(store.release_idle(0).stale_pending_dropped, 0);

    tokio::time::sleep(ttl + Duration::from_millis(100)).await;
    let outcome = store.release_idle(0);
    assert_eq!(outcome.stale_pending_dropped, 1, "{outcome:?}");
    let stats = debug_memory(&proxy).await;
    assert_eq!(stats["pending_turns"], 0, "{stats}");
    assert_eq!(stats["pending_approx_bytes"], 0, "{stats}");
    proxy.shutdown().await;
}
