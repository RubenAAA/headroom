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

// ─── Delivery: the note must reach the session and stay there ────────────

const NOTE: &str =
    "learn: high | unverified-tests | No test run appears after the change; ask ops@example.com.";

/// One main-agent turn as Claude Code sends it: session header, optional
/// subagent header, and a tool of its own.
async fn post_turn(
    proxy_url: &str,
    model: &str,
    agent: Option<&str>,
    messages: &serde_json::Value,
) -> u16 {
    let mut request = common::shared_client()
        .post(format!("{proxy_url}/v1/messages"))
        .header("authorization", "Bearer test-key")
        .header("anthropic-version", "2023-06-01")
        .header("x-claude-code-session-id", "sess-1");
    if let Some(agent) = agent {
        request = request.header("x-claude-code-agent-id", agent);
    }
    let response = request
        .json(&json!({
            "model": model,
            "max_tokens": 100,
            // Replay stores a turn only when its stream completes.
            "stream": true,
            "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
            "messages": messages,
        }))
        .send()
        .await
        .expect("proxy answers");
    let status = response.status().as_u16();
    response.bytes().await.expect("body arrives");
    status
}

async fn observed_sessions(proxy_url: &str) -> String {
    let url = format!("{proxy_url}/debug/observer-notes");
    let answer = common::shared_client().get(url).send().await;
    answer.expect("answers").text().await.expect("text")
}

async fn check_counts(proxy_url: &str) -> serde_json::Value {
    let notes: serde_json::Value = common::shared_client()
        .get(format!("{proxy_url}/debug/observer-notes"))
        .send()
        .await
        .expect("notes endpoint answers")
        .json()
        .await
        .expect("notes json");
    notes["checks"].clone()
}

async fn wait_for_count(proxy_url: &str, outcome: &str, at_least: u64) {
    for _ in 0..500 {
        if check_counts(proxy_url).await[outcome].as_u64() >= Some(at_least) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never saw {at_least} {outcome} checks");
}

async fn mount_observer(mock: &MockServer, answer: &str) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("second pair of eyes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message(answer)))
        .mount(mock)
        .await;
}

async fn mount_main(mock: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ANTHROPIC_SSE, "text/event-stream"))
        .mount(mock)
        .await;
}

const ANTHROPIC_SSE: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-5-sonnet-20241022\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0,\"cache_creation_input_tokens\":9000,\"cache_read_input_tokens\":0}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
    "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
    "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
);

const RESPONSES_SSE: &str = concat!(
    "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r1\"}}\n\n",
    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":9010,\"output_tokens\":2,\"input_tokens_details\":{\"cached_tokens\":9000}}}}\n\n",
);

const CHAT_SSE: &str = concat!(
    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"other\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"}}]}\n\n",
    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"other\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"model\":\"other\",\"choices\":[],\"usage\":{\"prompt_tokens\":9010,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":9000}}}\n\n",
    "data: [DONE]\n\n",
);

/// Bodies of main-agent requests, oldest first.
async fn main_bodies(mock: &MockServer) -> Vec<String> {
    mock.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .filter(|b| !b.contains("second pair of eyes"))
        .collect()
}

fn observer_config(cfg: &mut headroom_proxy::config::Config, interval: u32) {
    cfg.compression = true;
    cfg.prefix_replay = true;
    cfg.observer = true;
    cfg.observer_model = Some("claude-observer".to_string());
    cfg.observer_interval = interval;
}

fn first_turn() -> serde_json::Value {
    json!([{"role": "user", "content": "please fix it"}])
}

