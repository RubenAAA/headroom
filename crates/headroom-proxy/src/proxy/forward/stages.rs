//! Request pipeline stages around the send: semantic cache lookup, replay
//! inputs and holds, prefix replay, endpoint rewrite, tool shape, TTL pin,
//! sidecar, image census, output shaper, and upstream selection.
//!
//! Moved out of `forward.rs` without behavior change. `use super::*`
//! keeps the parent's items and imports in reach; the parent re-exports
//! this module, so callers keep their paths.

use super::*;

/// Semantic-cache lookup on the buffered body.
///
/// Non-streaming only. On a hit returns `Some(response)`; otherwise `None`.
/// Extracted from `forward_http` without behavior change.
pub(crate) fn check_semantic_cache(
    state: &AppState,
    buffered: &bytes::Bytes,
    upstream_url: &url::Url,
    request_id: &str,
    path_for_log: &str,
    // `None` on paths that dropped the inbound headers: the lookup then
    // lands in the anonymous partition, matching the store below.
    request_headers: Option<&HeaderMap>,
) -> Option<Response<Body>> {
    if let Some(ref cache) = state.semantic_cache
        && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(buffered)
    {
        let is_streaming = parsed
            .get("stream")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !is_streaming {
            let model = parsed
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown");
            let upstream = serde_json::Value::String(upstream_url.to_string());
            // Upstream `ee6cfccc`: partition the lookup by inbound
            // credential, so a caller never receives the completion
            // generated for another caller's provider key.
            let empty = HeaderMap::new();
            let headers = request_headers.unwrap_or(&empty);
            let partition = crate::semantic_cache::compute_cache_partition(headers);
            if let Some(entry) = crate::semantic_cache::cache_key_inputs(&parsed, &upstream)
                .and_then(|(messages, extra)| cache.get(&partition, &messages, model, &extra))
            {
                tracing::info!(
                    event = "semantic_cache_hit",
                    request_id = %request_id,
                    path = %path_for_log,
                    model = model,
                    hit_count = entry.hit_count,
                    body_bytes = entry.response_body.len(),
                    "semantic cache hit; returning cached response"
                );
                // Build a synthetic Response from the cached entry.
                let mut resp_headers = HeaderMap::new();
                for (k, v) in &entry.response_headers {
                    if let (Ok(name), Ok(val)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        http::HeaderValue::from_str(v),
                    ) {
                        resp_headers.insert(name, val);
                    }
                }
                resp_headers.insert(
                    http::header::CONTENT_LENGTH,
                    http::HeaderValue::from(entry.response_body.len()),
                );
                return Some(
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from(entry.response_body))
                        .unwrap(),
                );
            }
        }
    }
    None
}

/// Tools-lift, effective auth mode, and replay extraction.
///
/// Lifts codex additional tools on Responses, mirrors the enforcement-flag
/// auth override, and extracts the replay-original messages. Returns
/// `(buffered, restore_plan, effective_auth_mode, replay_original_messages)`.
/// Extracted from `forward_http` without behavior change.
pub(crate) fn prepare_replay_inputs(
    buffered: bytes::Bytes,
    endpoint: compression::CompressibleEndpoint,
    state: &AppState,
    request_id: &str,
    auth_mode: AuthMode,
) -> (
    bytes::Bytes,
    Option<crate::handlers::responses::AdditionalToolsRestorePlan>,
    AuthMode,
    Option<Vec<serde_json::Value>>,
) {
    let (buffered, additional_tools_restore_plan) =
        if matches!(endpoint, compression::CompressibleEndpoint::OpenAiResponses) {
            // Before the lift, which moves `additional_tools` declarations:
            // a Codex compaction holding `web_search_call` history and no
            // web_search tool gets a dead in-band error upstream.
            let buffered = crate::handlers::responses::drop_undeclared_web_search_calls_body(
                buffered, request_id,
            );
            crate::handlers::responses::lift_codex_additional_tools_body(buffered, request_id)
        } else {
            (buffered, None)
        };

    // Mirror the enforcement-flag override already applied to
    // CompressionPolicy at request entry (line ~416): when
    // `--auth-mode-policy-enforcement disabled` is set, treat
    // every request as PAYG.
    let effective_auth_mode = if state.config.auth_mode_policy_enforcement.is_enabled() {
        auth_mode
    } else {
        AuthMode::Payg
    };

    // Chat completions too (upstream `deca575c`): its live zone compresses
    // the newest message, which the next turn would otherwise resend raw.
    let replay_original_messages: Option<Vec<serde_json::Value>> = if state.config.prefix_replay
        && matches!(
            endpoint,
            compression::CompressibleEndpoint::AnthropicMessages
                | compression::CompressibleEndpoint::OpenAiChatCompletions
        ) {
        serde_json::from_slice::<serde_json::Value>(&buffered)
            .ok()
            .and_then(|v| v.get("messages").and_then(|m| m.as_array().cloned()))
    } else {
        None
    };
    (
        buffered,
        additional_tools_restore_plan,
        effective_auth_mode,
        replay_original_messages,
    )
}

