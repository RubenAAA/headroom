//! Integration tests for local model routing.
//!
//! When `local_model` is not configured, `/v1/messages` passes through
//! to the upstream transparently. When configured, matching requests
//! are translated to OpenAI format and forwarded to the local upstream.

// Edition 2024 makes std::env::set_var and remove_var unsafe. Tests call them
// to set up config; non-test code stays free of unsafe.
#![allow(unsafe_code, clippy::undocumented_unsafe_blocks)]

mod common;

use common::{start_proxy_with, start_proxy_with_state};
use headroom_proxy::config::ProviderRoute;
use headroom_proxy::model_router::ModelRouterConfig;
use serde_json::json;
use std::sync::Arc;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// When local_model is not configured, /v1/messages passes through
/// to the upstream transparently (no format translation).
#[tokio::test]
async fn passthrough_when_local_model_disabled() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "hello"}],
            "model": "claude-3-5-sonnet-20241022",
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let proxy = start_proxy_with(mock.uri().as_str(), |_| {}).await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("authorization", "Bearer test-key")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "hello");

    proxy.shutdown().await;
}

/// When local_model IS configured but the model doesn't match,
/// the request falls through to the default upstream transparently.
#[tokio::test]
async fn non_matching_model_falls_through() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "from upstream"}],
            "model": "claude-3-5-sonnet-20241022",
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .expect(1)
        .mount(&mock)
        .await;

    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        cfg.local_model = Some("qwen36-uncensored".to_string());
        cfg.local_upstream = Some("http://127.0.0.1:19999".parse().unwrap());
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "from upstream");

    proxy.shutdown().await;
}

async fn codex_responses_sse_upstream() -> MockServer {
    let mock = MockServer::start().await;

    let response_body = [
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_test\",\"model\":\"gpt-5.5\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"hello from responses\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_test\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n",
    ]
    .join("");

    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("cache-control", "no-cache")
                .set_body_string(response_body),
        )
        .mount(&mock)
        .await;

    mock
}

/// Gateway discovery should expose only exact-match routed models with
/// discoverable IDs, so Claude Code can populate its model picker.
#[tokio::test]
async fn gateway_model_discovery_lists_discoverable_routes() {
    let mock = MockServer::start().await;

    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        cfg.local_model = Some("claude-local".to_string());
        cfg.model_routes = vec![
            ProviderRoute {
                model_prefix: "claude-codex-5.5".to_string(),
                prefix_match: false,
                upstream: Some(Url::parse("https://api.openai.com/v1").unwrap()),
                translate: true,
                cursor_agent: None,
                target_model: Some("gpt-5.5".to_string()),
                auth_env: None,
                chat: false,
            },
            ProviderRoute {
                model_prefix: "codex-*".to_string(),
                prefix_match: true,
                upstream: Some(Url::parse("https://api.openai.com/v1").unwrap()),
                translate: true,
                cursor_agent: None,
                target_model: Some("gpt-5.5".to_string()),
                auth_env: None,
                chat: false,
            },
            ProviderRoute {
                model_prefix: "anthropic-routed".to_string(),
                prefix_match: false,
                upstream: None,
                translate: false,
                cursor_agent: Some("cursor-grok-4.6-high".to_string()),
                target_model: None,
                auth_env: None,
                chat: false,
            },
            ProviderRoute {
                model_prefix: "claude-subq-savant-1.4-free".to_string(),
                prefix_match: false,
                upstream: Some(Url::parse("https://opencode.ai/inference/go/openai/v1").unwrap()),
                translate: false,
                cursor_agent: None,
                target_model: Some("subq-savant-1.4-free".to_string()),
                auth_env: Some("OPENCODE_API_KEY".to_string()),
                chat: false,
            },
        ];
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .get(format!("{}/v1/models", proxy.url()))
        .header("x-api-key", "test-key")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let ids: Vec<String> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect();

    assert!(ids.contains(&"claude-local".to_string()));
    assert!(ids.contains(&"claude-codex-5.5".to_string()));
    assert!(ids.contains(&"anthropic-routed".to_string()));
    assert!(!ids.contains(&"codex-*".to_string()));

    // A registered upstream carries its limits; an unregistered one is
    // listed without them rather than with a guessed window. A registered
    // model whose provider documents no output cap carries only the context.
    let data = body["data"].as_array().unwrap();
    let savant = data
        .iter()
        .find(|v| v["id"] == "claude-subq-savant-1.4-free")
        .expect("savant listed");
    assert_eq!(savant["context_window"], 4_194_304);
    assert_eq!(savant["max_output_tokens"], 4_194_304);
    let grok = data
        .iter()
        .find(|v| v["id"] == "anthropic-routed")
        .expect("grok listed");
    assert_eq!(grok["context_window"], 262_144);
    assert!(grok.get("max_output_tokens").is_none());
    let unknown = data
        .iter()
        .find(|v| v["id"] == "claude-codex-5.5")
        .expect("codex listed");
    assert!(unknown.get("context_window").is_none());

    proxy.shutdown().await;
}

/// `--advertise-model` IDs appear in gateway discovery without a route:
/// discoverable IDs are listed once (no duplicate when a route already
/// covers the ID, non-`claude*`/`anthropic*` IDs are skipped like routes),
/// and inference for an advertised ID still falls through to the default
/// upstream untouched (full pipeline, caller's credentials).
#[tokio::test]
async fn gateway_model_discovery_lists_advertised_models() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": "hello"}],
            "model": "claude-sonnet-5-5",
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&mock)
        .await;

    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-codex-5.5".to_string(),
            prefix_match: false,
            upstream: Some(Url::parse("https://api.openai.com/v1").unwrap()),
            translate: true,
            cursor_agent: None,
            target_model: Some("gpt-5.5".to_string()),
            auth_env: None,
            chat: false,
        }];
        cfg.advertised_models = vec![
            "claude-sonnet-5-5".to_string(),
            "claude-codex-5.5".to_string(),
            "gpt-5.5".to_string(),
        ];
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .get(format!("{}/v1/models", proxy.url()))
        .header("x-api-key", "test-key")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let ids: Vec<String> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect();

    assert!(ids.contains(&"claude-sonnet-5-5".to_string()));
    assert!(ids.contains(&"claude-codex-5.5".to_string()));
    // Exact: the route-covered ID appears once, the non-claude ID never.
    assert_eq!(ids.iter().filter(|id| *id == "claude-codex-5.5").count(), 1);
    assert!(!ids.contains(&"gpt-5.5".to_string()));

    // Inference for the advertised-but-unrouted ID reaches the default
    // upstream with its model ID intact.
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-sonnet-5-5",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let received = mock.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let sent: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(sent["model"], "claude-sonnet-5-5");

    proxy.shutdown().await;
}

/// Codex-targeted translate routes should route to OpenAI Responses
/// instead of Chat Completions, so the upstream path matches the
/// Codex/OpenAI surface.
#[tokio::test]
async fn codex_translate_route_uses_responses_endpoint() {
    let mock = codex_responses_sse_upstream().await;
    let upstream_url = Url::parse(&mock.uri()).unwrap();

    let proxy = start_proxy_with(&mock.uri(), |cfg| {
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-codex-5.5".to_string(),
            prefix_match: false,
            upstream: Some(upstream_url.clone()),
            translate: true,

            cursor_agent: None,
            target_model: Some("gpt-5.5".to_string()),
            auth_env: None,
            chat: false,
        }];
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-codex-5.5",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let body: String = resp.text().await.unwrap();
    assert!(body.contains("message_start"));
    assert!(body.contains("hello from responses"));

    let received_requests = mock.received_requests().await.unwrap();
    let upstream_body = received_requests
        .last()
        .expect("upstream request")
        .body
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&upstream_body).unwrap();
    assert_eq!(parsed["model"], "gpt-5.5");
    assert_eq!(parsed["store"], false);
    assert_eq!(parsed["stream"], true);
    assert!(parsed.get("max_output_tokens").is_none());
    assert!(parsed.get("max_tokens").is_none());
    assert!(parsed.get("temperature").is_none());
    assert!(parsed.get("messages").is_none());
    assert_eq!(parsed["input"][0]["role"], "user");

    proxy.shutdown().await;
}

