//! Response assembly: CCR/memory resolution rounds, post hooks, semantic
//! cache store, buffered outcome, SSE reframing, streaming wrap, and the
//! final response.
//!
//! Moved out of `forward.rs` without behavior change. `use super::*`
//! keeps the parent's items and imports in reach; the parent re-exports
//! this module, so callers keep their paths.

use super::*;

/// CCR/memory alternation loop over a buffered success body.
///
/// Alternates retrieval and memory resolution until a whole pass changes
/// nothing. Returns . Extracted from
/// without behavior change.
/// What the memory half of the alternation needs: the tool context, and the
/// provider whose dialect the calls come back in.
pub(crate) struct MemoryRound<'a> {
    pub(crate) ctx: Option<MemoryToolContext>,
    pub(crate) provider: Option<&'a str>,
}

pub(crate) async fn resolve_ccr_memory_rounds(
    mut body_bytes: bytes::Bytes,
    state: &AppState,
    request_id: &str,
    path_for_log: &str,
    continuation_base: &bytes::Bytes,
    upstream: UpstreamCall<'_>,
    memory: MemoryRound<'_>,
) -> (bytes::Bytes, CcrRoundUsage) {
    let UpstreamCall {
        client: upstream_client,
        url: upstream_url,
        headers: outgoing_headers,
    } = upstream;
    let MemoryRound {
        ctx: memory_ctx,
        provider: memory_provider,
    } = memory;
    let mut ccr_round_usage = CcrRoundUsage::default();
    let answered = body_bytes.clone();
    let continuation_client = ContinuationClient::from(upstream_client.clone());
    let mut alternation_budget_exhausted = true;
    for _ in 0..MAX_RESOLVER_ALTERNATIONS {
        let before = body_bytes.clone();

        // CCR response handling: detect headroom_retrieve tool
        // calls, fetch from CCR store, and continue conversation.
        if state.config.ccr_handle_responses
            && !body_bytes.is_empty()
            && state.ctx_offload.is_some()
        {
            // Derive the CCR provider shape from the request path so
            // interception fires for all three provider shapes:
            // Anthropic messages, OpenAI chat-completions, and OpenAI
            // Responses. Each has a distinct request/response layout.
            let ccr_provider = if path_for_log.contains("/v1/messages") {
                Some("anthropic")
            } else if path_for_log.contains("/v1/chat/completions") {
                Some("openai")
            } else if path_for_log.contains("/v1/responses") {
                Some("openai_responses")
            } else {
                None
            };
            if let (Some(ccr_provider), Some(offload)) = (ccr_provider, state.ctx_offload.as_ref())
            {
                let ccr_store = offload.store.ccr();
                let ccr_stores = offload.store.stores();
                let (resolved, extra) = handle_ccr_response(
                    &body_bytes,
                    continuation_base,
                    upstream_url,
                    &continuation_client,
                    ccr_store.as_ref(),
                    Some(&ccr_stores),
                    &state.config,
                    request_id,
                    outgoing_headers,
                    ccr_provider,
                    // Anthropic path: redaction lives on routed
                    // translate paths only.
                    None,
                )
                .await;
                body_bytes = resolved;
                ccr_round_usage.absorb(extra);
            }
        }

        if let (Some(memory), Some(provider)) = (memory_ctx.as_ref(), memory_provider) {
            let (resolved, extra) = handle_memory_response(
                &body_bytes,
                continuation_base,
                upstream_url,
                &continuation_client,
                memory,
                &state.config,
                request_id,
                outgoing_headers,
                provider,
                None,
            )
            .await;
            body_bytes = resolved;
            ccr_round_usage.absorb(extra);
        }

        if body_bytes == before {
            alternation_budget_exhausted = false;
            break;
        }
    }
    // As on the streamed path, the last memory continuation can return a
    // retrieval after CCR already ran in that pass. Resolve it locally before
    // returning a proxy-owned tool call to a client that cannot run it.
    if alternation_budget_exhausted
        && state.config.ccr_handle_responses
        && let Some(offload) = state.ctx_offload.as_ref()
    {
        let ccr_provider = if path_for_log.contains("/v1/messages") {
            Some("anthropic")
        } else if path_for_log.contains("/v1/chat/completions") {
            Some("openai")
        } else if path_for_log.contains("/v1/responses") {
            Some("openai_responses")
        } else {
            None
        };
        if let Some(ccr_provider) = ccr_provider {
            let ccr_store = offload.store.ccr();
            let ccr_stores = offload.store.stores();
            body_bytes = crate::proxy::splice_residual_ccr_calls_in_place(
                &body_bytes,
                continuation_base,
                ccr_store.as_ref(),
                Some(&ccr_stores),
                &state.config,
                request_id,
                outgoing_headers,
                ccr_provider,
                None,
            )
            .await;
        }
    }
    // A resolved turn is the last continuation's message, not the one
    // upstream first answered with. Fields this proxy does not model (Claude
    // Code auto mode's `safeguard_results`) belong to the exchange, so the
    // client keeps them (upstream `12c15796`).
    if body_bytes != answered
        && path_for_log.contains("/v1/messages")
        && let (Ok(original), Ok(mut resolved)) = (
            serde_json::from_slice::<serde_json::Value>(&answered),
            serde_json::from_slice::<serde_json::Value>(&body_bytes),
        )
        && crate::sse::ccr_stream::keep_unknown_message_fields(&original, &mut resolved)
        && let Ok(merged) = serde_json::to_vec(&resolved)
    {
        body_bytes = merged.into();
    }
    (body_bytes, ccr_round_usage)
}

/// Post-response turn hooks over a buffered success body.
///
/// Inert unless hooks are registered. Returns (body, hook_usage).
/// Extracted from forward_http without behavior change.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_buffered_post_hooks(
    body_bytes: bytes::Bytes,
    request_id: &str,
    path_for_log: &str,
    original_buffered: &bytes::Bytes,
    outcome_ctx: &Option<OutcomeContext>,
    upstream_url: &Url,
    upstream_client: &reqwest::Client,
    outgoing_headers: &HeaderMap,
) -> (bytes::Bytes, TurnHookUsage) {
    if !body_bytes.is_empty() && !crate::turn_hooks::registered_turn_hooks().is_empty() {
        let provider = if path_for_log.contains("/v1/messages") {
            "anthropic"
        } else {
            "openai"
        };
        // The outcome block parses usage by the finer label, and
        // the hook own calls have to be read the same way.
        let usage_provider = outcome_ctx
            .as_ref()
            .map(|c| c.provider.clone())
            .unwrap_or_else(|| provider.to_string());
        let (hooked, hook_usage) = apply_response_hooks(
            body_bytes,
            original_buffered,
            provider,
            &usage_provider,
            upstream_url,
            upstream_client,
            outgoing_headers,
            request_id,
        )
        .await;
        (hooked, hook_usage)
    } else {
        (body_bytes, TurnHookUsage::default())
    }
}