fn second_turn() -> serde_json::Value {
    json!([
        {"role": "user", "content": "please fix it"},
        {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
        {"role": "user", "content": "continue"}
    ])
}

fn third_turn() -> serde_json::Value {
    let mut messages = second_turn();
    let list = messages.as_array_mut().expect("array");
    list.push(json!({"role": "assistant", "content": [{"type": "text", "text": "more"}]}));
    list.push(json!({"role": "user", "content": "and again"}));
    messages
}

/// A side request does not swallow the note, a client retry carries it again,
/// and the next turn still has it in history.
#[tokio::test]
async fn note_survives_side_requests_retries_and_later_turns() {
    let mock = MockServer::start().await;
    mount_observer(&mock, NOTE).await;
    mount_main(&mock).await;
    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| observer_config(cfg, 1)).await;
    let url = proxy.url();
    let model = "claude-3-5-sonnet-20241022";

    assert_eq!(post_turn(&url, model, None, &first_turn()).await, 200);
    wait_for_count(&url, "finished", 1).await;

    let errand = json!([
        {"role": "user", "content": "please fix it"},
        {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
        {"role": "user", "content": "[SUGGESTION MODE: guess the next prompt]"}
    ]);
    assert_eq!(post_turn(&url, model, None, &errand).await, 200);
    assert!(
        !main_bodies(&mock)
            .await
            .last()
            .unwrap()
            .contains("<observer>")
    );

    for _ in 0..2 {
        assert_eq!(post_turn(&url, model, None, &second_turn()).await, 200);
        assert!(
            main_bodies(&mock)
                .await
                .last()
                .unwrap()
                .contains("<observer>")
        );
    }

    assert_eq!(post_turn(&url, model, None, &third_turn()).await, 200);
    let last = main_bodies(&mock).await.pop().unwrap();
    assert_eq!(last.matches("<observer>").count(), 1, "{last}");

    proxy.shutdown().await;
}

/// On a translated route the note is kept by replay too, and is redacted like
/// the rest of the body.
async fn routed_note_stays_in_history(chat: bool, sse: &str) {
    let main = MockServer::start().await;
    mount_observer(&main, NOTE).await;
    let routed = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse.to_string(), "text/event-stream"))
        .mount(&routed)
        .await;
    let proxy = start_proxy_with(main.uri().as_str(), |cfg| {
        observer_config(cfg, 1);
        cfg.redact_sensitive = true;
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-routed".to_string(),
            prefix_match: false,
            upstream: Some(routed.uri().parse().expect("mock url")),
            translate: true,
            cursor_agent: None,
            target_model: Some("other".to_string()),
            auth_env: None,
            chat,
        }];
    })
    .await;
    let url = proxy.url();

    assert_eq!(
        post_turn(&url, "claude-routed", None, &first_turn()).await,
        200
    );
    wait_for_count(&url, "finished", 1).await;
    assert_eq!(
        post_turn(&url, "claude-routed", None, &second_turn()).await,
        200
    );
    assert_eq!(
        post_turn(&url, "claude-routed", None, &third_turn()).await,
        200
    );

    let bodies = main_bodies(&routed).await;
    for body in &bodies[1..] {
        assert_eq!(body.matches("<observer>").count(), 1, "{body}");
        assert!(!body.contains("ops@example.com"), "{body}");
    }

    proxy.shutdown().await;
}

#[tokio::test]
async fn responses_route_keeps_the_note_and_redacts_it() {
    routed_note_stays_in_history(false, RESPONSES_SSE).await;
}

#[tokio::test]
async fn chat_route_keeps_the_note_and_redacts_it() {
    routed_note_stays_in_history(true, CHAT_SSE).await;
}

/// A summary replaces the first message; the pending note is still found. A
/// subagent's high-severity note also reaches its parent.
#[tokio::test]
async fn note_survives_a_summary_and_reaches_the_parent() {
    let mock = MockServer::start().await;
    mount_observer(&mock, NOTE).await;
    mount_main(&mock).await;
    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| observer_config(cfg, 1)).await;
    let url = proxy.url();
    let model = "claude-3-5-sonnet-20241022";

    assert_eq!(post_turn(&url, model, Some("a1"), &first_turn()).await, 200);
    wait_for_count(&url, "finished", 1).await;

    let summarized = json!([{"role": "user", "content": "Summary of the work so far"}]);
    assert_eq!(post_turn(&url, model, None, &summarized).await, 200);
    let parent = main_bodies(&mock).await.pop().unwrap();
    assert!(parent.contains("(from your subagent a1)"), "{parent}");

    let resumed = json!([{"role": "user", "content": "Another summary"},
        {"role": "assistant", "content": "ok"},
        {"role": "user", "content": "go on"}]);
    assert_eq!(post_turn(&url, model, Some("a1"), &resumed).await, 200);
    let child = main_bodies(&mock).await.pop().unwrap();
    assert!(child.contains("<observer>"), "{child}");

    proxy.shutdown().await;
}

