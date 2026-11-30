//! Proxy-tool resolution for the routed paths.
//!
//! This path injects `headroom_retrieve` (and memory tools), so it owns
//! running the calls the model makes, in the upstream's own shape.

use axum::http::HeaderMap;
use bytes::Bytes;
use serde_json::Value;
use std::sync::Arc;

/// Spark keeps Headroom's proxy tools, but its hidden continuation path must
/// not inherit the full Claude-side loop. A long chain is invisible to
/// Claude Code and can hold the session even when every upstream call is a
/// successful HTTP 200.
const ZEN_PROXY_TOOL_ROUND_CAP: usize = 2;
const ZEN_PROXY_TOOL_ALTERNATION_CAP: usize = 2;

fn is_zen_route(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|url| {
        crate::routed::quirks::classify_upstream(&url, false)
            == crate::routed::quirks::UpstreamKind::OpenCodeZen
    })
}

/// Resolve `headroom_retrieve` on a buffered routed reply, in the upstream's
/// own shape. Returns the resolved response and the usage of the rounds the
/// client never saw.
pub(crate) async fn resolve_routed_ccr(
    response: &Value,
    ccr: &RoutedCcr,
) -> (Value, crate::proxy::CcrRoundUsage) {
    let provider = if ccr.responses_shape {
        "openai_responses"
    } else {
        "openai"
    };
    let Ok(url) = url::Url::parse(&ccr.upstream_url) else {
        tracing::warn!(
            event = "routed_ccr_bad_upstream_url",
            url = %ccr.upstream_url,
            "cannot resolve headroom_retrieve on this turn"
        );
        return (response.clone(), crate::proxy::CcrRoundUsage::default());
    };
    let body = match serde_json::to_vec(response) {
        Ok(b) => Bytes::from(b),
        Err(_) => return (response.clone(), crate::proxy::CcrRoundUsage::default()),
    };
    let config = ccr.resolver_config();
    let (resolved, usage) = crate::proxy::handle_ccr_response(
        &body,
        &ccr.request_body,
        &url,
        &ccr.client,
        ccr.store.as_ref(),
        ccr.stores.as_ref(),
        &config,
        &ccr.request_id,
        &ccr.headers,
        provider,
        ccr.redact.clone(),
    )
    .await;
    match serde_json::from_slice(&resolved) {
        Ok(v) => (v, usage),
        Err(_) => (response.clone(), usage),
    }
}

/// Run both resolvers over a routed turn until a pass changes nothing.
///
/// Each of them only runs the calls standing when it starts, and either one's
/// continuation can come back asking for the other — a `memory_search` the
/// proxy answered can leave the model asking for a `headroom_retrieve` that
/// retrieval has already passed by. Running them once each, in a fixed order,
/// left that call with nobody to run it. See `MAX_RESOLVER_ALTERNATIONS`.
pub(crate) async fn resolve_routed_proxy_tools(
    response: &Value,
    ccr: &RoutedCcr,
) -> (Value, crate::proxy::CcrRoundUsage) {
    let mut body = response.clone();
    let mut rounds = crate::proxy::CcrRoundUsage::default();
    let alternations = if is_zen_route(&ccr.upstream_url) {
        ZEN_PROXY_TOOL_ALTERNATION_CAP
    } else {
        crate::proxy::MAX_RESOLVER_ALTERNATIONS
    };
    // Answering a shadow call gets the model one more round, once per turn.
    let mut shadow_answered = false;
    for _ in 0..alternations {
        let before = body.clone();

        let (next, ccr_rounds) = resolve_routed_ccr(&body, ccr).await;
        rounds.absorb(ccr_rounds);
        let (mut next, mem_rounds) = resolve_routed_memory(&next, ccr).await;
        rounds.absorb(mem_rounds);
        if ccr.client_toolless && ccr.responses_shape && !shadow_answered {
            let before_shadow = next.clone();
            let (answered, shadow_rounds) = resolve_routed_shadow(&next, ccr).await;
            rounds.absorb(shadow_rounds);
            shadow_answered = answered != before_shadow;
            next = answered;
        }
        body = next;

        if body == before {
            break;
        }
    }
    (body, rounds)
}

