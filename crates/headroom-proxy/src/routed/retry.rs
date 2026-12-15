//! Upstream send with retry for the routed paths.
//!
//! One OAuth-token refresh outside the retry budget (a credential fix, not a
//! transient failure), then backoff on 429/5xx/transport errors honoring
//! Retry-After — the same bounds the Claude path uses, so
//! `--retry-max-attempts` and the backoff window mean one thing on both.

use crate::codex::refresh_codex_token;
use crate::proxy::AppState;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use serde_json::Value;

/// Short classification for a routed upstream transport failure.
pub(crate) fn transport_error_kind(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_builder() {
        "builder"
    } else if error.is_body() {
        "body"
    } else if error.is_request() {
        "request"
    } else if error.is_decode() {
        "decode"
    } else {
        "unknown"
    }
}

/// reqwest's Display omits the transport cause, so retain the source chain in
/// the log. Cap the depth and length because some transport implementations
/// include verbose diagnostic text.
pub(crate) fn transport_error_chain(error: &reqwest::Error) -> String {
    use std::error::Error;

    let mut parts = Vec::new();
    let mut source = error.source();
    while let Some(cause) = source {
        parts.push(cause.to_string());
        if parts.len() >= 4 {
            break;
        }
        source = cause.source();
    }
    if parts.is_empty() {
        return "no underlying source".to_string();
    }
    parts.join(" <- ").chars().take(500).collect()
}

/// The transcript array on the translated wire shape: `messages` on Chat
/// Completions, `input` on Responses. Translation drops the Anthropic
/// `cache_control` markers (neither translator carries them), so replay
/// evidence on the wire is the shape of the array itself, not a marker.
fn wire_transcript(body: &Value) -> Option<&Vec<Value>> {
    body.get("messages")
        .or_else(|| body.get("input"))
        .and_then(|m| m.as_array())
}

/// True when the translated outbound body is big enough that a 413 retry
/// without the cached head is worth one round trip: at least two transcript
/// entries, so dropping the head leaves a non-empty tail. With zero or one
/// entries there is no prefix to strip — the refusal is the turn's own size,
/// and a re-send would just repeat it.
fn prepared_replay_applies(body: &Bytes) -> bool {
    let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    wire_transcript(&parsed).is_some_and(|t| t.len() > 1)
}

/// Strip the replay prefix from an already-serialized translated body: drop
/// the first transcript entry — the cached head the provider already holds —
/// and resend the tail. The remaining entries keep their order and content,
/// so the turn reads as a continuation, not a new turn. Returns the original
/// body unchanged when there is no head to drop, so a single-entry 413 never
/// pays for a pointless re-send.
fn strip_replay_prefix(body: &Bytes) -> Bytes {
    let Ok(mut parsed) = serde_json::from_slice::<Value>(body) else {
        return body.clone();
    };
    let transcript_len = wire_transcript(&parsed).map(Vec::len).unwrap_or(0);
    if transcript_len < 2 {
        return body.clone();
    }
    let key = if parsed.get("messages").is_some() {
        "messages"
    } else {
        "input"
    };
    let stripped_len = if let Some(items) = parsed.get_mut(key).and_then(|m| m.as_array_mut()) {
        items.remove(0);
        items.len()
    } else {
        return body.clone();
    };
    if stripped_len == 0 {
        return body.clone();
    }
    serde_json::to_vec(&parsed)
        .map(Bytes::from)
        .unwrap_or_else(|_| body.clone())
}

/// A turn the upstream accepted (or refused with a status): the response, how
/// many attempts it took, and the headers as last sent — the 401 refresh may
/// have replaced the bearer token, and continuations must use the live one.
pub(crate) struct UpstreamSend {
    pub resp: reqwest::Response,
    pub headers: HeaderMap,
    pub attempts: u32,
    /// The Zen lane that answered; `None` off Zen and on the 413 resend.
    pub egress_slot: Option<usize>,
    /// Set when a 413 was answered by re-sending the same turn with the
    /// replay prefix stripped. The handler refreshes the outcome context's
    /// `outbound_bytes` from this so the measured diagnosis reports the
    /// bytes actually refused, not the first attempt's.
    pub retried_without_replay: Option<u64>,
    /// Remains armed through the first upstream body bytes for slow routed
    /// turns, so its bodyless path probe covers routed model aliases too.
    pub slow_probe: Option<crate::upstream_route_probe::SlowUpstreamProbe>,
}

/// Send with retry. `Err` is the 502 to return when the transport itself
/// failed and the budget is spent (or the error was never retryable).
///
/// `is_zen` enables the rate-limit hold: a Zen (opencode.ai) 429 that
/// exhausts the fast budget waits on, bounded by
/// `retry_zen_hold_budget_ms`, instead of returning the fatal 429. The rate
/// limit event carries the selected egress identity so an egress-aware
/// rotation controller can rotate only the limited path.
///
/// `zen_hold` is false for a turn the model router moved onto Zen: the
/// client never asked for Zen, so its 429 goes back to the handler, which
/// re-sends on the client's own model. Held, it waited on a 14.9h
/// rate limit with no budget, and the client hung (WebFetch, 2026-11-06).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_with_retry(
    state: &AppState,
    upstream_url: &str,
    mut headers: HeaderMap,
    mut body: Bytes,
    request_id: &str,
    session_key: Option<&str>,
    lane_key: Option<&str>,
    is_chatgpt_auth: bool,
    is_zen: bool,
    zen_hold: bool,
) -> Result<UpstreamSend, Response> {
    let (max_attempts, max_delay_ms) = retry_bounds(state);
    let hold_zen_429 = is_zen && zen_hold && state.config.retry_zen_hold_enabled;
    let turn_started = std::time::Instant::now();
    let mut blobs_dropped = false;
    // `egress_guard` counts this turn against its Zen egress until the last
    // byte of the answer (it rides in the response body) — except while the
    // turn is parked in the 429 hold, which is waiting on that egress's
    // rotation and must not block its drain.
    let selected = select_upstream_client(state, lane_key, request_id, is_zen)?;
    let upstream_host = crate::routed::upstream_gate::upstream_host(upstream_url)
        .unwrap_or_else(|| "unknown-upstream".to_string());
    let mut lane = Lane::new(selected, &upstream_host);
    let mut transport_hold: Option<HoldClock> = None;
    let mut overload_hold: Option<HoldClock> = None;
    if is_zen {
        log_zen_egress_selected(lane.id, lane.slot, lane_key, request_id);
    }
    let mut refreshed = false;
    let mut attempt: u32 = 0;
    // Zen in-flight cap: bound the first wave (concurrent POST starts),
    // which no backoff can stagger because nothing has failed yet. The slot
    // releases when this function returns or when a 429 hold begins; the
    // streamed body outlives it by design (streams already accepted need
    // no gate). Fail-open: over-cap turns proceed without a slot rather
    // than stalling.
    let mut zen_slot = if is_zen {
        Some(
            crate::routed::upstream_gate::acquire_global_zen_slot(
                &lane.gate_key,
                state.config.retry_zen_max_inflight,
                max_delay_ms,
                request_id,
            )
            .await,
        )
    } else {
        None
    };
    wait_behind_parked_host(upstream_url, &lane.gate_key, max_delay_ms, request_id).await;
    let mut slow_probe = None;
    let upstream_resp = loop {
        attempt += 1;
        let attempt_started = std::time::Instant::now();
        let probe = url::Url::parse(upstream_url).ok().and_then(|url| {
            crate::upstream_route_probe::SlowUpstreamProbe::arm(
                lane.client.clone(),
                &url,
                request_id,
                state.config.http_proxy.is_some(),
            )
        });
        let result = lane
            .client
            .post(upstream_url)
            .headers(headers.clone())
            .body(body.clone())
            .send()
            .await;
        // A spent plan quota (Codex's `usage_limit_reached`) lifts in days,
        // not inside any backoff: marked here, it breaks the retry below and
        // the error arm tells the client not to retry either.
        let result = crate::routed::usage_limit::screen(
            result,
            is_zen,
            upstream_url,
            &headers,
            max_delay_ms,
            (attempt, request_id),
        )
        .await;

        match result {
            Ok(r) => {
                let status = r.status();
                log_response_headers(
                    state,
                    &r,
                    request_id,
                    &upstream_host,
                    attempt_started,
                    attempt,
                    lane.slot,
                );
                // `--zen-reasoning-replay`: Zen refused a blob that is not this
                // caller's. Resend once without any blob and remember them.
                let r = match resend_without_refused_blobs(
                    state,
                    is_zen && !blobs_dropped,
                    r,
                    &body,
                    (lane.slot, request_id),
                )
                .await
                {
                    BlobRetry::Resend(clean) => {
                        blobs_dropped = true;
                        body = clean;
                        drop(probe);
                        // The resend is not an attempt against the budget.
                        attempt -= 1;
                        continue;
                    }
                    BlobRetry::Pass(r) => r,
                };
                note_lane_answered(state, is_zen, status, lane.slot);
                if is_zen && status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    log_zen_rate_limited(lane.id, lane.slot, status, request_id);
                    // New turns pinned to this lane start elsewhere for a
                    // few seconds instead of each learning it is limited.
                    state.mark_zen_lane_limited(lane.slot);
                    // The limit is per egress, so another lane answers now
                    // where this one would hold for the watcher's rotation.
                    // The limited lane stays parked for the turns behind it.
                    let limited_key = lane.gate_key.clone();
                    if lane.move_on(state, &upstream_host, "rate_limited", request_id) {
                        crate::routed::upstream_gate::gate_hold(
                            &limited_key,
                            crate::proxy::backoff_ms(state, attempt - 1),
                        );
                        drop(r);
                        drop(probe);
                        // The move is not an attempt against the budget.
                        attempt -= 1;
                        continue;
                    }
                }
                if status == reqwest::StatusCode::UNAUTHORIZED && !refreshed && is_chatgpt_auth {
                    drop(probe);
                    let Some(r) = try_codex_token_refresh(
                        state,
                        lane.client,
                        &mut headers,
                        &mut refreshed,
                        r,
                    )
                    .await
                    else {
                        continue;
                    };
                    break r;
                }
                if (status.as_u16() == 429 || status.is_server_error()) && attempt < max_attempts {
                    match backoff_retryable_status(
                        state,
                        r,
                        attempt,
                        max_attempts,
                        max_delay_ms,
                        upstream_url,
                        &lane.gate_key,
                        request_id,
                        session_key,
                        hold_zen_429,
                    )
                    .await
                    {
                        StatusRetry::Waited => continue,
                        StatusRetry::Break(r) => {
                            slow_probe = probe;
                            break r;
                        }
                    }
                }
                // Zen rate-limit hold: the fast budget above spent itself
                // (the 3-attempt default is ~3s) on a Zen 429, and returning
                // it kills the turn before the watcher can rotate. Hand the
                // turn to the hold: it sleeps in capped backoff slices and
                // re-sends, and the loop breaks with the hold's answer —
                // recovered, or the last still-429 (whose error-arm log
                // line re-arms the watcher).
                // 413 replay-strip: the replay prefix pins the outbound body at
                // the session maximum, so a body the gateway refuses is retried
                // once with the cached head dropped. The tail keeps its order
                // and content, so the turn reads as a continuation that cache-
                // misses the head — not a new turn. Any error arm downstream
                // still books the outcome once.
                if status.as_u16() == 413 && prepared_replay_applies(&body) {
                    drop(r);
                    drop(probe);
                    return try_replay_stripped_resend(
                        state,
                        lane.client,
                        upstream_url,
                        &headers,
                        &body,
                        attempt,
                        request_id,
                        session_key,
                    )
                    .await
                    .map(|mut send| {
                        send.resp = crate::proxy::attach_egress_guard(send.resp, lane.guard);
                        send
                    });
                }
                if status.as_u16() == 429 && hold_zen_429 {
                    drop(r);
                    match try_zen_hold(
                        state,
                        lane.client,
                        lane.slot,
                        &mut lane.guard,
                        upstream_url,
                        &mut headers,
                        &body,
                        &mut attempt,
                        &mut zen_slot,
                        request_id,
                    )
                    .await
                    {
                        Ok(r) => {
                            slow_probe = probe;
                            break r;
                        }
                        Err(resp) => return Err(resp),
                    }
                }
                if is_zen
                    && is_provider_overload(status)
                    && hold_for_overload(
                        state,
                        &mut lane,
                        &mut zen_slot,
                        &mut overload_hold,
                        status,
                        &mut attempt,
                        request_id,
                    )
                    .await
                {
                    drop(r);
                    drop(probe);
                    continue;
                }
                slow_probe = probe;
                break r;
            }
            Err(e) => {
                log_send_failed(
                    state,
                    &e,
                    request_id,
                    &upstream_host,
                    attempt_started,
                    attempt,
                    (lane.slot, lane.id),
                );
                drop(probe);
                if is_zen
                    && recover_zen_send(
                        state,
                        &mut lane,
                        &mut transport_hold,
                        &e,
                        &mut attempt,
                        max_attempts,
                        &upstream_host,
                        request_id,
                    )
                    .await
                {
                    continue;
                }
                // Same filter the Claude path uses: a decode or builder error
                // is not transient and gets no retry, only the transport-level
                // ones do.
                match handle_transport_error(
                    state,
                    e,
                    attempt,
                    max_attempts,
                    upstream_url,
                    request_id,
                )
                .await
                {
                    TransportOutcome::Retry => continue,
                    TransportOutcome::Fail(resp) => return Err(resp),
                }
            }
        }
    };
    log_zen_turn_failed_over(is_zen, &lane, turn_started, attempt, request_id);
    Ok(UpstreamSend {
        resp: crate::proxy::attach_egress_guard(upstream_resp, lane.guard),
        headers,
        attempts: attempt,
        egress_slot: is_zen.then_some(lane.slot),
        slow_probe,
        retried_without_replay: None,
    })
}