/// Applies pre-replay holds and reasoning strips.
///
/// System holds plus unsigned/signed reasoning-block drops on Anthropic
/// messages; other endpoints pass through. Extracted from forward_http
/// without behavior change.
pub(crate) fn run_prereplay_holds(
    body_to_send: bytes::Bytes,
    endpoint: compression::CompressibleEndpoint,
    state: &AppState,
    request_id: &str,
    request_lane_key: &str,
) -> bytes::Bytes {
    // Hold the working-directory line in system still. Runs BEFORE prefix
    // replay so the note it adds is part of the tail the overlay stores.
    let body_to_send = if matches!(
        endpoint,
        compression::CompressibleEndpoint::AnthropicMessages
    ) {
        apply_system_holds_to_bytes(state, body_to_send, request_lane_key, request_id)
    } else {
        body_to_send
    };
    // Ahead of prefix replay, which parks the forwarded message array in
    // the replay store to overlay onto the next turn. Stripping after that
    // would leave the store holding a block that never went on the wire,
    // and every later turn would overlay it back in - the proxy idea of
    // the cached prefix drifting from the provider, which is the shape
    // of a cache_recache_observed mismatch.
    if matches!(
        endpoint,
        compression::CompressibleEndpoint::AnthropicMessages
    ) {
        // Both stages remove a thinking block Anthropic would refuse, for
        // two unrelated reasons - a stream that died before the signature
        // arrived, and a signature this proxy wrote on a routed turn - so
        // they count and log separately.
        drop_headroom_signed_reasoning_blocks(
            drop_unsigned_reasoning_blocks(body_to_send, request_id),
            request_id,
        )
    } else {
        body_to_send
    }
}

/// Background observer: count the step, maybe start a check, and append any
/// waiting note to the live tail. Anthropic-shaped turns only, since the
/// observer's own request is Anthropic-shaped, and inert unless `--observer`
/// built the runtime. The note is tail content, the same placement memory
/// uses, so the cached prefix is untouched.
pub(crate) fn run_observer_stage(
    body: bytes::Bytes,
    scope: RequestScope<'_>,
    client_addr: SocketAddr,
    session_key: &str,
    path: &str,
) -> bytes::Bytes {
    let (Some(observer), Some(headers)) = (
        scope.state.observer.as_ref(),
        scope.headers_snapshot.as_ref(),
    ) else {
        return body;
    };
    let anthropic = matches!(
        scope.endpoint,
        compression::CompressibleEndpoint::AnthropicMessages
    );
    if !anthropic || session_key.is_empty() {
        return body;
    }
    observer.on_request(crate::observer::ObserverTurn {
        state: scope.state,
        body,
        headers,
        client_addr,
        request_id: scope.request_id,
        session_key,
        path,
    })
}

/// Tells the usage observer when the replay store just adopted another
/// session's prefix for this lane.
pub(crate) fn note_prefix_adoption(state: &AppState, request_id: &str, lane_key: &str) {
    if let Some(donor_session_key_hash) = state.replay_store.take_adoption(lane_key) {
        state.usage_observer.note_prefix_adoption(
            request_id,
            cache_stabilization::usage_observer::PrefixAdoption {
                donor_session_key_hash,
            },
        );
    }
}

/// Fills the savings record with what is known before the send: the model and
/// the compression totals.
pub(crate) fn note_request_side_stats(
    pending: Option<&mut capture::PendingRecord>,
    ctx: Option<&OutcomeContext>,
    tokens_before: i64,
    tokens_saved: i64,
    strategies: &[String],
) {
    let Some(pending) = pending else {
        return;
    };
    if let Some(ctx) = ctx {
        pending.set_model(&ctx.model);
    }
    pending.set_compression(
        tokens_before.max(0) as u64,
        (tokens_before - tokens_saved).max(0) as u64,
        strategies.to_vec(),
    );
}

