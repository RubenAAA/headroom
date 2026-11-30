//! Gemini-native request handlers with compression.
//!
//! Ports `headroom/proxy/handlers/gemini.py`. Gemini's native API uses
//! `contents[]` with `parts[]` instead of OpenAI's `messages[]`, and
//! `systemInstruction` instead of a system message. The handler converts
//! to OpenAI format for the compression pipeline, then converts back.

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use headroom_core::auth_mode::{AuthMode, classify as classify_auth_mode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

use crate::compression::Outcome;
use crate::compression::live_zone_openai::compress_openai_chat_request;
use crate::config::CompressionMode;
use crate::error::ProxyError;
use crate::proxy::AppState;

/// Output-token count for a Gemini `usageMetadata`, including thinking tokens.
///
/// Gemini reports `candidatesTokenCount` sometimes inclusive of the
/// `thoughtsTokenCount` (2.5-family reasoning) and sometimes exclusive of it.
/// When `promptTokenCount + candidatesTokenCount != totalTokenCount` the
/// thinking tokens are a separate bucket and must be added, or the output cost
/// (billed at the output rate) is undercounted. Mirrors litellm's
/// `is_candidate_token_count_inclusive` rule. Robust to missing/null fields.
pub(crate) fn gemini_output_tokens(usage_meta: &Value) -> u64 {
    let field = |key: &str| usage_meta.get(key).and_then(Value::as_u64).unwrap_or(0);

    let candidates = field("candidatesTokenCount");
    let thoughts = field("thoughtsTokenCount");
    if thoughts == 0 {
        return candidates;
    }
    // Inclusive iff prompt + candidates already equals total; otherwise the
    // thinking tokens are a separate bucket that belongs in the output count.
    if field("promptTokenCount") + candidates == field("totalTokenCount") {
        candidates
    } else {
        candidates + thoughts
    }
}

/// Parse `model:action` where the action is the part AFTER the last colon.
/// For `"gemini-2.0-flash:generateContent"` returns `("gemini-2.0-flash", "generateContent")`.
pub(crate) fn parse_model_and_action(model_action: &str) -> Option<(&str, &str)> {
    // rsplit_once splits "model:action" into (head, tail) = (model, action).
    model_action.rsplit_once(':')
}

// ─── Query params ─────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
pub struct GeminiQuery {
    pub alt: Option<String>,
    pub key: Option<String>,
}

// ─── Gemini format conversion utilities ───────────────────────────────────

/// Part keys the text round trip cannot rebuild. The REST API accepts both
/// the camelCase JSON names and the snake_case proto names, and Google's own
/// curl samples use snake_case; checking only camelCase let compression drop
/// snake_case image and tool turns. `thought` / `thoughtSignature` parts must
/// round-trip intact, and code-execution parts are echoed back on later turns.
const NON_TEXT_PART_KEYS: &[&str] = &[
    "inlineData",
    "fileData",
    "functionCall",
    "functionResponse",
    "executableCode",
    "codeExecutionResult",
    "thought",
    "thoughtSignature",
    "inline_data",
    "file_data",
    "function_call",
    "function_response",
    "executable_code",
    "code_execution_result",
    "thought_signature",
];

/// Check if a Gemini content entry has non-text parts, including a `text`
/// that is not a string (the round trip would drop it).
pub fn has_non_text_parts(content: &Value) -> bool {
    content
        .get("parts")
        .and_then(Value::as_array)
        .map(|parts| {
            parts.iter().any(|part| {
                part.get("text").is_some_and(|t| !t.is_string())
                    || NON_TEXT_PART_KEYS.iter().any(|k| part.get(*k).is_some())
            })
        })
        .unwrap_or(false)
}

/// Extract text parts from a Gemini content entry.
pub fn text_parts(content: &Value) -> Vec<String> {
    content
        .get("parts")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Convert Gemini contents[] format to OpenAI messages[] format for compression.
pub fn gemini_contents_to_messages(
    contents: &[Value],
    system_instruction: Option<&Value>,
) -> (Vec<Value>, HashSet<usize>) {
    let mut messages = Vec::new();
    let mut preserved_indices = HashSet::new();

    if let Some(system_instruction) = system_instruction {
        let parts = text_parts(system_instruction);
        if !parts.is_empty() {
            messages.push(json!({
                "role": "system",
                "content": parts.join("\n"),
            }));
        }
    }

    for (idx, content) in contents.iter().enumerate() {
        if has_non_text_parts(content) {
            preserved_indices.insert(idx);
        }

        let role = match content
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
        {
            "model" => "assistant",
            other => other,
        };
        let parts = text_parts(content);
        if !parts.is_empty() {
            messages.push(json!({
                "role": role,
                "content": parts.join("\n"),
            }));
        }
    }

    (messages, preserved_indices)
}

/// Convert OpenAI messages[] format back to Gemini contents[] plus systemInstruction.
pub fn messages_to_gemini_contents(messages: &[Value]) -> (Vec<Value>, Option<Value>) {
    let mut contents = Vec::new();
    let mut system_instruction = None;

    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let content = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        };

        if role == "system" {
            system_instruction = Some(json!({"parts": [{"text": content}]}));
            continue;
        }

        let gemini_role = if role == "assistant" { "model" } else { "user" };
        contents.push(json!({
            "role": gemini_role,
            "parts": [{"text": content}],
        }));
    }

    (contents, system_instruction)
}

