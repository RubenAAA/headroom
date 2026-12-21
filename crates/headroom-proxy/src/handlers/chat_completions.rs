//! POST `/v1/chat/completions` handler — Phase C PR-C2.
//!
//! # Why an explicit handler?
//!
//! Most paths flow through `forward_http` via the catch-all fallback;
//! the path gate in `forward_http` runs the per-provider live-zone
//! dispatcher (added to the gate by PR-C2). Spec PR-C2 still mandates
//! an explicit route handler for `/v1/chat/completions` so future
//! Phase-D wiring (Bedrock OpenAI-shape, Vertex), Phase-E auth-mode
//! gating, and per-endpoint rate-limit shaping have an obvious
//! attachment point.
//!
//! # What this handler does
//!
//! 1. Pre-buffers the request body (Bytes) so we can inspect
//!    `n`, `stream`, `messages`, `tool_choice`, `stream_options`
//!    before forwarding.
//! 2. Reconstructs a `Request<Body>` from the buffered bytes plus
//!    the original method, URI, and headers.
//! 3. Hands off to [`crate::proxy::forward_http`] — the same single
//!    forwarder that the catch-all uses. The compression gate inside
//!    `forward_http` re-classifies the path and runs
//!    [`crate::compression::compress_openai_chat_request`].
//!
//! Re-using `forward_http` keeps the SSE state-machine wiring
//! (PR-C1), header-stripping (PR-A5), `x-headroom-*` policy, and
//! request-id plumbing single-source. The alternative — duplicating
//! the forwarder body inside this handler — would diverge over time.
//!
//! # Skip / passthrough behaviours surfaced here
//!
//! - **`n > 1`** — multiple completions imply non-determinism.
//!   `compression::should_skip_compression` (called from the gate
//!   inside `forward_http`) returns `NGreaterThanOne(n)` and the
//!   gate skips dispatch entirely. The handler does not need to
//!   touch the body.
//! - **`stream: true`** — handled by the existing SSE state-machine
//!   tee in `forward_http` (PR-C1's `ChunkState`).
//! - **`tool_choice` change** — never read, never mutated.
//!   `tools[]` definitions live in the cache hot zone and the
//!   live-zone dispatcher only walks `messages[*].content`.
//! - **`stream_options.include_usage`** — same. Round-trips byte-equal
//!   as a side effect of byte-range surgery in the dispatcher.

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Extensions, HeaderMap, Method, Request, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};
use std::net::SocketAddr;

use crate::proxy::{AppState, UpstreamTarget, forward_http};
use crate::routed::auth::anthropic_auth_headers;
use crate::routed::quirks::classify_upstream;
use crate::routed::routing::RouteTarget;
use crate::tool_schema_compaction::{compact_tool_descriptions, tool_desc_max_chars};

/// Translate the legacy OpenAI `max_tokens` field to
/// `max_completion_tokens` in a buffered chat-completions body.
///
/// GPT-5 / o-series chat models REJECT `max_tokens`
/// ("Unsupported parameter … Use 'max_completion_tokens' instead");
/// gpt-4o/4.1 accept `max_completion_tokens` too. openai-compatible
/// clients (opencode, older SDKs) still send `max_tokens`, so translate
/// it here — the proxy already owns the outbound body — and those
/// requests work unchanged. The rename is one-way and safe for current
/// OpenAI models; it is a no-op when the caller already set
/// `max_completion_tokens`, when there is no `max_tokens`, or when the
/// body is not a JSON object. On any parse/serialize failure the
/// original bytes are returned untouched so the passthrough invariant
/// holds.
pub(crate) fn normalize_openai_max_tokens(body: Bytes) -> Bytes {
    let mut parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return body,
    };
    let Some(obj) = parsed.as_object_mut() else {
        return body;
    };
    if !obj.contains_key("max_tokens") {
        return body;
    }
    let legacy = obj.remove("max_tokens");
    if let Some(legacy) = legacy {
        // Preserve an already-set `max_completion_tokens`; only fill it
        // from the legacy key when absent or explicitly null.
        let needs_fill = matches!(
            obj.get("max_completion_tokens"),
            None | Some(serde_json::Value::Null)
        );
        if !legacy.is_null() && needs_fill {
            obj.insert("max_completion_tokens".to_string(), legacy);
        }
    }
    match serde_json::to_vec(&parsed) {
        Ok(v) => Bytes::from(v),
        Err(_) => body,
    }
}