/// Stores a buffered success body in the semantic cache.
///
/// No-op unless the cache is configured and the original request was
/// non-streaming with a non-empty body. Extracted from forward_http
/// without behavior change.
pub(crate) fn store_semantic_cache_response(
    state: &AppState,
    original_buffered: &bytes::Bytes,
    body_bytes: &bytes::Bytes,
    resp_headers: &HeaderMap,
    // `None` on paths that dropped the inbound headers: the store then
    // lands in the anonymous partition, matching the lookup. Never the
    // outgoing (upstream-bound) headers: those carry the same credential,
    // but only when the path kept it, so keying on them would split the
    // store from the lookup whenever the snapshot is `None`.
    request_headers: Option<&HeaderMap>,
    upstream_url: &Url,
    request_id: &str,
) {
    let empty = HeaderMap::new();
    let request_headers = request_headers.unwrap_or(&empty);
    if let Some(ref cache) = state.semantic_cache
        && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(original_buffered)
        // An auto-mode reply carries classifier results for this turn only.
        && !crate::auto_mode::is_auto_mode_turn(&parsed, request_headers)
    {
        let is_streaming = parsed
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !is_streaming && !body_bytes.is_empty() {
            let model = parsed
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            let response_headers: std::collections::HashMap<String, String> = resp_headers
                .iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_string(), val.to_string()))
                })
                .collect();
            // Same key derivation as the lookup above; the two
            // have to move together or the cache stops hitting. The
            // partition comes from the inbound request headers (upstream
            // `ee6cfccc`) — `None` (no snapshot on this path) hashes to
            // the anonymous partition on both sides.
            let upstream = serde_json::Value::String(upstream_url.to_string());
            let partition = crate::semantic_cache::compute_cache_partition(request_headers);
            if let Some((messages, extra)) =
                crate::semantic_cache::cache_key_inputs(&parsed, &upstream)
            {
                cache.set(
                    &partition,
                    &messages,
                    model,
                    body_bytes.to_vec(),
                    response_headers,
                    0,
                    &extra,
                );
                tracing::debug!(
                    event = "semantic_cache_set",
                    request_id = %request_id,
                    model = model,
                    body_bytes = body_bytes.len(),
                    "cached non-streaming response"
                );
            }
        }
    }
}

/// Records the buffered non-streaming outcome.
///
/// Parses the buffered usage block and emits the same outcome the SSE
/// sites build. Extracted from forward_http without behavior change.
pub(crate) fn emit_buffered_outcome(
    outcome_ctx: &Option<OutcomeContext>,
    body_bytes: &bytes::Bytes,
    ccr_round_usage: &CcrRoundUsage,
    turn_hook_usage: &TurnHookUsage,
    status: StatusCode,
    request_id: &str,
) {
    // Non-streaming outcome recording. The SSE state machine
    // emits a `RequestOutcome` at stream close for streaming
    // responses; the buffered (non-streaming) path had no
    // equivalent, so PERF/savings/cost/cache metrics were all
    // silently dropped for backend-routed non-streaming traffic.
    // Parse the buffered body's `usage` block (shape depends on
    // provider) and emit the same outcome the SSE sites build.
    if let Some(ctx) = outcome_ctx
        && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body_bytes)
    {
        let usage = parsed.get("usage");
        let get_i64 = |u: Option<&serde_json::Value>, key: &str| -> i64 {
            u.and_then(|v| v.get(key))
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
        };
        // (attempted_input, output, cache_read, cache_write)
        let (attempted_input, output_tok, cache_read, cache_write) = match ctx.provider.as_str() {
            "anthropic" => (
                get_i64(usage, "input_tokens"),
                get_i64(usage, "output_tokens"),
                get_i64(usage, "cache_read_input_tokens"),
                get_i64(usage, "cache_creation_input_tokens"),
            ),
            "openai_responses" => {
                let cached = usage
                    .and_then(|u| u.get("input_tokens_details"))
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                (
                    get_i64(usage, "input_tokens"),
                    get_i64(usage, "output_tokens"),
                    cached,
                    usage
                        .and_then(crate::proxy::responses_cache_write)
                        .unwrap_or(0),
                )
            }
            // openai_chat (and any other) shape.
            _ => {
                let cached = usage
                    .and_then(|u| u.get("prompt_tokens_details"))
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                (
                    get_i64(usage, "prompt_tokens"),
                    get_i64(usage, "completion_tokens"),
                    cached,
                    0,
                )
            }
        };
        // Anthropic's `input_tokens` already excludes cache
        // reads and writes, so it *is* the uncached count.
        // Both OpenAI shapes report a total that includes the
        // cached prefix (and Responses its reported write), so
        // there those have to come off.
        let uncached_input = if ctx.provider == "anthropic" {
            attempted_input
        } else {
            attempted_input
                .saturating_sub(cache_read)
                .saturating_sub(cache_write)
        };
        observe_proactive_expansion_cache_write(ctx, u64::try_from(cache_write).unwrap_or(0));
        // Fold in the CCR continuation rounds. The client saw
        // one turn; the upstream billed several, and only the
        // last one's usage is in `parsed`. Without this the
        // savings figures are computed against a fraction of
        // what the turn actually cost.
        if !ccr_round_usage.is_empty() {
            tracing::info!(
                request_id = %request_id,
                event = "ccr_continuation_usage",
                rounds = ccr_round_usage.rounds,
                input_tokens = ccr_round_usage.input_tokens,
                output_tokens = ccr_round_usage.output_tokens,
                cache_write_tokens = ccr_round_usage.cache_write_tokens,
                "billed CCR continuation rounds the client never saw"
            );
        }
        let attempted_input = attempted_input + ccr_round_usage.input_tokens;
        let output_tok = output_tok + ccr_round_usage.output_tokens;
        let cache_read = cache_read + ccr_round_usage.cache_read_tokens;
        let cache_write = cache_write + ccr_round_usage.cache_write_tokens;
        // Same split as the turn-hook rounds below: OpenAI shapes count the
        // cached prefix inside input, so it comes off before booking uncached.
        let ccr_uncached_input = if ctx.provider == "anthropic" {
            ccr_round_usage.input_tokens
        } else {
            (ccr_round_usage.input_tokens
                - ccr_round_usage.cache_read_tokens
                - ccr_round_usage.cache_write_tokens)
                .max(0)
        };
        let uncached_input = uncached_input + ccr_uncached_input;
        // Same for a turn hook's re-drives. The usage parsed
        // above describes the one response the hook handed
        // back; anything it called on the way there was just
        // as billed, and leaving it out lets a token-saving
        // hook hide its overhead behind the saving it claims.
        if !turn_hook_usage.is_empty() {
            tracing::info!(
                request_id = %request_id,
                event = "turn_hook_usage",
                calls = turn_hook_usage.calls,
                input_tokens = turn_hook_usage.input_tokens,
                output_tokens = turn_hook_usage.output_tokens,
                cache_write_tokens = turn_hook_usage.cache_write_tokens,
                "billed turn-hook re-drives the client never saw"
            );
        }
        // Anthropic's `input_tokens` is already the uncached
        // count; both OpenAI shapes report a total the read
        // has to come off, exactly as above.
        let hook_uncached_input = if ctx.provider == "anthropic" {
            turn_hook_usage.input_tokens
        } else {
            (turn_hook_usage.input_tokens
                - turn_hook_usage.cache_read_tokens
                - turn_hook_usage.cache_write_tokens)
                .max(0)
        };
        let attempted_input = attempted_input + turn_hook_usage.input_tokens;
        let output_tok = output_tok + turn_hook_usage.output_tokens;
        let cache_read = cache_read + turn_hook_usage.cache_read_tokens;
        let cache_write = cache_write + turn_hook_usage.cache_write_tokens;
        let uncached_input = uncached_input + hook_uncached_input;
        // The final response's split plus the rounds' 1-hour writes.
        // Turn-hook re-drives carry no breakdown, so the split stays a
        // subset of the write total and pricing charges the remainder
        // at the cheaper 5m rate.
        let (cache_write_5m, cache_write_1h) = anthropic_cache_ttl_split(usage);
        let cache_write_1h = cache_write_1h + ccr_round_usage.cache_write_1h_tokens;
        let outcome = headroom_core::request_outcome::RequestOutcome {
            request_id: request_id.to_owned(),
            provider: ctx.provider.clone(),
            model: ctx.model.clone(),
            status_code: status.as_u16() as i64,
            upstream_attempts: ctx.upstream_attempts,
            provider_input_tokens: usage.map(|_| {
                if ctx.provider == "anthropic" {
                    attempted_input + cache_read + cache_write
                } else {
                    attempted_input
                }
            }),
            provider_output_tokens: usage.map(|_| output_tok),
            original_tokens: ctx.sizes(attempted_input).0,
            optimized_tokens: ctx.sizes(attempted_input).1,
            output_tokens: output_tok,
            tokens_saved: ctx.tokens_saved,
            conversation_key: ctx.conversation_key.clone(),
            pays_per_token: ctx.pays_per_token,
            conversation_tokens_saved: Some(ctx.tokens_saved),
            attempted_input_tokens: ctx.attempted(attempted_input),
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            cache_write_5m_tokens: cache_write_5m,
            cache_write_1h_tokens: cache_write_1h,
            uncached_input_tokens: uncached_input,
            // Uncached counts, the same way they were folded in above.
            hidden_rounds: headroom_core::request_outcome::HiddenRoundUsage {
                input_tokens: ccr_uncached_input + hook_uncached_input,
                output_tokens: ccr_round_usage.output_tokens + turn_hook_usage.output_tokens,
                cache_read_tokens: ccr_round_usage.cache_read_tokens
                    + turn_hook_usage.cache_read_tokens,
                cache_write_tokens: ccr_round_usage.cache_write_tokens
                    + turn_hook_usage.cache_write_tokens,
            },
            total_latency_ms: ctx.total_latency_ms,
            overhead_ms: ctx.overhead_ms,
            // `ttfb_ms` stays at its 0 default: the convention
            // is 0 for non-streaming, and this path has the
            // whole body buffered before it runs.
            transforms_applied: ctx.transforms_applied.clone(),
            num_messages: ctx.num_messages,
            tags: ctx.tags.clone(),
            client: ctx.client.clone(),
            project: ctx.project.clone(),
            ..Default::default()
        };
        record_wire_footprint(ctx, uncached_input, cache_read, cache_write);
        headroom_core::request_outcome::emit_request_outcome(ctx.sink.as_ref(), &outcome);
    }
}