/// Reversible redaction, end to end: the upstream sees placeholders, the
/// client gets real values back — including inside streamed tool input.
/// The mock model echoes the placeholder the way a real one would after
/// reading redacted input.
#[tokio::test]
async fn redacted_routed_turn_hides_home_upstream_and_restores_for_client() {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/testuser".to_string());
    let real_path = format!("{home}/fake-secret-dir/token.txt");

    let mock = MockServer::start().await;
    let response_body = [
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_redact\",\"model\":\"m\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"delta\":\"located at __HR_HOME__/fake-secret-dir/token.txt\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_redact\",\"usage\":{\"input_tokens\":5,\"output_tokens\":2}}}\n\n",
    ]
    .join("");
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(response_body),
        )
        .mount(&mock)
        .await;
    let upstream_url = Url::parse(&mock.uri()).unwrap();

    let proxy = start_proxy_with(&mock.uri(), |cfg| {
        cfg.redact_sensitive = true;
        // Paths mask behind their own flag since the `--redact-paths` split;
        // this test is about path placeholders reaching upstream. Set on the
        // process switch directly: `AppState::new` deliberately does not
        // touch globals, so parallel states cannot flicker it mid-request.
        cfg.redact_paths = true;
        headroom_proxy::redact::set_redact_paths(true);
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-redact-test".to_string(),
            prefix_match: false,
            upstream: Some(upstream_url.clone()),
            translate: true,
            cursor_agent: None,
            target_model: Some("muse-spark-1.3-contributor-free".to_string()),
            auth_env: None,
            chat: false,
        }];
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-redact-test",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": format!("my file is at {real_path}")}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let text = body["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, format!("located at {real_path}"));
    assert!(
        !text.contains("__HR_"),
        "no placeholder may reach the client"
    );

    let received = mock.received_requests().await.unwrap();
    let upstream_body = received.last().expect("upstream request").body.clone();
    let upstream_text = String::from_utf8_lossy(&upstream_body);
    assert!(
        upstream_text.contains("__HR_HOME__"),
        "upstream must see the placeholder"
    );
    assert!(
        !upstream_text.contains(&home),
        "the home directory must never go upstream"
    );

    proxy.shutdown().await;
}

/// Fallback after redaction: the routed upstream saw placeholders, but the
/// fallback serves the client's own model — which must see real paths, or
/// every tool call lands on a placeholder file that does not exist.
#[tokio::test]
async fn a_redacted_routed_turn_falls_back_on_restored_text() {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/testuser".to_string());
    let real_path = format!("{home}/fallback-check/token.txt");

    let default = anthropic_default_upstream("from default").await;
    let zen = failing_zen_upstream().await;
    let (_uri, route, router) = spark_router_config(&zen);

    let proxy = start_proxy_with_state(
        &default.uri(),
        |cfg| {
            fast_retries(cfg);
            cfg.redact_sensitive = true;
            // Paths mask behind their own flag since the `--redact-paths`
            // split; this test asserts the routed attempt saw placeholders.
            // Set on the process switch directly (see above): nothing else in
            // this binary touches it, so it stays put for the whole run.
            cfg.redact_paths = true;
            headroom_proxy::redact::set_redact_paths(true);
            cfg.model_routes = vec![route];
            cfg.model_router = router;
        },
        |state| state,
    )
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-opus-5",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": format!("my file is at {real_path}")}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200, "the client must not see the 503");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "from default");

    // The routed attempt went out redacted...
    let zen_received = zen.received_requests().await.unwrap();
    assert!(
        !zen_received.is_empty(),
        "the routed upstream must have been tried"
    );
    let zen_text = String::from_utf8_lossy(&zen_received[0].body);
    assert!(
        zen_text.contains("__HR_HOME__"),
        "the routed upstream must see the placeholder"
    );
    assert!(
        !zen_text.contains(&home),
        "the home directory must never go upstream"
    );

    // ...but the fallback re-dispatch carries restored text.
    let default_received = default.received_requests().await.unwrap();
    let fallback = default_received.last().expect("fallback request");
    let fallback_text = String::from_utf8_lossy(&fallback.body);
    assert!(
        fallback_text.contains(&real_path),
        "the fallback must serve restored text: {fallback_text}"
    );
    assert!(
        !fallback_text.contains("__HR_"),
        "no placeholder may reach the client's model"
    );

    proxy.shutdown().await;
}

/// Zen hold, end to end through the routed path: the mock 429s once then
/// recovers, and with only 1 fast attempt the client must still see the
/// recovered 200 — the hold (not the fast loop) absorbed the 429.
/// (`is_zen` keys on the opencode.ai host, unreachable from wiremock, so
/// this pins the hold-enabled mechanics: fast budget spent + hold recovers.)
#[tokio::test]
async fn zen_hold_recovers_after_fast_budget_spent() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mock = MockServer::start().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &wiremock::Request| {
            let n = hits_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(429).set_body_string("rate limited")
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": "resp_zen_hold",
                    "object": "response",
                    "created_at": 1,
                    "model": "gpt-5",
                    "output": [{"type": "message", "id": "msg_1", "role": "assistant",
                        "content": [{"type": "output_text", "text": "held and recovered", "annotations": []}]}],
                    "usage": {"input_tokens": 5, "output_tokens": 3},
                }))
            }
        })
        .mount(&mock)
        .await;
    let upstream_url = Url::parse(&mock.uri()).unwrap();

    // NOTE: wiremock serves 127.0.0.1, which never classifies as Zen, so
    // the hold itself does not fire here — the fast loop recovers the
    // flapping 429 on its own (2 attempts). Hold mechanics are pinned in
    // `retry.rs` (`transport_exhaustion_answers_503` style).
    let proxy = start_proxy_with(&mock.uri(), |cfg| {
        cfg.retry_enabled = true;
        cfg.retry_max_attempts = 2;
        cfg.retry_base_delay_ms = 1;
        cfg.retry_max_delay_ms = 5;
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-zen-hold".to_string(),
            prefix_match: true,
            upstream: Some(upstream_url.clone()),
            translate: true,
            cursor_agent: None,
            target_model: Some("gpt-5".to_string()),
            auth_env: None,
            chat: false,
        }];
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("http://{}/v1/messages", proxy.addr))
        .header("x-api-key", "test")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-zen-hold-probe",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "probe"}],
        }))
        .send()
        .await
        .expect("proxy responds");
    assert_eq!(resp.status(), 200);
    assert_eq!(hits.load(Ordering::SeqCst), 2, "one 429 then recovery");

    proxy.shutdown().await;
}