/// Runs the prefix-replay overlay over the compressed body.
///
/// Replays the previously-forwarded prefix byte-identical when this turn
/// append-only-extends it, with a cold-prefix recompaction fork. Records
/// the replay stage timing. Returns the body. Extracted from forward_http
/// without behavior change.
pub(crate) fn run_prefix_replay(
    body_to_send: bytes::Bytes,
    replay_original_messages: Option<Vec<serde_json::Value>>,
    scope: RequestScope<'_>,
    request_lane_key: &str,
    outcome_ctx: &mut Option<OutcomeContext>,
    stage_timer: &mut crate::stage_timer::StageTimer,
    replay_start: &Instant,
) -> bytes::Bytes {
    let RequestScope {
        state,
        endpoint,
        request_id,
        headers_snapshot,
    } = scope;
    let body_to_send = match (replay_original_messages, headers_snapshot.as_ref()) {
        (Some(original_messages), Some(_headers))
            if matches!(
                endpoint,
                compression::CompressibleEndpoint::OpenAiChatCompletions
            ) =>
        {
            apply_chat_prefix_replay(
                &state.replay_store,
                request_lane_key,
                request_id,
                original_messages,
                body_to_send,
                state.started_at.elapsed().as_secs(),
            )
        }
        // `_headers` is matched, not used: the key was derived once above
        // from the unmutated body. The arm still guards on `Some` because
        // `request_lane_key` is empty without headers, which would key
        // every session into one replay slot.
        (Some(original_messages), Some(_headers)) => {
            let session_key = request_lane_key;
            // Cold-prefix fork (upstream `HEADROOM_COLD_RECOMPACT`,
            // default off): a lane idle past its real TTL holds a dead
            // prefix, so the byte-identical splice below preserves
            // nothing — skip it, recompacing losslessly instead in
            // cache mode. Warm lanes (and the default flag) fall
            // through to the normal replay untouched. Recompaction runs
            // on the post-compression messages, so compression savings
            // are kept and only lossless whole-prefix folds add on top.
            let cold_fork = (|| {
                use headroom_core::transforms::cold_prefix as cp;
                if !cp::cold_recompact_enabled() {
                    return None;
                }
                let mut parsed: serde_json::Value = serde_json::from_slice(&body_to_send).ok()?;
                let messages = parsed.get("messages")?.as_array()?.clone();
                let system = parsed.get("system").cloned();
                let model = outcome_ctx
                    .as_ref()
                    .map(|ctx| ctx.model.as_str())
                    .unwrap_or("");
                let fork = maybe_cold_fork(
                    true,
                    crate::modes::is_cache_mode(Some(&state.config.mode)),
                    state.config.lossless,
                    model,
                    &messages,
                    system.as_ref(),
                    state.replay_store.idle_seconds(session_key),
                    state.ccr_store(),
                )?;
                tracing::info!(
                    event = "cold_prefix_recompaction",
                    request_id = %request_id,
                    cc_cache_ttl = %fork.ttl_desc,
                    idle_secs = format!("{:.0}", fork.idle_secs),
                    "cold-prefix recompaction: cache lapsed — recompacting whole prefix"
                );
                if let Some(ctx) = outcome_ctx.as_mut() {
                    ctx.transforms_applied
                        .extend(fork.transforms.iter().cloned());
                }
                parsed["messages"] = serde_json::Value::Array(fork.messages);
                serde_json::to_vec(&parsed).ok().map(bytes::Bytes::from)
            })();
            if let Some(bytes) = cold_fork {
                bytes
            } else {
                apply_prefix_replay(
                    &state.replay_store,
                    session_key,
                    request_id,
                    original_messages,
                    body_to_send,
                    Some(&state.usage_observer),
                    state.started_at.elapsed().as_secs(),
                    state.config.cache_tail_breakpoints as usize,
                    state.config.strip_system_cache_breakpoints,
                )
            }
        }
        _ => body_to_send,
    };
    stage_timer.record("replay", replay_start.elapsed().as_secs_f64() * 1000.0);
    body_to_send
}