/// Wraps a buffered success body: CCR resynthesis or plain passthrough.
///
/// On a flipped buffered-CCR turn resynthesizes SSE (or fails closed);
/// otherwise hands the bytes on unchanged. Mutates status and headers on
/// the resynth paths. Extracted from forward_http without behavior change.
pub(crate) fn wrap_buffered_success_body(
    body_bytes: bytes::Bytes,
    buffered_responses_ccr: bool,
    status: &mut StatusCode,
    resp_headers: &mut HeaderMap,
    request_id: &str,
) -> Body {
    if buffered_responses_ccr {
        // The client asked for a stream but upstream was called
        // buffered so CCR could resolve. Resynthesize SSE — or
        // fail closed, never handing the client an unanswerable
        // `headroom_retrieve` call.
        match serde_json::from_slice::<serde_json::Value>(&body_bytes) {
            Ok(json) => {
                let unresolved =
                    headroom_core::ccr::response_handler::CCRResponseHandler::new(None)
                        .has_ccr_tool_calls(&json, "openai_responses");
                if unresolved {
                    // Handling above did not fully resolve the
                    // retrieve call (max rounds, or mixed with a
                    // client tool call). Fail closed rather than
                    // stream a call the client cannot act on. Nothing
                    // is on the wire yet, so a plain JSON error under
                    // the 502 serves a streaming client too; a bare
                    // `data:` frame lacks the `type` every Responses
                    // event needs (upstream `53a25216`).
                    tracing::warn!(
                        request_id = %request_id,
                        event = "buffered_responses_ccr_unresolved",
                        "buffered streaming Responses reply still contains headroom_retrieve after handling; failing closed"
                    );
                    *status = StatusCode::BAD_GATEWAY;
                    resp_headers.remove(http::header::CONTENT_TYPE);
                    resp_headers.remove(http::header::CONTENT_LENGTH);
                    resp_headers.insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("application/json"),
                    );
                    Body::from(crate::openai_buffered_ccr::openai_json_error_body(
                        "Unable to safely complete streamed CCR retrieval.",
                    ))
                } else {
                    resp_headers.remove(http::header::CONTENT_TYPE);
                    resp_headers.remove(http::header::CONTENT_LENGTH);
                    resp_headers.insert(
                        http::header::CONTENT_TYPE,
                        http::HeaderValue::from_static("text/event-stream"),
                    );
                    let frames = crate::openai_buffered_ccr::responses_json_to_sse(&json);
                    let mut out =
                        bytes::BytesMut::with_capacity(frames.iter().map(|f| f.len()).sum());
                    for f in &frames {
                        out.extend_from_slice(f);
                    }
                    Body::from(out.freeze())
                }
            }
            Err(_) => {
                tracing::warn!(
                    request_id = %request_id,
                    event = "buffered_responses_ccr_malformed",
                    body_bytes = body_bytes.len(),
                    "rejecting malformed buffered Responses 200 reply"
                );
                *status = StatusCode::BAD_GATEWAY;
                resp_headers.remove(http::header::CONTENT_TYPE);
                resp_headers.remove(http::header::CONTENT_LENGTH);
                resp_headers.insert(
                    http::header::CONTENT_TYPE,
                    http::HeaderValue::from_static("application/json"),
                );
                Body::from(crate::openai_buffered_ccr::openai_json_error_body(
                    crate::openai_buffered_ccr::GENERIC_FAILURE_MESSAGE,
                ))
            }
        }
    } else {
        // Upstream's length describes the body it sent. Retrieval, memory
        // and turn hooks can each replace that body, and a stale length cuts
        // the client's read short or leaves it waiting; the body knows its own.
        resp_headers.remove(http::header::CONTENT_LENGTH);
        Body::from(body_bytes)
    }
}