/// A Zen lane that answered ends its run of 429s, so the next one starts the
/// pass-over at its shortest again.
fn note_lane_answered(state: &AppState, is_zen: bool, status: reqwest::StatusCode, slot: usize) {
    if is_zen && status.is_success() {
        state.mark_zen_lane_answered(slot);
    }
}

/// One line per Zen turn that changed lane: how long passed before the
/// answer's headers arrived, moves and gate waits included.
fn log_zen_turn_failed_over(
    is_zen: bool,
    lane: &Lane<'_>,
    turn_started: std::time::Instant,
    attempts: u32,
    request_id: &str,
) {
    if !is_zen || lane.failovers == 0 {
        return;
    }
    tracing::info!(
        event = "zen_turn_failed_over",
        request_id = %request_id,
        final_slot = lane.slot,
        failovers = lane.failovers,
        attempts,
        wait_ms = turn_started.elapsed().as_secs_f64() * 1000.0,
        "Zen turn answered after changing lane"
    );
}

/// The Zen lane a send is on, and what the turn has tried since its last
/// pause. `guard` counts the turn against the lane until the last byte of the
/// answer (it rides in the response body) — except while the turn is parked,
/// which is waiting on that lane's rotation and must not block its drain.
struct Lane<'a> {
    client: &'a reqwest::Client,
    slot: usize,
    id: &'a str,
    guard: Option<crate::proxy::EgressInflightGuard>,
    gate_key: String,
    tried: Vec<usize>,
    failovers: u32,
}

impl<'a> Lane<'a> {
    fn new((client, slot, id, guard): crate::proxy::ZenEgressSelection<'a>, host: &str) -> Self {
        Self {
            client,
            slot,
            id,
            guard,
            gate_key: format!("{host}#{id}"),
            tried: vec![slot],
            failovers: 0,
        }
    }

    /// Move to another lane when the turn may still move and one is open.
    fn move_on(&mut self, state: &'a AppState, host: &str, reason: &str, request_id: &str) -> bool {
        if self.failovers >= MAX_LANE_FAILOVERS {
            return false;
        }
        let Some(next) = switch_lane(state, self.slot, &mut self.tried, reason, request_id) else {
            return false;
        };
        self.failovers += 1;
        (self.client, self.slot, self.id, self.guard) = next;
        self.gate_key = format!("{host}#{}", self.id);
        true
    }
}

/// After a failed send on a Zen lane: `true` when the turn moved to another
/// lane, or paused and started a fresh round, and should send again.
#[allow(clippy::too_many_arguments)]
async fn recover_zen_send<'a>(
    state: &'a AppState,
    lane: &mut Lane<'a>,
    hold: &mut Option<HoldClock>,
    e: &reqwest::Error,
    attempt: &mut u32,
    max_attempts: u32,
    host: &str,
    request_id: &str,
) -> bool {
    if e.is_connect() {
        state.mark_zen_lane_unhealthy(lane.slot);
    }
    // A connect that failed sent nothing, so the turn can go to another lane
    // with no wait. The backoff in `handle_transport_error` only applies once
    // the lanes are out.
    if crate::proxy::is_retryable_transport_error(e)
        && lane.move_on(state, host, transport_error_kind(e), request_id)
    {
        *attempt -= 1;
        return true;
    }
    // Every lane it tried failed to connect: pause and start over rather than
    // return the 503 that ends an agent.
    if !(e.is_connect() && *attempt >= max_attempts) {
        return false;
    }
    let hold = hold.get_or_insert_with(HoldClock::start);
    let Some(pause) = hold.next_pause(
        state.config.retry_zen_transport_hold_ms,
        TRANSPORT_HOLD_PAUSE_CAP_MS,
        state,
    ) else {
        return false;
    };
    tracing::warn!(
        event = "zen_transport_hold",
        pause_ms = pause.as_millis() as u64,
        held_ms = hold.started.elapsed().as_millis() as u64,
        round = hold.rounds,
        request_id = %request_id,
        "every tried Zen lane failed to connect; pausing before another round"
    );
    lane.guard.take();
    tokio::time::sleep(pause).await;
    lane.tried = vec![lane.slot];
    lane.failovers = 0;
    *attempt = 0;
    if !lane.move_on(state, host, "hold_round", request_id) {
        lane.guard = state.acquire_zen_egress(lane.slot).ok().flatten();
    }
    true
}

/// Lane moves a turn may make before it backs off. Ten lanes, and a bad one
/// or two at a time, so three moves reach a working one.
const MAX_LANE_FAILOVERS: u32 = 3;

/// Longest single pause while every lane the turn tried is failing.
const TRANSPORT_HOLD_PAUSE_CAP_MS: u64 = 5_000;

/// Longest single pause while Zen's backend answers 5xx. Longer than the lane
/// pause: every held turn re-sends its whole body, and an overloaded backend
/// is not helped by ten agents doing that every five seconds.
const OVERLOAD_HOLD_PAUSE_CAP_MS: u64 = 15_000;