/// Interleave preserved (non-text) entries back into optimized_contents at their
/// original positions.
pub fn rebuild_gemini_contents(
    original_contents: &[Value],
    preserved_indices: &HashSet<usize>,
    preserved_contents: &HashMap<usize, Value>,
    optimized_contents: Vec<Value>,
) -> Vec<Value> {
    let mut optimized_iter = optimized_contents.into_iter();
    let mut result = Vec::new();

    for (idx, original_content) in original_contents.iter().enumerate() {
        let had_text = !text_parts(original_content).is_empty();
        if preserved_indices.contains(&idx) {
            if let Some(preserved) = preserved_contents.get(&idx) {
                result.push(preserved.clone());
            }
            if had_text {
                let _ = optimized_iter.next();
            }
        } else if let Some(optimized) = optimized_iter.next() {
            result.push(optimized);
        }
    }

    result
}

// ─── Helpers ──────────────────────────────────────────────────────────────

fn strip_headroom_headers(headers: &HeaderMap) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (name, value) in headers.iter() {
        let name_str = name.as_str();
        let lower = name_str.to_ascii_lowercase();
        if lower.starts_with("x-headroom-")
            || lower == "host"
            || lower == "content-length"
            || lower == "accept-encoding"
        {
            continue;
        }
        if let Ok(v) = value.to_str() {
            out.insert(lower, v.to_string());
        }
    }
    out
}

fn error_response(status: StatusCode, message: impl Into<String>, code: i32) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message.into(),
                "code": code,
            }
        })),
    )
        .into_response()
}

fn compress_messages(
    messages: &[Value],
    model: &str,
    mode: CompressionMode,
    auth_mode: AuthMode,
    request_id: &str,
    exclude_tools: &[String],
) -> Option<(Vec<Value>, usize, usize)> {
    let wrapper = json!({
        "model": model,
        "messages": messages,
    });
    let body = Bytes::from(serde_json::to_vec(&wrapper).ok()?);
    match compress_openai_chat_request(&body, mode, auth_mode, request_id, exclude_tools) {
        Outcome::Compressed {
            body,
            tokens_before,
            tokens_after,
            ..
        } if tokens_after <= tokens_before => {
            let compressed: Value = serde_json::from_slice(&body).ok()?;
            let compressed_messages = compressed
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_else(|| messages.to_vec());
            Some((compressed_messages, tokens_before, tokens_after))
        }
        Outcome::Compressed { tokens_before, .. } => {
            Some((messages.to_vec(), tokens_before, tokens_before))
        }
        _ => None,
    }
}

fn auth_mode_for_gemini(headers: &HeaderMap) -> AuthMode {
    let mode = classify_auth_mode(headers);
    if matches!(mode, AuthMode::Payg) {
        AuthMode::Payg
    } else {
        mode
    }
}

// ─── Token counting (simple heuristic) ────────────────────────────────────

/// Rough token count: split on whitespace/punctuation, ~4 chars per token.
fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    text.split(|c: char| c.is_whitespace() || c == ',' || c == '.' || c == ';' || c == ':')
        .filter(|s| !s.is_empty())
        .count()
}

fn count_message_tokens(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter_map(|m| m.get("content").and_then(Value::as_str))
        .map(estimate_tokens)
        .sum()
}

// ─── Shared request shape ──────────────────────────────────────────────────

/// A parsed Gemini request, in the form all three routes work from.
///
/// `generateContent`, `streamGenerateContent` and `countTokens` each used to
/// open with their own copy of this parse. The copies stayed in step, but only
/// because nobody touched them.
struct GeminiRequest {
    body_json: Value,
    contents: Vec<Value>,
    /// OpenAI-shaped messages, which is what the compressors speak.
    messages: Vec<Value>,
    /// Indices of `contents` entries held back from compression because they
    /// carry non-text parts; `preserved_contents` holds the originals.
    preserved_indices: HashSet<usize>,
    preserved_contents: HashMap<usize, Value>,
    original_tokens: usize,
    upstream_headers: HashMap<String, String>,
}

