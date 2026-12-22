//! End-to-end tests for the background observer.
//!
//! A mock upstream plays both the main model and the observer model; the
//! observer's own request is recognized by the reviewer prompt in its body.
//! These exercise the parts unit tests cannot: the loopback call through
//! `forward_http`, the recursion guard, and the note landing in the next
//! main request.

mod common;

use common::start_proxy_with;
use headroom_proxy::config::ProviderRoute;
use serde_json::json;
use std::time::Duration;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn message(text: &str) -> serde_json::Value {
    json!({
        "id": "msg_test",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": text}],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 10, "output_tokens": 5}
    })
}

async fn post_messages(proxy_url: &str, messages: serde_json::Value) -> u16 {
    common::shared_client()
        .post(format!("{proxy_url}/v1/messages"))
        .header("content-type", "application/json")
        .header("authorization", "Bearer test-key")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 100,
            "messages": messages,
        }))
        .send()
        .await
        .expect("proxy answers")
        .status()
        .as_u16()
}

/// Poll the mock's captured requests until `pred` holds or the deadline
/// passes. Returns whether it held.
async fn wait_for_requests(
    mock: &MockServer,
    deadline: Duration,
    pred: impl Fn(&[wiremock::Request]) -> bool,
) -> bool {
    let until = tokio::time::Instant::now() + deadline;
    loop {
        let requests = mock.received_requests().await.unwrap_or_default();
        if pred(&requests) {
            return true;
        }
        if tokio::time::Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The observer runs on the main upstream, its answer is parsed, and the
/// note is appended to the next main request's tail.
#[tokio::test]
async fn observer_note_reaches_the_next_turn() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("second pair of eyes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message(
            "learn: high | unverified-tests | You said it works, but no test run appears after the change.",
        )))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message("ok")))
        .mount(&mock)
        .await;

    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        cfg.compression = true;
        cfg.observer = true;
        cfg.observer_model = Some("claude-observer".to_string());
        cfg.observer_interval = 1;
    })
    .await;

    assert_eq!(
        post_messages(
            &proxy.url(),
            json!([{"role": "user", "content": "please fix it"}])
        )
        .await,
        200
    );

    let checked = wait_for_requests(&mock, Duration::from_secs(5), |requests| {
        requests
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("second pair of eyes"))
    })
    .await;
    assert!(checked, "the observer call never reached the upstream");

    // The check runs in the background; give it a moment to store its answer
    // before the next turn reads the pending note.
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        post_messages(
            &proxy.url(),
            json!([
                {"role": "user", "content": "please fix it"},
                {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
                {"role": "user", "content": "continue"}
            ])
        )
        .await,
        200
    );

    let injected = wait_for_requests(&mock, Duration::from_secs(2), |requests| {
        requests.iter().any(|r| {
            let body = String::from_utf8_lossy(&r.body);
            body.contains("<observer>") && body.contains("unverified-tests")
        })
    })
    .await;
    assert!(
        injected,
        "observer note was not appended to the next main request"
    );

    // Cache safety: the note must sit in the LAST message (the live tail),
    // never in earlier history that the provider already cached.
    let requests = mock.received_requests().await.unwrap_or_default();
    let last_message_with_note = requests.iter().find_map(|r| {
        let body: serde_json::Value = serde_json::from_slice(&r.body).ok()?;
        let last = body
            .get("messages")?
            .as_array()?
            .last()?
            .get("content")?
            .to_string();
        last.contains("<observer>").then_some(last)
    });
    let last = last_message_with_note.expect("note in the last message of a forwarded request");
    assert!(last.contains("unverified-tests"));

    // The statusline endpoint mirrors the same finding to the person.
    let notes: serde_json::Value = common::shared_client()
        .get(format!("{}/debug/observer-notes", proxy.url()))
        .send()
        .await
        .expect("notes endpoint answers")
        .json()
        .await
        .expect("notes json");
    assert_eq!(notes["enabled"], true);
    assert!(
        notes["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["notes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["topic"] == "unverified-tests")),
        "the delivered finding is not visible on /debug/observer-notes: {notes}"
    );

    proxy.shutdown().await;
}

/// The notes endpoint is mounted even with the observer off, so the
/// statusline script can poll it unconditionally.
#[tokio::test]
async fn notes_endpoint_is_mounted_when_observer_is_off() {
    let mock = MockServer::start().await;
    let proxy = start_proxy_with(mock.uri().as_str(), |_| {}).await;

    let resp = common::shared_client()
        .get(format!("{}/debug/observer-notes", proxy.url()))
        .send()
        .await
        .expect("notes endpoint answers");
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.expect("notes json");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["sessions"], json!([]));

    proxy.shutdown().await;
}

/// `--observer-model` accepts a routed alias: the observer call follows the
/// proxy's model route table like any other request, while main turns stay on
/// the main upstream.
#[tokio::test]
async fn observer_model_can_be_a_routed_alias() {
    let main = MockServer::start().await;
    let observer = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message("main answer")))
        .mount(&main)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("second pair of eyes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message("learn: none")))
        .mount(&observer)
        .await;

    let proxy = start_proxy_with(main.uri().as_str(), |cfg| {
        cfg.compression = true;
        cfg.observer = true;
        cfg.observer_model = Some("claude-observer".to_string());
        cfg.observer_interval = 1;
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-observer".to_string(),
            prefix_match: false,
            upstream: Some(observer.uri().parse().expect("mock url")),
            translate: false,
            cursor_agent: None,
            target_model: None,
            auth_env: None,
            chat: false,
        }];
    })
    .await;

    assert_eq!(
        post_messages(&proxy.url(), json!([{"role": "user", "content": "hi"}])).await,
        200
    );

    let routed = wait_for_requests(&observer, Duration::from_secs(5), |requests| {
        requests
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("second pair of eyes"))
    })
    .await;
    assert!(
        routed,
        "observer model did not follow the model route table"
    );

    proxy.shutdown().await;
}