/// Runs the endpoint rewrite match over the compressed body.
///
/// OpenAI prompt-cache-key injection or the Anthropic rewrite pipeline.
/// Returns the body. Extracted from forward_http without behavior change.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_endpoint_rewrite(
    body_to_send: bytes::Bytes,
    scope: RequestScope<'_>,
    path_for_log: &str,
    effective_auth_mode: AuthMode,
    selected_upstream_base: &str,
    skip_model_routing: bool,
    auto_mode_turn: bool,
    outcome_ctx: &mut Option<OutcomeContext>,
) -> bytes::Bytes {
    let RequestScope {
        state,
        endpoint,
        request_id,
        headers_snapshot,
    } = scope;
    // A fleet agent's role, read once for the routing stage. `None` for
    // every non-fleet request, which matches only role-less rules.
    let agent_role = headers_snapshot
        .as_ref()
        .and_then(crate::cache_stabilization::fleet_prefix::role_from_headers);
    match endpoint {
        compression::CompressibleEndpoint::OpenAiChatCompletions
        | compression::CompressibleEndpoint::OpenAiResponses => {
            let shape = match endpoint {
                compression::CompressibleEndpoint::OpenAiResponses => {
                    cache_stabilization::openai_cache_key::OpenAiShape::Responses
                }
                _ => cache_stabilization::openai_cache_key::OpenAiShape::ChatCompletions,
            };
            // Policy gate before the helper so a disabled E4 reports
            // `pass_disabled` (operator intent) rather than the
            // helper's own `auth_mode` skip. Same E-gate as the
            // compression stage: the enforcement-folded mode covers
            // E4 too.
            let e4_allowed = match endpoint {
                compression::CompressibleEndpoint::OpenAiResponses => state
                    .config
                    .phase_e_passes
                    .allows_responses(crate::config::PhaseEPass::E4),
                _ => state
                    .config
                    .phase_e_passes
                    .allows_chat(crate::config::PhaseEPass::E4),
            };
            if !e4_allowed {
                tracing::info!(
                    event = "e4_skipped",
                    request_id = %request_id,
                    path = %path_for_log,
                    reason = "pass_disabled",
                    "E4 not listed in --phase-e-chat-passes/--phase-e-responses-passes; prompt_cache_key injection skipped"
                );
                return body_to_send;
            }
            maybe_inject_openai_prompt_cache_key(
                body_to_send,
                shape,
                effective_auth_mode,
                request_id,
                path_for_log,
            )
        }
        compression::CompressibleEndpoint::AnthropicMessages => rewrite_anthropic_body(
            body_to_send,
            state,
            request_id,
            selected_upstream_base,
            skip_model_routing,
            auto_mode_turn,
            agent_role,
            outcome_ctx,
        ),
    }
}

/// Runs the tool-shape stabilization stages.
///
/// Schema compaction, roster pin, stable tool order, and tail breakpoint
/// on Anthropic messages; other endpoints pass through. Returns the body.
/// Extracted from forward_http without behavior change.
pub(crate) fn run_tool_shape_stages(
    body_to_send: bytes::Bytes,
    endpoint: compression::CompressibleEndpoint,
    state: &AppState,
    request_id: &str,
    request_lane_key: &str,
    decision_should_compress: bool,
) -> bytes::Bytes {
    // Tool schema compaction. Runs last, once tools are final for every
    // endpoint (routing, sanitising, pruning and CCR injection are all
    // done), so what goes on the wire is what gets compacted. Byte-
    // identical passthrough when there is nothing to strip.
    //
    // Auxiliary passes honor the same disable/bypass decision as message
    // compression (upstream fb79055b): a request the decision passes
    // through must keep its tools byte-identical and accrue no
    // compaction savings, so this stage is skipped outright rather than
    // merely finding nothing to strip.
    let body_to_send = if decision_should_compress
        && !matches!(
            state.config.compression_mode,
            crate::config::CompressionMode::Off
        ) {
        maybe_compact_tool_schemas(body_to_send, request_id)
    } else {
        body_to_send
    };
    // B2 tool-order stabilization. Must follow every other tool mutation
    // above, so the order we record is the order the provider caches.
    let body_to_send = if state.config.cache_pin_tool_roster
        && matches!(
            endpoint,
            compression::CompressibleEndpoint::AnthropicMessages
        ) {
        maybe_pin_tool_roster(
            body_to_send,
            &state.roster_pin_state,
            request_lane_key,
            request_id,
        )
    } else {
        body_to_send
    };
    let body_to_send = if state.config.cache_stable_tool_order
        && matches!(
            endpoint,
            compression::CompressibleEndpoint::AnthropicMessages
        ) {
        maybe_stabilize_tool_order(
            body_to_send,
            &state.tool_order_state,
            request_lane_key,
            request_id,
        )
    } else {
        body_to_send
    };
    // Tail breakpoint. Before the TTL pin, so the moved marker is one of
    // the markers that pin covers.
    if state.config.cache_tail_breakpoint
        && matches!(
            endpoint,
            compression::CompressibleEndpoint::AnthropicMessages
        )
    {
        maybe_push_tail_breakpoint(body_to_send, request_id)
    } else {
        body_to_send
    }
}