/// Parse a Gemini body, or hand back the error response to return instead.
#[allow(clippy::result_large_err)]
fn parse_gemini_request(body: &Bytes, headers: &HeaderMap) -> Result<GeminiRequest, Response> {
    let body_json: Value = serde_json::from_slice(body).map_err(|e| {
        error_response(
            StatusCode::BAD_REQUEST,
            super::invalid_request_body_message(&e),
            400,
        )
    })?;

    let contents = body_json
        .get("contents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let (messages, preserved_indices) =
        gemini_contents_to_messages(&contents, body_json.get("systemInstruction"));
    let preserved_contents: HashMap<usize, Value> = preserved_indices
        .iter()
        .map(|&idx| (idx, contents[idx].clone()))
        .collect();
    let original_tokens = count_message_tokens(&messages);

    Ok(GeminiRequest {
        body_json,
        contents,
        messages,
        preserved_indices,
        preserved_contents,
        original_tokens,
        upstream_headers: strip_headroom_headers(headers),
    })
}

/// What compressing a Gemini request produced.
struct GeminiCompressed {
    /// The body to forward — the original when nothing shrank.
    output_body: Value,
    tokens_saved: usize,
    transforms_applied: Vec<String>,
}

impl GeminiRequest {
    /// Compress the live messages and fold the result back into Gemini shape.
    ///
    /// The preserved non-text entries go back at their original indices, so a
    /// request that mixes images and text keeps its ordering.
    fn compress(
        &self,
        state: &AppState,
        model: &str,
        headers: &HeaderMap,
        request_id: &str,
    ) -> GeminiCompressed {
        let auth_mode = auth_mode_for_gemini(headers);
        let decision = crate::compression_decision::CompressionDecision::decide(
            headers,
            state.config.compression,
            true,
            !self.messages.is_empty(),
        );

        let mut optimized_messages = self.messages.clone();
        let mut tokens_saved = 0usize;
        let mut transforms_applied: Vec<String> = Vec::new();

        if decision.should_compress
            && let Some((compressed, before, after)) = compress_messages(
                &self.messages,
                model,
                state.config.compression_mode,
                auth_mode,
                request_id,
                &state.config.exclude_tools,
            )
        {
            optimized_messages = compressed;
            tokens_saved = before.saturating_sub(after);
            transforms_applied.push("gemini_openai_compression".to_string());
        }

        let mut output_body = self.body_json.clone();
        if optimized_messages != self.messages {
            let (opt_contents, opt_sys) = messages_to_gemini_contents(&optimized_messages);
            let rebuilt = rebuild_gemini_contents(
                &self.contents,
                &self.preserved_indices,
                &self.preserved_contents,
                opt_contents,
            );
            output_body["contents"] = Value::Array(rebuilt);
            if let Some(sys) = opt_sys {
                output_body["systemInstruction"] = sys;
            } else if output_body.get("systemInstruction").is_some() {
                output_body
                    .as_object_mut()
                    .unwrap()
                    .remove("systemInstruction");
            }
        }

        GeminiCompressed {
            output_body,
            tokens_saved,
            transforms_applied,
        }
    }
}

// ─── Unified dispatcher ────────────────────────────────────────────────────

/// Unified dispatcher for `POST /v1beta/models/*model_action`.
/// Routes to the appropriate handler based on the action suffix.
pub async fn handle_gemini_action(
    state: State<AppState>,
    Path(model_action): Path<String>,
    query: Query<GeminiQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (model, action) = match parse_model_and_action(&model_action) {
        Some(pair) => pair,
        None => {
            return error_response(
                StatusCode::BAD_REQUEST,
                format!("Invalid path: expected model:action, got '{model_action}'"),
                400,
            );
        }
    };
    let model = model.to_string();
    match action {
        "generateContent" => {
            handle_generate_content_inner(state, model, query, headers, body).await
        }
        "streamGenerateContent" => {
            handle_stream_generate_content_inner(state, model, query, headers, body).await
        }
        "countTokens" => handle_count_tokens_inner(state, model, query, headers, body).await,
        "batchGenerateContent" => {
            if state.config.enable_batch_api {
                // Delegate to the batch handler.
                crate::handlers::batch::google_batch_create(
                    state,
                    Path(model_action),
                    headers,
                    body,
                )
                .await
            } else {
                // Batch API disabled: forward to upstream unchanged,
                // preserving the flag's documented passthrough semantics.
                let base = state.config.upstream.as_str().trim_end_matches('/');
                let mut url = format!("{base}/v1beta/models/{model_action}");
                if let Some(ref key) = query.key {
                    url.push_str(&format!("?key={key}"));
                }
                let upstream_headers = strip_headroom_headers(&headers);
                let body_json: Value = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(e) => {
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            super::invalid_request_body_message(&e),
                            400,
                        );
                    }
                };
                match forward_to_upstream(
                    &state,
                    "POST",
                    &url,
                    upstream_headers,
                    &body_json,
                    &state.client,
                )
                .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        // The transport detail (upstream URL included) stays
                        // in the log; the client gets the generic body, same
                        // redaction as `crate::error`.
                        tracing::warn!(
                            event = "gemini_upstream_error",
                            error = %e,
                            "gemini upstream request failed"
                        );
                        error_response(StatusCode::BAD_GATEWAY, "upstream request failed", 502)
                    }
                }
            }
        }
        _ => error_response(
            StatusCode::NOT_FOUND,
            format!("Unknown Gemini action '{action}'"),
            404,
        ),
    }
}

// ─── Route: :generateContent ──────────────────────────────────────────────

/// The `x-headroom-*` metrics headers on a non-streaming Gemini response.
/// Extracted from `handle_generate_content_inner` without behavior change.
fn insert_metrics_headers(
    resp_headers: &mut HeaderMap,
    model: &str,
    original_tokens: usize,
    optimized_tokens: usize,
    transforms_applied: &[String],
    cached: bool,
) {
    let actual_saved = original_tokens.saturating_sub(optimized_tokens);
    resp_headers.remove("content-encoding");
    resp_headers.remove("content-length");
    resp_headers.insert(
        "x-headroom-tokens-before",
        HeaderValue::from_str(&original_tokens.to_string()).unwrap(),
    );
    resp_headers.insert(
        "x-headroom-tokens-after",
        HeaderValue::from_str(&optimized_tokens.to_string()).unwrap(),
    );
    resp_headers.insert(
        "x-headroom-tokens-saved",
        HeaderValue::from_str(&actual_saved.to_string()).unwrap(),
    );
    // `model` comes from the URL path — invalid header bytes must not panic.
    if let Ok(hv) = HeaderValue::from_str(model) {
        resp_headers.insert("x-headroom-model", hv);
    }
    if !transforms_applied.is_empty() {
        resp_headers.insert(
            "x-headroom-transforms",
            HeaderValue::from_str(&transforms_applied.join(",")).unwrap(),
        );
    }
    if cached {
        resp_headers.insert("x-headroom-cached", HeaderValue::from_str("true").unwrap());
    }
}

