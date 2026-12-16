//! usage_observer::keys — split from usage_observer.rs (pure move, no logic change).
use super::*;
use sha2::Digest;
pub(super) struct DigestSink<'a>(pub(super) &'a mut sha2::Sha256);

impl std::io::Write for DigestSink<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);

        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Bounded capacities. Same rationale as the drift detector's LRU:
/// a flood of unique keys must not grow memory unboundedly.
pub(super) const PENDING_CAPACITY: usize = 512;

/// How long a pending turn can count as "still in flight" for another turn of
/// its conversation.
///
/// `complete` pops a pending entry only when the stream reached
/// `message_stop`. A 429, a stream that dropped, or a client that hung up
/// leaves the entry behind until the LRU evicts it, and every later turn of
/// that conversation then looks concurrent with a turn that ended long ago.
/// Over 2026-09-01/02, 133 of 218 `concurrent_turn_in_flight` events had no
/// other request of the session in flight at all. A real turn cannot stream
/// longer than this, so an older entry is a leftover, not a race.
pub(super) const IN_FLIGHT_HORIZON: Duration = Duration::from_secs(15 * 60);
/// How long after a clean completion a same-key turn still counts as a commit
/// race suspect (see `PendingRequest::commit_race_suspect`).
///
/// `complete` pops the pending entry the moment the stream ends, but the
/// provider commits the write later: `MissedNewestWrite` landings peak at
/// inter-turn gaps of 3-5s and fall away past 10s. Five seconds keeps scripted
/// back-to-back turns (fan-out, retries) while ordinary interactive turns,
/// which arrive slower, stay out.
///
/// Measured 2026-09-21 over 558 witnessed recache events (Anthropic models,
/// 2026-09-17..21). Among `MissedNewestWrite` landings the suspect rate is
/// 100% at every inter-turn gap below 10s, 76% at 10-60s and 20% past 60s,
/// against a 94% base rate over all witnessed events. Five seconds already
/// covers the whole race band — the two clocks differ, since this window ages
/// a *sibling completion* while the gap above is time since the previous turn.
pub(super) const COMMIT_LATENCY_WINDOW: Duration = Duration::from_secs(5);
/// How long after a clean completion a *sibling* key of the same session
/// still counts as recently completed (see
/// `PendingRequest::sibling_completed_recently`). Fan-out arrivals cluster in
/// seconds-to-a-minute; beyond that a sibling completion is context, not a
/// suspect.
pub(super) const SIBLING_COMPLETION_WINDOW: Duration = Duration::from_secs(60);
/// Bounded recent-completion log for the two windows above. Same rationale as
/// the drift detector's LRU: a flood of unique keys must not grow memory
/// unboundedly. Completions arrive far less often than requests, so 1024
/// entries cover hours of traffic; pruning is by window on read, by cap on
/// write.
pub(super) const RECENT_COMPLETION_CAPACITY: usize = 1024;
pub(super) const CONVERSATION_CAPACITY: usize = 512;

/// What each cache class costs against fresh input, for one way of paying.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheWeights {
    pub read: f64,
    pub write_5m: f64,
    pub write_1h: f64,
}

impl CacheWeights {
    pub const fn for_billing(pays_per_token: bool) -> Self {
        if pays_per_token {
            API_WEIGHTS
        } else {
            METER_WEIGHTS
        }
    }

    /// The write weight for the tier a stock client's markers bought.
    pub fn write(self, tier: crate::cache_stabilization::cache_ttl::StockTtl) -> f64 {
        use crate::cache_stabilization::cache_ttl::StockTtl;
        match tier {
            StockTtl::FiveMinutes => self.write_5m,
            StockTtl::OneHour => self.write_1h,
        }
    }

    /// `total` written tokens, `one_hour` of them at the 1-hour tier.
    pub fn write_split(self, total: u64, one_hour: u64) -> f64 {
        let one_hour = one_hour.min(total);
        (total - one_hour) as f64 * self.write_5m + one_hour as f64 * self.write_1h
    }
}