/// A fleet helper is a session of its own. Its high note reaches the lead it
/// names, once. A helper that names none keeps its note to itself, and so does
/// a session outside any fleet that names one.
#[tokio::test]
async fn fleet_helper_note_reaches_the_lead_it_names() {
    let mock = MockServer::start().await;
    mount_observer(&mock, NOTE).await;
    mount_main(&mock).await;
    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| observer_config(cfg, 1)).await;
    let url = proxy.url();
    let helper_turn = async |session: &str, fleet: bool, lead: Option<&str>| {
        let mut request = common::shared_client()
            .post(format!("{url}/v1/messages"))
            .header("authorization", "Bearer test-key")
            .header("anthropic-version", "2023-06-01")
            .header("x-claude-code-session-id", session)
            .header("x-headroom-agent-role", "helper")
            .header("x-headroom-agent-id", "h1");
        if fleet {
            request = request.header("x-headroom-fleet-id", "flt");
        }
        if let Some(lead) = lead {
            request = request.header("x-headroom-lead-session", lead);
        }
        let response = request
            .json(&json!({
                "model": "claude-3-5-sonnet-20241022",
                "max_tokens": 100,
                "stream": true,
                "tools": [{"name": "Bash", "input_schema": {"type": "object"}}],
                "messages": first_turn(),
            }))
            .send()
            .await
            .expect("proxy answers");
        assert_eq!(response.status(), 200);
        response.bytes().await.expect("body arrives");
    };

    let model = "claude-3-5-sonnet-20241022";
    helper_turn("helper-alone", true, None).await;
    helper_turn("no-fleet", false, Some("sess-1")).await;
    wait_for_count(&url, "finished", 2).await;
    // "sess-1" is the session `post_turn` speaks for.
    let sessions = observed_sessions(&url).await;
    assert!(!sessions.contains("cc:sess-1:"), "{sessions}");
    helper_turn("helper-led", true, Some("sess-1")).await;
    wait_for_count(&url, "finished", 3).await;

    // A headless session ends its turns with a system reminder. The note
    // skips a summary request, whose text is thrown away, and waits.
    let summary = json!([
        {"role": "user", "content": "Your task is to create a detailed summary of this"},
        {"role": "system", "content": "a reminder"}]);
    assert_eq!(post_turn(&url, model, None, &summary).await, 200);
    let body = main_bodies(&mock).await.pop().unwrap();
    assert!(!body.contains("from your subagent"), "{body}");

    let lead = json!([{"role": "user", "content": "lead"},
        {"role": "system", "content": "a reminder"}]);
    assert_eq!(post_turn(&url, model, None, &lead).await, 200);
    let body = main_bodies(&mock).await.pop().unwrap();
    assert_eq!(body.matches("from your subagent").count(), 1, "{body}");

    proxy.shutdown().await;
}

/// A lost check is counted and runs again on the next step, not an interval
/// later.
#[tokio::test]
async fn lost_check_is_counted_and_retried_on_the_next_step() {
    let mock = MockServer::start().await;
    mount_observer(&mock, "").await;
    mount_main(&mock).await;
    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| observer_config(cfg, 3)).await;
    let url = proxy.url();
    let model = "claude-3-5-sonnet-20241022";

    for turn in [first_turn(), second_turn(), third_turn()] {
        assert_eq!(post_turn(&url, model, None, &turn).await, 200);
    }
    wait_for_count(&url, "failed", 1).await;
    let mut fourth = third_turn();
    let list = fourth.as_array_mut().expect("array");
    list.push(json!({"role": "assistant", "content": "x"}));
    list.push(json!({"role": "user", "content": "once more"}));
    assert_eq!(post_turn(&url, model, None, &fourth).await, 200);
    wait_for_count(&url, "failed", 2).await;
    let metrics = common::shared_client()
        .get(format!("{url}/metrics"))
        .send()
        .await
        .expect("metrics answer")
        .text()
        .await
        .expect("metrics text");
    assert!(
        metrics.contains("proxy_observer_total{kind=\"empty_answer\"}"),
        "lost checks are not counted on /metrics"
    );
    assert_eq!(check_counts(&url).await["started"], 2);

    proxy.shutdown().await;
}

/// A dropped upstream connection is tried again inside the same check.
#[tokio::test]
async fn check_survives_one_upstream_error() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(body_string_contains("second pair of eyes"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&mock)
        .await;
    mount_observer(&mock, "learn: flaky-link | medium | the link dropped once").await;
    mount_main(&mock).await;
    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        observer_config(cfg, 3);
        // The proxy's own retry would hide the failure from the observer.
        cfg.retry_max_attempts = 1;
    })
    .await;
    let url = proxy.url();

    for turn in [first_turn(), second_turn(), third_turn()] {
        let model = "claude-3-5-sonnet-20241022";
        assert_eq!(post_turn(&url, model, None, &turn).await, 200);
    }
    wait_for_count(&url, "finished", 1).await;
    let counts = check_counts(&url).await;
    assert_eq!(counts["failed"], 0);
    assert_eq!(counts["started"], 1);

    proxy.shutdown().await;
}
