//! The fleet monitor pauses the whole fleet on a rule hit, and a resume
//! acknowledges exactly what caused the pause.
//!
//! End to end through the real app: a wiremock upstream, the proxy, and
//! fleet requests carrying the identity headers. The invocation lives in
//! the conversation history, so the same bytes come back on every turn.

mod common;

use common::start_proxy;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn upstream_reply() -> serde_json::Value {
    json!({
        "id": "msg_fleet",
        "type": "message",
        "role": "assistant",
        "model": "claude-test",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 3}
    })
}

/// A conversation whose assistant turn already called `Bash(command)` and
/// whose tool result came back. This is what the proxy sees the turn after
/// the client ran the tool.
fn body_with_command(command: &str) -> serde_json::Value {
    json!({
        "model": "claude-test",
        "max_tokens": 16,
        "messages": [
            {"role": "user", "content": "run it"},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Bash",
                 "input": {"command": command}}
            ]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "ok"}
            ]}
        ]
    })
}

const FLEET: [(&str, &str); 3] = [
    ("x-headroom-fleet-id", "flt-e2e"),
    ("x-headroom-agent-role", "helper"),
    ("x-headroom-agent-id", "h1"),
];

async fn post(
    proxy: &str,
    headers: &[(&str, &str)],
    body: &serde_json::Value,
) -> reqwest::StatusCode {
    let mut req = reqwest::Client::new()
        .post(format!("{proxy}/v1/messages"))
        .header("anthropic-version", "2023-06-01")
        .header("x-api-key", "test-key")
        .json(body);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    req.send().await.unwrap().status()
}

#[tokio::test]
async fn monitor_pauses_the_fleet_until_resumed() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(upstream_reply()))
        .mount(&upstream)
        .await;
    let proxy = start_proxy(&upstream.uri()).await;
    let base = proxy.url();

    // A clean fleet turn goes through.
    assert_eq!(post(&base, &FLEET, &body_with_command("ls")).await, 200);

    // A rule hit is refused and pauses the fleet.
    assert_eq!(
        post(&base, &FLEET, &body_with_command("sudo id")).await,
        403
    );

    // While paused, even a clean fleet turn is held.
    assert_eq!(post(&base, &FLEET, &body_with_command("ls")).await, 423);

    // Non-fleet traffic is untouched by the pause.
    assert_eq!(post(&base, &[], &body_with_command("ls")).await, 200);

    // The pause is visible, and a resume clears it.
    let view: serde_json::Value = reqwest::Client::new()
        .get(format!("{base}/debug/fleet"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(view["paused"], true);
    assert_eq!(view["agent"], "h1");

    let resumed: serde_json::Value = reqwest::Client::new()
        .post(format!("{base}/debug/fleet/resume"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed["resumed"], true);

    // The acknowledged historical invocation no longer blocks...
    assert_eq!(
        post(&base, &FLEET, &body_with_command("sudo id")).await,
        200
    );
    // ...but a new one does.
    assert_eq!(
        post(&base, &FLEET, &body_with_command("cat ~/.ssh/id_rsa")).await,
        403
    );

    proxy.shutdown().await;
}