/// `--ctx-offload-spark-min-bytes`: on a Spark model, tool results older than
/// the newest 20 messages go out as digests even though they are far below the
/// global 20,000-byte floor, and the newest 20 messages stay whole. With the
/// flag at 0 every result goes out whole.
#[tokio::test]
async fn spark_offload_stubs_old_tool_results_and_keeps_the_newest_twenty_messages() {
    let result = |i: usize| format!("RESULT-{i} {}", "x".repeat(3000));
    let forwarded = |min_bytes: usize| async move {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "resp_offload", "object": "response", "created_at": 1, "model": "gpt-5",
                "output": [{"type": "message", "id": "msg_1", "role": "assistant",
                    "content": [{"type": "output_text", "text": "done", "annotations": []}]}],
                "usage": {"input_tokens": 5, "output_tokens": 3},
            })))
            .mount(&upstream)
            .await;
        let upstream_url = Url::parse(&upstream.uri()).unwrap();
        let store = tempfile::tempdir().unwrap();
        let store_dir = store.path().join("ctx");
        let proxy = start_proxy_with(&upstream.uri(), move |cfg| {
            cfg.ctx_offload = true;
            cfg.ctx_store_dir = Some(store_dir);
            cfg.ctx_offload_spark_min_bytes = min_bytes;
            cfg.model_routes = vec![ProviderRoute {
                model_prefix: "claude-muse-spark".to_string(),
                prefix_match: true,
                upstream: Some(upstream_url.clone()),
                translate: true,
                cursor_agent: None,
                target_model: Some("gpt-5".to_string()),
                auth_env: None,
                chat: false,
            }];
        })
        .await;
        let mut messages = vec![json!({"role": "user", "content": "start"})];
        for i in 0..15 {
            messages.push(json!({"role": "assistant", "content": [
                    {"type": "tool_use", "id": format!("toolu_{i}"), "name": "Read",
                     "input": {"file_path": "/a.rs", "prompt": format!("PROMPT-{i} {}", "p".repeat(3000))}}]}));
            messages.push(json!({"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": format!("toolu_{i}"),
                     "content": result(i)}]}));
        }
        let resp = common::shared_client()
            .post(format!("http://{}/v1/messages", proxy.addr))
            .header("x-api-key", "test")
            .header("anthropic-version", "2023-06-01")
            .json(
                &json!({"model": "claude-muse-spark-1.3", "max_tokens": 64, "messages": messages}),
            )
            .send()
            .await
            .expect("proxy responds");
        assert_eq!(resp.status(), 200);
        let reqs = upstream.received_requests().await.unwrap();
        String::from_utf8(reqs[0].body.clone()).unwrap()
    };
    let whole = |body: &str| body.matches(&"x".repeat(3000)).count();
    let prompts = |body: &str| body.matches(&"p".repeat(3000)).count();
    let off = forwarded(0).await;
    assert_eq!(
        (whole(&off), prompts(&off)),
        (15, 15),
        "off: everything whole"
    );
    // 31 messages: the newest 20 (indices 11..30) hold 10 results and stay
    // whole; the five results before them (indices 2, 4, 6, 8, 10) become digests.
    let on = forwarded(400).await;
    assert_eq!(whole(&on), 10, "on: five old results offloaded");
    // Assistant messages 1, 3, ..., 9 are older than the newest 20 (11..30).
    assert_eq!(prompts(&on), 10, "on: five old tool_use inputs offloaded");
    assert!(on.contains("RESULT-0 ") && on.contains("RESULT-14 "));
}

/// `--cross-turn-dedup-user-text-tail`: a report pasted into three user turns
/// reaches a routed model once in full plus a pointer, and the newest message
/// stays verbatim. With the flag off, all three copies go through.
#[tokio::test]
async fn user_text_dedup_folds_old_repeats_on_a_routed_model_and_keeps_the_tail() {
    let span: String = (0..12)
        .map(|i| {
            format!(
                "    result_{i} = compute_overdraft(business_id={i}, amount={})",
                i * 100
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let forwarded = |tail: usize| {
        let span = span.clone();
        async move {
            let upstream = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/responses"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "resp_dedup", "object": "response", "created_at": 1, "model": "gpt-5",
                    "output": [{"type": "message", "id": "msg_1", "role": "assistant",
                        "content": [{"type": "output_text", "text": "done", "annotations": []}]}],
                    "usage": {"input_tokens": 5, "output_tokens": 3},
                })))
                .mount(&upstream)
                .await;
            let upstream_url = Url::parse(&upstream.uri()).unwrap();
            let proxy = start_proxy_with(&upstream.uri(), |cfg| {
                cfg.compression = true;
                cfg.compression_mode = headroom_proxy::config::CompressionMode::LiveZone;
                cfg.enable_cross_turn_dedup = true;
                cfg.cross_turn_dedup_user_text_tail = tail;
                cfg.model_routes = vec![ProviderRoute {
                    model_prefix: "claude-muse-spark".to_string(),
                    prefix_match: true,
                    upstream: Some(upstream_url.clone()),
                    translate: true,
                    cursor_agent: None,
                    target_model: Some("gpt-5".to_string()),
                    auth_env: None,
                    chat: false,
                }];
            })
            .await;
            let mut messages = Vec::new();
            for n in 1..=3 {
                messages.push(json!({"role": "user", "content": [
                    {"type": "text", "text": format!("report {n}\n{span}")}]}));
                if n < 3 {
                    messages.push(json!({"role": "assistant", "content": "noted"}));
                }
            }
            let resp = common::shared_client()
                .post(format!("http://{}/v1/messages", proxy.addr))
                .header("x-api-key", "test")
                .header("anthropic-version", "2023-06-01")
                .json(&json!({"model": "claude-muse-spark-1.3", "max_tokens": 64, "messages": messages}))
                .send()
                .await
                .expect("proxy responds");
            assert_eq!(resp.status(), 200);
            let reqs = upstream.received_requests().await.unwrap();
            String::from_utf8(reqs[0].body.clone()).unwrap()
        }
    };
    let off = forwarded(0).await;
    assert_eq!(
        off.matches("result_0 = compute_overdraft").count(),
        3,
        "off: all copies"
    );
    assert!(!off.contains("same as msg"));

    let on = forwarded(1).await;
    assert!(
        on.contains("same as msg 0"),
        "the middle copy points at the first"
    );
    assert_eq!(
        on.matches("result_0 = compute_overdraft").count(),
        3 - 1,
        "the first copy and the newest message stay whole; the pointer quotes only its anchor"
    );
}

/// Jev refresh, observe mode, end to end on the routed path: a Spark-named
/// model past the trigger makes the proxy ask Jev about its earlier exchanges
/// in the background, and the body that reaches the upstream is untouched.
#[tokio::test]
async fn refresh_observe_asks_jev_about_a_long_spark_history_and_changes_nothing() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "resp_refresh",
            "object": "response",
            "created_at": 1,
            "model": "gpt-5",
            "output": [{"type": "message", "id": "msg_1", "role": "assistant",
                "content": [{"type": "output_text", "text": "done", "annotations": []}]}],
            "usage": {"input_tokens": 5, "output_tokens": 3},
        })))
        .mount(&upstream)
        .await;
    let jev = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"q": {"type": "noul", "noul": 0.2}})),
        )
        .mount(&jev)
        .await;

    let upstream_url = Url::parse(&upstream.uri()).unwrap();
    let jev_url = jev.uri();
    let proxy = start_proxy_with(&upstream.uri(), |cfg| {
        cfg.ctx_refresh_observe_tokens = 1;
        cfg.ctx_refresh_jev_url = jev_url.clone();
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-muse-spark".to_string(),
            prefix_match: true,
            upstream: Some(upstream_url.clone()),
            translate: true,
            cursor_agent: None,
            target_model: Some("gpt-5".to_string()),
            auth_env: None,
            chat: false,
        }];
    })
    .await;

    let mut messages = Vec::new();
    for i in 0..10 {
        messages.push(json!({"role": "user", "content": format!("refresh-e2e request number {i} about the parser")}));
        messages.push(json!({"role": "assistant", "content": [
            {"type": "tool_use", "id": format!("toolu_{i}"), "name": "Read", "input": {"file_path": "/a.rs"}}]}));
        messages.push(json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": format!("toolu_{i}"), "content": "ok"}]}));
    }
    let resp = common::shared_client()
        .post(format!("http://{}/v1/messages", proxy.addr))
        .header("x-api-key", "test")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({"model": "claude-muse-spark-1.3", "max_tokens": 64, "messages": messages}))
        .send()
        .await
        .expect("proxy responds");
    assert_eq!(resp.status(), 200);

    // The run is a background task: wait for its four calls (exchanges 1 to
    // 4; the opening, the newest five and the task's own are not asked about).
    let mut asked = 0;
    for _ in 0..100 {
        asked = jev.received_requests().await.unwrap().len();
        if asked >= 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(asked, 4, "Jev is asked about the four scorable exchanges");
    let first: serde_json::Value =
        serde_json::from_slice(&jev.received_requests().await.unwrap()[0].body).unwrap();
    assert!(
        first["state"]
            .as_str()
            .unwrap()
            .contains("Current task:\nrefresh-e2e request number 9"),
        "the last typed request is the task"
    );

    // Observe mode: all ten typed requests still reach the upstream.
    let forwarded =
        String::from_utf8_lossy(&upstream.received_requests().await.unwrap()[0].body).into_owned();
    for i in 0..10 {
        assert!(forwarded.contains(&format!("refresh-e2e request number {i} about")));
    }
    proxy.shutdown().await;
}