/// Truncate over-long tool descriptions in a buffered chat-completions body.
///
/// Layer 2 of tool-schema compaction, opt-in via
/// `HEADROOM_TOOL_DESC_MAX_CHARS` (0 — the default — disables it). The
/// implementation already existed in [`crate::tool_schema_compaction`]; no
/// handler called it, so the env var was a silent no-op for every chat client
/// (opencode, Cline, Aider, Roo, LiteLLM-routed). Nothing else covers it
/// either: descriptions live on the `tools` array, and the live-zone
/// dispatcher only walks `messages[*].content`.
///
/// `compact_tool_descriptions` understands both the nested chat shape
/// (`{"function": {"description": …}}`) and the flat Responses shape, so the
/// whole body can be handed to it as-is.
///
/// A parse or serialize failure returns the original bytes, so the
/// passthrough invariant holds.
pub(crate) fn compact_chat_tool_descriptions(body: Bytes) -> Bytes {
    // Checked before parsing: this runs on every chat request and the
    // feature is off by default.
    let max_chars = tool_desc_max_chars();
    if max_chars <= 0 {
        return body;
    }
    let parsed: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return body,
    };
    let (compacted, modified, before, after) = compact_tool_descriptions(parsed, max_chars);
    if !modified {
        return body;
    }
    match serde_json::to_vec(&compacted) {
        Ok(v) => {
            tracing::debug!(
                event = "openai_chat_tool_desc_compaction",
                before_chars = before,
                after_chars = after,
                max_chars,
                "compacted tool descriptions"
            );
            Bytes::from(v)
        }
        Err(_) => body,
    }
}

/// Axum POST handler for `/v1/chat/completions`. Buffers the body,
/// decides which wire shape the resolved upstream speaks, and forwards via
/// [`forward_http`]. Compression dispatch + SSE telemetry is handled
/// inside `forward_http`'s shared gate (PR-C1 + PR-C2).
pub async fn handle_chat_completions(
    State(state): State<AppState>,
    ConnectInfo(client_addr): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
    body: Bytes,
) -> Response {
    // Compatibility shim: GPT-5 / o-series chat models reject the legacy
    // `max_tokens`; translate it to `max_completion_tokens` before
    // forwarding. Runs on the always-buffered chat body regardless of
    // whether compression later intercepts it downstream.
    let body = normalize_openai_max_tokens(body);

    // Tool-description compaction. Off unless HEADROOM_TOOL_DESC_MAX_CHARS
    // is set; runs here because the `tools` array never reaches the
    // live-zone dispatcher inside forward_http.
    let body = compact_chat_tool_descriptions(body);

    // Reversible redaction seam. No-op when the flag is off, when the body
    // is not JSON, or when it holds nothing sensitive. Keyed on the
    // conversation (not the request id) so one turn's placeholders stay
    // valid — and byte-identical upstream — for the next.
    let session_key = if state.config.redact_sensitive {
        crate::proxy::redact_session_key(
            &headers,
            &client_addr,
            &body,
            crate::cache_stabilization::drift_detector::ApiKind::OpenAiChat,
        )
    } else {
        crate::proxy::ensure_request_id(&headers)
    };
    let gate = crate::redact::RedactGate::new(
        state.config.redact_sensitive,
        &state.redact_store,
        &session_key,
    );
    let (body, seam) = gate.seam_bytes(body);

    let response = forward_chat(state, client_addr, method, uri, headers, extensions, body).await;
    crate::redact::restore_response(seam, response)
}