/// Handle `POST /v1beta/models/*model_action` where model_action is `model:generateContent`.
async fn handle_generate_content_inner(
    State(state): State<AppState>,
    model: String,
    Query(query): Query<GeminiQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = crate::proxy::ensure_request_id(&headers);
    let (upstream_base, upstream_client) =
        match resolve_gemini_upstream(&state, &headers, &request_id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    let start = std::time::Instant::now();

    let req = match parse_gemini_request(&body, &headers) {
        Ok(req) => req,
        Err(response) => return response,
    };

    // Nothing here is text, so there is nothing to compress.
    if req.preserved_indices.len() == req.contents.len() {
        return forward_to_gemini_upstream(
            &state,
            &model,
            &req.upstream_headers,
            &req.body_json,
            &query,
            &upstream_base,
            &upstream_client,
        )
        .await;
    }

    let GeminiCompressed {
        output_body,
        tokens_saved,
        transforms_applied,
    } = req.compress(&state, &model, &headers, &request_id);
    let original_tokens = req.original_tokens;
    let upstream_headers = req.upstream_headers;

    // Forward to upstream
    let is_streaming = query.alt.as_deref() == Some("sse")
        || headers
            .get("accept")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.contains("text/event-stream"))
            .unwrap_or(false);

    if is_streaming {
        return forward_streaming(
            &state,
            &model,
            &upstream_headers,
            &output_body,
            &query,
            &request_id,
            original_tokens,
            original_tokens.saturating_sub(tokens_saved),
            tokens_saved,
            &transforms_applied,
            &upstream_base,
            &upstream_client,
        )
        .await;
    }

    // Non-streaming forward
    let upstream_url = build_gemini_upstream_url(&upstream_base, &model, &query, false);
    let resp = forward_to_upstream(
        &state,
        "POST",
        &upstream_url,
        upstream_headers.clone(),
        &output_body,
        &upstream_client,
    )
    .await;

    let latency = start.elapsed().as_millis() as f64;
    let response = match resp {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(
                event = "gemini_upstream_error",
                request_id = %request_id,
                model = %model,
                error = %e,
                "Gemini upstream request failed"
            );
            return error_response(StatusCode::BAD_GATEWAY, "Upstream request failed", 502);
        }
    };

    // Extract usage from response
    let resp_status = response.status();
    let resp_headers_map = crate::headers::filter_response_headers(response.headers());
    let resp_body = response.into_body();
    let resp_bytes = axum::body::to_bytes(resp_body, 10 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let resp_json: Value = serde_json::from_slice(&resp_bytes).unwrap_or_default();
    let usage = resp_json.get("usageMetadata").cloned().unwrap_or_default();
    let upstream_input_tokens = usage
        .get("promptTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(original_tokens as u64) as usize;
    let output_tokens = gemini_output_tokens(&usage) as usize;
    let cache_read_tokens = usage
        .get("cachedContentTokenCount")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;

    let optimized_tokens = upstream_input_tokens;
    let actual_saved = original_tokens.saturating_sub(optimized_tokens);

    // Build response with metrics headers
    let mut resp_headers: HeaderMap = resp_headers_map;
    insert_metrics_headers(
        &mut resp_headers,
        &model,
        original_tokens,
        optimized_tokens,
        &transforms_applied,
        cache_read_tokens > 0,
    );

    // Log outcome
    tracing::info!(
        event = "gemini_request",
        request_id = %request_id,
        model = %model,
        original_tokens = original_tokens,
        optimized_tokens = optimized_tokens,
        tokens_saved = actual_saved,
        output_tokens = output_tokens,
        cache_read_tokens = cache_read_tokens,
        latency_ms = latency,
        "Gemini generateContent completed"
    );

    (resp_status, resp_headers, resp_bytes).into_response()
}

// ─── Route: :streamGenerateContent ────────────────────────────────────────

/// Handle `POST /v1beta/models/*model_action` where model_action is `model:streamGenerateContent`.
async fn handle_stream_generate_content_inner(
    State(state): State<AppState>,
    model: String,
    Query(query): Query<GeminiQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = crate::proxy::ensure_request_id(&headers);
    let (upstream_base, upstream_client) =
        match resolve_gemini_upstream(&state, &headers, &request_id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };

    let req = match parse_gemini_request(&body, &headers) {
        Ok(req) => req,
        Err(response) => return response,
    };
    let GeminiCompressed {
        output_body,
        tokens_saved,
        transforms_applied,
    } = req.compress(&state, &model, &headers, &request_id);
    let original_tokens = req.original_tokens;

    // Forward as streaming
    forward_streaming(
        &state,
        &model,
        &req.upstream_headers,
        &output_body,
        &query,
        &request_id,
        original_tokens,
        original_tokens.saturating_sub(tokens_saved),
        tokens_saved,
        &transforms_applied,
        &upstream_base,
        &upstream_client,
    )
    .await
}

// ─── Route: :countTokens ──────────────────────────────────────────────────

/// Handle `POST /v1beta/models/*model_action` where model_action is `model:countTokens`.
async fn handle_count_tokens_inner(
    State(state): State<AppState>,
    model: String,
    Query(query): Query<GeminiQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = crate::proxy::ensure_request_id(&headers);
    let (upstream_base, upstream_client) =
        match resolve_gemini_upstream(&state, &headers, &request_id).await {
            Ok(resolved) => resolved,
            Err(response) => return response,
        };
    let start = std::time::Instant::now();

    let req = match parse_gemini_request(&body, &headers) {
        Ok(req) => req,
        Err(response) => return response,
    };

    // Nothing here is text, so there is nothing to compress.
    if req.preserved_indices.len() == req.contents.len() {
        return forward_to_gemini_upstream(
            &state,
            &model,
            &req.upstream_headers,
            &req.body_json,
            &query,
            &upstream_base,
            &upstream_client,
        )
        .await;
    }

    let GeminiCompressed {
        output_body,
        transforms_applied,
        ..
    } = req.compress(&state, &model, &headers, &request_id);
    let original_tokens = req.original_tokens;
    let upstream_headers = req.upstream_headers;

    // Forward to upstream countTokens
    let upstream_url = format!(
        "{}/v1beta/models/{}:countTokens",
        upstream_base.as_str().trim_end_matches('/'),
        model
    );
    let resp = forward_to_upstream(
        &state,
        "POST",
        &upstream_url,
        upstream_headers,
        &output_body,
        &upstream_client,
    )
    .await;

    let latency = start.elapsed().as_millis() as f64;

    match resp {
        Ok(r) => {
            let resp_status = r.status();
            let resp_headers_map = crate::headers::filter_response_headers(r.headers());
            let resp_body = r.into_body();
            let resp_bytes = axum::body::to_bytes(resp_body, 10 * 1024 * 1024)
                .await
                .unwrap_or_default();
            let resp_json: Value = serde_json::from_slice(&resp_bytes).unwrap_or_default();
            let compressed_tokens = resp_json
                .get("totalTokens")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let tokens_saved = original_tokens.saturating_sub(compressed_tokens);

            tracing::info!(
                event = "gemini_count_tokens",
                request_id = %request_id,
                model = %model,
                original_tokens = original_tokens,
                compressed_tokens = compressed_tokens,
                tokens_saved = tokens_saved,
                // countTokens has no upstream field to forward these on, but
                // the saving it reports is meaningless without knowing which
                // rewrites produced it. The other two handlers pass theirs to
                // the upstream call; this one logs them.
                transforms_applied = %transforms_applied.join(","),
                latency_ms = latency,
                "Gemini countTokens completed"
            );

            let mut resp_headers: HeaderMap = resp_headers_map;
            resp_headers.remove("content-encoding");
            resp_headers.remove("content-length");

            (resp_status, resp_headers, resp_bytes).into_response()
        }
        Err(e) => {
            tracing::error!(
                event = "gemini_upstream_error",
                request_id = %request_id,
                model = %model,
                error = %e,
                "Gemini countTokens upstream request failed"
            );
            error_response(StatusCode::BAD_GATEWAY, "Upstream request failed", 502)
        }
    }
}

// ─── Upstream forwarding ──────────────────────────────────────────────────

/// Upstream base plus transport for a Gemini request.
///
/// Ports the `supports_custom_base_url` opt-in from upstream
/// `headroom/providers/route_specs.py` (0ad996a8): when the
/// `x-headroom-base-url` header names a caller-selected base, Gemini traffic
/// runs the same native transforms as direct traffic but is forwarded to that
/// base over the DNS-pinned caller transport. A present-but-unsafe (or
/// malformed, or non-ASCII) value stops with 400 before any handler connects to it; absent
/// or blank falls back to the configured upstream. Trim/strip contract
/// mirrors `header_upstream_override` in `proxy/upstream.rs`.
async fn resolve_gemini_upstream(
    state: &AppState,
    headers: &HeaderMap,
    request_id: &str,
) -> Result<(url::Url, reqwest::Client), Response> {
    // Only scheme, host and port reach the log: userinfo, path and query can
    // carry a credential (our 711daffe, upstream 911c75ff).
    let reject = |reason: &str, value: &str| {
        tracing::warn!(
            event = "gemini_override_rejected",
            request_id = %request_id,
            value = %value,
            reason = %reason,
            "rejecting caller-selected upstream on Gemini route",
        );
        error_response(
            StatusCode::BAD_REQUEST,
            "Rejected unsafe upstream base URL",
            400,
        )
    };
    let Some(raw) = headers.get(crate::headers::UPSTREAM_OVERRIDE_HEADER) else {
        return Ok((state.config.upstream.clone(), state.client.clone()));
    };
    // Not visible ASCII, so no URL, but the client did send it: falling back
    // would hand its credentials to the default upstream.
    let Ok(raw) = raw.to_str() else {
        return Err(reject("non_ascii", "<unreadable>"));
    };
    let custom = raw.trim().trim_end_matches('/');
    if custom.is_empty() {
        return Ok((state.config.upstream.clone(), state.client.clone()));
    }
    let url = match url::Url::parse(custom) {
        Ok(url) => url,
        Err(_) => return Err(reject("malformed", "<unparseable>")),
    };
    let logged = crate::proxy::loggable_url(&url);
    match crate::upstream_guard::ResolvedCallerUpstream::resolve(url).await {
        Some(resolved) => {
            let base = resolved.url().clone();
            match crate::proxy::caller_upstream_client(state, &resolved) {
                Ok(client) => Ok((base, client)),
                Err(e) => {
                    tracing::error!(
                        event = "gemini_override_client_failed",
                        request_id = %request_id,
                        error = %e,
                        "caller upstream client build failed",
                    );
                    Err(error_response(
                        StatusCode::BAD_GATEWAY,
                        "Upstream client build failed",
                        502,
                    ))
                }
            }
        }
        None => Err(reject("unsafe", &logged)),
    }
}

fn build_gemini_upstream_url(
    base: &url::Url,
    model: &str,
    query: &GeminiQuery,
    streaming: bool,
) -> String {
    let base = base.as_str().trim_end_matches('/');
    let action = if streaming {
        "streamGenerateContent"
    } else {
        "generateContent"
    };
    let mut url = format!("{}/v1beta/models/{}:{}", base, model, action);
    if streaming {
        url.push_str("?alt=sse");
    }
    if let Some(ref key) = query.key {
        let sep = if url.contains('?') { '&' } else { '?' };
        url.push_str(&format!("{}key={}", sep, key));
    }
    url
}

async fn forward_to_upstream(
    state: &AppState,
    method: &str,
    url: &str,
    headers: HashMap<String, String>,
    body: &Value,
    client: &reqwest::Client,
) -> Result<axum::response::Response<Body>, ProxyError> {
    let method = Method::from_bytes(method.as_bytes())
        .map_err(|e| ProxyError::InvalidUpstream(format!("invalid method: {e}")))?;
    let body_bytes = Bytes::from(serde_json::to_vec(body).unwrap_or_default());
    // Reversible redaction seam, the same one the forward_http routes use.
    // Encrypt and decrypt are paired inside this call, so the request id (or
    // a fresh one) is a sufficient session key. Deliberately NOT the
    // conversation key the other seam sites use (`redact_session_key` needs a
    // HeaderMap, a client addr, and an ApiKind — this path has a HashMap, no
    // addr at hand, and no Gemini ApiKind variant): same-secret turns remint
    // per request here and churn the provider prefix. Correct, not stable.
    let gate = crate::redact::RedactGate::new(
        state.config.redact_sensitive,
        &state.redact_store,
        &headers
            .get("x-request-id")
            .cloned()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    );
    let (body_bytes, seam) = gate.seam_bytes(body_bytes);
    let mut req_builder = client.request(method, url);
    for (k, v) in &headers {
        if let Ok(hv) = HeaderValue::from_str(v) {
            req_builder = req_builder.header(k.as_str(), hv);
        }
    }
    // `url` can carry the client's `?key=`; reqwest errors print their URL,
    // and every caller logs the error (upstream `dffc4dcc`).
    let upstream_err = |e| ProxyError::Upstream(crate::error::without_url_query(e));
    let resp = req_builder
        .body(body_bytes)
        .send()
        .await
        .map_err(upstream_err)?;
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let resp_headers = crate::headers::filter_response_headers(resp.headers());
    let resp_body = resp.bytes().await.map_err(upstream_err)?;
    let mut response = Response::builder().status(status);
    {
        let h = response.headers_mut().expect("builder has headers");
        for (name, value) in resp_headers.iter() {
            if name.as_str().eq_ignore_ascii_case("content-length")
                || name.as_str().eq_ignore_ascii_case("content-encoding")
            {
                continue;
            }
            h.insert(name.clone(), value.clone());
        }
    }
    response
        .body(Body::from(resp_body))
        .map(|r| crate::redact::restore_response(seam, r))
        .map_err(|e| ProxyError::InvalidUpstream(format!("response build: {e}")))
}

async fn forward_to_gemini_upstream(
    state: &AppState,
    model: &str,
    headers: &HashMap<String, String>,
    body: &Value,
    query: &GeminiQuery,
    upstream_base: &url::Url,
    upstream_client: &reqwest::Client,
) -> Response {
    let url = build_gemini_upstream_url(upstream_base, model, query, false);
    match forward_to_upstream(state, "POST", &url, headers.clone(), body, upstream_client).await {
        Ok(r) => {
            let status = r.status();
            let resp_headers = crate::headers::filter_response_headers(r.headers());
            let resp_body = axum::body::to_bytes(r.into_body(), 10 * 1024 * 1024)
                .await
                .unwrap_or_default();
            let mut builder = Response::builder().status(status);
            {
                let h = builder.headers_mut().expect("builder has headers");
                for (name, value) in resp_headers.iter() {
                    if name.as_str().eq_ignore_ascii_case("content-length")
                        || name.as_str().eq_ignore_ascii_case("content-encoding")
                    {
                        continue;
                    }
                    h.insert(name.clone(), value.clone());
                }
            }
            builder.body(Body::from(resp_body)).unwrap_or_else(|e| {
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("response build: {e}"),
                    500,
                )
            })
        }
        Err(e) => {
            tracing::error!(event = "gemini_upstream_failed", error = %e, "Gemini upstream request failed");
            error_response(StatusCode::BAD_GATEWAY, "Upstream request failed", 502)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_streaming(
    state: &AppState,
    model: &str,
    headers: &HashMap<String, String>,
    body: &Value,
    query: &GeminiQuery,
    request_id: &str,
    original_tokens: usize,
    optimized_tokens: usize,
    tokens_saved: usize,
    transforms_applied: &[String],
    upstream_base: &url::Url,
    upstream_client: &reqwest::Client,
) -> Response {
    let url = build_gemini_upstream_url(upstream_base, model, query, true);

    let method = Method::POST;
    let body_bytes = Bytes::from(serde_json::to_vec(body).unwrap_or_default());
    // Same seam as the buffered routes; `restore_response` restores an SSE
    // body chunk by chunk.
    let gate = crate::redact::RedactGate::new(
        state.config.redact_sensitive,
        &state.redact_store,
        request_id,
    );
    let (body_bytes, seam) = gate.seam_bytes(body_bytes);
    let mut req_builder = upstream_client.request(method, &url);
    for (k, v) in headers {
        if let Ok(hv) = HeaderValue::from_str(v) {
            req_builder = req_builder.header(k.as_str(), hv);
        }
    }
    // Request SSE encoding
    req_builder = req_builder.header("accept", "text/event-stream");

    let resp = match req_builder.body(body_bytes).send().await {
        Ok(r) => r,
        Err(e) => {
            let e = crate::error::without_url_query(e);
            tracing::error!(
                event = "gemini_stream_error",
                request_id = %request_id,
                model = %model,
                error = %e,
                "Gemini streaming upstream request failed"
            );
            return error_response(
                StatusCode::BAD_GATEWAY,
                "Upstream streaming request failed",
                502,
            );
        }
    };

    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut resp_headers: HeaderMap = crate::headers::filter_response_headers(resp.headers());
    resp_headers.remove("content-length");
    resp_headers.insert(
        "x-headroom-tokens-before",
        HeaderValue::from_str(&original_tokens.to_string()).unwrap(),
    );
    resp_headers.insert(
        "x-headroom-tokens-after",
        HeaderValue::from_str(&optimized_tokens.to_string()).unwrap(),
    );
    resp_headers.insert(
        "x-headroom-tokens-saved",
        HeaderValue::from_str(&tokens_saved.to_string()).unwrap(),
    );
    // `model` comes from the URL path — invalid header bytes must not panic.
    if let Ok(hv) = HeaderValue::from_str(model) {
        resp_headers.insert("x-headroom-model", hv);
    }
    if !transforms_applied.is_empty() {
        resp_headers.insert(
            "x-headroom-transforms",
            HeaderValue::from_str(&transforms_applied.join(",")).unwrap(),
        );
    }

    // Stream the response body. Tracked so the rotation drain sees it.
    let stream = resp.bytes_stream();
    let body = Body::from_stream(crate::proxy::track_streaming(stream));

    let mut builder = Response::builder().status(status);
    {
        let h = builder.headers_mut().expect("builder has headers");
        for (name, value) in resp_headers.iter() {
            h.insert(name.clone(), value.clone());
        }
    }
    let response = builder.body(body).unwrap_or_else(|e| {
        error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("stream response build: {e}"),
            500,
        )
    });
    crate::redact::restore_response(seam, response)
}

// ─── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A body that is not JSON is the client's fault: 400, as upstream.
    #[test]
    fn unparseable_body_is_a_400() {
        let Err(resp) = parse_gemini_request(&Bytes::from_static(b"{nope"), &HeaderMap::new())
        else {
            panic!("bad body must be rejected");
        };
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn has_non_text_parts_file_data_and_function_response() {
        assert!(has_non_text_parts(&json!({
            "parts": [{"text": "look"}, {"inlineData": {"mimeType": "image/png", "data": "abc"}}]
        })));
        assert!(has_non_text_parts(&json!({
            "parts": [{"fileData": {"fileUri": "gs://bucket/file", "mimeType": "image/png"}}]
        })));
        assert!(has_non_text_parts(&json!({
            "parts": [{"functionCall": {"name": "lookup", "args": {}}}]
        })));
        assert!(has_non_text_parts(&json!({
            "parts": [{"functionResponse": {"name": "lookup", "response": {}}}]
        })));
        assert!(!has_non_text_parts(&json!({
            "parts": [{"text": "plain"}]
        })));
    }

    #[test]
    fn has_non_text_parts_every_preserved_key() {
        for key in NON_TEXT_PART_KEYS {
            let content = json!({"parts": [{"text": "x"}, {*key: {}}]});
            assert!(has_non_text_parts(&content), "{key} not detected");
        }
        assert!(has_non_text_parts(&json!({"parts": [{"text": null}]})));
        assert!(has_non_text_parts(&json!({"parts": [{"text": ["a"]}]})));
    }

    /// Snake_case image and tool turns must survive compression rewriting the
    /// text: before the fix they were not preserved, so the image vanished and
    /// the text-less function_call / function_response turns were dropped.
    #[test]
    fn snake_case_parts_survive_compression_round_trip() {
        let contents = vec![
            json!({"role": "user", "parts": [
                {"text": "Describe this image"},
                {"inline_data": {"mime_type": "image/png", "data": "iVBORw0KGgo="}}
            ]}),
            json!({"role": "model", "parts": [{"function_call": {"name": "lookup", "args": {}}}]}),
            json!({"role": "user", "parts": [
                {"function_response": {"name": "lookup", "response": {"r": "ok"}}}
            ]}),
            json!({"role": "user", "parts": [{"text": "thanks ".repeat(100)}]}),
        ];
        let (messages, preserved) = gemini_contents_to_messages(&contents, None);
        assert_eq!(preserved, HashSet::from([0, 1, 2]));

        let mut optimized = messages.clone();
        optimized.last_mut().unwrap()["content"] = json!("thanks (compressed)");
        let (opt_contents, _) = messages_to_gemini_contents(&optimized);
        let preserved_contents: HashMap<usize, Value> = preserved
            .iter()
            .map(|&i| (i, contents[i].clone()))
            .collect();
        let rebuilt =
            rebuild_gemini_contents(&contents, &preserved, &preserved_contents, opt_contents);

        assert_eq!(rebuilt.len(), 4);
        assert_eq!(rebuilt[..3], contents[..3]);
        assert_eq!(
            rebuilt[3],
            json!({"role": "user", "parts": [{"text": "thanks (compressed)"}]})
        );
    }

    #[test]
    fn has_non_text_parts_inline_data() {
        let content = json!({
            "parts": [{"inlineData": {"mimeType": "image/png", "data": "abc"}}]
        });
        assert!(has_non_text_parts(&content));
    }

    #[test]
    fn has_non_text_parts_function_call() {
        let content = json!({
            "parts": [{"functionCall": {"name": "get_weather", "args": {}}}]
        });
        assert!(has_non_text_parts(&content));
    }

    #[test]
    fn has_non_text_parts_text_only() {
        let content = json!({
            "parts": [{"text": "hello"}]
        });
        assert!(!has_non_text_parts(&content));
    }

    #[test]
    fn gemini_to_messages_basic() {
        let contents = vec![
            json!({"role": "user", "parts": [{"text": "Hi"}]}),
            json!({"role": "model", "parts": [{"text": "Hello!"}]}),
        ];
        let (messages, preserved) = gemini_contents_to_messages(&contents, None);
        assert_eq!(messages.len(), 2);
        assert!(preserved.is_empty());
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Hi");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"], "Hello!");
    }

    #[test]
    fn gemini_to_messages_with_system() {
        let contents = vec![json!({"role": "user", "parts": [{"text": "Hi"}]})];
        let sys = json!({"parts": [{"text": "You are helpful"}]});
        let (messages, _) = gemini_contents_to_messages(&contents, Some(&sys));
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[0]["content"], "You are helpful");
    }

    #[test]
    fn gemini_to_messages_preserves_non_text() {
        let contents = vec![
            json!({"role": "user", "parts": [{"text": "Hi"}]}),
            json!({"role": "user", "parts": [{"inlineData": {"data": "abc"}}]}),
            json!({"role": "model", "parts": [{"text": "Response"}]}),
        ];
        let (messages, preserved) = gemini_contents_to_messages(&contents, None);
        assert_eq!(messages.len(), 2); // text-only entries
        assert!(preserved.contains(&1));
    }

    #[test]
    fn messages_to_gemini_roundtrip() {
        let messages = vec![
            json!({"role": "system", "content": "Be helpful"}),
            json!({"role": "user", "content": "Hi"}),
            json!({"role": "assistant", "content": "Hello!"}),
        ];
        let (contents, sys) = messages_to_gemini_contents(&messages);
        assert_eq!(contents.len(), 2);
        assert!(sys.is_some());
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
    }

    #[test]
    fn rebuild_gemini_contents_interleaves() {
        let original = vec![
            json!({"role": "user", "parts": [{"text": "msg1"}]}),
            json!({"role": "user", "parts": [{"inlineData": {"data": "x"}}]}),
            json!({"role": "user", "parts": [{"text": "msg2"}]}),
        ];
        let preserved_indices: HashSet<usize> = [1].into();
        let preserved_contents: HashMap<usize, Value> = [(1, original[1].clone())].into();
        let optimized = vec![
            json!({"role": "user", "parts": [{"text": "compressed1"}]}),
            json!({"role": "user", "parts": [{"text": "compressed2"}]}),
        ];
        let result = rebuild_gemini_contents(
            &original,
            &preserved_indices,
            &preserved_contents,
            optimized,
        );
        assert_eq!(result.len(), 3);
        assert_eq!(result[0]["parts"][0]["text"], "compressed1");
        assert!(result[1]["parts"][0].get("inlineData").is_some());
        assert_eq!(result[2]["parts"][0]["text"], "compressed2");
    }

    #[test]
    fn estimate_tokens_empty() {
        assert_eq!(estimate_tokens(""), 0);
    }

    #[test]
    fn estimate_tokens_basic() {
        let count = estimate_tokens("hello world");
        assert!((1..=3).contains(&count));
    }

    #[test]
    fn strip_headroom_headers_removes_internal() {
        let mut headers = HeaderMap::new();
        headers.insert("x-headroom-project-id", HeaderValue::from_static("test"));
        headers.insert("authorization", HeaderValue::from_static("Bearer tok"));
        headers.insert("host", HeaderValue::from_static("example.com"));
        let result = strip_headroom_headers(&headers);
        assert!(!result.contains_key("x-headroom-project-id"));
        assert!(result.contains_key("authorization"));
        assert!(!result.contains_key("host"));
    }

    /// Gemini 2.5 reasoning: thinking tokens are billed at the output rate but
    /// are sometimes a separate bucket from `candidatesTokenCount`.
    #[test]
    fn gemini_thinking_tokens_counted_when_exclusive() {
        // prompt + candidates != total → thoughts are separate, so add them.
        let usage = serde_json::json!({
            "promptTokenCount": 1000,
            "candidatesTokenCount": 200,
            "thoughtsTokenCount": 500,
            "totalTokenCount": 1700,
        });
        assert_eq!(gemini_output_tokens(&usage), 700);
    }

    #[test]
    fn gemini_thinking_tokens_not_double_counted_when_inclusive() {
        // prompt + candidates == total → candidates already includes thoughts.
        let usage = serde_json::json!({
            "promptTokenCount": 1000,
            "candidatesTokenCount": 700,
            "thoughtsTokenCount": 500,
            "totalTokenCount": 1700,
        });
        assert_eq!(gemini_output_tokens(&usage), 700);
    }

    #[test]
    fn gemini_output_tokens_without_thinking_or_fields() {
        let plain = serde_json::json!({"candidatesTokenCount": 42});
        assert_eq!(gemini_output_tokens(&plain), 42);
        assert_eq!(gemini_output_tokens(&serde_json::json!({})), 0);
        // Null / wrong-typed fields must not panic or poison the count.
        let junk = serde_json::json!({"candidatesTokenCount": null, "thoughtsTokenCount": "x"});
        assert_eq!(gemini_output_tokens(&junk), 0);
    }
}