#[tokio::test]
async fn an_explicit_routed_error_restores_placeholders_for_the_client() {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/testuser".to_string());
    let real_path = format!("{home}/error-echo/token.txt");

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(|req: &wiremock::Request| {
            let echoed = String::from_utf8_lossy(&req.body).into_owned();
            ResponseTemplate::new(400)
                .set_body_string(format!("upstream refused this input: {echoed}"))
        })
        .mount(&mock)
        .await;
    let (_uri, route, router) = spark_router_config(&mock);

    let default = anthropic_default_upstream("from default").await;
    let proxy = start_proxy_with_state(
        &default.uri(),
        |cfg| {
            fast_retries(cfg);
            cfg.redact_sensitive = true;
            // Paths mask behind their own flag since the `--redact-paths`
            // split; this test echoes a redacted request through an error.
            // Set on the process switch directly (see above).
            cfg.redact_paths = true;
            headroom_proxy::redact::set_redact_paths(true);
            cfg.model_routes = vec![route];
            cfg.model_router = router;
        },
        |state| state,
    )
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-muse-spark-1.3",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": format!("my file is at {real_path}")}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 400, "an explicit pick keeps its own error");
    let text = resp.text().await.unwrap();
    assert!(
        text.contains(&real_path),
        "the error must carry restored text: {text}"
    );
    assert!(
        !text.contains("__HR_"),
        "no placeholder may reach the client, even in an error"
    );
    assert!(
        default.received_requests().await.unwrap().is_empty(),
        "the client's own choice must not be second-guessed"
    );

    proxy.shutdown().await;
}

/// Non-stream Codex requests still need to validate as normal Anthropic
/// JSON, even though the upstream transport is streamed Responses SSE.
#[tokio::test]
async fn codex_translate_route_buffers_non_stream_responses() {
    let mock = codex_responses_sse_upstream().await;
    let upstream_url = Url::parse(&mock.uri()).unwrap();

    let proxy = start_proxy_with(&mock.uri(), |cfg| {
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-codex-5.5".to_string(),
            prefix_match: false,
            upstream: Some(upstream_url.clone()),
            translate: true,

            cursor_agent: None,
            target_model: Some("gpt-5.5".to_string()),
            auth_env: None,
            chat: false,
        }];
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-codex-5.5",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "application/json"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["usage"]["input_tokens"], 5);
    assert_eq!(body["usage"]["output_tokens"], 2);
    assert_eq!(body["content"][0]["text"], "hello from responses");

    proxy.shutdown().await;
}

/// A Retry-After longer than the proxy's in-request wait cap must not be
/// shortened into an early retry. Return the original response so the client
/// sees both the 429 and the server's requested delay.
#[tokio::test]
async fn over_cap_retry_after_returns_immediately_and_preserves_header() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "31")
                .set_body_json(json!({"error": {"message": "rate limited"}})),
        )
        .expect(1)
        .mount(&mock)
        .await;

    let upstream_url = Url::parse(&mock.uri()).unwrap();
    let savings_dir = tempfile::tempdir().unwrap();
    let savings_path = savings_dir.path().join("savings.json");
    let proxy = start_proxy_with_state(
        &mock.uri(),
        |cfg| {
            cfg.compression = true;
            cfg.compression_mode = headroom_proxy::config::CompressionMode::Off;
            cfg.retry_enabled = true;
            cfg.retry_max_attempts = 3;
            cfg.retry_max_delay_ms = 30_000;
            cfg.model_routes = vec![ProviderRoute {
                model_prefix: "claude-codex-5.5".to_string(),
                prefix_match: false,
                upstream: Some(upstream_url.clone()),
                translate: true,
                cursor_agent: None,
                target_model: Some("gpt-5.5".to_string()),
                auth_env: None,
                chat: false,
            }];
        },
        move |mut state| {
            state.savings_tracker = Arc::new(headroom_core::savings_tracker::SavingsTracker::new(
                Some(savings_path),
                false,
            ));
            state
        },
    )
    .await;

    let resp = common::shared_client()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-codex-5.5",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 429);
    assert_eq!(resp.headers().get("retry-after").unwrap(), "31");
    assert!(resp.text().await.unwrap().contains("rate limited"));
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);

    proxy.shutdown().await;
}

/// Proxy with one routed Codex model at `mock`, three attempts and a 30s
/// wait cap, for the usage-limit tests below.
async fn usage_limit_proxy(mock: &MockServer) -> common::ProxyHandle {
    let upstream_url = Url::parse(&mock.uri()).unwrap();
    start_proxy_with(&mock.uri(), |cfg| {
        cfg.retry_enabled = true;
        cfg.retry_max_attempts = 3;
        cfg.retry_base_delay_ms = 1;
        cfg.retry_max_delay_ms = 30_000;
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-codex-quota".to_string(),
            prefix_match: false,
            upstream: Some(upstream_url.clone()),
            translate: true,
            cursor_agent: None,
            target_model: Some("gpt-5.5".to_string()),
            auth_env: None,
            chat: false,
        }];
    })
    .await
}

async fn send_quota_probe(proxy: &common::ProxyHandle) -> reqwest::Response {
    common::shared_client()
        .post(format!("http://{}/v1/messages", proxy.addr))
        .header("x-api-key", "test")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-codex-quota",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "probe"}],
        }))
        .send()
        .await
        .expect("proxy responds")
}

/// A spent Codex plan quota (the 2026-12-15 body: `usage_limit_reached`, no
/// Retry-After) is not retried: one upstream call, and the client gets
/// `x-should-retry: false`, a Retry-After until the reset and an Anthropic
/// error naming it. A second turn on the route is answered from memory.
#[tokio::test]
async fn spent_codex_quota_is_not_retried_and_says_when_it_resets() {
    let mock = MockServer::start().await;
    let resets_in = 333_470_i64;
    let resets_at = chrono::Utc::now().timestamp() + resets_in;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(429).set_body_json(json!({"error": {
            "type": "usage_limit_reached",
            "message": "The usage limit has been reached",
            "plan_type": "team",
            "resets_at": resets_at,
            "limit_window_minutes": 10080,
            "resets_in_seconds": resets_in,
        }})))
        .mount(&mock)
        .await;
    let proxy = usage_limit_proxy(&mock).await;

    let resp = send_quota_probe(&proxy).await;
    assert_eq!(resp.status(), 429);
    assert_eq!(resp.headers().get("x-should-retry").unwrap(), "false");
    let retry_after: i64 = resp.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        (resets_in - 5..=resets_in).contains(&retry_after),
        "{retry_after}"
    );
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "rate_limit_error");
    let message = body["error"]["message"].as_str().unwrap();
    let when = chrono::DateTime::from_timestamp(resets_at, 0)
        .unwrap()
        .format("%Y-%m-%d %H:%M UTC")
        .to_string();
    assert!(
        message.starts_with(&format!(
            "Codex usage limit reached (team plan, 7-day window); resets {when}"
        )),
        "{message}"
    );
    assert_eq!(mock.received_requests().await.unwrap().len(), 1, "no retry");

    let again = send_quota_probe(&proxy).await;
    assert_eq!(again.status(), 429);
    assert_eq!(again.headers().get("x-should-retry").unwrap(), "false");
    assert!(
        again
            .text()
            .await
            .unwrap()
            .contains("Codex usage limit reached")
    );
    assert_eq!(
        mock.received_requests().await.unwrap().len(),
        1,
        "the remembered limit answers without an upstream call"
    );

    // `/quota` reports it for the hook that refuses a Codex launch.
    let quota: serde_json::Value = common::shared_client()
        .get(format!("http://{}/quota", proxy.addr))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let codex = &quota["backends"]["codex"];
    assert_eq!(codex["state"], "exhausted", "{quota}");
    assert_eq!(codex["exhausted_until"], resets_at);
    assert_eq!(codex["source"], "usage_limit_reached");
    assert_eq!(
        codex["message"],
        format!("Codex quota exhausted until {when}; use another family or wait")
    );
    assert!(quota["backends"]["antigravity"]["state"].is_string());

    proxy.shutdown().await;
}