/// Dispatch one buffered chat turn.
///
/// OpenAI-format clients are the proxy's secondary wire shape, so the turn
/// is classified before it is forwarded:
///
/// - a route that speaks OpenAI keeps the body verbatim and pins the route's
///   upstream (the same passthrough the Anthropic path does for
///   `translate` routes);
/// - a route that speaks Anthropic, and the default upstream for a
///   Claude-family model id, get the full translation: request to
///   `/v1/messages`, reply back to the OpenAI shape, buffered or streamed.
///
/// With no route, a non-Claude id keeps the old verbatim passthrough: an
/// operator fronting an OpenAI-shaped gateway configures it as a route, and
/// guessing a translation for an unknown model would only break it.
async fn forward_chat(
    state: AppState,
    client_addr: SocketAddr,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
    body: Bytes,
) -> Response {
    let parsed: Option<Value> = serde_json::from_slice(&body).ok();
    let model = parsed
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let decision = crate::handlers::route_resolve::resolve_route(
        &state.config,
        parsed.as_ref().unwrap_or(&Value::Null),
        &model,
    );
    // Cursor routes have no upstream URL, so the URL match below cannot see
    // them. The agent wants an Anthropic-shaped turn, so translate first.
    if let (crate::handlers::route_resolve::RouteDecision::Cursor { cursor_model }, Some(parsed)) =
        (&decision, &parsed)
    {
        let anthropic = match crate::openai::inbound::openai_chat_to_anthropic(parsed) {
            Ok(anthropic) => anthropic,
            Err(detail) => {
                return openai_error(StatusCode::BAD_REQUEST, "invalid_request_error", &detail);
            }
        };
        let request_id = crate::proxy::ensure_request_id(&headers);
        return crate::handlers::local_model::dispatch_cursor_route(
            state,
            &headers,
            &client_addr,
            &anthropic,
            &model,
            cursor_model,
            &request_id,
        )
        .await;
    }
    let route = match decision {
        crate::handlers::route_resolve::RouteDecision::Route { target } => Some(target),
        _ => None,
    };
    let anthropic_shaped = match &route {
        Some(target) => !target.translate,
        None => model_looks_anthropic(&model),
    };

    match parsed {
        Some(parsed) if anthropic_shaped => {
            forward_as_anthropic(
                state,
                client_addr,
                method,
                headers,
                &parsed,
                &model,
                route,
                InboundShape::Chat,
                extensions,
            )
            .await
        }
        _ => match route {
            Some(target) => {
                forward_openai_route(
                    state,
                    client_addr,
                    method,
                    uri,
                    headers,
                    extensions,
                    body,
                    &target,
                )
                .await
            }
            None => forward_plain(state, client_addr, method, uri, headers, extensions, body).await,
        },
    }
}

/// The OpenAI wire shape of an inbound request, for the translation arms.
#[derive(Clone, Copy)]
pub(crate) enum InboundShape {
    Chat,
    Responses,
}

/// Without an explicit route, only Claude-family ids are known to belong to
/// the Anthropic upstream. Everything else keeps the verbatim passthrough.
pub(crate) fn model_looks_anthropic(model: &str) -> bool {
    let model = model.to_ascii_lowercase();
    model.starts_with("claude") || model.contains("anthropic")
}

async fn forward_plain(
    state: AppState,
    client_addr: SocketAddr,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
    body: Bytes,
) -> Response {
    let req = match build_request(method, uri, headers, extensions, body) {
        Ok(req) => req,
        Err(response) => return response,
    };
    forward_http(state, client_addr, req)
        .await
        .unwrap_or_else(|e| e.into_response())
}