/// Answers a non-streaming client from an SSE upstream body.
///
/// Reads the event stream to its end; on an incomplete stream answers 502.
/// Mutates status and headers. Extracted from forward_http without
/// behavior change.
pub(crate) async fn reframe_sse_as_message<S, E>(
    resp_stream: S,
    request_id: &str,
    status: &mut StatusCode,
    resp_headers: &mut HeaderMap,
) -> Body
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    match buffer_sse_as_message(resp_stream, request_id).await {
        Ok(json) => {
            resp_headers.remove(http::header::CONTENT_TYPE);
            resp_headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            );
            resp_headers.remove(http::header::CONTENT_LENGTH);
            Body::from(json)
        }
        Err(e) => {
            tracing::warn!(
                request_id = %request_id,
                error = %e,
                event = "upstream_protocol_error",
                "upstream sent an event stream for a non-streaming request                  and it did not complete"
            );
            *status = StatusCode::BAD_GATEWAY;
            resp_headers.remove(http::header::CONTENT_TYPE);
            resp_headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            );
            resp_headers.remove(http::header::CONTENT_LENGTH);
            Body::from(
                serde_json::json!({
                    "type": "error",
                    "error": {
                        "type": "upstream_protocol_error",
                        "message": "upstream answered a non-streaming request                                     with an incomplete event stream",
                    }
                })
                .to_string(),
            )
        }
    }
}

/// Assembles the teed upstream response stream.
///
/// Builds the retry-wrapped body, reframes buffered-Responses SSE, and runs
/// the streamed CCR rewrite. Returns (stream, is_sse, sse_kind, round usage).
/// Extracted from forward_http without behavior change.
/// Where an upstream request goes and with what headers.
///
/// The verb rides alongside rather than inside: the CCR continuation rounds
/// are POST by construction and never have a method in hand to pass.
#[derive(Clone, Copy)]
pub(crate) struct UpstreamCall<'a> {
    pub(crate) client: &'a reqwest::Client,
    pub(crate) url: &'a Url,
    pub(crate) headers: &'a HeaderMap,
}

/// Everything the stream assembly reads besides the upstream response and
/// the bytes already peeled off it.
pub(crate) struct ResponseStreamCtx<'a> {
    pub(crate) state: &'a AppState,
    pub(crate) request_id: &'a str,
    pub(crate) path_for_log: &'a str,
    pub(crate) slow_upstream_probe: Option<crate::upstream_route_probe::SlowUpstreamProbe>,
    pub(crate) status: StatusCode,
    pub(crate) is_sse: bool,
    pub(crate) sse_kind: SseStreamKind,
    pub(crate) buffered_responses_ccr: bool,
    pub(crate) forwarded_body: &'a Option<bytes::Bytes>,
    pub(crate) original_buffered: &'a bytes::Bytes,
    pub(crate) upstream: UpstreamCall<'a>,
    pub(crate) reqwest_method: &'a reqwest::Method,
    pub(crate) headers_snapshot: &'a Option<HeaderMap>,
}

impl ResponseStreamCtx<'_> {
    /// Arm the context-limit guard (#3998) for this response's client-bound
    /// stream, or `None` when the stream must stay byte-faithful: non-Anthropic
    /// SSE, the kill switch off, or no buffered request to read the model from.
    pub(crate) fn context_guard_for(
        sse_kind: SseStreamKind,
        original_buffered: &bytes::Bytes,
        forwarded_body: Option<&bytes::Bytes>,
        outgoing_headers: &HeaderMap,
        headers_snapshot: Option<&HeaderMap>,
        request_id: &str,
    ) -> Option<super::context_guard::StreamUsageGuard> {
        use super::context_guard as guard;
        if !matches!(sse_kind, SseStreamKind::Anthropic) || !guard::context_guard_enabled() {
            return None;
        }
        let body = if forwarded_body.is_some_and(|b| !b.is_empty()) {
            forwarded_body.unwrap_or(original_buffered)
        } else {
            original_buffered
        };
        let model = guard::request_model(body)?;
        if model.is_empty() {
            return None;
        }
        let outbound_beta = outgoing_headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok());
        let client_beta = headers_snapshot
            .and_then(|h| h.get("anthropic-beta"))
            .and_then(|v| v.to_str().ok());
        let scope = guard::credential_scope_from_headers(outgoing_headers);
        let declared_limit = guard::declared_context_limit_from_headers(headers_snapshot);
        let armed = guard::stream_guard_for(
            Some(&model),
            outbound_beta,
            client_beta,
            &scope,
            declared_limit,
            request_id,
        )?;
        tracing::debug!(
            request_id = %request_id,
            event = "context_guard_armed",
            model = %model,
            believed_limit = armed.believed_limit(),
            effective_limit = armed.effective_limit(),
            "context guard armed for anthropic stream"
        );
        Some(armed)
    }
}

#[allow(clippy::type_complexity)]
/// The reply to a de-streamed Responses request was an event stream with no
/// `response.completed` in it (`reframe_buffered_responses_sse` found none).
/// Port of upstream 000fefce: a body that held only keepalives used to reach
/// the client as a 200 stream with nothing in it. An error event still passes
/// through unchanged, so the client sees the upstream's own error; anything
/// else is answered 502 rather than as an empty success.
pub(crate) async fn reject_unterminated_responses_sse<S, E>(
    resp_stream: S,
    request_id: &str,
    status: &mut StatusCode,
    resp_headers: &mut HeaderMap,
) -> Body
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    use futures_util::TryStreamExt as _;
    let collected: Result<Vec<bytes::Bytes>, E> = resp_stream.try_collect().await;
    let reason = match collected {
        Ok(chunks) => {
            let bytes = chunks.concat();
            if crate::openai_buffered_ccr::responses_sse_has_error(&String::from_utf8_lossy(&bytes))
            {
                return Body::from(bytes);
            }
            "no terminal event".to_string()
        }
        Err(e) => e.to_string(),
    };
    tracing::warn!(
        request_id = %request_id,
        reason = %reason,
        event = "upstream_protocol_error",
        "upstream answered a buffered Responses request with an event stream \
         that never completed"
    );
    *status = StatusCode::BAD_GATEWAY;
    resp_headers.remove(http::header::CONTENT_TYPE);
    resp_headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    resp_headers.remove(http::header::CONTENT_LENGTH);
    Body::from(
        serde_json::json!({
            "error": {
                "message": "upstream answered with an event stream that never completed",
                "type": "upstream_protocol_error",
            }
        })
        .to_string(),
    )
}