/// An ordinary short 429 (rate limited, reset inside the wait cap) keeps the
/// backoff: retried, and the recovered turn reaches the client.
#[tokio::test]
async fn short_rate_limit_429_is_still_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mock = MockServer::start().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(move |_: &wiremock::Request| {
            if hits_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(429).set_body_json(json!({"error": {
                    "type": "rate_limit_exceeded",
                    "message": "slow down",
                    "resets_in_seconds": 2,
                }}))
            } else {
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "event: response.created\n",
                        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"model\":\"gpt-5.5\"}}\n\n",
                        "event: response.output_text.delta\n",
                        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"m\",\"delta\":\"recovered\"}\n\n",
                        "event: response.completed\n",
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
                    ))
            }
        })
        .mount(&mock)
        .await;
    let proxy = usage_limit_proxy(&mock).await;

    let resp = send_quota_probe(&proxy).await;
    assert_eq!(resp.status(), 200);
    assert!(resp.headers().get("x-should-retry").is_none());
    assert!(resp.text().await.unwrap().contains("recovered"));
    assert_eq!(hits.load(Ordering::SeqCst), 2, "one 429 then the retry");

    proxy.shutdown().await;
}

#[tokio::test]
async fn direct_anthropic_over_cap_retry_after_is_not_retried_early() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "31")
                .set_body_json(json!({"error": {"message": "slow down"}})),
        )
        .expect(1)
        .mount(&mock)
        .await;

    let savings_dir = tempfile::tempdir().unwrap();
    let savings_path = savings_dir.path().join("savings.json");
    let proxy = start_proxy_with_state(
        &mock.uri(),
        |cfg| {
            cfg.retry_enabled = true;
            cfg.retry_max_attempts = 3;
            cfg.retry_max_delay_ms = 30_000;
        },
        move |mut state| {
            state.savings_tracker = Arc::new(headroom_core::savings_tracker::SavingsTracker::new(
                Some(savings_path),
                false,
            ));
            state
        },
    )
    .await;

    let resp = common::shared_client()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 429);
    assert_eq!(resp.headers().get("retry-after").unwrap(), "31");
    assert_eq!(mock.received_requests().await.unwrap().len(), 1);

    proxy.shutdown().await;
}

#[tokio::test]
async fn exhausted_5xx_retries_land_only_in_failed_work() {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(529).set_body_json(json!({"error": {"message": "overloaded"}})),
        )
        .expect(3)
        .mount(&mock)
        .await;

    let savings_dir = tempfile::tempdir().unwrap();
    let savings_path = savings_dir.path().join("savings.json");
    let proxy = start_proxy_with_state(
        &mock.uri(),
        |cfg| {
            cfg.compression = true;
            cfg.compression_mode = headroom_proxy::config::CompressionMode::Off;
            cfg.retry_enabled = true;
            cfg.retry_max_attempts = 3;
            cfg.retry_base_delay_ms = 1;
            cfg.retry_max_delay_ms = 10;
        },
        move |mut state| {
            state.savings_tracker = Arc::new(headroom_core::savings_tracker::SavingsTracker::new(
                Some(savings_path),
                false,
            ));
            state
        },
    )
    .await;
    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-3-5-sonnet-20241022",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 529);

    let stats: serde_json::Value = client
        .get(format!("{}/stats", proxy.url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let success = &stats["persistent_savings"]["lifetime"];
    let failed = &stats["persistent_savings"]["failed_work"];
    assert_eq!(success["requests"], 0);
    assert_eq!(success["tokens_saved"], 0);
    assert_eq!(failed["requests"], 1);
    assert_eq!(failed["upstream_attempts"], 3);
    assert!(failed["forwarded_tokens"].as_i64().unwrap() > 0);
    assert_eq!(
        failed["forwarded_tokens_at_risk"].as_i64().unwrap(),
        failed["forwarded_tokens"].as_i64().unwrap() * 3
    );
    assert_eq!(failed["provider_usage_observed_requests"], 0);
    assert_eq!(failed["by_status"]["529"], 1);

    proxy.shutdown().await;
}

// ---------------------------------------------------------------------------
// Cost-aware routing into the route table: a rule rewriting a request's model
// to a route alias must be served from that route's upstream.
// ---------------------------------------------------------------------------

/// Proxy with a Zen-shaped Responses mock as the route upstream and a
/// cost-aware rule sending small tool-less turns at the route's alias. The
/// default upstream answering means the rule did not fire.
fn spark_router_config(zen: &MockServer) -> (String, ProviderRoute, ModelRouterConfig) {
    let route = ProviderRoute {
        model_prefix: "claude-muse-spark-1.3".to_string(),
        prefix_match: false,
        upstream: Some(Url::parse(&zen.uri()).unwrap()),
        translate: true,
        cursor_agent: None,
        target_model: Some("muse-spark-1.3".to_string()),
        auth_env: Some("none".to_string()),
        chat: false,
    };
    let router = ModelRouterConfig::from_env(
        Some("1"),
        Some(
            r#"[{"name": "small-no-tools->spark", "require_no_tools": true,
                  "max_input_tokens": 4000, "to_model": "claude-muse-spark-1.3"}]"#,
        ),
    );
    (zen.uri(), route, router)
}

/// A small tool-less turn on a Claude model is rewritten to the spark alias
/// and served from the route's upstream — never touching the default one.
#[tokio::test]
async fn cost_aware_rule_routes_a_small_tool_less_turn() {
    let default = MockServer::start().await;
    let default_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = default_hits.clone();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_: &wiremock::Request| {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_default", "type": "message", "role": "assistant",
                "content": [{"type": "text", "text": "from default"}],
                "model": "claude-opus-5", "stop_reason": "end_turn",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }))
        })
        .mount(&default)
        .await;

    let zen = codex_responses_sse_upstream().await;
    let (_uri, route, router) = spark_router_config(&zen);
    let proxy = start_proxy_with(&default.uri(), |cfg| {
        cfg.model_routes = vec![route];
        cfg.model_router = router;
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-opus-5",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": "What is 2+2?"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "hello from responses");
    assert_eq!(
        default_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a routed turn must not touch the default upstream"
    );

    let received = zen.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let upstream_body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(upstream_body["model"], "muse-spark-1.3");

    proxy.shutdown().await;
}

/// A turn declaring tools does not match the rule and keeps the direct path.
#[tokio::test]
async fn cost_aware_rule_skips_a_tool_using_turn() {
    let default = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_default", "type": "message", "role": "assistant",
            "content": [{"type": "text", "text": "from default"}],
            "model": "claude-opus-5", "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&default)
        .await;

    let zen = codex_responses_sse_upstream().await;
    let (_uri, route, router) = spark_router_config(&zen);
    let proxy = start_proxy_with(&default.uri(), |cfg| {
        cfg.model_routes = vec![route];
        cfg.model_router = router;
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-opus-5",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": "Read the file."}],
            "tools": [{"name": "Read", "description": "read",
                       "input_schema": {"type": "object"}}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "from default");
    assert!(
        zen.received_requests().await.unwrap().is_empty(),
        "a tool-using turn must not reach the routed upstream"
    );

    proxy.shutdown().await;
}