/// OpenAI-shaped route: the body already is what the upstream speaks, so it
/// is forwarded unchanged with the route's upstream and credential.
///
/// Shared with the `/v1/responses` handler: the route decision is about the
/// upstream, not the inbound OpenAI shape.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_openai_route(
    state: AppState,
    client_addr: SocketAddr,
    method: Method,
    uri: Uri,
    mut headers: HeaderMap,
    extensions: Extensions,
    mut body: Bytes,
    target: &RouteTarget,
) -> Response {
    let request_id = crate::proxy::ensure_request_id(&headers);
    // Same credential rules as the Anthropic routed path: a route credential
    // when it names one, the Codex headers when the route is Codex-bound, the
    // caller's own Authorization otherwise.
    let (auth, is_chatgpt_auth) = match crate::routed::auth::auth_headers(
        target.auth_env.as_deref(),
        &headers,
        state.config.codex_auth_file.as_deref(),
        &target.upstream,
        &request_id,
        None,
    ) {
        Ok(auth) => auth,
        Err(response) => return response,
    };
    headers.remove(http::header::AUTHORIZATION);
    headers.remove("x-api-key");
    for (name, value) in auth.iter() {
        headers.insert(name.clone(), value.clone());
    }
    if let Some(target_model) = target.target_model.as_deref()
        && let Ok(mut parsed) = serde_json::from_slice::<Value>(&body)
        && let Some(obj) = parsed.as_object_mut()
    {
        obj.insert("model".to_string(), json!(target_model));
        if let Ok(bytes) = serde_json::to_vec(&parsed) {
            body = Bytes::from(bytes);
        }
    }
    headers.remove(http::header::CONTENT_LENGTH);
    let exact = route_endpoint(
        &classify_upstream(&target.upstream, is_chatgpt_auth),
        &target.upstream,
        &uri,
    );
    let mut req = match build_request(method, uri, headers, extensions, body) {
        Ok(req) => req,
        Err(response) => return response,
    };
    if let Some(exact) = exact {
        req.extensions_mut().insert(UpstreamTarget(exact));
    }
    forward_http(state, client_addr, req)
        .await
        .unwrap_or_else(|e| e.into_response())
}

/// The exact endpoint for an OpenAI-shaped turn on a route: the provider
/// quirk owns the version handling, so a base ending in `/v1` or `/v4` is
/// not repeated by the client path.
fn route_endpoint(
    kind: &crate::routed::quirks::UpstreamKind,
    upstream: &url::Url,
    uri: &Uri,
) -> Option<url::Url> {
    let path = uri.path();
    let endpoint = if path.ends_with("/chat/completions") {
        kind.chat_url(upstream)
    } else if path.ends_with("/responses") {
        kind.responses_url(upstream)
    } else {
        return crate::proxy::join_upstream_path(upstream, path, uri.query()).ok();
    };
    url::Url::parse(&endpoint).ok()
}