/// Applies the B1 cache-TTL pin on Anthropic messages.
///
/// Skips on PAYG and on explicit client-5m tiers. Returns the body.
/// Extracted from forward_http without behavior change.
/// Decide whether an unmarked `cc_is_subagent=true` body stays on 5m (`true`)
/// or promotes to 1h without busting a warm 5m cache (`false`, with `upgraded`
/// set to `true` when promotion fired).
fn subagent_leaves_5m_ttl(
    pin_1h: bool,
    shape: Option<cache_stabilization::cache_ttl::ClientTtl>,
    body_to_send: &bytes::Bytes,
    state: &AppState,
    request_id: &str,
) -> (bool, bool) {
    let subagent_unmarked = pin_1h
        && state.config.subagent_5m_ttl
        && shape == Some(cache_stabilization::cache_ttl::ClientTtl::Unmarked)
        && cache_stabilization::billing_header::is_subagent_body(body_to_send);
    if !subagent_unmarked {
        return (false, false);
    }
    if let Some(upgrade_reason) = state
        .usage_observer
        .subagent_should_upgrade_to_1h(request_id, body_to_send.len())
    {
        tracing::info!(
            event = "ttl_1h_pin_subagent_upgraded",
            request_id = %request_id,
            reason = upgrade_reason,
            body_bytes = body_to_send.len(),
            "subagent promoted to 1h TTL without busting a warm 5m prefix (--subagent-5m-ttl)"
        );
        return (false, true);
    }
    tracing::info!(
        event = "ttl_1h_pin_skipped",
        request_id = %request_id,
        reason = "subagent",
        "subagent body left on the 5m default (--subagent-5m-ttl)"
    );
    (true, false)
}

pub(crate) fn run_ttl_pin(
    body_to_send: bytes::Bytes,
    endpoint: compression::CompressibleEndpoint,
    state: &AppState,
    request_id: &str,
    auth_mode: AuthMode,
) -> bytes::Bytes {
    // B1 cache-TTL pin. Last of all, so every marker any earlier stage
    // placed or moved is covered. Skipped on PAYG, where a 1h write is
    // priced 60% above a 5m one and the operator pays the difference in
    // dollars rather than in a token-counted usage window.
    //
    // Subagent passthrough: with --respect-client-5m-ttl, a body whose
    // markers are all explicitly 5m keeps the tier it asked for instead
    // of being upgraded to 1h entries that die unused. Read back from
    // the observer, which saw the client markers before any stage
    // added or moved one; a turn that never reached the gate falls back
    // to pinning.
    let shape = state.usage_observer.client_ttl_for(request_id);
    let pin_1h = shape.is_none_or(|shape| {
        cache_stabilization::cache_ttl::pin_1h_applies(shape, state.config.respect_client_5m_ttl)
    });
    if !pin_1h {
        tracing::info!(
            event = "ttl_1h_pin_skipped",
            request_id = %request_id,
            "client asked 5m everywhere; leaving its tier alone (--respect-client-5m-ttl)"
        );
    }
    let (subagent_5m, subagent_upgraded) =
        subagent_leaves_5m_ttl(pin_1h, shape, &body_to_send, state, request_id);
    let pin_1h = pin_1h && !subagent_5m;
    let skip_oneshot = state.config.subagent_5m_ttl
        && !subagent_upgraded
        && shape == Some(cache_stabilization::cache_ttl::ClientTtl::Unmarked);
    if (state.config.force_1h_cache_ttl || state.config.split_cache_ttl)
        && pin_1h
        && auth_mode != AuthMode::Payg
        && matches!(
            endpoint,
            compression::CompressibleEndpoint::AnthropicMessages
        )
    {
        // The split takes precedence: pinning the moving message tail to 1h
        // buys an hour of retention for content the next turn supersedes in
        // seconds, at 2.0x base input against 5m's 1.25x.
        maybe_pin_cache_ttl(
            body_to_send,
            request_id,
            state.config.split_cache_ttl,
            skip_oneshot,
        )
    } else {
        body_to_send
    }
}

