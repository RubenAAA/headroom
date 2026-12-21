//! GET /model-context: last routed turn's context usage for the statusline.
//! Pure observer over the bounded request log; null until a routed turn lands.
//! `/spark-context` is the same handler under its old name.

use super::common;

use common::{ProxyHandle, start_proxy_with_state};
use headroom_proxy::config::ProviderRoute;
use headroom_proxy::request_logger::RequestLogEntry;

fn entry(model: &str, input_tokens_original: i64, error: Option<&str>) -> RequestLogEntry {
    RequestLogEntry {
        request_id: format!("req-{model}-{input_tokens_original}"),
        timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false),
        provider: "openai_responses".into(),
        model: model.into(),
        input_tokens_original,
        input_tokens_optimized: input_tokens_original,
        output_tokens: 10,
        tokens_saved: 0,
        savings_percent: 0.0,
        total_latency_ms: 1.0,
        tags: std::collections::HashMap::new(),
        cache_hit: false,
        transforms_applied: vec![],
        turn_id: None,
        error: error.map(str::to_string),
    }
}

/// A turn that went straight to Anthropic, not through a route.
fn anthropic_entry(model: &str, input_tokens_original: i64) -> RequestLogEntry {
    RequestLogEntry {
        provider: "anthropic".into(),
        ..entry(model, input_tokens_original, None)
    }
}

fn savant_route() -> ProviderRoute {
    ProviderRoute {
        model_prefix: "claude-subq-savant-1.4-free".into(),
        prefix_match: false,
        upstream: Some(
            "https://opencode.ai/inference/go/openai/v1"
                .parse()
                .unwrap(),
        ),
        translate: false,
        cursor_agent: None,
        target_model: Some("subq-savant-1.4-free".into()),
        auth_env: Some("OPENCODE_API_KEY".into()),
        chat: false,
    }
}

async fn seed_with(routes: Vec<ProviderRoute>, models: Vec<RequestLogEntry>) -> ProxyHandle {
    start_proxy_with_state(
        "http://127.0.0.1:1",
        |cfg| cfg.model_routes = routes,
        |s| {
            for e in models {
                s.request_logger.log(e);
            }
            s
        },
    )
    .await
}

async fn seed(models: Vec<RequestLogEntry>) -> ProxyHandle {
    seed_with(vec![], models).await
}