pub(crate) async fn assemble_response_stream(
    upstream_resp: reqwest::Response,
    sse_prefix: bytes::Bytes,
    retry_body: Option<bytes::Bytes>,
    ctx: ResponseStreamCtx<'_>,
) -> (
    std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Send>>,
    bool,
    SseStreamKind,
    Option<Arc<Mutex<CcrRoundUsage>>>,
    bytes::Bytes,
) {
    let ResponseStreamCtx {
        state,
        request_id,
        path_for_log,
        slow_upstream_probe,
        status,
        is_sse,
        sse_kind,
        buffered_responses_ccr,
        forwarded_body,
        original_buffered,
        upstream,
        reqwest_method,
        headers_snapshot,
    } = ctx;
    let UpstreamCall {
        client: upstream_client,
        url: upstream_url,
        headers: outgoing_headers,
    } = upstream;
    let ccr_stream_eligible = is_sse
        && status.is_success()
        && matches!(sse_kind, SseStreamKind::Anthropic)
        && state.config.ccr_handle_responses
        && state.ctx_offload.is_some()
        && path_for_log.contains("/v1/messages");
    let upstream_body = assemble_upstream_body(
        upstream_resp,
        sse_prefix,
        retry_body,
        is_sse,
        status,
        UpstreamBodyRetry {
            enabled: state.config.retry_enabled,
            hold_bytes: state.config.retry_stream_hold_bytes,
            max_attempts: state.config.retry_max_attempts,
            client: upstream_client.clone(),
            method: reqwest_method.clone(),
            url: upstream_url.to_string(),
            headers: outgoing_headers.clone(),
            request_id: request_id.to_owned(),
            base_delay_ms: state.config.retry_base_delay_ms,
            max_delay_ms: state.config.retry_max_delay_ms,
        },
        slow_upstream_probe,
    );
    let (upstream_body, is_sse, sse_kind) = reframe_buffered_responses_sse(
        upstream_body,
        is_sse,
        sse_kind,
        buffered_responses_ccr,
        status,
        request_id,
    )
    .await;
    // What every continuation round appends to: the bytes the provider saw and
    // cached, falling back to the client own body on the passthrough branch,
    // which forwards nothing of its own. Shared by the streamed CCR rewrite
    // above and the buffered CCR/memory rounds below.
    let continuation_base: bytes::Bytes = forwarded_body
        .clone()
        .unwrap_or_else(|| original_buffered.clone());
    // Upstream `1cf49661`: a streamed turn carrying injected memory tools must
    // run them server-side even when CCR is off. Without this the client's
    // stream carries `tool_use` blocks for tools it never declared, and
    // Claude Code answers `No such tool available: memory_save` (every
    // request streams). The tools scan gates the CCR-off case only. On every
    // turn the context exists only when the proxy injected the memory tools
    // (upstream `fda75de5`): a memory-named call on any other turn is the
    // client's, or one nobody offered, and streams through to the client.
    // Non-memory, non-CCR turns stream through untouched exactly as before.
    // Transport guards mirror `ccr_stream_eligible`: the fold only
    // understands Anthropic SSE — a buffered or failed body has no events to
    // frame, and sending one through would swallow it whole.
    let streamed_memory = if is_sse
        && status.is_success()
        && matches!(sse_kind, SseStreamKind::Anthropic)
        && path_for_log.contains("/v1/messages")
        && (ccr_stream_eligible
            || state
                .memory_handler
                .as_ref()
                .is_some_and(|handler| handler.is_initialized())
                && forward::request_carries_memory_tools(
                    forwarded_body.as_ref().unwrap_or(original_buffered),
                )) {
        memory_tool_context(
            state,
            headers_snapshot,
            Some("anthropic"),
            original_buffered,
            forward::proxy_injected_memory_tools(original_buffered, &continuation_base),
        )
        .await
    } else {
        None
    };
    let (upstream_body, ccr_round_usage) = maybe_rewrite_anthropic_stream(
        upstream_body,
        ccr_stream_eligible,
        continuation_base.clone(),
        state,
        upstream_client,
        upstream_url,
        outgoing_headers,
        request_id,
        streamed_memory,
    )
    .await;
    (
        upstream_body,
        is_sse,
        sse_kind,
        ccr_round_usage,
        continuation_base,
    )
}