/// Answers the spinner-text sidecar request directly when applicable.
///
/// Returns Some(response) when the body is a sidecar describe-action handled
/// without the main pipeline; None otherwise. Extracted from forward_http
/// without behavior change.
pub(crate) async fn maybe_handle_sidecar(
    buffered: &bytes::Bytes,
    uri_path: &str,
    state: &AppState,
    request_id: &str,
    upstream_client: &reqwest::Client,
    upstream_url: &Url,
    headers_snapshot: &Option<HeaderMap>,
) -> Option<Response<Body>> {
    const DESCRIBE: &[u8] = crate::sidecar::DESCRIBE_ACTION_PREFIX.as_bytes();
    if compression::classify_compressible_path(uri_path)
        == Some(compression::CompressibleEndpoint::AnthropicMessages)
        && memchr::memmem::find(buffered, DESCRIBE).is_some()
        && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(buffered)
    {
        if let Some(text) = state.config.sidecar_local_answer.as_deref()
            && crate::sidecar::is_describe_action_sidecar(&parsed)
        {
            return Some(crate::sidecar::local_answer(&parsed, text, request_id));
        }
        let empty = http::HeaderMap::new();
        if let Some(sidecar_model) = crate::sidecar::direct_sidecar_model(&state.config)
            && let Some(resp) = crate::sidecar::try_handle(
                upstream_client,
                upstream_url,
                request_id,
                headers_snapshot.as_ref().unwrap_or(&empty),
                &parsed,
                &sidecar_model,
                crate::sidecar::SidecarRetry::from_config(&state.config),
            )
            .await
        {
            return Some(resp);
        }
    }
    None
}

/// Logs the image-prefix census over the replay-original messages.
///
/// Observability only. Extracted from forward_http without behavior change.
pub(crate) fn log_image_prefix_census(
    replay_original_messages: &Option<Vec<serde_json::Value>>,
    headers_snapshot: &Option<HeaderMap>,
    request_id: &str,
    request_session_key: &str,
) {
    if let Some(messages) = replay_original_messages.as_deref() {
        let (image_blocks, collapsed_blocks, image_b64_bytes) = image_census(messages);
        if image_blocks > 0 || collapsed_blocks > 0 {
            // What makes the client let go of an image is still unknown.
            // Message count is out: one session collapsed at 235 messages
            // while another held six images past 385. Prompt size is out
            // too - 172,658 tokens at the collapse against 230,693 without
            // one - and so is the fraction of the window, since both of
            // those sessions ran the 1M context. Record the window anyway,
            // so the next collapse is judged against something written
            // down rather than remembered.
            let beta = headers_snapshot
                .as_ref()
                .and_then(|h| h.get("anthropic-beta"))
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            tracing::info!(
                request_id = %request_id,
                event = "image_prefix_census",
                session_key_hash = %cache_stabilization::drift_detector::session_key_log_prefix(
                    request_session_key
                ),
                message_count = messages.len(),
                image_blocks,
                collapsed_blocks,
                image_b64_bytes,
                context_1m = beta.contains("context-1m"),
                anthropic_beta = %beta,
                "images the client is carrying in its prefix"
            );
        }
    }
}