/// The statuses Zen answers while its model backend is short of capacity.
fn is_provider_overload(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 500 | 502 | 503 | 504)
}

/// A Zen turn waiting out a stretch in which it cannot be served.
struct HoldClock {
    started: std::time::Instant,
    rounds: u32,
}

impl HoldClock {
    fn start() -> Self {
        Self {
            started: std::time::Instant::now(),
            rounds: 0,
        }
    }

    /// How long to pause before the next round, or `None` once `budget_ms` is
    /// spent.
    fn next_pause(
        &mut self,
        budget_ms: u32,
        cap_ms: u64,
        state: &AppState,
    ) -> Option<std::time::Duration> {
        let left = std::time::Duration::from_millis(budget_ms.into())
            .checked_sub(self.started.elapsed())
            .filter(|d| !d.is_zero())?;
        let backoff = crate::proxy::backoff_ms(state, self.rounds).min(cap_ms);
        self.rounds += 1;
        Some(std::time::Duration::from_millis(backoff).min(left))
    }
}

/// The fast attempts are spent and Zen still answers 5xx: pause and go round
/// again rather than return the error that ends an agent. `true` means the
/// caller re-sends. The lane's count and the global slot are given back for the
/// pause, as in the 429 hold, so a parked turn blocks neither a rotation's
/// drain nor the turns behind it.
async fn hold_for_overload(
    state: &AppState,
    lane: &mut Lane<'_>,
    zen_slot: &mut Option<crate::routed::upstream_gate::ZenSlot>,
    hold: &mut Option<HoldClock>,
    status: reqwest::StatusCode,
    attempt: &mut u32,
    request_id: &str,
) -> bool {
    let (max_attempts, _) = retry_bounds(state);
    if *attempt < max_attempts {
        return false;
    }
    let hold = hold.get_or_insert_with(HoldClock::start);
    let Some(pause) = hold.next_pause(
        state.config.retry_zen_overload_hold_ms,
        OVERLOAD_HOLD_PAUSE_CAP_MS,
        state,
    ) else {
        return false;
    };
    tracing::warn!(
        event = "zen_overload_hold",
        status = status.as_u16(),
        pause_ms = pause.as_millis() as u64,
        held_ms = hold.started.elapsed().as_millis() as u64,
        round = hold.rounds,
        egress_slot = lane.slot,
        request_id = %request_id,
        "Zen's backend is overloaded; pausing before another round"
    );
    lane.guard.take();
    zen_slot.take();
    tokio::time::sleep(pause).await;
    lane.guard = state.acquire_zen_egress(lane.slot).ok().flatten();
    *attempt = 0;
    true
}

pub(super) enum BlobRetry {
    /// The body to send again, without the refused blobs.
    Resend(Bytes),
    /// Nothing to retry: the response as it came.
    Pass(reqwest::Response),
}

/// Reads a Zen 400 to see whether it refused a reasoning blob. The response
/// comes back with the same status, headers and body when there is nothing to
/// resend, so an unrelated 400 reaches the client untouched.
pub(super) async fn resend_without_refused_blobs(
    state: &AppState,
    first_try: bool,
    r: reqwest::Response,
    body: &Bytes,
    (egress_slot, request_id): (usize, &str),
) -> BlobRetry {
    use crate::routed::reasoning_blobs::{drop_all_remembering, is_refusal};
    if !first_try
        || !state.config.zen_reasoning_replay
        || r.status() != reqwest::StatusCode::BAD_REQUEST
    {
        return BlobRetry::Pass(r);
    }
    let (status, headers) = (r.status(), r.headers().clone());
    let text = r.bytes().await.unwrap_or_default();
    if is_refusal(&text)
        && let Some(clean) = drop_all_remembering(body)
    {
        tracing::warn!(
            event = "zen_reasoning_blobs_dropped",
            egress_slot,
            request_id = %request_id,
            "Zen refused the replayed reasoning; resending without it"
        );
        return BlobRetry::Resend(clean);
    }
    let mut rebuilt = http::Response::new(text);
    *rebuilt.status_mut() = status;
    *rebuilt.headers_mut() = headers;
    BlobRetry::Pass(reqwest::Response::from(rebuilt))
}

/// Take another lane for a Zen turn, and log the move.
fn switch_lane<'a>(
    state: &'a AppState,
    from_slot: usize,
    tried_slots: &mut Vec<usize>,
    reason: &str,
    request_id: &str,
) -> Option<crate::proxy::ZenEgressSelection<'a>> {
    let next = state.zen_failover(from_slot, tried_slots)?;
    tried_slots.push(next.1);
    tracing::warn!(
        event = "zen_egress_failover",
        reason,
        from_slot,
        to_slot = next.1,
        to_egress_id = next.2,
        request_id = %request_id,
        "moving the turn to another Zen lane"
    );
    Some(next)
}

/// The client to send on. A Zen turn gets its lane's sticky egress; one whose
/// egress is rotating is refused with a transient error the client retries.
#[allow(clippy::result_large_err)]
fn select_upstream_client<'a>(
    state: &'a AppState,
    lane_key: Option<&str>,
    request_id: &str,
    is_zen: bool,
) -> Result<crate::proxy::ZenEgressSelection<'a>, Response> {
    if !is_zen {
        return Ok((&state.client, 0, state.default_egress_id.as_str(), None));
    }
    state.zen_client_for_lane(lane_key).map_err(|egress_id| {
        tracing::debug!(
            event = "zen_egress_maintenance_reject",
            egress_id,
            request_id = %request_id,
            "rejecting request while its provider egress is rotating"
        );
        crate::error::transient_response(
            "the selected Zen egress is rotating; retry this turn shortly".to_string(),
        )
    })
}

fn log_zen_egress_selected(
    egress_id: &str,
    egress_slot: usize,
    lane_key: Option<&str>,
    request_id: &str,
) {
    tracing::debug!(
        event = "zen_egress_selected",
        egress_id,
        egress_slot,
        lane_key_hash = %lane_key
            .map(crate::cache_stabilization::drift_detector::session_key_log_prefix)
            .unwrap_or_default(),
        request_id = %request_id,
        "selected sticky provider egress for routed stream lane"
    );
}

fn log_response_headers(
    state: &AppState,
    r: &reqwest::Response,
    request_id: &str,
    upstream_host: &str,
    attempt_started: std::time::Instant,
    attempt: u32,
    egress_slot: usize,
) {
    tracing::info!(
        target: "headroom.proxy",
        event = "routed_upstream_response_headers",
        request_id = %request_id,
        // Only a Zen lane has a real slot; other hosts read 0.
        egress_slot,
        upstream_host = %upstream_host,
        upstream_wait_ms = attempt_started.elapsed().as_secs_f64() * 1000.0,
        configured_http_proxy = state.config.http_proxy.is_some(),
        upstream_peer = ?r.remote_addr(),
        upstream_http_version = ?r.version(),
        upstream_status = r.status().as_u16(),
        attempt,
        "routed upstream response headers became available"
    );
}

fn log_zen_rate_limited(
    egress_id: &str,
    egress_slot: usize,
    status: reqwest::StatusCode,
    request_id: &str,
) {
    tracing::warn!(
        event = "zen_egress_rate_limited",
        egress_id,
        egress_slot,
        status = status.as_u16(),
        request_id = %request_id,
        "Zen rate limit observed on this provider egress"
    );
}

fn log_send_failed(
    state: &AppState,
    e: &reqwest::Error,
    request_id: &str,
    upstream_host: &str,
    attempt_started: std::time::Instant,
    attempt: u32,
    (egress_slot, egress_id): (usize, &str),
) {
    tracing::warn!(
        target: "headroom.proxy",
        event = "routed_upstream_send_failed",
        egress_slot,
        egress_id,
        request_id = %request_id,
        upstream_host = %upstream_host,
        upstream_wait_ms = attempt_started.elapsed().as_secs_f64() * 1000.0,
        configured_http_proxy = state.config.http_proxy.is_some(),
        error_kind = transport_error_kind(e),
        attempt,
        "routed upstream send failed"
    );
}

/// Retry bounds from the same config the Claude path uses, so
/// `--retry-max-attempts` and the backoff window mean one thing across both
/// paths. The 401-refresh is codex-specific and sits outside the budget:
/// it is a credential fix, not a transient failure, and always gets its one
/// shot regardless of how retries are configured.
/// Extracted from `send_with_retry` without behavior change.
fn retry_bounds(state: &AppState) -> (u32, u64) {
    let max_attempts = if state.config.retry_enabled {
        state.config.retry_max_attempts.max(1)
    } else {
        1
    };
    (max_attempts, state.config.retry_max_delay_ms)
}

/// Shared 429 gate: a recent 429 parks only this upstream egress until
/// now+backoff, so turns behind a known-limited egress wait instead of
/// re-colliding while independent egresses keep going. Capped at
/// `retry_max_delay_ms`; the request is untouched.
/// Extracted from `send_with_retry` without behavior change.
async fn wait_behind_parked_host(
    upstream_url: &str,
    egress_gate_key: &str,
    max_delay_ms: u64,
    request_id: &str,
) {
    if let Some(host) = crate::routed::upstream_gate::upstream_host(upstream_url) {
        let wait_ms = crate::routed::upstream_gate::gate_wait_ms(egress_gate_key).min(max_delay_ms);
        if wait_ms > 0 {
            tracing::warn!(
                event = "upstream_backoff_gate_wait",
                upstream = %host,
                wait_ms,
                request_id = %request_id,
                "upstream is parked by a recent 429; waiting behind it instead of re-colliding"
            );
            tokio::time::sleep(std::time::Duration::from_millis(wait_ms)).await;
        }
    }
}