/// Anthropic-shaped target: translate the chat request to Messages, send it
/// through the normal forwarder (so compression, SSE plumbing and stats all
/// stay single-source), then translate the reply back to the OpenAI shape.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward_as_anthropic(
    state: AppState,
    client_addr: SocketAddr,
    method: Method,
    mut headers: HeaderMap,
    parsed: &Value,
    model: &str,
    route: Option<RouteTarget>,
    shape: InboundShape,
    extensions: Extensions,
) -> Response {
    let include_usage = match shape {
        InboundShape::Chat => parsed
            .pointer("/stream_options/include_usage")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        InboundShape::Responses => false,
    };
    let translated = match shape {
        InboundShape::Chat => crate::openai::inbound::openai_chat_to_anthropic(parsed),
        InboundShape::Responses => crate::openai::inbound::openai_responses_to_anthropic(parsed),
    };
    let mut anthropic = match translated {
        Ok(anthropic) => anthropic,
        Err(detail) => {
            return openai_error(StatusCode::BAD_REQUEST, "invalid_request_error", &detail);
        }
    };
    if let Some(target_model) = route.as_ref().and_then(|r| r.target_model.as_deref()) {
        anthropic["model"] = json!(target_model);
    }

    let request_id = crate::proxy::ensure_request_id(&headers);
    let auth_env = route.as_ref().and_then(|r| r.auth_env.as_deref());
    // The default upstream has no route table entry, so it gets no
    // provider-gated extras; a route gets its own upstream's.
    let auth_upstream = route.as_ref().map(|r| &r.upstream);
    match anthropic_auth_headers(auth_env, &headers, auth_upstream, &request_id) {
        Ok(auth) => {
            if auth_env.is_some() {
                // The route's credential replaces whatever the client sent.
                // Merging left an OpenAI bearer beside the route's x-api-key.
                headers.remove(http::header::AUTHORIZATION);
                headers.remove("x-api-key");
            }
            for (name, value) in auth.iter() {
                headers.insert(name.clone(), value.clone());
            }
        }
        Err(response) => return response,
    }
    headers.remove(http::header::CONTENT_LENGTH);

    let body = serde_json::to_vec(&anthropic).unwrap_or_default();
    let uri = Uri::from_static("/v1/messages");
    let mut req = match build_request(method, uri, headers, extensions, Bytes::from(body)) {
        Ok(req) => req,
        Err(response) => return response,
    };
    if let Some(target) = &route
        && let Ok(exact) = url::Url::parse(&crate::routed::quirks::v1_endpoint(
            &target.upstream,
            "/messages",
        ))
    {
        req.extensions_mut().insert(UpstreamTarget(exact));
    }
    let response = forward_http(state.clone(), client_addr, req)
        .await
        .unwrap_or_else(|e| e.into_response());
    convert_anthropic_response(&state, response, model, include_usage, shape).await
}

/// Turn an Anthropic reply into the OpenAI shape the chat client asked for.
/// SSE bodies are reframed chunk by chunk; buffered bodies are rebuilt once.
async fn convert_anthropic_response(
    state: &AppState,
    response: Response,
    model: &str,
    include_usage: bool,
    shape: InboundShape,
) -> Response {
    let (parts, body) = response.into_parts();
    let is_sse = parts
        .headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.trim()
                .to_ascii_lowercase()
                .starts_with("text/event-stream")
        });

    let (mut parts, body) = if is_sse {
        let body = match shape {
            InboundShape::Chat => {
                crate::openai::inbound::translate_sse_body(body, model, include_usage)
            }
            InboundShape::Responses => {
                crate::openai::inbound::translate_responses_sse_body(body, model)
            }
        };
        (parts, body)
    } else {
        let limit = state.config.max_body_bytes as usize;
        let bytes = match axum::body::to_bytes(body, limit).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return openai_error(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    "could not read the upstream reply",
                );
            }
        };
        let converted = if parts.status.is_success() {
            serde_json::from_slice::<Value>(&bytes)
                .ok()
                .map(|value| match shape {
                    InboundShape::Chat => {
                        crate::openai::inbound::anthropic_message_to_openai_chat(&value, model)
                    }
                    InboundShape::Responses => {
                        crate::openai::inbound::anthropic_message_to_openai_responses(&value, model)
                    }
                })
        } else {
            crate::openai::inbound::error_body_to_openai(&bytes)
        };
        match converted {
            Some(value) => (
                parts,
                Body::from(serde_json::to_vec(&value).unwrap_or_default()),
            ),
            // A shape we cannot translate: hand the upstream's bytes on.
            None => return Response::from_parts(parts, Body::from(bytes)),
        }
    };
    parts.headers.remove(http::header::CONTENT_LENGTH);
    parts.headers.insert(
        http::header::CONTENT_TYPE,
        if is_sse {
            "text/event-stream"
        } else {
            "application/json"
        }
        .parse()
        .expect("static header"),
    );
    Response::from_parts(parts, body)
}

fn openai_error(status: StatusCode, kind: &str, message: &str) -> Response {
    let body = json!({ "error": { "message": message, "type": kind } });
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("static response")
}