pub(crate) async fn build_outcome_context(
    buffered: &bytes::Bytes,
    endpoint: compression::CompressibleEndpoint,
    headers_snapshot: &Option<HeaderMap>,
    state: &AppState,
    start: &Instant,
    totals: CompressionTotals<'_>,
    tags: std::collections::HashMap<String, String>,
) -> OutcomeContext {
    let CompressionTotals {
        tokens_before: compress_tokens_before,
        tokens_saved: compress_tokens_saved,
        strategies: compress_strategies,
        proactive_expansion_applied,
    } = totals;
    // Build OutcomeContext for emit_request_outcome at SSE stream close.
    // Offload JSON parse + waste_signals_for_request (which tokenizes every
    // message in the body) to Tokio's blocking pool so large requests do not
    // stall the async runtime worker thread (upstream `2b0e98f58`).
    let buffered_for_task = buffered.clone();
    let header_session_id = headers_snapshot.as_ref().and_then(|headers| {
        headers
            .get("conversation_id")
            .or_else(|| headers.get("session_id"))
            .or_else(|| headers.get("x-headroom-session-id"))
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    });
    let hdrs: std::collections::HashMap<String, String> = headers_snapshot
        .as_ref()
        .map(|h| {
            h.iter()
                .filter_map(|(k, v)| {
                    v.to_str()
                        .ok()
                        .map(|val| (k.as_str().to_lowercase(), val.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let project_root_override = state.config.memory_project_root.clone();

    let (model, num_messages, project, waste_signals, conversation_key) =
        tokio::task::spawn_blocking(move || {
            let parsed_body: serde_json::Value =
                serde_json::from_slice(&buffered_for_task).unwrap_or_default();
            let model = parsed_body
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown")
                .to_string();
            let num_messages = message_array_length(&buffered_for_task, endpoint).unwrap_or(0);

            // Resolve project from headers + the working directory the client
            // stated last (upstream `3f3cf19e`). Claude Code states it in a user
            // message, not `system`, so a system-only read labelled every turn
            // with the fallback project.
            let system_prompt = crate::memory::router::extract_project_prompt(&parsed_body);
            let project_ctx = crate::memory::router::RequestContext {
                headers: hdrs,
                system_prompt,
                base_user_id: String::new(),
                project_root_override,
            };
            let project = crate::memory::router::ProjectResolver::resolve(&project_ctx)
                .map(|(key, _display)| key);

            let waste_signals = waste_signals_for_request(&parsed_body, &model);
            let conversation_key = headroom_core::conversation_savings::savings_conversation_key(
                &parsed_body,
                header_session_id.as_deref(),
            );
            (
                model,
                num_messages,
                project,
                waste_signals,
                conversation_key,
            )
        })
        .await
        .unwrap_or_else(|_| ("unknown".to_string(), 0, None, None, None));

    let provider_label = match endpoint {
        compression::CompressibleEndpoint::AnthropicMessages => "anthropic",
        compression::CompressibleEndpoint::OpenAiChatCompletions => "openai_chat",
        compression::CompressibleEndpoint::OpenAiResponses => "openai_responses",
    };

    // Set thread-local project context for downstream modules
    // (compression feedback, audit, output shaping).
    crate::project_context::set_current_project(project.as_deref());

    OutcomeContext {
        sink: Arc::new(ProxyOutcomeSink {
            cost_tracker: state.cost_tracker.clone(),
            savings_tracker: state.savings_tracker.clone(),
            request_logger: state.request_logger.clone(),
        }),
        model,
        provider: provider_label.to_string(),
        tags,
        client: None,
        project,
        // Keep PERF savings scoped to the compression dispatcher. CTX
        // offload has its own per-request accounting below; folding it
        // into this field makes a prior offload re-application look like
        // compression savings and can re-emit a conversation-sized value.
        original_tokens: compress_tokens_before,
        tokens_saved: compress_tokens_saved,
        transforms_applied: compress_strategies.to_vec(),
        num_messages: num_messages as i64,
        total_latency_ms: start.elapsed().as_millis() as f64,
        // Set once compression has run; see the `stage_timer.record`
        // call below.
        overhead_ms: 0.0,
        started_at: *start,
        waste_signals,
        proactive_expansion_applied,
        // Filled in at the send point, where the final body exists.
        wire_bytes: None,
        forwarded_tokens_estimate: 0,
        upstream_attempts: 1,
        // Derived from the client's own body, before compression:
        // a rewritten first user message must not move the key
        // mid-conversation. `None` on every shape but
        // whole-transcript `/v1/responses`, where the booked
        // per-turn diff is the conversation's running total.
        conversation_key,
        pays_per_token: headers_snapshot
            .as_ref()
            .is_some_and(headroom_core::auth_mode::pays_per_token),
    }
}

/// Spawns the SSE parser tee and wraps the stream for the client.
///
/// Returns the client-facing response stream. Extracted from forward_http
/// without behavior change.
///
/// The pending ledger event rides into the parser tee and is finalized
/// when the stream closes; non-SSE responses finalize from a JSON usage
/// capture instead (see `spawn_sse_parser_tee`).
/// Everything `tee_response_stream` needs besides the upstream body: the
/// parser-tee inputs plus the context guard for the client-bound leg.
pub(crate) struct TeeCtx<'a> {
    pub(crate) sse_kind: SseStreamKind,
    pub(crate) state: &'a AppState,
    pub(crate) outcome_ctx: Option<OutcomeContext>,
    pub(crate) ccr_round_usage: Option<Arc<Mutex<CcrRoundUsage>>>,
    pub(crate) status: StatusCode,
    pub(crate) request_id: &'a str,
    pub(crate) pending_stats: Option<capture::PendingRecord>,
    pub(crate) path_for_log: &'a str,
    pub(crate) context_guard: Option<super::context_guard::StreamUsageGuard>,
}

pub(crate) fn tee_response_stream<S>(
    upstream_body: S,
    ctx: TeeCtx<'_>,
) -> impl futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + use<S>
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send,
{
    let TeeCtx {
        sse_kind,
        state,
        outcome_ctx,
        ccr_round_usage,
        status,
        request_id,
        pending_stats,
        path_for_log,
        context_guard,
    } = ctx;
    let rid = request_id.to_owned();
    let parser_telemetry = std::sync::Arc::new(ParserTelemetry::default());
    let parser_tx = spawn_sse_parser_tee(
        sse_kind,
        state,
        outcome_ctx,
        ccr_round_usage,
        status,
        request_id,
        &parser_telemetry,
        pending_stats,
        path_for_log,
    );
    // The context guard wraps the client-bound leg *below* the parser tee, so
    // savings metrics and telemetry keep parsing the original upstream bytes.
    super::context_guard::GuardedStream::new(
        tee_stream_to_parser(upstream_body, parser_tx, parser_telemetry, rid),
        context_guard,
    )
}

/// Wraps the final streaming body: SSE finish or plain passthrough.
///
/// Last stop before the client on the streaming arms. Extracted from
/// forward_http without behavior change.
pub(crate) fn wrap_streaming_body<S>(
    resp_stream: S,
    is_sse: bool,
    status: StatusCode,
    sse_kind: SseStreamKind,
    request_id: &str,
) -> Body
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + 'static,
{
    if is_sse && status.is_success() && matches!(sse_kind, SseStreamKind::Anthropic) {
        // Last stop before the client. retry_on_early_drop above saves the
        // drops it can still take back; past that point the only thing left to
        // save is the shape of the reply. This closes an interrupted message
        // properly - marked as truncated - so a dead connection costs one
        // short answer instead of the session. It runs above the telemetry
        // tee, so accounting still books the turn as the incomplete one it was.
        // track_streaming keeps the drain check nonzero until the last byte:
        // without it the pipeline guard already dropped and a rotation reads
        // idle mid-stream.
        Body::from_stream(track_streaming(
            crate::sse::stream_finisher::finish_on_drop(resp_stream, request_id.to_owned()),
        ))
    } else {
        Body::from_stream(track_streaming(resp_stream))
    }
}

/// Stamps what this turn's compression did as `x-headroom-*` response
/// headers, the set the Gemini handler already sends (upstream `2c4dc446`).
/// Every value is known before the first byte, so streamed turns carry them
/// too.
pub(crate) fn stamp_compression_headers(headers: &mut HeaderMap, ctx: &OutcomeContext) {
    let before = ctx.original_tokens.max(0);
    let saved = ctx.tokens_saved.clamp(0, before);
    for (name, value) in [
        ("x-headroom-tokens-before", before),
        ("x-headroom-tokens-after", before - saved),
        ("x-headroom-tokens-saved", saved),
    ] {
        headers.insert(
            HeaderName::from_static(name),
            http::HeaderValue::from(value),
        );
    }
    // The model is client-supplied; bytes a header cannot carry are skipped.
    if let Ok(v) = http::HeaderValue::from_str(&ctx.model) {
        headers.insert(HeaderName::from_static("x-headroom-model"), v);
    }
    let tags = header_safe_transforms(&ctx.transforms_applied);
    if !tags.is_empty()
        && let Ok(v) = http::HeaderValue::from_str(&tags.join(","))
    {
        headers.insert(HeaderName::from_static("x-headroom-transforms"), v);
    }
}

/// The transform tags fit for the comma-joined `x-headroom-transforms`
/// header, after upstream's `header_safe_transforms`: tags that carry detail
/// (`read_lifecycle:<state>:<path>`, `smart_crush:<n>:<names>`) are cut back
/// to their first two fields, since a path or a name list may hold a comma.
/// The output-shaper holdout labels are ledger bookkeeping (arm, stratum,
/// conversation digest), not something done to this request, so they stay
/// out. Full detail stays in the request log.
fn header_safe_transforms(tags: &[String]) -> Vec<&str> {
    use headroom_core::output_savings::{parse_conversation_label, parse_stratum_label};
    tags.iter()
        .filter(|t| parse_stratum_label(t).is_none() && parse_conversation_label(t).is_none())
        .map(|t| {
            if t.starts_with("read_lifecycle:") || t.starts_with("smart_crush:") {
                // Byte index of the second ':' if there is one.
                match t.match_indices(':').nth(1) {
                    Some((end, _)) => &t[..end],
                    None => t.as_str(),
                }
            } else {
                t.as_str()
            }
        })
        .collect()
}

/// Builds the final HTTP response with headers, timing log, and outcome.
///
/// Extracted from forward_http without behavior change.
/// The three pieces of the response as the upstream arms left them.
pub(crate) struct FinalResponseParts {
    pub(crate) status: StatusCode,
    pub(crate) resp_headers: HeaderMap,
    pub(crate) body: Body,
}

/// The ids the upstream gave this turn. Three, not one: a routed provider
/// answers under its own id, and a support ticket needs whichever one the
/// provider recognises.
pub(crate) struct UpstreamRequestIds<'a> {
    pub(crate) generic: &'a Option<String>,
    pub(crate) anthropic: &'a Option<String>,
    pub(crate) openai: &'a Option<String>,
}

/// The clocks the access-log line reports: whole-request latency and the
/// per-stage breakdown.
#[derive(Clone, Copy)]
pub(crate) struct ResponseTiming<'a> {
    pub(crate) start: &'a Instant,
    pub(crate) stage_timer: &'a crate::stage_timer::StageTimer,
}

pub(crate) fn build_final_response(
    parts: FinalResponseParts,
    request_id: &str,
    method: &axum::http::Method,
    path_for_log: &str,
    timing: ResponseTiming<'_>,
    inflight: &InflightGuard,
    upstream_ids: UpstreamRequestIds<'_>,
) -> Result<Response<Body>, ProxyError> {
    let FinalResponseParts {
        status,
        resp_headers,
        body,
    } = parts;
    let ResponseTiming { start, stage_timer } = timing;
    let UpstreamRequestIds {
        generic: upstream_request_id,
        anthropic: upstream_request_id_anthropic,
        openai: upstream_request_id_openai,
    } = upstream_ids;
    // One observation per upstream response, whatever its status. The refusal
    // count alone is the number that let a 22.5% rejection rate pass for
    // ordinary bad luck; the ratio is what makes it obvious.
    crate::observability::upstream_health::observe_upstream_response(status.as_u16());
    let mut response = Response::builder().status(status);
    {
        let h = response.headers_mut().expect("builder has headers");
        h.extend(resp_headers);
        // Echo X-Request-Id back to the client.
        if let Ok(v) = http::HeaderValue::from_str(request_id) {
            h.insert(HeaderName::from_static("x-request-id"), v);
        }
        // PR-A8 / P5-57: surface the upstream id in a distinct
        // header so it never conflated with the proxy own.
        if let Some(uid) = upstream_request_id.as_deref()
            && let Ok(v) = http::HeaderValue::from_str(uid)
        {
            h.insert(HeaderName::from_static("headroom-upstream-request-id"), v);
        }
    }
    let response = response
        .body(body)
        .map_err(|e| ProxyError::InvalidHeader(e.to_string()))?;
    tracing::info!(
        request_id = %request_id,
        upstream_request_id = upstream_request_id.as_deref().unwrap_or(""),

        upstream_request_id_anthropic = upstream_request_id_anthropic.as_deref().unwrap_or(""),

        upstream_request_id_openai = upstream_request_id_openai.as_deref().unwrap_or(""),

        method = %method,
        path = %path_for_log,
        upstream_status = status.as_u16(),
        latency_ms = start.elapsed().as_millis() as u64,
        protocol = "http",
        "forwarded"
    );
    // Emit stage timings for observability.
    crate::stage_timer::emit_stage_timings_log(
        path_for_log,
        request_id,
        "",
        stage_timer,
        &[
            "buffer",
            "parse",
            "memory",
            "compression",
            "replay",
            "rewrite",
            "footprint",
            "post",
            "pre_forward",
            "upstream",
        ],
        inflight.count(),
    );
    Ok(response)
}

/// Everything the response-body arms read besides the stream itself.
pub(crate) struct ResponseBodyCtx<'a> {
    pub(crate) state: &'a AppState,
    pub(crate) request_id: &'a str,
    pub(crate) path_for_log: &'a str,
    pub(crate) headers_snapshot: &'a Option<HeaderMap>,
    pub(crate) original_buffered: &'a bytes::Bytes,
    pub(crate) continuation_base: &'a bytes::Bytes,
    pub(crate) upstream_url: &'a Url,
    pub(crate) upstream_client: &'a reqwest::Client,
    pub(crate) outgoing_headers: &'a HeaderMap,
    pub(crate) outcome_ctx: &'a Option<OutcomeContext>,
    pub(crate) buffered_responses_ccr: bool,
    pub(crate) is_sse: bool,
    pub(crate) sse_kind: SseStreamKind,
}

/// The memory-tool provider for a request path, or `None` when the path is
/// not an LLM endpoint the memory tools speak.
fn memory_provider_for_path(path_for_log: &str) -> Option<&'static str> {
    if path_for_log.contains("/v1/messages") {
        Some("anthropic")
    } else if path_for_log.contains("/v1/chat/completions") {
        Some("openai")
    } else if path_for_log.contains("/v1/responses") {
        Some("openai_responses")
    } else {
        None
    }
}

/// Picks the response body shape: buffered error, buffered success, reframed
/// SSE, or a straight stream.
///
/// Hands back `status` and `resp_headers` because the buffered and reframed
/// arms rewrite them. Extracted from `forward_http` without behavior change.
pub(crate) async fn build_response_body<S>(
    resp_stream: S,
    ctx: ResponseBodyCtx<'_>,
    status: StatusCode,
    resp_headers: HeaderMap,
) -> (Body, StatusCode, HeaderMap)
where
    S: futures_util::Stream<Item = Result<bytes::Bytes, reqwest::Error>> + Send + Unpin + 'static,
{
    let ResponseBodyCtx {
        state,
        request_id,
        path_for_log,
        headers_snapshot,
        original_buffered,
        continuation_base,
        upstream_url,
        upstream_client,
        outgoing_headers,
        outcome_ctx,
        buffered_responses_ccr,
        is_sse,
        sse_kind,
    } = ctx;
    let mut status = status;
    let mut resp_headers = resp_headers;
    // For non-SSE successful responses, buffer the body so we can
    // cache it. SSE responses stream through without buffering.
    // NOTE: `sse_kind == None` also covers SSE streams on paths with no
    // telemetry parser (e.g. arbitrary upstream SSE endpoints), so gate on
    // `is_sse` — buffering an unbounded SSE stream never completes and
    // breaks client-disconnect propagation.
    let should_buffer_for_cache = !is_sse && status.is_success();
    // An upstream rejection arrives as a small JSON body that streams straight
    // through to the client, so the proxy never learns why its own request was
    // refused. That is the most expensive blind spot here: a rejected turn is a
    // whole turn lost, worse than any cache miss, and until now the log showed
    // only `upstream_status=400`. Buffer the body, log the provider's reason,
    // and hand the same bytes on unchanged.
    let should_buffer_error = !is_sse && (status.is_client_error() || status.is_server_error());
    let body = if should_buffer_error {
        // Context-guard learning key (#3998): computed even on paths that end
        // up not learning — `note_prompt_too_long` only fires on a 400 whose
        // body carries the prompt-too-long shape.
        let learn_model = super::context_guard::request_model(original_buffered);
        let learn_beta = outgoing_headers
            .get("anthropic-beta")
            .and_then(|v| v.to_str().ok());
        let learn_scope = super::context_guard::credential_scope_from_headers(outgoing_headers);
        let learn_from = learn_model
            .as_deref()
            .filter(|m| !m.is_empty())
            .map(|m| (m, learn_beta, learn_scope.as_str()));
        forward::collect_error_body(
            resp_stream,
            status,
            outcome_ctx,
            request_id,
            path_for_log,
            learn_from,
        )
        .await
    } else if should_buffer_for_cache {
        // Wrap the mapped stream into a hyper Body so BodyExt::collect can
        // buffer it. This is only for non-SSE success responses where we
        // want to cache the full body.
        let body_stream = Body::from_stream(resp_stream);
        match http_body_util::BodyExt::collect(body_stream).await {
            Ok(collected) => {
                let mut body_bytes = collected.to_bytes();
                // Usage from CCR continuation rounds, which are billed
                // upstream calls the client never sees. Stays zero unless
                // the model asked for a retrieval.
                let mut ccr_round_usage = CcrRoundUsage::default();
                // Same for a turn hook's own re-drives. Bound at the post-hooks
                // call below (inert default when unregistered).

                // Memory tools: same contract as CCR below. The proxy
                // injects `memory_search` and friends, so the proxy runs them —
                // the client has never heard of them. Resolved up here because
                // it depends only on the request, and the pair below runs more
                // than once.
                let memory_provider = memory_provider_for_path(path_for_log);
                let memory_ctx = memory_tool_context(
                    state,
                    headers_snapshot,
                    memory_provider,
                    original_buffered,
                    forward::proxy_injected_memory_tools(original_buffered, continuation_base),
                )
                .await;

                // Retrieval and memory each run only the calls standing when
                // they start, and either one's continuation can come back
                // asking for the other. Alternate until a whole pass changes
                // nothing. See `MAX_RESOLVER_ALTERNATIONS`.
                let (resolved_body, loop_usage) = forward::resolve_ccr_memory_rounds(
                    body_bytes,
                    state,
                    request_id,
                    path_for_log,
                    continuation_base,
                    UpstreamCall {
                        client: upstream_client,
                        url: upstream_url,
                        headers: outgoing_headers,
                    },
                    MemoryRound {
                        ctx: memory_ctx,
                        provider: memory_provider,
                    },
                )
                .await;
                body_bytes = resolved_body;
                ccr_round_usage.absorb(loop_usage);
                let (hooked_body, hook_usage) = forward::apply_buffered_post_hooks(
                    body_bytes,
                    request_id,
                    path_for_log,
                    original_buffered,
                    outcome_ctx,
                    upstream_url,
                    upstream_client,
                    outgoing_headers,
                )
                .await;
                body_bytes = hooked_body;
                let turn_hook_usage = hook_usage;
                forward::store_semantic_cache_response(
                    state,
                    original_buffered,
                    &body_bytes,
                    &resp_headers,
                    headers_snapshot.as_ref(),
                    upstream_url,
                    request_id,
                );
                // A buffered chat completion commits its parked replay turn
                // here; streamed ones do it at SSE close.
                if state.config.prefix_replay
                    && outcome_ctx
                        .as_ref()
                        .is_some_and(|ctx| ctx.provider == "openai_chat")
                {
                    let cached = serde_json::from_slice::<serde_json::Value>(&body_bytes)
                        .ok()
                        .and_then(|v| {
                            v.pointer("/usage/prompt_tokens_details/cached_tokens")?
                                .as_u64()
                        })
                        .unwrap_or(0);
                    state.replay_store.complete(request_id, cached, 0);
                }
                forward::emit_buffered_outcome(
                    outcome_ctx,
                    &body_bytes,
                    &ccr_round_usage,
                    &turn_hook_usage,
                    status,
                    request_id,
                );

                // Buffered context-guard nudge (#3998): the non-streaming
                // equivalent of the SSE usage rewrite. Scoped to the messages
                // endpoint like Python's `handle_anthropic_messages`, after
                // `emit_buffered_outcome` so telemetry parses the original bytes.
                // (Only the path gates here: buffered replies carry
                // `SseStreamKind::None`, which says nothing about the provider.)
                if path_for_log.contains("/v1/messages") {
                    use super::context_guard as guard;
                    if let Some(model) = guard::request_model(original_buffered)
                        && !model.is_empty()
                    {
                        let outbound_beta = outgoing_headers
                            .get("anthropic-beta")
                            .and_then(|v| v.to_str().ok());
                        let client_beta = headers_snapshot
                            .as_ref()
                            .and_then(|h| h.get("anthropic-beta"))
                            .and_then(|v| v.to_str().ok());
                        let scope = guard::credential_scope_from_headers(outgoing_headers);
                        let declared_limit =
                            guard::declared_context_limit_from_headers(headers_snapshot.as_ref());
                        if let Some((believed, effective)) = guard::guard_limits_for(
                            &model,
                            outbound_beta,
                            client_beta,
                            &scope,
                            declared_limit,
                        ) && let Some(nudged) = guard::nudge_response_usage(
                            &body_bytes,
                            believed,
                            effective,
                            request_id,
                        ) {
                            body_bytes = nudged;
                        }
                    }
                }

                forward::wrap_buffered_success_body(
                    body_bytes,
                    buffered_responses_ccr,
                    &mut status,
                    &mut resp_headers,
                    request_id,
                )
            }
            Err(e) => {
                tracing::warn!(
                    event = "non_sse_buffer_failed",
                    request_id = %request_id,
                    error = %e,
                    "failed to buffer non-SSE response"
                );
                // Can't recover the stream after partial consumption. Surface
                // a gateway error rather than the upstream 2xx with a
                // plain-text body that JSON clients would choke on. The
                // detail is in the warn above, not the client body.
                status = StatusCode::BAD_GATEWAY;
                Body::from("upstream response buffering failed")
            }
        }
    } else if is_sse && status.is_success() && buffered_responses_ccr {
        forward::reject_unterminated_responses_sse(
            resp_stream,
            request_id,
            &mut status,
            &mut resp_headers,
        )
        .await
    } else if is_sse
        && status.is_success()
        && matches!(sse_kind, SseStreamKind::Anthropic)
        && !client_wants_stream(original_buffered)
    {
        // The client asked for one JSON reply and upstream answered with an
        // event stream. Handing the SSE body straight back gives a client that
        // never opted into streaming something it cannot parse. Read the stream
        // to its end and answer in the shape that was asked for; if it did not
        // complete, say so with a 502 rather than inventing a partial turn.
        forward::reframe_sse_as_message(resp_stream, request_id, &mut status, &mut resp_headers)
            .await
    } else {
        forward::wrap_streaming_body(resp_stream, is_sse, status, sse_kind, request_id)
    };
    (body, status, resp_headers)
}

#[cfg(test)]
mod header_tag_tests {
    use super::header_safe_transforms;

    #[test]
    fn header_tags_drop_bookkeeping_and_detail() {
        let tags: Vec<String> = [
            "live_zone",
            "read_lifecycle:stale:/src/a,b.rs",
            "smart_crush:3:tool_a,tool_b",
            "output_shaper:verbosity:L2",
            "output_shaper:stratum:small",
            "output_shaper:control:small",
            "output_shaper:conv:0123456789ab",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            header_safe_transforms(&tags),
            [
                "live_zone",
                "read_lifecycle:stale",
                "smart_crush:3",
                "output_shaper:verbosity:L2"
            ]
        );
    }
}

#[cfg(test)]
mod buffered_ccr_tests {
    use super::wrap_buffered_success_body;
    use axum::http::{HeaderMap, StatusCode};
    use http_body_util::BodyExt;

    /// A retrieve call left standing fails closed with a 502. Nothing is on
    /// the wire yet, so the error is OpenAI's JSON envelope, not a bare
    /// `data: {"error": ...}` frame a Responses client parsing by `type`
    /// rejects (upstream `53a25216`).
    #[tokio::test]
    async fn unresolved_retrieve_fails_closed_with_a_json_error() {
        let body = serde_json::json!({
            "id": "resp_x",
            "object": "response",
            "status": "completed",
            "output": [{
                "type": "function_call",
                "call_id": "call_1",
                "name": "headroom_retrieve",
                "arguments": "{\"hash\":\"0123456789abcdef01234567\"}",
            }],
        });
        let mut status = StatusCode::OK;
        let mut headers = HeaderMap::new();
        let out = wrap_buffered_success_body(
            serde_json::to_vec(&body).unwrap().into(),
            true,
            &mut status,
            &mut headers,
            "req-test",
        );
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(headers["content-type"], "application/json");
        let bytes = out.collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON error body");
        assert_eq!(json["error"]["type"], "server_error");
        assert_eq!(
            json["error"]["message"],
            "Unable to safely complete streamed CCR retrieval."
        );
    }
}