/// Scale an observed token count back to what a stock client would have sent.
///
/// Strips base64 image payloads before taking the byte ratio: Anthropic bills
/// images by pixel dimensions (~115 B/tok), not base64 bytes (~4 B/tok), so
/// re-encoding an image changes wire bytes wildly relative to token count.
pub(super) fn scale_by_wire_bytes(
    tokens: u64,
    client_bytes: Option<u64>,
    forwarded_bytes: Option<u64>,
    image_b64_bytes: Option<(u64, u64)>,
) -> u64 {
    let (Some(sent), Some(fwd)) = (client_bytes, forwarded_bytes) else {
        return tokens;
    };
    let (img_sent, img_fwd) = image_b64_bytes.unwrap_or((0, 0));
    let text_sent = sent.saturating_sub(img_sent);
    let text_fwd = fwd.saturating_sub(img_fwd);
    let (num, den) = if text_sent > 0 && text_fwd > 0 {
        (text_sent, text_fwd)
    } else {
        (sent, fwd)
    };
    if den == 0 {
        return tokens;
    }
    ((tokens as f64) * (num as f64) / (den as f64)).round() as u64
}

/// The Claude subscription meter (Opus fit, [`headroom_core::meter_weights`]):
/// reads about 0.040x, 5-minute writes about 1.32x, 1-hour writes about 1.67x
/// (measured 5m/1h ratio ~0.79, replacing the old 1.25/2.0 API placeholder).
/// One set for every model keeps the stock comparison free of a per-model
/// lookup; Sonnet's reads weigh a little less.
const METER: headroom_core::meter_weights::MeterRates = headroom_core::meter_weights::OPUS;
pub const METER_WEIGHTS: CacheWeights = CacheWeights {
    read: METER.cache_read / METER.input,
    write_5m: METER.cache_write_5m / METER.input,
    write_1h: METER.cache_write_1h / METER.input,
};
/// Anthropic's API price list, the same multipliers for every model, for
/// callers on an API key.
pub const API_WEIGHTS: CacheWeights = CacheWeights {
    read: 0.1,
    write_5m: 1.25,
    write_1h: 2.0,
};
/// Rolling window for the fleet-wide hit-rate shown in the
/// statusline (`/cache-health`).
pub(super) const RECENT_SAMPLE_CAPACITY: usize = 100;
/// Message-0 hashes of recent first turns, keyed for the fan-out check in
/// [`first_turn_reason`](super::first_turn::first_turn_reason). Parallel
/// subagents launch within seconds of each other, so a small window and a
/// small table are enough.
pub(super) const FIRST_TURN_OPENER_CAPACITY: usize = 256;
/// Translated-route (Spark, Codex) conversation keys already past their first
/// turn. Native turns learn "first under key" from the tracked-stream table,
/// which translated turns never enter; this is their equivalent, sized the
/// same.
pub(super) const TRANSLATED_FIRST_TURN_CAPACITY: usize = 256;
pub(super) const IDENTICAL_PROMPT_FANOUT_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Watchdog conversation key — SHA-256 over the lane key (session key +
/// system digest, see `stream_lane_key`) plus the FIRST MESSAGE ONLY.
///
/// The lane is what lets same-opener subagent streams stop sharing usage
/// baselines. Price, stated plainly: a mid-conversation system rewrite now
/// mints a fresh key, so the busted turn reads as a first turn of a new
/// lineage rather than a recache of the old one. That is the correct
/// accounting — new bytes must be written once — and the backstop still
/// holds: a fresh key arriving WITH history trips the first-turn
/// contradiction path (`arrived_with_history`), which is what distinguishes
/// a genuine new lineage from a retry that abandoned its own.
///
/// This differs from [`crate::ctx::identity::conversation_key`] (which also
/// hashes `system`) only in that the lane, not the raw system, is folded in.
/// The CTX capture/injection stores keep the system-inclusive key; only the
/// watchdog needs bust-surviving identity, and the lane preserves exactly
/// the failures that matter (same-lane rewrites) while retiring the ones
/// that were always two streams (cross-lane alternation).
pub fn conversation_key(parsed: &serde_json::Value, session_key: &str) -> String {
    use sha2::{Digest, Sha256};
    // Stream the first message straight into the digest: the old
    // `first.to_string()` built a full serialized copy of msg0 just
    // to feed it here. `to_writer` emits identical bytes.
    let mut hasher = Sha256::new();
    hasher.update(session_key.as_bytes());
    if let Some(first) = parsed.get("messages").and_then(|m| m.get(0)) {
        let _ = serde_json::to_writer(DigestSink(&mut hasher), first);
    }
    hex16(hasher.finalize().as_slice())
}