/// Reconstruct the `Request<Body>` shape `forward_http` expects. `Err` is the
/// response to return when the pieces cannot form a request (an internal bug).
#[allow(clippy::result_large_err)]
fn build_request(
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    extensions: Extensions,
    body: Bytes,
) -> Result<Request<Body>, Response> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(hs) = builder.headers_mut() {
        *hs = headers;
    }
    if let Some(ext) = builder.extensions_mut() {
        *ext = extensions;
    }
    builder.body(Body::from(body)).map_err(|e| {
        tracing::error!(
            event = "handler_error",
            handler = "chat_completions",
            error = %e,
            "failed to reconstruct request from buffered body"
        );
        Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("internal handler error"))
            .expect("static response")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn norm(v: Value) -> Value {
        let out = normalize_openai_max_tokens(Bytes::from(serde_json::to_vec(&v).unwrap()));
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn renames_legacy_max_tokens() {
        let out = norm(json!({"model": "gpt-5", "max_tokens": 256}));
        assert_eq!(out.get("max_tokens"), None);
        assert_eq!(out["max_completion_tokens"], json!(256));
    }

    #[test]
    fn keeps_existing_max_completion_tokens_and_drops_legacy() {
        let out = norm(json!({"max_tokens": 256, "max_completion_tokens": 512}));
        assert_eq!(out.get("max_tokens"), None);
        assert_eq!(out["max_completion_tokens"], json!(512));
    }

    #[test]
    fn noop_without_max_tokens() {
        let out = norm(json!({"model": "gpt-4o", "max_completion_tokens": 128}));
        assert_eq!(out.get("max_tokens"), None);
        assert_eq!(out["max_completion_tokens"], json!(128));
    }

    #[test]
    fn null_legacy_drops_without_filling() {
        let out = norm(json!({"max_tokens": Value::Null}));
        assert_eq!(out.get("max_tokens"), None);
        assert_eq!(out.get("max_completion_tokens"), None);
    }

    #[test]
    fn non_object_body_untouched() {
        let bytes = Bytes::from_static(b"[1,2,3]");
        assert_eq!(normalize_openai_max_tokens(bytes.clone()), bytes);
    }

    #[test]
    fn invalid_json_untouched() {
        let bytes = Bytes::from_static(b"not json");
        assert_eq!(normalize_openai_max_tokens(bytes.clone()), bytes);
    }

    fn chat_body_with_tools() -> Value {
        json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "search",
                    "description": "Search the web and return the ten most relevant results \
                                    together with a short summary of each one.",
                    "parameters": {"type": "object", "properties": {}}
                }
            }]
        })
    }

    fn desc_of(body: &Bytes) -> String {
        let v: Value = serde_json::from_slice(body).unwrap();
        v["tools"][0]["function"]["description"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn chat_tool_descriptions_are_compacted() {
        use crate::tool_schema_compaction::{
            compaction_test_lock, invalidate_cache, reset_env_cache,
        };
        let _guard = compaction_test_lock();

        let body = Bytes::from(serde_json::to_vec(&chat_body_with_tools()).unwrap());

        // Default (unset) leaves the body byte-identical.
        unsafe { std::env::remove_var("HEADROOM_TOOL_DESC_MAX_CHARS") };
        reset_env_cache();
        invalidate_cache();
        assert_eq!(compact_chat_tool_descriptions(body.clone()), body);

        unsafe { std::env::set_var("HEADROOM_TOOL_DESC_MAX_CHARS", "20") };
        reset_env_cache();
        invalidate_cache();
        let out = compact_chat_tool_descriptions(body.clone());
        assert!(
            desc_of(&out).chars().count() < desc_of(&body).chars().count(),
            "description not truncated: {}",
            desc_of(&out)
        );
        // Everything else round-trips.
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["model"], json!("gpt-4o"));
        assert_eq!(v["messages"], chat_body_with_tools()["messages"]);

        unsafe { std::env::remove_var("HEADROOM_TOOL_DESC_MAX_CHARS") };
        reset_env_cache();
        invalidate_cache();
    }
}