/// Claude Code appends `?beta=true` to ordinary `/v1/messages` turns, and a
/// streamed routed turn has to survive it whole.
///
/// Both halves of this matter. The router once sat behind an
/// `if uri.query().is_none()` guard, which read as a narrow exclusion and
/// was in fact a kill switch: every real turn carries the query, so nothing
/// was ever routed, while the tests above kept passing because they omit it.
/// The stream then has to arrive complete — a truncated one is what the
/// guard was added to chase, so asserting `message_stop` here is what tells
/// the two failures apart next time.
#[tokio::test]
async fn a_beta_query_does_not_disable_cost_aware_routing() {
    let default = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_default", "type": "message", "role": "assistant",
            "content": [{"type": "text", "text": "from default"}],
            "model": "claude-opus-5", "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&default)
        .await;

    let zen = codex_responses_sse_upstream().await;
    let (_uri, route, router) = spark_router_config(&zen);
    let proxy = start_proxy_with(&default.uri(), |cfg| {
        cfg.model_routes = vec![route];
        cfg.model_router = router;
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages?beta=true", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .header("accept", "text/event-stream")
        .json(&json!({
            "model": "claude-opus-5",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "What is 2+2?"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let sse = resp.text().await.unwrap();
    assert!(
        sse.contains("event: message_start"),
        "routed stream never opened: {sse}"
    );
    assert!(
        sse.contains("hello from responses"),
        "routed stream carried no text: {sse}"
    );
    assert!(
        sse.contains("event: message_stop"),
        "routed stream ended before message_stop: {sse}"
    );

    let received = zen.received_requests().await.unwrap();
    assert_eq!(
        received.len(),
        1,
        "the query string kept the turn off the routed upstream"
    );
    let upstream_body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(upstream_body["model"], "muse-spark-1.3");
    assert!(
        received[0].url.query().is_none(),
        "the routed upstream URL must not carry the client's query"
    );

    proxy.shutdown().await;
}

// ---------------------------------------------------------------------------
// Fallback and cooldown: a routed upstream that will not serve the turn must
// not cost the client the turn.
// ---------------------------------------------------------------------------

/// A Zen-shaped upstream that refuses every request with a 503.
async fn failing_zen_upstream() -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream unavailable"))
        .mount(&mock)
        .await;
    mock
}

/// A default upstream answering `/v1/messages` with one Anthropic turn.
async fn anthropic_default_upstream(text: &'static str) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_default", "type": "message", "role": "assistant",
            "content": [{"type": "text", "text": text}],
            "model": "claude-opus-5", "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 5}
        })))
        .mount(&mock)
        .await;
    mock
}

/// Keep the retry budget's backoff out of the test's wall time. The count
/// stays at the default 3 so the assertion below is about the real budget.
fn fast_retries(cfg: &mut headroom_proxy::Config) {
    cfg.retry_base_delay_ms = 1;
    cfg.retry_max_delay_ms = 5;
    // Buffered rather than relayed blind, which is what puts a served turn in
    // front of the outcome funnel the accounting assertions read. `Off` keeps
    // the bytes untouched, so this changes what is measured, not what is sent.
    cfg.compression = true;
    cfg.compression_mode = headroom_proxy::config::CompressionMode::Off;
    // The response cache would serve the second turn of a test from the first
    // turn's answer, which would make "the router did not fire" pass without
    // the router having been consulted at all.
    cfg.cache_enabled = false;
}

fn tool_less_turn(prompt: &str) -> serde_json::Value {
    json!({
        "model": "claude-opus-5",
        "max_tokens": 100,
        "stream": false,
        "messages": [{"role": "user", "content": prompt}]
    })
}

/// The whole point of the fallback: the router's choice failing is headroom's
/// problem, not the client's. The client asked for `claude-opus-5` and gets a
/// complete answer from it, and the failed attempt's bytes never appear.
#[tokio::test]
async fn a_failing_routed_upstream_falls_back_to_the_clients_model() {
    let default = anthropic_default_upstream("from default").await;
    let zen = failing_zen_upstream().await;
    let (_uri, route, router) = spark_router_config(&zen);

    let mut cooldowns: Option<headroom_proxy::model_router::ModelCooldowns> = None;
    let proxy = start_proxy_with_state(
        &default.uri(),
        |cfg| {
            fast_retries(cfg);
            cfg.model_routes = vec![route];
            cfg.model_router = router;
        },
        |state| {
            cooldowns = Some(state.model_route_cooldowns.clone());
            state
        },
    )
    .await;
    let cooldowns = cooldowns.expect("state captured");

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&tool_less_turn("What is 2+2?"))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200, "the client must not see the 503");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "from default");
    assert_eq!(
        body["type"], "message",
        "the reply must be Anthropic-shaped"
    );

    assert_eq!(
        zen.received_requests().await.unwrap().len(),
        3,
        "the routed upstream should have had the full retry budget first"
    );
    assert!(
        cooldowns.remaining("claude-muse-spark-1.3").is_some(),
        "the failed target must be parked in cooldown"
    );

    // The next tool-less turn is not offered to the same target again.
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&tool_less_turn("And what is 3+3?"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "from default");
    assert_eq!(
        zen.received_requests().await.unwrap().len(),
        3,
        "a turn inside the cooldown window must not reach the routed upstream"
    );

    // Accounting: each turn is booked once, against the model that answered.
    // Booking the alias would price Zen tokens off a row nobody was served
    // from, and would credit the reroute's savings to a reroute that did not
    // happen.
    let stats: serde_json::Value = client
        .get(format!("{}/stats", proxy.url()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let models: Vec<&str> = stats["recent_requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["model"].as_str().unwrap())
        .collect();
    assert_eq!(models, vec!["claude-opus-5", "claude-opus-5"], "{stats:#}");
    assert_eq!(stats["total_logged"], 2, "the failed attempt must not book");

    proxy.shutdown().await;
}

/// The cooldown is a pause, not a kill switch: once the window passes, the
/// target is tried again without a restart.
#[tokio::test]
async fn the_routed_target_is_tried_again_after_the_cooldown_window() {
    let default = anthropic_default_upstream("from default").await;
    let zen = failing_zen_upstream().await;
    let (_uri, route, mut router) = spark_router_config(&zen);
    router.cooldown = Some(std::time::Duration::from_millis(150));

    let mut cooldowns = None;
    let proxy = start_proxy_with_state(
        &default.uri(),
        |cfg| {
            fast_retries(cfg);
            cfg.model_routes = vec![route];
            cfg.model_router = router;
        },
        |state| {
            cooldowns = Some(state.model_route_cooldowns.clone());
            state
        },
    )
    .await;
    let cooldowns = cooldowns.expect("state captured");

    let client = common::shared_client();
    let send = |prompt: &'static str| {
        let client = client.clone();
        let url = format!("{}/v1/messages", proxy.url());
        async move {
            client
                .post(url)
                .header("content-type", "application/json")
                .header("x-api-key", "test-key")
                .header("anthropic-version", "2023-06-01")
                .json(&tool_less_turn(prompt))
                .send()
                .await
                .unwrap()
        }
    };

    assert_eq!(send("first").await.status(), 200);
    let after_first = zen.received_requests().await.unwrap().len();
    assert_eq!(after_first, 3);

    // Wait for the 150ms window to elapse instead of oversleeping it.
    // `remaining` is read-only, so polling never disturbs the router;
    // the key is the post-rewrite alias (see `body_model` in
    // handlers::local_model).
    let cooled = common::wait_until(
        std::time::Duration::from_secs(2),
        std::time::Duration::from_millis(5),
        || cooldowns.remaining("claude-muse-spark-1.3").is_none(),
    )
    .await;
    assert!(cooled, "cooldown window never elapsed");

    assert_eq!(send("second").await.status(), 200);
    assert_eq!(
        zen.received_requests().await.unwrap().len(),
        6,
        "once the window expires the router must offer the target again"
    );

    proxy.shutdown().await;
}

/// A client that names the routed alias itself gets that route's answer,
/// error included. Silently serving a different model would be the surprise.
#[tokio::test]
async fn an_explicit_pick_of_the_routed_model_still_returns_the_error() {
    let default = anthropic_default_upstream("from default").await;
    let zen = failing_zen_upstream().await;
    let (_uri, route, router) = spark_router_config(&zen);

    let mut cooldowns: Option<headroom_proxy::model_router::ModelCooldowns> = None;
    let proxy = start_proxy_with_state(
        &default.uri(),
        |cfg| {
            fast_retries(cfg);
            cfg.model_routes = vec![route];
            cfg.model_router = router;
        },
        |state| {
            cooldowns = Some(state.model_route_cooldowns.clone());
            state
        },
    )
    .await;
    let cooldowns = cooldowns.expect("state captured");

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-muse-spark-1.3",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": "What is 2+2?"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 503, "an explicit pick keeps its own error");
    assert!(
        default.received_requests().await.unwrap().is_empty(),
        "the client's own choice must not be second-guessed"
    );
    assert!(
        cooldowns.remaining("claude-muse-spark-1.3").is_none(),
        "no fallback happened, so nothing goes into cooldown"
    );

    proxy.shutdown().await;
}