/// One-shot Codex OAuth refresh outside the retry budget. Returns `None`
/// when the token was refreshed (caller updates headers and re-sends), or
/// `Some(r)` to break the loop with the 401 when no refresh applied.
/// Extracted from `send_with_retry` without behavior change.
async fn try_codex_token_refresh(
    state: &AppState,
    client: &reqwest::Client,
    headers: &mut HeaderMap,
    refreshed: &mut bool,
    r: reqwest::Response,
) -> Option<reqwest::Response> {
    if let Some(auth_file) = state.config.codex_auth_file.as_deref()
        && let Some(token) = refresh_codex_token(client, auth_file).await
    {
        if let Ok(val) = http::HeaderValue::from_str(&format!("Bearer {token}")) {
            headers.insert(http::header::AUTHORIZATION, val);
        }
        *refreshed = true;
        return None;
    }
    Some(r)
}

/// What the 429/5xx backoff arm decided: the turn slept and must re-send,
/// or the loop breaks with this response.
/// Extracted from `send_with_retry` without behavior change.
enum StatusRetry {
    Waited,
    Break(reqwest::Response),
}

/// Backoff on a retryable 429/5xx inside the attempt budget: honor
/// Retry-After (except the Zen-owned 429, which belongs to the hold), clamp
/// to the cap, park the host for parallel turns, sleep. Breaks with the
/// response when Retry-After exceeds the cap — unless the Zen hold owns it.
/// Extracted from `send_with_retry` without behavior change.
#[allow(clippy::too_many_arguments)]
async fn backoff_retryable_status(
    state: &AppState,
    r: reqwest::Response,
    attempt: u32,
    max_attempts: u32,
    max_delay_ms: u64,
    upstream_url: &str,
    egress_gate_key: &str,
    request_id: &str,
    session_key: Option<&str>,
    hold_zen_429: bool,
) -> StatusRetry {
    let status = r.status();
    // Upstream explicitly refuses the retry (#3992 half): `x-should-retry:
    // false` means no same-key wait outlasts the window, so break at once
    // instead of sleeping through the backoff for the same error. Checked
    // before the Zen carve-out — an explicit refusal owns even the hold.
    // A spent plan quota (marked by `usage_limit::screen`) is the same
    // refusal, read from the body instead of a header.
    if headroom_core::retry::upstream_refuses_retry(r.headers(), status.as_u16())
        || crate::routed::usage_limit::is_marked(&r)
    {
        tracing::warn!(
            event = "routed_retry_refused",
            status = status.as_u16(),
            attempt,
            max_attempts,
            request_id = %request_id,
            session_key_hash = %session_key.map(crate::cache_stabilization::drift_detector::session_key_log_prefix).unwrap_or_default(),
            "upstream refused the retry (x-should-retry: false or a spent quota); returning the response without retry"
        );
        return StatusRetry::Break(r);
    }
    let retry_after_uncapped = r
        .headers()
        .get(http::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(headroom_core::retry::retry_after_ms_uncapped);
    // A Zen 429 belongs to the hold below, which re-probes
    // until `retry_zen_hold_budget_ms`. Breaking out here on
    // a long Retry-After skipped the hold entirely, and Zen's
    // header is a constant (~53568, read as 14.9h) that keeps
    // its value while the route serves other turns fine.
    let zen_hold_owns_this = hold_zen_429 && status.as_u16() == 429;
    if !zen_hold_owns_this && retry_after_uncapped.is_some_and(|delay| delay > max_delay_ms as f64)
    {
        tracing::warn!(
            event = "routed_retry_after_exceeds_cap",
            status = status.as_u16(),
            attempt,
            max_attempts,
            retry_after_ms = retry_after_uncapped.unwrap_or_default(),
            retry_max_delay_ms = max_delay_ms,
            request_id = %request_id,
            session_key_hash = %session_key.map(crate::cache_stabilization::drift_detector::session_key_log_prefix).unwrap_or_default(),
            "upstream Retry-After exceeds the internal wait cap; returning the response without an early retry"
        );
        return StatusRetry::Break(r);
    }
    let (delay_source, backoff) = routed_retry_backoff(
        state,
        attempt,
        max_delay_ms,
        retry_after_uncapped,
        zen_hold_owns_this,
    );
    tracing::warn!(
        event = "routed_upstream_retry",
        status = status.as_u16(),
        attempt,
        backoff_ms = backoff.as_millis() as u64,
        retry_after_header = r.headers().contains_key(http::header::RETRY_AFTER),
        delay_source,
        retry_after_clamped = false,
        request_id = %request_id,
        session_key_hash = %session_key.map(crate::cache_stabilization::drift_detector::session_key_log_prefix).unwrap_or_default(),
        "retrying transient upstream error"
    );
    crate::observability::record_upstream_retry(
        "routed",
        crate::observability::retry_reason::from_status(status.as_u16()),
    );
    park_egress(upstream_url, egress_gate_key, backoff);
    tokio::time::sleep(backoff).await;
    StatusRetry::Waited
}

/// Share the pain only within this egress: parallel turns behind the
/// same limited IP wait together, while other egresses remain independent.
fn park_egress(upstream_url: &str, egress_gate_key: &str, backoff: std::time::Duration) {
    if crate::routed::upstream_gate::upstream_host(upstream_url).is_some() {
        crate::routed::upstream_gate::gate_hold(
            egress_gate_key,
            backoff.as_millis().min(u64::MAX as u128) as u64,
        );
    }
}

/// Where this attempt's delay came from (`header` or `backoff`) and the
/// clamped sleep before the next attempt.
fn routed_retry_backoff(
    state: &AppState,
    attempt: u32,
    max_delay_ms: u64,
    retry_after_uncapped: Option<f64>,
    zen_hold_owns_this: bool,
) -> (&'static str, std::time::Duration) {
    // Same reason as `zen_hold_owns_this` in the caller: a Zen
    // Retry-After past the cap is not a
    // wait, so it must not stretch the fast loop's ~1s slices
    // into cap-length sleeps before the hold takes over.
    let retry_after = match retry_after_uncapped {
        Some(delay) if zen_hold_owns_this && delay > max_delay_ms as f64 => None,
        other => other,
    };
    // Shared selection (C5); the outer min to the cap below
    // stays here — this loop clamps, `forward_http` does not.
    let backoff = std::time::Duration::from_millis(headroom_core::retry::next_delay_ms(
        retry_after,
        crate::proxy::backoff_ms(state, attempt - 1),
    ))
    .min(std::time::Duration::from_millis(max_delay_ms));
    let delay_source = if retry_after.is_some() {
        "header"
    } else {
        "backoff"
    };
    (delay_source, backoff)
}

/// 413 replay-strip: the replay prefix pins the outbound body at the session
/// maximum, so a body the gateway refuses is retried once with the cached
/// head dropped. Caller checked `prepared_replay_applies`; the tail keeps its
/// order and content, so the turn reads as a continuation that cache-misses
/// the head — not a new turn.
/// Extracted from `send_with_retry` without behavior change.
#[allow(clippy::too_many_arguments)]
async fn try_replay_stripped_resend(
    state: &AppState,
    client: &reqwest::Client,
    upstream_url: &str,
    headers: &HeaderMap,
    body: &Bytes,
    attempt: u32,
    request_id: &str,
    session_key: Option<&str>,
) -> Result<UpstreamSend, Response> {
    let upstream_host = crate::routed::upstream_gate::upstream_host(upstream_url)
        .unwrap_or_else(|| "unknown".to_string());
    let stripped = strip_replay_prefix(body);
    let attempt_started = std::time::Instant::now();
    let slow_probe = url::Url::parse(upstream_url).ok().and_then(|url| {
        crate::upstream_route_probe::SlowUpstreamProbe::arm(
            client.clone(),
            &url,
            request_id,
            state.config.http_proxy.is_some(),
        )
    });
    match client
        .post(upstream_url)
        .headers(headers.clone())
        .body(stripped.clone())
        .send()
        .await
    {
        Ok(r) => {
            tracing::info!(
                target: "headroom.proxy",
                event = "routed_upstream_response_headers",
                request_id = %request_id,
                upstream_host = %upstream_host,
                upstream_wait_ms = attempt_started.elapsed().as_secs_f64() * 1000.0,
                configured_http_proxy = state.config.http_proxy.is_some(),
                upstream_peer = ?r.remote_addr(),
                upstream_http_version = ?r.version(),
                upstream_status = r.status().as_u16(),
                attempt = attempt + 1,
                "routed upstream response headers became available after replay retry"
            );
            tracing::warn!(
                event = "routed_413_replay_stripped",
                request_id = %request_id,
                session_key_hash = %session_key.map(crate::cache_stabilization::drift_detector::session_key_log_prefix).unwrap_or_default(),
                stripped_bytes = stripped.len() as u64,
                stripped_status = r.status().as_u16(),
                "upstream refused the replay-pinned body; retried once without the replay prefix"
            );
            Ok(UpstreamSend {
                resp: r,
                headers: headers.clone(),
                attempts: attempt + 1,
                egress_slot: None,
                retried_without_replay: Some(stripped.len() as u64),
                slow_probe,
            })
        }
        Err(e) => {
            tracing::warn!(
                event = "routed_upstream_error",
                error = %e,
                error_kind = transport_error_kind(&e),
                cause_chain = %transport_error_chain(&e),
                attempts = attempt + 1,
                upstream_host = %upstream_host,
                request_id = %request_id,
                "routed upstream connection failed after replay-prefix retry"
            );
            Err(transport_failure_response(&e))
        }
    }
}

/// Zen rate-limit hold: the fast budget spent itself on a Zen 429, and
/// returning it kills the turn before the watcher can rotate. Hands the
/// turn to the hold and applies its answer to the caller's headers/attempt.
/// Returns the response to break the loop with, or the 502 to fail with.
/// Extracted from `send_with_retry` without behavior change.
#[allow(clippy::too_many_arguments)]
async fn try_zen_hold(
    state: &AppState,
    client: &reqwest::Client,
    egress_slot: usize,
    egress_guard: &mut Option<crate::proxy::EgressInflightGuard>,
    upstream_url: &str,
    headers: &mut HeaderMap,
    body: &Bytes,
    attempt: &mut u32,
    zen_slot: &mut Option<crate::routed::upstream_gate::ZenSlot>,
    request_id: &str,
) -> Result<reqwest::Response, Response> {
    // A hold sleeps for up to the hold budget (187 s seen
    // 2026-09-14) with nothing in flight. Holding the Zen
    // slot through it pinned every slot behind 429s, so the
    // 1,152 over-cap turns that day each waited the full
    // 30 s and then went without one anyway. Give it back;
    // the per-egress gate already staggers arrivals behind
    // the same egress-specific 429.
    zen_slot.take();
    // Same for the egress count: a parked turn is waiting on this egress's
    // rotation, so it must not hold the drain. Each probe re-takes it.
    egress_guard.take();
    let upstream_host = crate::routed::upstream_gate::upstream_host(upstream_url)
        .unwrap_or_else(|| "unknown".to_string());
    match crate::routed::zen_hold::hold_for_rotation(
        state,
        client,
        egress_slot,
        upstream_url,
        headers.clone(),
        body.clone(),
        *attempt,
        request_id,
    )
    .await
    {
        Some(held) => {
            *headers = held.headers;
            *attempt = held.attempts_made;
            Ok(held.resp)
        }
        // The hold declined (non-retryable error inside):
        // the fast loop's last 429 is already dropped, so
        // re-send once for the honest answer rather than
        // inventing a status.
        None => {
            let guard = state.acquire_zen_egress(egress_slot).map_err(|_| {
                crate::error::transient_response(
                    "the selected Zen egress is rotating; retry this turn shortly".to_string(),
                )
            })?;
            match client
                .post(upstream_url)
                .headers(headers.clone())
                .body(body.clone())
                .send()
                .await
            {
                Ok(r) => Ok(crate::proxy::attach_egress_guard(r, guard)),
                Err(e) => {
                    tracing::warn!(
                        event = "routed_upstream_error",
                        error = %e,
                        error_kind = transport_error_kind(&e),
                        cause_chain = %transport_error_chain(&e),
                        attempts = *attempt + 1,
                        upstream_host = %upstream_host,
                        request_id = %request_id,
                        "routed upstream connection failed after Zen rate-limit hold"
                    );
                    Err(transport_failure_response(&e))
                }
            }
        }
    }
}

/// The client's answer to a re-send that failed in transport. A transient
/// error gets 503 + Retry-After; one after the request went out (a TLS
/// record error) gets a bare 502, so the client does not re-send a POST the
/// provider may have seen. Generic bodies: the detail is in the caller's
/// warn and must not reach the client (same redaction as `crate::error`).
fn transport_failure_response(e: &reqwest::Error) -> Response {
    if crate::proxy::is_retryable_transport_error(e) {
        return crate::error::transient_response("upstream transient error".to_string());
    }
    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .body(Body::from("upstream request failed"))
        .expect("static response")
}

/// What the transport-error arm decided: sleep and re-send, or fail now.
/// Extracted from `send_with_retry` without behavior change.
enum TransportOutcome {
    Retry,
    Fail(Response),
}

/// Transport-error arm with the same filter the Claude path uses: a decode
/// or builder error is not transient and gets no retry, only the
/// transport-level ones do. Exhaustion answers 503 + Retry-After so the
/// client retries; a non-retryable error answers a bare 502.
/// Extracted from `send_with_retry` without behavior change.
async fn handle_transport_error(
    state: &AppState,
    e: reqwest::Error,
    attempt: u32,
    max_attempts: u32,
    upstream_url: &str,
    request_id: &str,
) -> TransportOutcome {
    // This arm used to retry every error alike, which
    // spent the whole budget re-sending a request that could not
    // succeed and delayed the 502 the caller was owed.
    let is_retryable = crate::proxy::is_retryable_transport_error(&e);
    if is_retryable && attempt < max_attempts {
        // Was a hardcoded 250ms doubling with no ceiling, which
        // ignored `retry_base_delay_ms` and could outrun
        // `retry_max_delay_ms`. Same backoff as every other site now.
        let backoff =
            std::time::Duration::from_millis(crate::proxy::backoff_ms(state, attempt - 1));
        tracing::warn!(
            event = "routed_upstream_retry",
            error = %e,
            error_kind = transport_error_kind(&e),
            cause_chain = %transport_error_chain(&e),
            attempt,
            backoff_ms = backoff.as_millis() as u64,
            delay_source = "transport_backoff",
            request_id = %request_id,
            "retrying failed upstream connection"
        );
        crate::observability::record_upstream_retry(
            "routed",
            crate::observability::retry_reason::TRANSPORT,
        );
        tokio::time::sleep(backoff).await;
        return TransportOutcome::Retry;
    }
    if is_retryable {
        crate::observability::record_upstream_retry_exhausted(
            "routed",
            crate::observability::retry_reason::TRANSPORT,
        );
        tracing::warn!(
            event = "routed_upstream_error",
            error = %e,
            error_kind = transport_error_kind(&e),
            cause_chain = %transport_error_chain(&e),
            retryable = is_retryable,
            attempts = attempt,
            upstream = %upstream_url,
            "failed to connect to routed upstream"
        );
        // Transient (rotation RST, wifi flap, corpse-pool
        // first-write miss): 503 + Retry-After so the client
        // retries — the same contract `ProxyError::Upstream`
        // upholds in `crate::error`. A bare 502 here would stall
        // the session until a human nudges it. The body stays generic:
        // the transport detail is in the warn above, and must not reach
        // the client (same redaction as `crate::error`).
        return TransportOutcome::Fail(crate::error::transient_response(
            "upstream transient error".to_string(),
        ));
    }
    tracing::warn!(
        event = "routed_upstream_error",
        error = %e,
        error_kind = transport_error_kind(&e),
        cause_chain = %transport_error_chain(&e),
        retryable = is_retryable,
        attempts = attempt,
        upstream = %upstream_url,
        "failed to connect to routed upstream"
    );
    TransportOutcome::Fail(
        Response::builder()
            .status(StatusCode::BAD_GATEWAY)
            // Generic like `crate::error`'s non-transport 502: the detail is
            // in the warn above and must not reach the client.
            .body(Body::from("upstream request failed"))
            .expect("static response"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Transport exhaustion on the routed path must answer 503 + Retry-After
    /// (not a bare 502): rotation RSTs, wifi flaps, and corpse-pool misses
    /// are transient, and the client should retry instead of stalling.
    /// Single attempt so the test never sleeps in backoff. The body stays
    /// generic: the refused address must not reach the client (same
    /// redaction as `crate::error`).
    #[tokio::test]
    async fn transport_exhaustion_answers_503_with_retry_after() {
        // A just-closed port refuses with RST: fast and deterministic.
        // (Port 1 blackholes instead of refusing in some sandboxes, which
        // costs a 30s connect timeout per run.)
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let upstream: url::Url = format!("http://127.0.0.1:{port}/unreachable")
            .parse()
            .unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        let state = AppState::new(config).expect("app state");
        let err = match send_with_retry(
            &state,
            &format!("http://127.0.0.1:{port}/unreachable"),
            http::HeaderMap::new(),
            bytes::Bytes::from("{}"),
            "test-request",
            None,
            None,
            false,
            false,
            true,
        )
        .await
        {
            Ok(_) => panic!("closed port must fail"),
            Err(e) => e,
        };
        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            err.headers().get(http::header::RETRY_AFTER).unwrap(),
            "2",
            "client must be told to retry shortly"
        );
        let bytes = axum::body::to_bytes(err.into_body(), 256).await.unwrap();
        let body = String::from_utf8_lossy(&bytes).to_string();
        assert_eq!(body, "upstream transient error");
        assert!(
            !body.contains(&port.to_string()),
            "refused address must not reach the client"
        );
    }

    /// Zen hold recovers a flapping 429 at the `send_with_retry` level
    /// (`is_zen` forced — the classifier keys on the opencode.ai host,
    /// unreachable from a unit test). One fast attempt, 1ms slices, so the
    /// test holds milliseconds, not seconds.
    #[tokio::test]
    async fn zen_hold_recovers_flapping_429() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let n = hits_clone.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    wiremock::ResponseTemplate::new(429).set_body_string("rate limited")
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#)
                }
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        let state = AppState::new(config).expect("app state");
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from("{}"),
            "test-zen-hold",
            None,
            None,
            false,
            true,
            true,
        )
        .await
        .expect("hold must recover into Ok");
        assert_eq!(send.resp.status(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "one 429 then recovery");
    }

    /// 2026-10-01: a Spark turn 429'd on every lane, parked in the hold, and
    /// the hold's re-send met Zen's "not issued to this caller" 400. The hold
    /// counted any non-429 as recovered, so the 400 reached the client, which
    /// keeps the stale blobs and hit it on every turn. The hold's re-send must
    /// drop the blobs and resend, as the fast loop does.
    #[tokio::test]
    async fn zen_hold_resend_drops_a_refused_blob() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = bodies.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |req: &wiremock::Request| {
                let text = String::from_utf8_lossy(&req.body).into_owned();
                let has_blob = text.contains("encrypted_content");
                seen.lock().unwrap().push(text);
                if hits_clone.fetch_add(1, Ordering::SeqCst) == 0 {
                    wiremock::ResponseTemplate::new(429).set_body_string("rate limited")
                } else if has_blob {
                    wiremock::ResponseTemplate::new(400).set_body_string(NOT_YOURS)
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string("ok")
                }
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        config.zen_reasoning_replay = true;
        let state = AppState::new(config).expect("app state");
        let body = r#"{"input":[{"type":"reasoning","id":"rs_1","encrypted_content":"blob-hold-test","summary":[]},{"type":"message","role":"user","content":"hi"}]}"#;
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from(body),
            "test-zen-hold-blob",
            None,
            None,
            false,
            true,
            true,
        )
        .await
        .expect("hold must recover into Ok");
        assert_eq!(send.resp.status(), 200);
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 3, "429, refused blob, clean resend");
        assert!(!bodies[2].contains("encrypted_content"), "{}", bodies[2]);
        assert!(bodies[2].contains(r#""content":"hi""#));
    }

    /// A turn parked in the 429 hold gives its egress back, so the rotation
    /// drain for that egress is not waiting on the turn that waits on it.
    /// While the egress is rotating, probes are skipped rather than sent over
    /// a pooled tunnel to the old exit; once it reopens, the recovering probe
    /// re-takes the count and the stream carries it to the last byte.
    #[tokio::test]
    async fn zen_hold_releases_its_egress_and_skips_probes_while_rotating() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let pool = Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![reqwest::Client::new()],
            vec!["proxy-a".to_string()],
        ));
        let hits = Arc::new(AtomicUsize::new(0));
        let mock = wiremock::MockServer::start().await;
        {
            let hits = hits.clone();
            let pool = pool.clone();
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .respond_with(move |_: &wiremock::Request| {
                    if hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        // The watcher starts rotating this egress on its 429.
                        assert!(pool.set_maintenance("proxy-a", true));
                        wiremock::ResponseTemplate::new(429)
                    } else {
                        wiremock::ResponseTemplate::new(200).set_body_string("recovered")
                    }
                })
                .mount(&mock)
                .await;
        }
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        let mut state = AppState::new(config).expect("app state");
        state.zen_egresses = Some(pool.clone());
        let count = || state.zen_egress_in_flight()["proxy-a"].as_u64().unwrap();

        let task_state = state.clone();
        let uri = mock.uri();
        let turn = tokio::spawn(async move {
            send_with_retry(
                &task_state,
                &uri,
                HeaderMap::new(),
                Bytes::from("{}"),
                "test-zen-hold-rotating",
                None,
                Some("lane-a"),
                false,
                true,
                true,
            )
            .await
        });

        // Dozens of 1ms probe slices pass; none may reach the upstream, and
        // the parked turn must not count against the rotating egress.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "probes skipped while rotating"
        );
        assert_eq!(count(), 0, "a held turn does not block the drain");
        assert!(!turn.is_finished());

        assert!(pool.set_maintenance("proxy-a", false));
        let send = tokio::time::timeout(std::time::Duration::from_secs(5), turn)
            .await
            .expect("hold recovers once the egress reopens")
            .unwrap()
            .unwrap_or_else(|_| panic!("hold must recover into Ok"));
        assert_eq!(send.resp.status(), 200);
        assert_eq!(count(), 1, "the recovering probe carries the count");
        assert_eq!(send.resp.text().await.unwrap(), "recovered");
        assert_eq!(count(), 0);
    }

    /// A Zen 429 carrying even a within-cap Retry-After still ignores it.
    /// Zen's header is a constant, not a wait, so no value of it may guide
    /// the hold probes — only the capped backoff sets the pace.
    #[tokio::test]
    async fn zen_hold_ignores_within_cap_retry_after() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let n = hits_clone.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    wiremock::ResponseTemplate::new(429)
                        .insert_header("retry-after", "0.05")
                        .set_body_string("rate limited")
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#)
                }
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 100;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        let state = AppState::new(config).expect("app state");
        let started = std::time::Instant::now();
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from("{}"),
            "test-zen-retry-after",
            None,
            None,
            false,
            true,
            true,
        )
        .await
        .expect("hold must recover into Ok");
        assert_eq!(send.resp.status(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "one 429 then recovery");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(45),
            "the within-cap Retry-After must not guide the first hold probe"
        );
    }

    /// The default budget (0) holds through a long run of 429s instead of
    /// giving up: 40 refusals at 1ms slices would have outrun any small
    /// positive budget, and the client sees only the eventual 200.
    #[tokio::test]
    async fn zen_hold_default_budget_never_gives_up() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let n = hits_clone.fetch_add(1, Ordering::SeqCst);
                if n < 40 {
                    wiremock::ResponseTemplate::new(429)
                        .insert_header("retry-after", "12123")
                        .set_body_string("rate limited")
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#)
                }
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 0;
        let state = AppState::new(config).expect("app state");
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from("{}"),
            "test-zen-hold-unbounded",
            None,
            None,
            false,
            true,
            true,
        )
        .await
        .expect("hold must recover into Ok");
        assert_eq!(send.resp.status(), 200, "the 429 never reaches the caller");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            41,
            "forty refusals then recovery"
        );
    }

    /// A turn the router moved onto Zen skips the hold, even with the
    /// unbounded default: the 429 goes back so the handler can re-send on
    /// the client's model. Held, WebFetch hung on 2026-11-06 behind a Zen
    /// limit with a 14h Retry-After.
    #[tokio::test]
    async fn zen_hold_skipped_for_router_moved_turn() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                wiremock::ResponseTemplate::new(429)
                    .insert_header("retry-after", "53568")
                    .set_body_string("rate limited")
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 3;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 0;
        let state = AppState::new(config).expect("app state");
        let send = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            send_with_retry(
                &state,
                &mock.uri(),
                HeaderMap::new(),
                Bytes::from("{}"),
                "test-zen-rerouted-no-hold",
                None,
                None,
                false,
                true,
                false,
            ),
        )
        .await
        .expect("a rerouted turn must not be held")
        .expect("the 429 comes back as a response");
        assert_eq!(send.resp.status(), 429);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "Retry-After past the cap returns at once"
        );
    }

    /// A Zen 429 carrying a Retry-After far past the cap still reaches the
    /// hold. Zen sends ~53568 (14.9h read as seconds) as a constant while the
    /// route keeps serving, so the header must not short-circuit the hold —
    /// that is what killed subagent turns on 2026-09-14.
    #[tokio::test]
    async fn zen_hold_ignores_retry_after_past_the_cap() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                let n = hits_clone.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    wiremock::ResponseTemplate::new(429)
                        .insert_header("retry-after", "53568")
                        .set_body_string("rate limited")
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#)
                }
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        let state = AppState::new(config).expect("app state");
        let started = std::time::Instant::now();
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from("{}"),
            "test-zen-long-retry-after",
            None,
            None,
            false,
            true,
            true,
        )
        .await
        .expect("hold must recover into Ok");
        assert_eq!(send.resp.status(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 3, "two 429s then recovery");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the header must not stretch the waits either"
        );
    }

    /// A Zen upstream that never recovers must still terminate: the hold
    /// gives up once `retry_zen_hold_budget_ms` elapses and returns the
    /// still-429 response rather than looping forever or firing an
    /// unbounded number of re-POSTs. This is the volume guard for the
    /// worst case — a rotation that never lands a fresh exit within budget.
    #[tokio::test]
    async fn zen_hold_gives_up_after_budget_when_never_recovering() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                wiremock::ResponseTemplate::new(429).set_body_string("rate limited")
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 50;
        let state = AppState::new(config).expect("app state");
        let started = std::time::Instant::now();
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from("{}"),
            "test-zen-hold-exhaust",
            None,
            None,
            false,
            true,
            true,
        )
        .await
        .expect("still-429 flows through as an Ok response, not an Err");
        assert_eq!(send.resp.status(), 429, "budget spent, still limited");
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "must give up near the budget, not hang: took {elapsed:?}"
        );
        let hit_count = hits.load(Ordering::SeqCst);
        assert!(
            (1..100).contains(&hit_count),
            "bounded by the budget and the 1ms-floor slice, not a tight loop: {hit_count} hits"
        );
    }

    /// Non-zen upstreams keep honoring a long Retry-After: no hold owns them,
    /// so the response goes back without burning the retry budget.
    #[tokio::test]
    async fn non_zen_upstream_honors_long_retry_after() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(429)
                    .insert_header("retry-after", "53568")
                    .set_body_string("rate limited"),
            )
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 3;
        config.retry_base_delay_ms = 1;
        config.retry_max_delay_ms = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        let state = AppState::new(config).expect("app state");
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from("{}"),
            "test-non-zen-long-retry-after",
            None,
            None,
            false,
            false,
            true,
        )
        .await
        .expect("429 comes back as Ok");
        assert_eq!(send.resp.status(), 429);
        assert_eq!(send.attempts, 1, "no early retry against a long window");
    }

    /// Non-zen upstreams never enter the hold: the honest 429 passes
    /// through even with the hold enabled and budget to spare.
    #[tokio::test]
    async fn non_zen_upstream_skips_hold() {
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(wiremock::ResponseTemplate::new(429).set_body_string("rate limited"))
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        let state = AppState::new(config).expect("app state");
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from("{}"),
            "test-no-hold",
            None,
            None,
            false,
            false,
            true,
        )
        .await
        .expect("passthrough is still Ok");
        assert_eq!(send.resp.status(), 429);
    }

    /// A 413 on a replay-pinned body retries once with the cached prefix
    /// stripped: the mock answers 413 to the pinned body and 200 to the
    /// smaller one. The reported bytes are the retried body's, and the gate
    /// fires exactly once even with budget to spare.
    #[tokio::test]
    async fn replay_strip_retries_413_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |req: &wiremock::Request| {
                let n = hits_clone.fetch_add(1, Ordering::SeqCst);
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
                let pinned = body
                    .get("messages")
                    .or_else(|| body.get("input"))
                    .and_then(|m| m.as_array())
                    .is_some_and(|a| a.len() > 1);
                if n == 0 {
                    assert!(pinned, "first attempt carries the replay prefix");
                    wiremock::ResponseTemplate::new(413).set_body_string("too large")
                } else {
                    assert!(!pinned, "retry arrives without the replay prefix");
                    wiremock::ResponseTemplate::new(200).set_body_string(r#"{"ok":true}"#)
                }
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.prefix_replay = true;
        assert_eq!(
            config.retry_max_attempts, 3,
            "regression must exercise the default retry budget"
        );
        let state = AppState::new(config).expect("app state");
        // Translated wire shape: no Anthropic `cache_control` markers survive
        // translation, so the pinned body is a two-entry transcript and the
        // retry must arrive as its one-entry tail.
        let pinned = Bytes::from(
            r#"{"model":"m","input":[{"type":"message","role":"user","content":"cached head"},{"type":"message","role":"user","content":"fresh tail"}]}"#,
        );
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            pinned.clone(),
            "test-413-strip",
            None,
            None,
            false,
            false,
            true,
        )
        .await
        .expect("strip retry must recover into Ok");
        assert_eq!(send.resp.status(), 200);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "one 413 then the stripped retry"
        );
        let stripped = send
            .retried_without_replay
            .expect("retry reports the stripped byte count");
        assert!(
            stripped < pinned.len() as u64,
            "stripped body is smaller than the refused one"
        );
    }

    /// A 413 with no replay evidence is not retried: re-sending the identical
    /// body can only be refused again, so the single attempt flows through to
    /// the measured error arm.
    #[tokio::test]
    async fn plain_413_without_replay_is_not_retried() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                wiremock::ResponseTemplate::new(413).set_body_string("too large")
            })
            .mount(&mock)
            .await;
        let upstream: url::Url = mock.uri().parse().unwrap();
        let mut config = crate::config::Config::for_test(upstream);
        config.retry_enabled = true;
        config.retry_max_attempts = 1;
        config.prefix_replay = true;
        let state = AppState::new(config).expect("app state");
        let send = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from(r#"{"model":"m","messages":[{"role":"user","content":"fresh"}]}"#),
            "test-413-plain",
            None,
            None,
            false,
            false,
            true,
        )
        .await
        .expect("plain 413 still returns Ok with the refusal");
        assert_eq!(send.resp.status(), 413);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "no pointless re-send");
        assert_eq!(send.retried_without_replay, None);
    }

    /// A client whose relay refuses connections at once: a port that was
    /// free a moment ago. (Port 1 is not an option; the sandbox drops those
    /// packets and the connect hangs for 30s.)
    fn dead_lane() -> reqwest::Client {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        crate::ssl_context::client_builder()
            .proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}")).unwrap())
            .build()
            .unwrap()
    }

    /// A lane whose relay refuses connections (slot 0, where a turn with no
    /// lane key lands) next to `healthy` working ones.
    fn lanes_with_dead_first(healthy: usize) -> Arc<crate::proxy::ProviderEgressPool> {
        let mut clients = vec![dead_lane()];
        let mut ids = vec!["proxy-dead".to_string()];
        for i in 0..healthy {
            clients.push(reqwest::Client::new());
            ids.push(format!("proxy-ok{i}"));
        }
        Arc::new(crate::proxy::ProviderEgressPool::new(clients, ids))
    }

    async fn zen_state(
        pool: &Arc<crate::proxy::ProviderEgressPool>,
        mock: &wiremock::MockServer,
        transport_hold_ms: u32,
    ) -> AppState {
        let mut config = crate::config::Config::for_test(mock.uri().parse().unwrap());
        config.retry_enabled = true;
        config.retry_max_attempts = 3;
        config.retry_base_delay_ms = 20;
        config.retry_max_delay_ms = 20;
        config.retry_zen_hold_enabled = true;
        config.retry_zen_hold_budget_ms = 30_000;
        config.retry_zen_transport_hold_ms = transport_hold_ms;
        let mut state = AppState::new(config).expect("app state");
        state.zen_egresses = Some(pool.clone());
        state
    }

    async fn zen_send(state: &AppState, url: &str, id: &str) -> Result<UpstreamSend, Response> {
        send_with_retry(
            state,
            url,
            HeaderMap::new(),
            Bytes::from("{}"),
            id,
            None,
            None,
            false,
            true,
            true,
        )
        .await
    }

    async fn ok_mock() -> (wiremock::MockServer, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let mock = wiremock::MockServer::start().await;
        let seen = hits.clone();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                seen.fetch_add(1, Ordering::SeqCst);
                wiremock::ResponseTemplate::new(200).set_body_string("ok")
            })
            .mount(&mock)
            .await;
        (mock, hits)
    }

    /// The failure this exists for: the lane a turn is pinned to cannot
    /// connect. The turn must land on another lane at once, not spend its
    /// retries (and a backoff each) on the dead one.
    #[tokio::test]
    async fn a_dead_lane_moves_the_turn_to_a_working_one_without_a_backoff() {
        let pool = lanes_with_dead_first(2);
        let (mock, hits) = ok_mock().await;
        let mut state = zen_state(&pool, &mock, 0).await;
        state.config = Arc::new({
            let mut c = (*state.config).clone();
            c.retry_base_delay_ms = 5_000;
            c.retry_max_delay_ms = 5_000;
            c
        });
        let started = std::time::Instant::now();
        let send = zen_send(&state, &mock.uri(), "t-dead-lane")
            .await
            .expect("served");
        assert_eq!(send.resp.status(), 200);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "one request reached upstream"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "took {:?}: a 5s backoff ran before the move",
            started.elapsed()
        );
        assert_eq!(state.zen_egress_in_flight()["proxy-ok0"].as_u64(), Some(1));
        assert_eq!(state.zen_egress_in_flight()["proxy-dead"].as_u64(), Some(0));
        assert_eq!(send.attempts, 1, "the move is not an attempt");
    }

    /// The next turn of the same session does not walk into the dead lane
    /// again while its failure is fresh.
    #[tokio::test]
    async fn a_lane_that_just_failed_is_skipped_by_the_next_turn() {
        let pool = lanes_with_dead_first(1);
        let (mock, _hits) = ok_mock().await;
        let state = zen_state(&pool, &mock, 0).await;
        let first = zen_send(&state, &mock.uri(), "t-skip-1")
            .await
            .expect("served");
        drop(first);
        let (_, slot, id, _guard) = state.zen_client_for_lane(None).expect("a lane");
        assert_eq!((slot, id), (1, "proxy-ok0"));
    }

    /// A lane that is rotating used to refuse its turns with a 503. Another
    /// lane takes them.
    #[tokio::test]
    async fn a_rotating_lane_hands_its_turn_to_another() {
        let pool = lanes_with_dead_first(1);
        let (mock, hits) = ok_mock().await;
        let state = zen_state(&pool, &mock, 0).await;
        assert!(pool.set_maintenance("proxy-dead", true));
        let send = zen_send(&state, &mock.uri(), "t-rotating")
            .await
            .expect("served");
        assert_eq!(send.resp.status(), 200);
        assert_eq!(send.attempts, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    /// A 429 is per lane: the turn goes to another lane instead of holding
    /// for the watcher's rotation of the limited one.
    #[tokio::test]
    async fn a_429_moves_the_turn_to_another_lane_instead_of_holding() {
        let pool = Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![reqwest::Client::new(), reqwest::Client::new()],
            vec!["proxy-a".to_string(), "proxy-b".to_string()],
        ));
        let hits = Arc::new(AtomicUsize::new(0));
        let mock = wiremock::MockServer::start().await;
        let seen = hits.clone();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    wiremock::ResponseTemplate::new(429)
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string("ok")
                }
            })
            .mount(&mock)
            .await;
        let state = zen_state(&pool, &mock, 0).await;
        let started = std::time::Instant::now();
        let send = zen_send(&state, &mock.uri(), "t-429-move")
            .await
            .expect("served");
        assert_eq!(send.resp.status(), 200);
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(state.zen_egress_in_flight()["proxy-b"].as_u64(), Some(1));
        assert_eq!(state.zen_egress_in_flight()["proxy-a"].as_u64(), Some(0));
        assert_eq!(send.egress_slot, Some(1), "the lane that answered");
    }

    /// The turns behind a 429 used to walk into the limited lane one by one
    /// (1,346 429s on 2026-09-30, each a round trip). The lane is passed over
    /// for a few seconds instead: the next turn of a session pinned to it
    /// reaches the other lane with no request to the limited one.
    #[tokio::test]
    async fn a_lane_that_just_answered_429_is_skipped_by_the_next_turn() {
        let pool = Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![reqwest::Client::new(), reqwest::Client::new()],
            vec!["proxy-a".to_string(), "proxy-b".to_string()],
        ));
        let hits = Arc::new(AtomicUsize::new(0));
        let mock = wiremock::MockServer::start().await;
        let seen = hits.clone();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    wiremock::ResponseTemplate::new(429)
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string("ok")
                }
            })
            .mount(&mock)
            .await;
        let state = zen_state(&pool, &mock, 0).await;
        let first = zen_send(&state, &mock.uri(), "t-429-skip-1")
            .await
            .expect("served");
        assert_eq!(hits.load(Ordering::SeqCst), 2, "one 429, then the answer");
        drop(first);
        // A turn with no lane key is pinned to slot 0, the lane that 429ed.
        let second = zen_send(&state, &mock.uri(), "t-429-skip-2")
            .await
            .expect("served");
        assert_eq!(second.resp.status(), 200);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            3,
            "the second turn went straight to the other lane"
        );
        assert_eq!(state.zen_egress_in_flight()["proxy-b"].as_u64(), Some(1));
        assert_eq!(state.zen_egress_in_flight()["proxy-a"].as_u64(), Some(0));
    }

    /// Every lane dead: the turn pauses for the configured hold, then gets
    /// the same 503 as before. With the hold at 0 the 503 is immediate.
    #[tokio::test]
    async fn every_lane_dead_pauses_for_the_hold_then_returns_the_503() {
        let pool = Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![dead_lane(), dead_lane()],
            vec!["proxy-a".to_string(), "proxy-b".to_string()],
        ));
        let (mock, _) = ok_mock().await;
        for (hold_ms, min_ms, max_ms) in [(0u32, 0u128, 1_500u128), (600, 600, 3_000)] {
            let state = zen_state(&pool, &mock, hold_ms).await;
            let started = std::time::Instant::now();
            let err = zen_send(&state, &mock.uri(), "t-all-dead")
                .await
                .err()
                .expect("no lane can connect");
            assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
            let took = started.elapsed().as_millis();
            assert!(
                (min_ms..=max_ms).contains(&took),
                "hold {hold_ms}ms: took {took}ms"
            );
        }
    }

    /// Zen's backend answers `503 service_overloaded` for a stretch. The fast
    /// attempts run out inside a couple of seconds; the hold is what keeps the
    /// turn alive until the backend answers, and a zero budget restores the old
    /// give-up.
    #[tokio::test]
    async fn a_zen_overload_is_ridden_out_by_the_hold_and_not_returned() {
        let pool = Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![reqwest::Client::new()],
            vec!["proxy-a".to_string()],
        ));
        // Overloaded for the first six sends: the three fast attempts, then
        // one more round of them. The seventh succeeds.
        let hits = Arc::new(AtomicUsize::new(0));
        let mock = wiremock::MockServer::start().await;
        let seen = hits.clone();
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |_: &wiremock::Request| {
                if seen.fetch_add(1, Ordering::SeqCst) < 6 {
                    wiremock::ResponseTemplate::new(503).set_body_string(
                        r#"{"error":{"code":"service_overloaded","message":"The backend is temporarily overloaded."}}"#,
                    )
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string("ok")
                }
            })
            .mount(&mock)
            .await;
        for (hold_ms, expect_ok) in [(0u32, false), (5_000, true)] {
            hits.store(0, Ordering::SeqCst);
            let mut state = zen_state(&pool, &mock, 0).await;
            let mut config = (*state.config).clone();
            config.retry_zen_overload_hold_ms = hold_ms;
            state.config = Arc::new(config);
            let sent = zen_send(&state, &mock.uri(), "t-overload").await;
            match (expect_ok, sent) {
                (true, Ok(send)) => {
                    assert_eq!(send.resp.status(), StatusCode::OK);
                    assert!(hits.load(Ordering::SeqCst) >= 7, "rode out six 503s");
                }
                (false, Ok(send)) => {
                    assert_eq!(send.resp.status(), StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(hits.load(Ordering::SeqCst), 3, "only the fast attempts");
                }
                (false, Err(resp)) => assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE),
                (true, Err(resp)) => panic!("hold {hold_ms}ms returned {}", resp.status()),
            }
        }
    }

    /// A Zen turn that replays reasoning blobs: `blobs` in the body, and a
    /// mock that answers `refusal` with a 400 while any blob is present.
    async fn blob_turn(
        replay: bool,
        refusal: &'static str,
    ) -> (Result<UpstreamSend, Response>, Arc<Mutex<Vec<String>>>) {
        let bodies = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = bodies.clone();
        let mock = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(move |req: &wiremock::Request| {
                let text = String::from_utf8_lossy(&req.body).into_owned();
                let has_blob = text.contains("encrypted_content");
                seen.lock().unwrap().push(text);
                if has_blob {
                    wiremock::ResponseTemplate::new(400).set_body_string(refusal)
                } else {
                    wiremock::ResponseTemplate::new(200).set_body_string("ok")
                }
            })
            .mount(&mock)
            .await;
        let pool = Arc::new(crate::proxy::ProviderEgressPool::new(
            vec![reqwest::Client::new()],
            vec!["proxy-ok".to_string()],
        ));
        let mut state = zen_state(&pool, &mock, 0).await;
        let mut config = (*state.config).clone();
        config.zen_reasoning_replay = replay;
        state.config = Arc::new(config);
        let body = r#"{"input":[{"type":"reasoning","id":"rs_1","encrypted_content":"blob-retry-test","summary":[]},{"type":"message","role":"user","content":"hi"}]}"#;
        let sent = send_with_retry(
            &state,
            &mock.uri(),
            HeaderMap::new(),
            Bytes::from(body),
            "t-blobs",
            None,
            None,
            false,
            true,
            true,
        )
        .await;
        (sent, bodies)
    }

    const NOT_YOURS: &str = "reasoning `encrypted_content` was not issued to this caller";

    /// Zen refuses a blob from another caller: the turn resends once with no
    /// blob and the client sees the 200, never the 400.
    #[tokio::test]
    async fn a_refused_blob_is_dropped_and_the_turn_resent_once() {
        let (sent, bodies) = blob_turn(true, NOT_YOURS).await;
        let send = sent.expect("resent turn is answered");
        assert_eq!(send.resp.status(), StatusCode::OK);
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2, "one refused send, one resend");
        assert!(bodies[0].contains("encrypted_content"));
        assert!(!bodies[1].contains("encrypted_content"), "{}", bodies[1]);
        assert!(
            bodies[1].contains(r#""content":"hi""#),
            "the turn itself survives"
        );
    }

    /// A 400 that is not the wrong-caller refusal belongs to the client: same
    /// status, same body, and no resend.
    #[tokio::test]
    async fn another_400_reaches_the_client_untouched() {
        let (sent, bodies) = blob_turn(true, "input too long").await;
        let send = sent.expect("a 400 is still a response");
        assert_eq!(send.resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(send.resp.text().await.unwrap(), "input too long");
        assert_eq!(bodies.lock().unwrap().len(), 1, "no resend");
    }

    /// With the flag off the retry does nothing: the 400 goes straight back.
    #[tokio::test]
    async fn without_the_flag_a_refusal_is_not_retried() {
        let (sent, bodies) = blob_turn(false, NOT_YOURS).await;
        let send = sent.expect("a 400 is still a response");
        assert_eq!(send.resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(bodies.lock().unwrap().len(), 1);
    }

    /// `x-should-retry: false` (#3992) breaks the loop at once — on the main
    /// path and on the Zen path, where an explicit refusal owns even the
    /// hold. Attempts left and a 1h Retry-After: still no wait.
    #[tokio::test]
    async fn refused_retry_breaks_at_once() {
        let config =
            crate::config::Config::for_test("http://127.0.0.1:9/unreachable".parse().unwrap());
        let state = AppState::new(config).expect("app state");
        for is_zen in [false, true] {
            let http_resp = http::Response::builder()
                .status(429)
                .header("x-should-retry", "false")
                .header(http::header::RETRY_AFTER, "3600")
                .body(reqwest::Body::from("exhausted"))
                .unwrap();
            match backoff_retryable_status(
                &state,
                reqwest::Response::from(http_resp),
                1,
                3,
                30_000,
                "http://127.0.0.1:9/unreachable",
                "gate",
                "test",
                None,
                is_zen,
            )
            .await
            {
                StatusRetry::Break(r) => {
                    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS)
                }
                StatusRetry::Waited => {
                    panic!("is_zen={is_zen}: a refused 429 must not wait")
                }
            }
        }
    }
}