/// Answer a call to a gate shadow tool on a tool-less Responses turn. The
/// twin of [`resolve_routed_ccr`] for the third tool the proxy answers itself.
async fn resolve_routed_shadow(
    response: &Value,
    ccr: &RoutedCcr,
) -> (Value, crate::proxy::CcrRoundUsage) {
    let Ok(url) = url::Url::parse(&ccr.upstream_url) else {
        return (response.clone(), crate::proxy::CcrRoundUsage::default());
    };
    let Ok(body) = serde_json::to_vec(response) else {
        return (response.clone(), crate::proxy::CcrRoundUsage::default());
    };
    let (resolved, usage) = crate::proxy::handle_shadow_response(
        &Bytes::from(body),
        &ccr.request_body,
        &url,
        &ccr.client,
        &ccr.resolver_config(),
        &ccr.request_id,
        &ccr.headers,
    )
    .await;
    match serde_json::from_slice(&resolved) {
        Ok(v) => (v, usage),
        Err(_) => (response.clone(), usage),
    }
}

/// Run any `memory_*` call the model made, in the upstream's own shape.
///
/// The twin of [`resolve_routed_ccr`]. `handle_memory_response` was already
/// provider-aware — it knows the Responses API keeps its items under `input`
/// rather than `messages` — but only the two Anthropic seams ever called it,
/// so on this path the injected tools had no one to run them.
pub(crate) async fn resolve_routed_memory(
    response: &Value,
    ccr: &RoutedCcr,
) -> (Value, crate::proxy::CcrRoundUsage) {
    let Some(memory) = ccr.memory.as_ref() else {
        return (response.clone(), crate::proxy::CcrRoundUsage::default());
    };
    let provider = if ccr.responses_shape {
        "openai_responses"
    } else {
        "openai"
    };
    let Ok(url) = url::Url::parse(&ccr.upstream_url) else {
        tracing::warn!(
            event = "routed_memory_bad_upstream_url",
            url = %ccr.upstream_url,
            "cannot resolve a memory tool call on this turn"
        );
        return (response.clone(), crate::proxy::CcrRoundUsage::default());
    };
    let body = match serde_json::to_vec(response) {
        Ok(b) => Bytes::from(b),
        Err(_) => return (response.clone(), crate::proxy::CcrRoundUsage::default()),
    };
    let config = ccr.resolver_config();
    let (resolved, usage) = crate::proxy::handle_memory_response(
        &body,
        &ccr.request_body,
        &url,
        &ccr.client,
        memory,
        &config,
        &ccr.request_id,
        &ccr.headers,
        provider,
        ccr.redact.clone(),
    )
    .await;
    match serde_json::from_slice(&resolved) {
        Ok(v) => (v, usage),
        Err(_) => (response.clone(), usage),
    }
}

/// What the routed response arms need to resolve a `headroom_retrieve` call.
///
/// Assembled once at the dispatch point because the request shape, URL and
/// headers are only in scope there.
pub(crate) struct RoutedCcr {
    pub store: Arc<dyn headroom_core::ccr::CcrStore>,
    /// Per-project content stores, for the cold-tier lookup when `store`
    /// has expired a block. `None` disables the fallback.
    pub stores: Option<Arc<crate::ctx::projects::ProjectStores>>,
    /// Memory tools are injected on this path too (see the injection site in
    /// `apply_ctx_request_transforms`), so this path has to run them. Without
    /// it the call streamed on to the client, which has never heard of
    /// `memory_search` and answered `No such tool available: memory_search`.
    pub memory: Option<crate::proxy::MemoryToolContext>,
    pub client: crate::proxy::ContinuationClient,
    pub upstream_url: String,
    pub headers: HeaderMap,
    /// The request as translated and sent upstream, in the upstream's shape.
    pub request_body: Bytes,
    pub config: Arc<crate::config::Config>,
    pub request_id: String,
    /// True when the upstream is the Responses API rather than
    /// chat-completions. The two disagree about where tool calls live.
    pub responses_shape: bool,
    /// Redaction memory for continuations this turn: content fetched mid-turn
    /// (memory answers, cold-tier blocks) is redacted before it joins an
    /// upstream-bound continuation. `None` when the outbound body needed no
    /// redaction — or the flag is off — and continuations pass through.
    pub redact: Option<crate::redact::RedactRef>,
    /// The client sent no tools, so the gate's shadow tools are the only ones
    /// on the turn and a call to one is the proxy's to answer
    /// (`proxy::handle_shadow_response`).
    pub client_toolless: bool,
}