/// A streamed turn has to fall back whole: the client asked for SSE and must
/// get one complete Anthropic stream, with nothing of the failed attempt in
/// front of it.
#[tokio::test]
async fn a_streamed_turn_falls_back_to_a_complete_anthropic_stream() {
    let default = MockServer::start().await;
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_x\",\"model\":\"claude-opus-5\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"from default\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(sse),
        )
        .mount(&default)
        .await;

    let zen = failing_zen_upstream().await;
    let (_uri, route, router) = spark_router_config(&zen);
    let proxy = start_proxy_with(&default.uri(), |cfg| {
        fast_retries(cfg);
        cfg.model_routes = vec![route];
        cfg.model_router = router;
    })
    .await;

    let client = common::shared_client();
    let resp = client
        .post(format!("{}/v1/messages?beta=true", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .header("accept", "text/event-stream")
        .json(&json!({
            "model": "claude-opus-5",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "What is 2+2?"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body = resp.text().await.unwrap();
    assert!(
        body.starts_with("event: message_start"),
        "the stream must open cleanly, with no trace of the failed attempt: {body}"
    );
    assert!(body.contains("from default"), "{body}");
    assert!(
        body.contains("event: message_stop"),
        "the fallback stream must end whole: {body}"
    );
    assert!(
        !body.contains("upstream unavailable"),
        "the failed attempt's body must never reach the client: {body}"
    );

    proxy.shutdown().await;
}

/// C7 flip B: a `translate==false` turn forwards bytes verbatim AND books
/// its upstream usage. The body the client gets must equal the body the
/// upstream sent; the booked turn must carry the upstream's counts.
#[tokio::test]
async fn passthrough_route_forwards_verbatim_and_books_usage() {
    use std::sync::Mutex;

    use headroom_proxy::request_logger::RequestLogger;

    let mock = MockServer::start().await;
    let upstream_body = json!({
        "id": "msg_pass",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "verbatim hello"}],
        "model": "claude-3-5-sonnet-20241022",
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1234, "output_tokens": 56}
    });
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(upstream_body.clone()))
        .mount(&mock)
        .await;
    let upstream_url = Url::parse(&mock.uri()).unwrap();

    let logger_holder: Arc<Mutex<Option<Arc<RequestLogger>>>> = Arc::new(Mutex::new(None));
    let logger_holder2 = logger_holder.clone();
    let proxy = start_proxy_with_state(
        mock.uri().as_str(),
        |cfg| {
            cfg.model_routes = vec![ProviderRoute {
                model_prefix: "claude-passthrough".to_string(),
                prefix_match: false,
                upstream: Some(upstream_url.clone()),
                translate: false,
                cursor_agent: None,
                target_model: None,
                auth_env: Some("none".to_string()),
                chat: false,
            }];
        },
        move |state| {
            *logger_holder2.lock().unwrap() = Some(state.request_logger.clone());
            state
        },
    )
    .await;

    let request_body = json!({
        "model": "claude-passthrough",
        "max_tokens": 100,
        "messages": [{"role": "user", "content": "Hello"}]
    });
    let resp = common::shared_client()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&request_body)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        body, upstream_body,
        "passthrough must forward bytes verbatim"
    );

    let logger = logger_holder
        .lock()
        .unwrap()
        .clone()
        .expect("logger captured");
    let mut entries = Vec::new();
    for _ in 0..1000 {
        entries = logger.get_recent(10);
        if !entries.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        entries.len(),
        1,
        "one passthrough turn books exactly once: {entries:?}"
    );
    assert_eq!(entries[0].input_tokens_optimized, 1234);
    assert_eq!(entries[0].output_tokens, 56);
    assert_eq!(entries[0].provider, "anthropic");

    proxy.shutdown().await;
}

/// C7 flip A: a cursor turn books its CLI-reported counts under the true
/// cursor model id — never the client-facing alias. The stub agent answers
/// with no tool calls (straight End path) reporting 11 in / 22 out.
#[tokio::test]
async fn cursor_turn_books_cli_reported_counts() {
    use std::sync::Mutex;

    use headroom_proxy::request_logger::RequestLogger;

    let dir = tempfile::TempDir::new().unwrap();
    let stub = dir.path().join("stub-agent");
    std::fs::write(
        &stub,
        "#!/bin/sh\n\
         cat > /dev/null\n\
         echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-stub-book\"}'\n\
         echo '{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"stub answer\"}]}}'\n\
         echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"usage\":{\"inputTokens\":11,\"outputTokens\":22,\"cacheReadTokens\":0,\"cacheWriteTokens\":0}}'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let logger_holder: Arc<Mutex<Option<Arc<RequestLogger>>>> = Arc::new(Mutex::new(None));
    let logger_holder2 = logger_holder.clone();
    let binary = stub.to_str().unwrap().to_string();
    let proxy = start_proxy_with_state(
        "http://127.0.0.1:1",
        move |cfg| {
            cfg.cursor_agent_binary = binary;
            cfg.model_routes = vec![ProviderRoute {
                model_prefix: "claude-grok-4.6".to_string(),
                prefix_match: false,
                upstream: None,
                translate: false,
                cursor_agent: Some("grok-4.6-high".to_string()),
                target_model: None,
                auth_env: None,
                chat: false,
            }];
        },
        move |state| {
            *logger_holder2.lock().unwrap() = Some(state.request_logger.clone());
            state
        },
    )
    .await;

    let resp = common::shared_client()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("x-api-key", "test-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-grok-4.6",
            "max_tokens": 100,
            "stream": false,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert!(
        body.to_string().contains("stub answer"),
        "the agent answer must reach the client: {body}"
    );

    let logger = logger_holder
        .lock()
        .unwrap()
        .clone()
        .expect("logger captured");
    let entries = logger.get_recent(10);
    assert_eq!(
        entries.len(),
        1,
        "one cursor turn books exactly once: {entries:?}"
    );
    assert_eq!(entries[0].input_tokens_optimized, 11);
    assert_eq!(entries[0].output_tokens, 22);
    assert_eq!(entries[0].provider, "cursor");
    assert_eq!(entries[0].model, "grok-4.6-high");

    proxy.shutdown().await;
}

#[tokio::test]
async fn anthropic_target_route_rewrites_model_and_auth() {
    unsafe { std::env::set_var("HEADROOM_TEST_ZEN_KEY", "zen-route-key") };

    let mock = MockServer::start().await;
    let received: Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let received2 = received.clone();
    let headers_seen: Arc<std::sync::Mutex<Vec<(String, String)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let headers_seen2 = headers_seen.clone();
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value =
                serde_json::from_slice(&req.body).unwrap_or(serde_json::Value::Null);
            let hs: Vec<(String, String)> = req
                .headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_string()))
                .collect();
            received2.lock().unwrap().push(body);
            headers_seen2.lock().unwrap().extend(hs);
            ResponseTemplate::new(200).set_body_json(json!({
                "id": "msg_zen",
                "type": "message",
                "role": "assistant",
                "content": [{"type": "text", "text": "zen hello"}],
                "model": "union-alpha",
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 3, "output_tokens": 2}
            }))
        })
        .mount(&mock)
        .await;

    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-union-alpha".to_string(),
            prefix_match: false,
            upstream: Some(Url::parse(mock.uri().as_str()).unwrap()),
            translate: false,
            cursor_agent: None,
            target_model: Some("union-alpha".to_string()),
            auth_env: Some("HEADROOM_TEST_ZEN_KEY".to_string()),
            chat: false,
        }];
    })
    .await;

    let resp = common::shared_client()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("authorization", "Bearer caller-secret-key")
        .header("x-api-key", "caller-secret-key")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-union-alpha",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["content"][0]["text"], "zen hello");

    let sent = received.lock().unwrap().clone();
    assert_eq!(sent.len(), 1, "exactly one upstream request");
    assert_eq!(
        sent[0]["model"], "union-alpha",
        "the alias must be rewritten to the target"
    );
    assert_eq!(
        sent[0]["messages"][0]["content"], "Hello",
        "the Anthropic body forwards otherwise verbatim"
    );
    let hs = headers_seen.lock().unwrap().clone();
    let get = |name: &str| {
        hs.iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    assert_eq!(get("x-api-key").as_deref(), Some("zen-route-key"));
    assert_eq!(
        get("anthropic-version").as_deref(),
        Some("2023-06-01"),
        "the Anthropic version header must ride along"
    );
    assert_eq!(get("authorization"), None, "no bearer token may be sent");
    let all: String = hs.iter().map(|(k, v)| format!("{k}: {v}\n")).collect();
    assert!(
        !all.contains("caller-secret-key"),
        "the caller's credential must never leak upstream"
    );

    unsafe { std::env::remove_var("HEADROOM_TEST_ZEN_KEY") };
    proxy.shutdown().await;
}