async fn context_for(proxy: &ProxyHandle, query: &str) -> serde_json::Value {
    reqwest::get(format!("{}/model-context{query}", proxy.url()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn model_context_returns_newest_routed_turn() {
    let proxy = seed(vec![
        entry("muse-spark-1.3-contributor-free", 1000, None),
        anthropic_entry("claude-sonnet-5", 5000),
        entry("muse-spark-1.3-contributor-free", 223762, None),
    ])
    .await;
    let body = context_for(&proxy, "").await;
    assert_eq!(body["input_tokens"], 223762);
    assert_eq!(body["model"], "muse-spark-1.3-contributor-free");
    assert_eq!(body["label"], "spark");
    assert_eq!(body["context_window"], 1048576);
    assert!(body["observed_at"].as_u64().unwrap() > 0);
    assert!(body["age_seconds"].as_u64().unwrap() <= 120);
    proxy.shutdown().await;
}

#[tokio::test]
async fn savant_turn_gets_its_registry_window_and_label() {
    let proxy = seed(vec![entry("subq-savant-1.4-free", 123456, None)]).await;
    let body = context_for(&proxy, "").await;
    assert_eq!(body["input_tokens"], 123456);
    assert_eq!(body["label"], "savant");
    assert_eq!(body["context_window"], 4194304);
    proxy.shutdown().await;
}

#[tokio::test]
async fn unregistered_routed_model_still_reports_used_tokens() {
    let proxy = seed(vec![entry("brand-new-model-2099", 4242, None)]).await;
    let body = context_for(&proxy, "").await;
    assert_eq!(body["input_tokens"], 4242);
    assert!(body["label"].is_null());
    assert!(body["context_window"].is_null());
    proxy.shutdown().await;
}

#[tokio::test]
async fn no_routed_turn_yet_is_null() {
    // An Anthropic turn is not a routed one: it already carries its own
    // context_window, so this endpoint has nothing to add.
    let proxy = seed(vec![anthropic_entry("claude-sonnet-5", 5000)]).await;
    assert!(context_for(&proxy, "").await["observed_at"].is_null());
    proxy.shutdown().await;
}

#[tokio::test]
async fn empty_log_is_null() {
    let proxy = seed(vec![]).await;
    assert!(context_for(&proxy, "").await["observed_at"].is_null());
    proxy.shutdown().await;
}

#[tokio::test]
async fn errored_turns_are_ignored() {
    let proxy = seed(vec![entry(
        "subq-savant-1.4-free",
        223762,
        Some("upstream 500"),
    )])
    .await;
    assert!(context_for(&proxy, "").await["observed_at"].is_null());
    proxy.shutdown().await;
}

#[tokio::test]
async fn old_spark_context_path_still_serves() {
    let proxy = seed(vec![entry("muse-spark-1.3-contributor-free", 1000, None)]).await;
    let body: serde_json::Value = reqwest::get(format!("{}/spark-context", proxy.url()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["input_tokens"], 1000);
    proxy.shutdown().await;
}

#[tokio::test]
async fn model_filter_resolves_alias_to_upstream() {
    // The newer spark turn must not leak into savant's reading.
    let proxy = seed_with(
        vec![savant_route()],
        vec![
            entry("subq-savant-1.4-free", 150_000, None),
            entry("muse-spark-1.3-contributor-free", 223_762, None),
        ],
    )
    .await;
    let body = context_for(&proxy, "?model=claude-subq-savant-1.4-free").await;
    assert_eq!(body["input_tokens"], 150_000);
    assert_eq!(body["label"], "savant");
    proxy.shutdown().await;
}

#[tokio::test]
async fn model_filter_unknown_alias_reports_nothing() {
    // An Anthropic model (or any alias this proxy does not route) must not
    // fall back to the last routed model's reading.
    let proxy = seed_with(
        vec![savant_route()],
        vec![entry("subq-savant-1.4-free", 150_000, None)],
    )
    .await;
    assert!(context_for(&proxy, "?model=claude-sonnet-5").await["observed_at"].is_null());
    proxy.shutdown().await;
}

#[tokio::test]
async fn models_status_shows_the_last_turn_outcome() {
    // connected only means "credentials in place"; the last turn tells the
    // /models reader whether the upstream actually answered.
    let proxy = seed_with(
        vec![savant_route()],
        vec![entry(
            "subq-savant-1.4-free",
            1000,
            Some("Model is unavailable"),
        )],
    )
    .await;
    let body: serde_json::Value = reqwest::get(format!("{}/models-status", proxy.url()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = body["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["model"] == "claude-subq-savant-1.4-free")
        .expect("savant row");
    assert_eq!(row["last_turn"]["error"], "Model is unavailable");
    assert!(row["last_turn"]["observed_at"].as_str().is_some());
    proxy.shutdown().await;
}

fn in_session(session: &str, mut e: RequestLogEntry) -> RequestLogEntry {
    e.tags.insert("session_id".into(), session.into());
    e
}

#[tokio::test]
async fn session_filter_returns_only_that_sessions_turn() {
    let model = "subq-savant-1.4-free";
    let proxy = seed(vec![
        in_session("sess-a", entry(model, 149_000, None)),
        in_session("sess-b", entry(model, 24_000, None)),
        in_session("sess-a", entry(model, 150_000, None)),
        in_session("sess-b", entry(model, 25_000, None)),
    ])
    .await;
    assert_eq!(
        context_for(&proxy, "?session=sess-a").await["input_tokens"],
        150_000
    );
    assert_eq!(
        context_for(&proxy, "?session=sess-b").await["input_tokens"],
        25_000
    );
    // No parameter keeps the old global behaviour: newest turn of any session.
    assert_eq!(context_for(&proxy, "").await["input_tokens"], 25_000);
    proxy.shutdown().await;
}

#[tokio::test]
async fn session_filter_skips_subagent_turns() {
    let model = "subq-savant-1.4-free";
    let mut sub = in_session("sess-a", entry(model, 20_000, None));
    sub.tags.insert("agent_id".into(), "agent-1".into());
    let proxy = seed(vec![in_session("sess-a", entry(model, 114_000, None)), sub]).await;
    // The subagent turn is newer, but it is not the session's own context.
    assert_eq!(
        context_for(&proxy, "?session=sess-a").await["input_tokens"],
        114_000
    );
    proxy.shutdown().await;
}

#[tokio::test]
async fn session_filter_never_falls_back_to_another_session() {
    let model = "subq-savant-1.4-free";
    let proxy = seed(vec![
        in_session("sess-a", entry(model, 150_000, None)),
        entry(model, 99_000, None),
    ])
    .await;
    let body = context_for(&proxy, "?session=sess-unknown").await;
    assert!(body["observed_at"].is_null());
    proxy.shutdown().await;
}