impl RoutedCcr {
    /// Use a bounded copy of the config for Spark's hidden proxy-tool work.
    /// The normal Claude path keeps the operator's configured budget; this
    /// only stops a routed Spark turn from waiting through the global six
    /// round budget before its client-visible turn can finish.
    pub(crate) fn resolver_config(&self) -> Arc<crate::config::Config> {
        if !is_zen_route(&self.upstream_url)
            || self.config.ccr_max_retrieval_rounds <= ZEN_PROXY_TOOL_ROUND_CAP
        {
            return self.config.clone();
        }
        let mut config = (*self.config).clone();
        config.ccr_max_retrieval_rounds = ZEN_PROXY_TOOL_ROUND_CAP;
        Arc::new(config)
    }

    /// Assemble what the routed response arms need to resolve the model's
    /// tool calls. Built at the dispatch point because the request shape, URL
    /// and headers are only in scope there.
    ///
    /// This path injects `headroom_retrieve` (above) and hands compression a
    /// CCR store, so it owns resolving the calls the model makes. Present only
    /// when the store exists; without it there is nothing to look a hash up in.
    /// Scoped off the client's own request: that is where the system prompt
    /// with the working directory lives, and the memory partition is keyed on
    /// it. The translated body upstream no longer carries it in that shape.
    /// `memory_tools_injected` says whether this turn's transforms added the
    /// memory tools; without it the model's memory calls are the client's.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn assemble(
        state: &crate::proxy::AppState,
        headers: &HeaderMap,
        parsed: &Value,
        upstream_url: String,
        upstream_headers: HeaderMap,
        request_body: Bytes,
        request_id: &str,
        responses_shape: bool,
        redact_session_key: &str,
        zen_lane_key: Option<&str>,
        memory_tools_injected: bool,
    ) -> Option<RoutedCcr> {
        let routed_memory = crate::proxy::memory_tool_context(
            state,
            &Some(headers.clone()),
            Some("openai"),
            &serde_json::to_vec(parsed)
                .map(Bytes::from)
                .unwrap_or_default(),
            memory_tools_injected,
        )
        .await;
        let ccr_stores = state.ctx_offload.as_ref().map(|r| r.store.stores());
        state.ccr_store().map(|store| RoutedCcr {
            store,
            stores: ccr_stores,
            memory: routed_memory,
            client: continuation_client(state, zen_lane_key),
            upstream_url,
            headers: upstream_headers,
            request_body,
            config: state.config.clone(),
            request_id: request_id.to_string(),
            responses_shape,
            client_toolless: parsed
                .get("tools")
                .and_then(Value::as_array)
                .is_none_or(|tools| tools.is_empty()),
            // Continuations inherit the turn's redaction: memory and cold-tier
            // content fetched mid-turn is redacted before it goes back upstream.
            // Gated on the flag, not on outbound spans — a clean prompt can
            // still retrieve secrets mid-turn.
            redact: state
                .config
                .redact_sensitive
                .then(|| crate::redact::RedactRef {
                    store: state.redact_store.clone(),
                    session_key: redact_session_key.to_string(),
                }),
        })
    }
}