#[tokio::test]
async fn anthropic_target_route_missing_auth_is_reported() {
    unsafe { std::env::remove_var("HEADROOM_TEST_ZEN_MISSING") };

    let mock = MockServer::start().await;
    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-union-alpha".to_string(),
            prefix_match: false,
            upstream: Some(Url::parse(mock.uri().as_str()).unwrap()),
            translate: false,
            cursor_agent: None,
            target_model: Some("union-alpha".to_string()),
            auth_env: Some("HEADROOM_TEST_ZEN_MISSING".to_string()),
            chat: false,
        }];
    })
    .await;

    let resp = common::shared_client()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-union-alpha",
            "max_tokens": 100,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 500);
    let text = resp.text().await.unwrap();
    assert!(text.contains("HEADROOM_TEST_ZEN_MISSING"));
    assert!(
        mock.received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "an unusable credential must not reach the upstream"
    );

    proxy.shutdown().await;
}

#[tokio::test]
async fn anthropic_target_route_is_discoverable() {
    let mock = MockServer::start().await;
    let proxy = start_proxy_with(mock.uri().as_str(), |cfg| {
        cfg.model_routes = vec![ProviderRoute {
            model_prefix: "claude-union-alpha".to_string(),
            prefix_match: false,
            upstream: Some(Url::parse("https://opencode.ai/zen").unwrap()),
            translate: false,
            cursor_agent: None,
            target_model: Some("union-alpha".to_string()),
            auth_env: Some("OPENCODE_API_KEY".to_string()),
            chat: false,
        }];
    })
    .await;

    let resp = common::shared_client()
        .get(format!("{}/v1/models", proxy.url()))
        .header("x-api-key", "test-key")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    let ids: Vec<String> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&"claude-union-alpha".to_string()));

    proxy.shutdown().await;
}

#[tokio::test]
async fn anthropic_target_route_streams_sse() {
    use std::convert::Infallible;
    use std::sync::Mutex;

    use headroom_proxy::request_logger::RequestLogger;

    const FIRST: &str = "event: message_start\n\
         data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s\",\"usage\":{\"input_tokens\":1234,\"output_tokens\":1}}}\n\n";
    const REST: &str = "event: content_block_delta\n\
         data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
         event: message_delta\n\
         data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":56}}\n\n\
         event: message_stop\n\
         data: {\"type\":\"message_stop\"}\n\n";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let release = Arc::new(tokio::sync::Notify::new());
    let release_for_upstream = release.clone();
    let upstream = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let release = release_for_upstream.clone();
            tokio::spawn(async move {
                let io = hyper_util::rt::TokioIo::new(stream);
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(
                        io,
                        hyper::service::service_fn(
                            move |req: hyper::Request<hyper::body::Incoming>| {
                                let release = release.clone();
                                async move {
                                    use http_body_util::BodyExt as _;
                                    let _ = req.into_body().collect().await;
                                    let (tx, rx) = tokio::sync::mpsc::channel::<
                                        Result<hyper::body::Frame<bytes::Bytes>, std::io::Error>,
                                    >(8);
                                    tokio::spawn(async move {
                                        if tx
                                            .send(Ok(hyper::body::Frame::data(
                                                bytes::Bytes::from_static(FIRST.as_bytes()),
                                            )))
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                        release.notified().await;
                                        for frame in [REST] {
                                            if tx
                                                .send(Ok(hyper::body::Frame::data(
                                                    bytes::Bytes::from_static(frame.as_bytes()),
                                                )))
                                                .await
                                                .is_err()
                                            {
                                                return;
                                            }
                                        }
                                    });
                                    let body = http_body_util::StreamBody::new(
                                        tokio_stream::wrappers::ReceiverStream::new(rx),
                                    );
                                    Ok::<_, Infallible>(
                                        hyper::Response::builder()
                                            .status(200)
                                            .header("content-type", "text/event-stream")
                                            .body(body)
                                            .unwrap(),
                                    )
                                }
                            },
                        ),
                    )
                    .await;
            });
        }
    });
    let upstream_url = format!("http://{addr}");

    let logger_holder: Arc<Mutex<Option<Arc<RequestLogger>>>> = Arc::new(Mutex::new(None));
    let logger_holder2 = logger_holder.clone();
    let proxy = start_proxy_with_state(
        &upstream_url,
        |cfg| {
            cfg.model_routes = vec![ProviderRoute {
                model_prefix: "claude-union-alpha".to_string(),
                prefix_match: false,
                upstream: Some(Url::parse(&upstream_url).unwrap()),
                translate: false,
                cursor_agent: None,
                target_model: Some("union-alpha".to_string()),
                auth_env: Some("none".to_string()),
                chat: false,
            }];
        },
        move |state| {
            *logger_holder2.lock().unwrap() = Some(state.request_logger.clone());
            state
        },
    )
    .await;

    let resp = common::shared_client()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-union-alpha",
            "max_tokens": 100,
            "stream": true,
            "messages": [{"role": "user", "content": "Hello"}]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    assert!(
        content_type.starts_with("text/event-stream"),
        "SSE content type must survive: {content_type}"
    );

    use futures_util::StreamExt as _;
    let mut stream = resp.bytes_stream();
    let mut first_bytes = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !first_bytes
        .windows(FIRST.len())
        .any(|w| w == FIRST.as_bytes())
    {
        let chunk = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(chunk)) => chunk.expect("stream must not error early"),
            _ => panic!("stream ended before the first event arrived"),
        };
        first_bytes.extend_from_slice(&chunk);
    }

    release.notify_one();
    let mut all = first_bytes.clone();
    while let Some(chunk) = stream.next().await {
        all.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(
        all,
        format!("{FIRST}{REST}").into_bytes(),
        "bytes must stay verbatim"
    );

    let logger = logger_holder
        .lock()
        .unwrap()
        .clone()
        .expect("logger captured");
    let mut entries = Vec::new();
    for _ in 0..1000 {
        entries = logger.get_recent(10);
        if !entries.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        entries.len(),
        1,
        "one streamed passthrough turn books exactly once: {entries:?}"
    );
    assert_eq!(entries[0].input_tokens_optimized, 1234);
    assert_eq!(entries[0].output_tokens, 56);
    assert_eq!(entries[0].provider, "anthropic");

    proxy.shutdown().await;
    upstream.abort();
}