/// Verbosity steering on Anthropic-shaped request bodies.
///
/// Sets `changed` when the shaper rewrote anything. Extracted from
/// `forward_http` without behavior change.
pub(crate) fn run_output_shaper(
    value: &mut serde_json::Value,
    state: &AppState,
    request_id: &str,
    changed: &mut bool,
    labels: &mut Vec<String>,
) {
    // Output shaping: verbosity steering on Anthropic-shaped
    // request bodies. Only runs when the output shaper is
    // enabled in config. The shaping is idempotent (steering
    // text includes a sentinel prefix) so repeated
    // applications are safe.
    // Runs in cache mode too: the level is fixed at startup, so
    // the steering block is byte-stable and joins the cached
    // prefix on turn 1 (upstream `c0292984`).
    // The holdout arm is fixed per conversation, so it keeps that
    // stability; its labels feed the output-savings ledger.
    if state.config.output_shaper_enabled {
        let shape_result = crate::output_shaper::shape_with_holdout(
            value,
            state.config.verbosity_level,
            state.config.output_holdout,
        );
        if shape_result.changed {
            *changed = true;
        }
        tracing::info!(
            request_id = %request_id,
            event = "output_shaper_arm",
            steered = shape_result.changed,
            labels = ?shape_result.labels,
            "output_shaper applied"
        );
        labels.extend(shape_result.labels);
    }
}

/// Verbosity steering on OpenAI-shaped request bodies (chat/completions and
/// Responses). The Anthropic shaper never sees these; the ctx gate skips them.
///
/// Hands back `buffered` untouched unless the shaper is on, the endpoint is
/// an OpenAI one, the body parses, and steering changed it. The holdout labels
/// join `labels` either way.
pub(crate) fn run_openai_output_shaper(
    buffered: bytes::Bytes,
    endpoint: compression::CompressibleEndpoint,
    state: &AppState,
    request_id: &str,
    labels: &mut Vec<String>,
) -> bytes::Bytes {
    let format = match endpoint {
        compression::CompressibleEndpoint::OpenAiChatCompletions => {
            crate::output_shaper::OpenAiFormat::Chat
        }
        compression::CompressibleEndpoint::OpenAiResponses => {
            crate::output_shaper::OpenAiFormat::Responses
        }
        compression::CompressibleEndpoint::AnthropicMessages => return buffered,
    };
    if !state.config.output_shaper_enabled {
        return buffered;
    }
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&buffered) else {
        return buffered;
    };
    let shaped = crate::output_shaper::shape_openai_with_holdout(
        &mut value,
        format,
        state.config.verbosity_level,
        state.config.output_holdout,
    );
    tracing::info!(
        request_id = %request_id,
        event = "output_shaper_arm",
        steered = shaped.changed,
        labels = ?shaped.labels,
        "output_shaper applied"
    );
    labels.extend(shaped.labels);
    if !shaped.changed {
        return buffered;
    }
    serde_json::to_vec(&value).map_or(buffered, bytes::Bytes::from)
}

/// Resolves which upstream base and client this request goes to.
///
/// Extracted from `forward_http` without behavior change.
pub(crate) async fn resolve_selected_upstream(
    extensions: &axum::http::Extensions,
    headers: &HeaderMap,
    state: &AppState,
) -> Result<SelectedUpstream, ProxyError> {
    // Provider routes (Foundry) may pin a different upstream base for
    // this request via the `UpstreamOverride` extension; everything
    // else forwards to the configured `--upstream`. Absent that, honor a
    // per-request `x-headroom-base-url` header (mirrors the Python proxy):
    // trim whitespace and strip a trailing `/`; an empty/whitespace-only
    // value falls through to the default upstream, and a malformed or
    // guard-refused one is a 400 (see `header_upstream_override`).
    // An exact target is always a trusted route URL, so it also pins the
    // trusted client: a caller-controlled base URL must not get a say.
    if let Some(target) = extensions.get::<UpstreamTarget>() {
        return Ok(SelectedUpstream {
            base: target.0.clone(),
            client: state.client.clone(),
            configured_http_proxy: state.config.http_proxy.is_some(),
            allow_slow_path_probe: true,
        });
    }
    Ok(match extensions.get::<UpstreamOverride>() {
        Some(o) => SelectedUpstream {
            base: o.0.clone(),
            client: state.client.clone(),
            configured_http_proxy: state.config.http_proxy.is_some(),
            allow_slow_path_probe: true,
        },
        None => match header_upstream_override(headers).await? {
            Some(resolved) => SelectedUpstream {
                client: caller_upstream_client(state, &resolved)?,
                base: resolved.url().clone(),
                configured_http_proxy: false,
                allow_slow_path_probe: false,
            },
            None => SelectedUpstream {
                base: state.effective_upstream().await,
                client: state.client.clone(),
                configured_http_proxy: state.config.http_proxy.is_some(),
                allow_slow_path_probe: true,
            },
        },
    })
}