/// The client a turn's continuations go out on: a Zen turn's own pool lane,
/// else the default client. On the default client every Spark session's
/// memory and retrieve continuations shared the machine's one IP: on
/// 2026-10-07, 14 of 15 memory continuations came back 429
/// FreeUsageLimitError while the turns themselves, spread across lanes, were
/// answered.
fn continuation_client(
    state: &crate::proxy::AppState,
    zen_lane_key: Option<&str>,
) -> crate::proxy::ContinuationClient {
    let lane = zen_lane_key.and_then(|lane| state.zen_client_for_lane(Some(lane)).ok());
    match (lane, state.zen_egresses.as_ref()) {
        (Some((client, slot, ..)), Some(pool)) => {
            crate::proxy::ContinuationClient::zen_lane(pool.clone(), slot, client.clone())
        }
        _ => state.client.clone().into(),
    }
}

/// The handoff between the two resolvers, on the shape that broke in the field.
///
/// A turn asks for `memory_search`; the proxy answers it and continues; the
/// model comes back asking for `headroom_retrieve`. Retrieval has already had
/// its turn by then, so before the alternation loop that second call stood
/// unresolved — the splice dropped it and downgraded the turn to `end_turn`,
/// and the user got an apology instead of the content.
#[cfg(test)]
mod resolver_alternation_tests {
    use super::*;
    use headroom_core::ccr::backends::InMemoryCcrStore;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const HASH: &str = "abc123def456abc123def456";
    const CONTENT: &str = "the original large content";

    fn memory_ctx() -> crate::proxy::MemoryToolContext {
        let mut handler = crate::memory::handler::MemoryHandler::new(
            crate::memory::handler::MemoryConfig {
                enabled: true,
                ..Default::default()
            },
            "test",
        );
        // An empty in-process store: what a search returns does not matter
        // here, only that the call resolves and the turn continues.
        handler.set_backend(Arc::new(
            crate::memory::local_backend::LocalMemoryBackend::new(),
        ));
        crate::proxy::MemoryToolContext {
            handler: Arc::new(handler),
            provider: crate::memory::tool_adapter::Provider::Openai,
            user_id: "u1".to_string(),
        }
    }

    /// One chat-completions turn carrying a single tool call by name.
    fn turn_calling(name: &str, arguments: &str) -> Value {
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": name, "arguments": arguments},
                    }],
                },
                "finish_reason": "tool_calls",
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5},
        })
    }

    #[tokio::test]
    async fn a_retrieval_asked_for_by_a_memory_continuation_still_runs() {
        let store = InMemoryCcrStore::new();
        headroom_core::ccr::CcrStore::put(&store, HASH, CONTENT);

        let server = MockServer::start().await;
        // First continuation — the answer to `memory_search`. The model uses it
        // to decide it now wants the offloaded content.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(turn_calling(
                "headroom_retrieve",
                &format!("{{\"hash\":\"{HASH}\"}}"),
            )))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // Second continuation — the answer to `headroom_retrieve`. Reaching
        // this at all is the thing under test.
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "done"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 11, "completion_tokens": 6},
            })))
            .mount(&server)
            .await;

        let ccr = RoutedCcr {
            client_toolless: false,
            stores: None,
            store: Arc::new(store),
            memory: Some(memory_ctx()),
            client: reqwest::Client::new().into(),
            upstream_url: format!("{}/v1/chat/completions", server.uri()),
            headers: HeaderMap::new(),
            request_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gpt-x",
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            config: Arc::new(crate::config::Config::for_test(
                server.uri().parse().unwrap(),
            )),
            request_id: "req-alt".to_string(),
            responses_shape: false,
            redact: None,
        };

        let opening = turn_calling("memory_search", "{\"query\":\"anything\"}");
        let (resolved, rounds) = resolve_routed_proxy_tools(&opening, &ccr).await;

        let message = &resolved["choices"][0]["message"];
        assert_eq!(
            message["content"], "done",
            "the second continuation never ran: {resolved}"
        );
        assert!(
            message
                .get("tool_calls")
                .is_none_or(|c| c.as_array().is_none_or(std::vec::Vec::is_empty)),
            "a proxy tool call survived to the client: {resolved}"
        );
        assert_eq!(
            rounds.rounds, 2,
            "both continuations are billed and neither reaches the client"
        );
    }

    /// A memory continuation whose lane answers 429 moves to another lane
    /// instead of retrying the limited one and stranding the call. Each lane
    /// is a proxy; the upstream host does not resolve, so only a send
    /// through a lane gets an answer.
    #[tokio::test]
    async fn a_rate_limited_memory_continuation_moves_to_another_lane() {
        let limited = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
            .expect(1)
            .mount(&limited)
            .await;
        let open = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "done"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 11, "completion_tokens": 6},
            })))
            .expect(1)
            .mount(&open)
            .await;
        let via = |proxy: &MockServer| {
            crate::ssl_context::client_builder()
                .proxy(reqwest::Proxy::all(proxy.uri()).unwrap())
                .build()
                .unwrap()
        };
        let first = via(&limited);
        let pool = Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![first.clone(), via(&open)],
            vec!["proxy-a".to_string(), "proxy-b".to_string()],
        ));
        let ccr = RoutedCcr {
            client_toolless: false,
            stores: None,
            store: Arc::new(InMemoryCcrStore::new()),
            memory: Some(memory_ctx()),
            client: crate::proxy::ContinuationClient::zen_lane(pool, 0, first),
            upstream_url: "http://muse-zen.invalid/v1/chat/completions".to_string(),
            headers: HeaderMap::new(),
            request_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gpt-x",
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            config: Arc::new(crate::config::Config::for_test(
                "http://muse-zen.invalid".parse().unwrap(),
            )),
            request_id: "req-lane".to_string(),
            responses_shape: false,
            redact: None,
        };

        let opening = turn_calling("memory_save", "{\"content\":\"a fact\"}");
        let (resolved, _) = resolve_routed_proxy_tools(&opening, &ccr).await;

        assert_eq!(
            resolved["choices"][0]["message"]["content"], "done",
            "the continuation was not moved off the limited lane: {resolved}"
        );
    }

    /// A turn with nothing for either resolver must not cost an upstream call,
    /// or the loop would tax every ordinary turn for a case that is rare.
    #[tokio::test]
    async fn a_turn_needing_neither_resolver_makes_no_upstream_call() {
        let server = MockServer::start().await;
        let ccr = RoutedCcr {
            client_toolless: false,
            stores: None,
            store: Arc::new(InMemoryCcrStore::new()),
            memory: Some(memory_ctx()),
            client: reqwest::Client::new().into(),
            upstream_url: format!("{}/v1/chat/completions", server.uri()),
            headers: HeaderMap::new(),
            request_body: Bytes::from(b"{}".to_vec()),
            config: Arc::new(crate::config::Config::for_test(
                server.uri().parse().unwrap(),
            )),
            request_id: "req-none".to_string(),
            responses_shape: false,
            redact: None,
        };

        let plain = serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": "hello"},
                "finish_reason": "stop",
            }]
        });
        let (resolved, rounds) = resolve_routed_proxy_tools(&plain, &ccr).await;

        assert_eq!(resolved, plain);
        assert_eq!(rounds.rounds, 0);
        assert!(
            server
                .received_requests()
                .await
                .unwrap_or_default()
                .is_empty(),
            "an idle pass must not call upstream"
        );
    }

    /// Regression for the 2026-09-24 Zen 400s (`No tool output found for
    /// function call call_…`): a Responses memory continuation must pair
    /// every `function_call` in `input[]` with a `function_call_output`.
    /// Drives the real pipeline — rebuilt streaming turn converted by
    /// `anthropic_turn_as_responses_output`, exactly as the streaming
    /// path hands it over — and inspects what would have gone upstream.
    #[tokio::test]
    async fn responses_memory_continuation_pairs_calls_with_outputs() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done"}],
                }],
                "status": "completed",
                "usage": {"input_tokens": 5, "output_tokens": 3},
            })))
            .mount(&server)
            .await;

        let rebuilt = serde_json::json!({
            "content": [
                {"type": "text", "text": "I'll search memory for that."},
                {"type": "tool_use", "id": "call_01a0pair", "name": "memory_search",
                 "input": {"query": "deploy key"}},
            ],
        });
        let opening = crate::sse::ccr_stream::anthropic_turn_as_responses_output(&rebuilt);

        let ccr = RoutedCcr {
            client_toolless: false,
            stores: None,
            store: Arc::new(InMemoryCcrStore::new()),
            memory: Some(memory_ctx()),
            client: reqwest::Client::new().into(),
            upstream_url: format!("{}/v1/responses", server.uri()),
            headers: HeaderMap::new(),
            request_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "muse-spark-1.3-contributor-free",
                    "input": [{"type": "message", "role": "user", "content": "hi"}],
                    "tools": [{
                        "type": "function",
                        "name": "memory_search",
                        "description": "search memory",
                        "parameters": {"type": "object"},
                        "strict": false,
                    }],
                }))
                .unwrap(),
            ),
            config: Arc::new(crate::config::Config::for_test(
                server.uri().parse().unwrap(),
            )),
            request_id: "req-resp-pair".to_string(),
            responses_shape: true,
            redact: None,
        };

        let (_resolved, _rounds) = resolve_routed_memory(&opening, &ccr).await;

        let received = server.received_requests().await.unwrap_or_default();
        assert!(
            !received.is_empty(),
            "no continuation was ever sent upstream"
        );
        for req in &received {
            let body: Value = serde_json::from_slice(&req.body).expect("continuation is json");
            let input = body
                .get("input")
                .and_then(|v| v.as_array())
                .expect("Responses continuation carries input[]");
            let calls: Vec<&str> = input
                .iter()
                .filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("function_call"))
                .filter_map(|i| i.get("call_id").and_then(|c| c.as_str()))
                .collect();
            let outputs: Vec<&str> = input
                .iter()
                .filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("function_call_output"))
                .filter_map(|i| i.get("call_id").and_then(|c| c.as_str()))
                .collect();
            assert!(!calls.is_empty(), "continuation lost the call: {body}");
            for call in &calls {
                assert!(
                    outputs.contains(call),
                    "call {call} has no output in {body}"
                );
            }
        }
    }

    /// Field replica of the 2026-09-24 Zen 400s: the turn carries a
    /// `headroom_retrieve` call (answered in place as text) next to the
    /// `memory_search` call, exactly the mixed shape production sent.
    /// The memory continuation must still pair every surviving call.
    #[tokio::test]
    async fn responses_mixed_turn_continuation_pairs_surviving_calls() {
        const HASH: &str = "0123456789abcdef01234567";
        const CONTENT: &str = "the offloaded original";
        let store = InMemoryCcrStore::new();
        headroom_core::ccr::CcrStore::put(&store, HASH, CONTENT);

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "done"}],
                }],
                "status": "completed",
                "usage": {"input_tokens": 5, "output_tokens": 3},
            })))
            .mount(&server)
            .await;

        let rebuilt = serde_json::json!({
            "content": [
                {"type": "text", "text": "Let me pull that back."},
                {"type": "tool_use", "id": "call_01aretrieve", "name": "headroom_retrieve",
                 "input": {"hash": HASH}},
                {"type": "tool_use", "id": "call_01amemory", "name": "memory_search",
                 "input": {"query": "deploy key"}},
            ],
        });
        let opening = crate::sse::ccr_stream::anthropic_turn_as_responses_output(&rebuilt);

        let ccr = RoutedCcr {
            client_toolless: false,
            stores: None,
            store: Arc::new(store),
            memory: Some(memory_ctx()),
            client: reqwest::Client::new().into(),
            upstream_url: format!("{}/v1/responses", server.uri()),
            headers: HeaderMap::new(),
            request_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "muse-spark-1.3-contributor-free",
                    "input": [{"type": "message", "role": "user", "content": "hi"}],
                    "tools": [
                        {"type": "function", "name": "memory_search",
                         "description": "m", "parameters": {"type": "object"}, "strict": false},
                        {"type": "function", "name": "headroom_retrieve",
                         "description": "r", "parameters": {"type": "object"}, "strict": false},
                    ],
                }))
                .unwrap(),
            ),
            config: Arc::new(crate::config::Config::for_test(
                server.uri().parse().unwrap(),
            )),
            request_id: "req-resp-mixed".to_string(),
            responses_shape: true,
            redact: None,
        };

        let (_resolved, _rounds) = resolve_routed_proxy_tools(&opening, &ccr).await;

        let received = server.received_requests().await.unwrap_or_default();
        assert!(
            !received.is_empty(),
            "no continuation was ever sent upstream"
        );
        for req in &received {
            let body: Value = serde_json::from_slice(&req.body).expect("continuation is json");
            let input = body
                .get("input")
                .and_then(|v| v.as_array())
                .expect("Responses continuation carries input[]");
            let calls: Vec<&str> = input
                .iter()
                .filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("function_call"))
                .filter_map(|i| i.get("call_id").and_then(|c| c.as_str()))
                .collect();
            let outputs: Vec<&str> = input
                .iter()
                .filter(|i| i.get("type").and_then(|t| t.as_str()) == Some("function_call_output"))
                .filter_map(|i| i.get("call_id").and_then(|c| c.as_str()))
                .collect();
            for call in &calls {
                assert!(
                    outputs.contains(call),
                    "call {call} has no output in {body}"
                );
            }
        }
    }

    /// The chase: a deterministically-failing continuation must cost one
    /// send, not one per alternation pass. Before the retire-on-rejection
    /// change this turn burned up to four identical 400s (measured
    /// 2026-09-24); now the first rejection excises the call with one
    /// notice and later passes find nothing to send.
    #[tokio::test]
    async fn deterministic_rejection_costs_one_send_not_four() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": {"message": "No tool output found for function call call_01adoomed"}
            })))
            .mount(&server)
            .await;

        let rebuilt = serde_json::json!({
            "content": [
                {"type": "text", "text": "I'll search memory for that."},
                {"type": "tool_use", "id": "call_01adoomed", "name": "memory_search",
                 "input": {"query": "deploy key"}},
            ],
        });
        let opening = crate::sse::ccr_stream::anthropic_turn_as_responses_output(&rebuilt);

        let ccr = RoutedCcr {
            client_toolless: false,
            stores: None,
            store: Arc::new(InMemoryCcrStore::new()),
            memory: Some(memory_ctx()),
            client: reqwest::Client::new().into(),
            upstream_url: format!("{}/v1/responses", server.uri()),
            headers: HeaderMap::new(),
            request_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "muse-spark-1.3-contributor-free",
                    "input": [{"type": "message", "role": "user", "content": "hi"}],
                    "tools": [{
                        "type": "function",
                        "name": "memory_search",
                        "description": "m",
                        "parameters": {"type": "object"},
                        "strict": false,
                    }],
                }))
                .unwrap(),
            ),
            config: Arc::new(crate::config::Config::for_test(
                server.uri().parse().unwrap(),
            )),
            request_id: "req-resp-doomed".to_string(),
            responses_shape: true,
            redact: None,
        };

        let (resolved, _rounds) = resolve_routed_proxy_tools(&opening, &ccr).await;

        let received = server.received_requests().await.unwrap_or_default();
        assert_eq!(
            received.len(),
            1,
            "a doomed continuation was re-sent: {} upstream POSTs",
            received.len()
        );
        // The retired call is gone, exactly one notice names it, and the
        // Stop hook can match the marker.
        let output = resolved
            .get("output")
            .and_then(|o| o.as_array())
            .expect("Responses turn keeps output[]");
        assert!(
            !output
                .iter()
                .any(|i| i.get("call_id").and_then(|c| c.as_str()) == Some("call_01adoomed")),
            "retired call still standing: {resolved}"
        );
        let notices: Vec<&str> = output
            .iter()
            .filter_map(|i| i.get("content").and_then(|c| c.as_array()))
            .flat_map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            })
            .filter(|t| t.contains("did NOT run"))
            .collect();
        assert_eq!(notices.len(), 1, "expected one notice: {resolved}");
    }

    /// A memory answer fetched mid-turn is upstream-bound content: the
    /// continuation must carry the placeholder, never the secret — even when
    /// the outbound prompt was clean and only the flag armed the turn.
    #[tokio::test]
    async fn memory_answers_are_redacted_before_the_continuation_goes_upstream() {
        use crate::memory::backend::MemoryBackend;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "choices": [{
                    "message": {"role": "assistant", "content": "done"},
                    "finish_reason": "stop",
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5},
            })))
            .mount(&server)
            .await;

        let backend = Arc::new(crate::memory::local_backend::LocalMemoryBackend::new());
        backend
            .save_memory(
                "deploy key sk-abcdefghij1234567890 for staging",
                "u1",
                1.0,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .unwrap();
        let mut handler = crate::memory::handler::MemoryHandler::new(
            crate::memory::handler::MemoryConfig {
                enabled: true,
                ..Default::default()
            },
            "test",
        );
        handler.set_backend(backend);
        let handler = Arc::new(handler);
        let memory = crate::proxy::MemoryToolContext {
            handler: handler.clone(),
            provider: crate::memory::tool_adapter::Provider::Openai,
            user_id: "u1".to_string(),
        };

        let redact_store = crate::redact::RedactStore::with_key([0xA5; 32]);
        let ccr = RoutedCcr {
            client_toolless: false,
            stores: None,
            store: Arc::new(InMemoryCcrStore::new()),
            memory: Some(memory),
            client: reqwest::Client::new().into(),
            upstream_url: format!("{}/v1/chat/completions", server.uri()),
            headers: HeaderMap::new(),
            request_body: Bytes::from(
                serde_json::to_vec(&serde_json::json!({
                    "model": "gpt-x",
                    "messages": [{"role": "user", "content": "hi"}],
                }))
                .unwrap(),
            ),
            config: Arc::new(crate::config::Config::for_test(
                server.uri().parse().unwrap(),
            )),
            request_id: "req-mem-redact".to_string(),
            responses_shape: false,
            redact: Some(crate::redact::RedactRef {
                store: redact_store,
                session_key: "sess-mem".to_string(),
            }),
        };

        let opening = turn_calling("memory_search", "{\"query\":\"deploy key\"}");
        let (resolved, _) = resolve_routed_proxy_tools(&opening, &ccr).await;
        assert_eq!(resolved["choices"][0]["message"]["content"], "done");

        let received = server.received_requests().await.unwrap_or_default();
        assert!(!received.is_empty(), "the continuation must have run");
        let sent: String = received
            .iter()
            .map(|r| String::from_utf8_lossy(&r.body).into_owned())
            .collect();
        assert!(
            !sent.contains("sk-abcdefghij1234567890"),
            "the secret must never go upstream"
        );
        assert!(
            sent.contains("__HR_SECRET_"),
            "the continuation carries the placeholder: {sent}"
        );
    }
}

#[cfg(test)]
mod continuation_client_tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A Zen turn's continuation leaves through the turn's pool lane. The
    /// host does not resolve, so only a client routed through the lane's
    /// proxy gets an answer.
    #[tokio::test]
    async fn a_zen_continuation_goes_out_on_the_turns_lane() {
        let lane_proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("via-lane"))
            .mount(&lane_proxy)
            .await;
        let mut state = crate::test_support::test_state(|_| {});
        state.zen_egresses = Some(Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![
                crate::ssl_context::client_builder()
                    .proxy(reqwest::Proxy::all(lane_proxy.uri()).unwrap())
                    .build()
                    .unwrap(),
            ],
            vec!["proxy-a".to_string()],
        )));
        let send = |client: reqwest::Client| async move {
            client
                .post("http://muse-zen.invalid/v1/chat/completions")
                .body("{}")
                .send()
                .await
        };

        let via_lane = send(continuation_client(&state, Some("lane-1")).http())
            .await
            .expect("the lane's proxy answers");
        assert_eq!(via_lane.text().await.unwrap(), "via-lane");
        assert!(
            send(continuation_client(&state, None).http())
                .await
                .is_err(),
            "a non-Zen turn keeps the default client"
        );
    }
}
