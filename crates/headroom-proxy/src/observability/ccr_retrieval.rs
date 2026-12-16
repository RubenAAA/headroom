//! What became of each proxy-handled `headroom_retrieve`.
//!
//! The proxy answers a retrieval by posting a continuation upstream and
//! splicing the tool_result back. Two shapes broke that and both failed
//! quietly:
//!
//! - a turn that mixes the retrieval with a real client tool call cannot be
//!   continued, because appending the assistant message would leave the
//!   client's `tool_use` unanswered. The old code skipped the retrieval and
//!   the model got nothing.
//! - a continuation that upstream refused was a single attempt, so an
//!   overload burst cost the retrieval outright.
//!
//! Neither showed up in `ctx_retrieval_hits_total`, which counts the store
//! lookup and not whether the content ever reached the model. `outcome` here
//! is the terminal fate of the call: `continuation`, `spliced_mixed`,
//! `spliced_failed` (all-failed splice, fell through to continuation), and
//! `spliced_salvaged` (fetched, then the continuation died in delivery, so
//! the fetched content was spliced as text), and `spliced_budget` (the
//! retrieval/memory alternation limit was reached, so the remaining retrieval
//! was fetched and spliced without another model round) mean the model was
//! answered, `unresolved` means it was not.
use std::sync::OnceLock;

use prometheus::{IntCounter, IntCounterVec, Opts, Registry};

use super::metric_names::{
    METRIC_PROXY_CCR_CONTINUATION_RETRIES_TOTAL, METRIC_PROXY_CCR_CONTINUATION_RETRIES_TOTAL_HELP,
    METRIC_PROXY_CCR_CROSS_PROJECT_HITS_TOTAL, METRIC_PROXY_CCR_CROSS_PROJECT_HITS_TOTAL_HELP,
    METRIC_PROXY_CCR_LOCAL_TIER_HITS_TOTAL, METRIC_PROXY_CCR_LOCAL_TIER_HITS_TOTAL_HELP,
    METRIC_PROXY_CCR_RETRIEVAL_OUTCOMES_TOTAL, METRIC_PROXY_CCR_RETRIEVAL_OUTCOMES_TOTAL_HELP,
};

/// Answered by a continuation turn carrying a real tool_result.
pub const OUTCOME_CONTINUATION: &str = "continuation";
/// Answered as text, because a real client tool call shared the turn.
pub const OUTCOME_SPLICED_MIXED: &str = "spliced_mixed";
/// Answered as text, because every retrieval failed and a continuation
/// would pay a full-prefix round to deliver errors the model can read free.
pub const OUTCOME_SPLICED_FAILED: &str = "spliced_failed";
/// Answered as text from content fetched on an earlier round, because the
/// continuation died in delivery (timeouts, refused attempts) after the
/// fetch had already succeeded.
pub const OUTCOME_SPLICED_SALVAGED: &str = "spliced_salvaged";
/// Answered as text after the retrieval/memory resolver alternation budget.
pub const OUTCOME_SPLICED_BUDGET: &str = "spliced_budget";
/// Not answered: out of rounds, upstream refused, or an unsupported shape.
pub const OUTCOME_UNRESOLVED: &str = "unresolved";

fn outcomes(registry: &Registry) -> &'static IntCounterVec {
    static COUNTER: OnceLock<IntCounterVec> = OnceLock::new();
    COUNTER.get_or_init(|| {
        let c = IntCounterVec::new(
            Opts::new(
                METRIC_PROXY_CCR_RETRIEVAL_OUTCOMES_TOTAL,
                METRIC_PROXY_CCR_RETRIEVAL_OUTCOMES_TOTAL_HELP,
            ),
            &[super::metric_names::LABEL_OUTCOME],
        )
        .expect("proxy_ccr_retrieval_outcomes_total descriptor is well-formed");
        registry
            .register(Box::new(c.clone()))
            .expect("proxy_ccr_retrieval_outcomes_total registers exactly once");
        c
    })
}

fn retries(registry: &Registry) -> &'static IntCounter {
    static COUNTER: OnceLock<IntCounter> = OnceLock::new();
    COUNTER.get_or_init(|| {
        let c = IntCounter::new(
            METRIC_PROXY_CCR_CONTINUATION_RETRIES_TOTAL,
            METRIC_PROXY_CCR_CONTINUATION_RETRIES_TOTAL_HELP,
        )
        .expect("proxy_ccr_continuation_retries_total descriptor is well-formed");
        registry
            .register(Box::new(c.clone()))
            .expect("proxy_ccr_continuation_retries_total registers exactly once");
        c
    })
}

/// Record `count` retrievals ending in `outcome`. `outcome` comes from the
/// three constants above, never from request input.
fn cross_project_hits(registry: &Registry) -> &'static IntCounter {
    static COUNTER: OnceLock<IntCounter> = OnceLock::new();
    COUNTER.get_or_init(|| {
        let c = IntCounter::new(
            METRIC_PROXY_CCR_CROSS_PROJECT_HITS_TOTAL,
            METRIC_PROXY_CCR_CROSS_PROJECT_HITS_TOTAL_HELP,
        )
        .expect("proxy_ccr_cross_project_hits_total descriptor is well-formed");
        registry
            .register(Box::new(c.clone()))
            .expect("proxy_ccr_cross_project_hits_total registers exactly once");
        c
    })
}

/// Record one block the CCR store missed and the content index recovered.
pub fn observe_cross_project_hit() {
    cross_project_hits(super::prometheus::registry()).inc();
}

/// Cross-project recoveries so far. Used by tests.
pub fn cross_project_hits_get() -> u64 {
    cross_project_hits(super::prometheus::registry()).get()
}

fn local_tier_hits(registry: &Registry) -> &'static IntCounter {
    static COUNTER: OnceLock<IntCounter> = OnceLock::new();
    COUNTER.get_or_init(|| {
        let c = IntCounter::new(
            METRIC_PROXY_CCR_LOCAL_TIER_HITS_TOTAL,
            METRIC_PROXY_CCR_LOCAL_TIER_HITS_TOTAL_HELP,
        )
        .expect("proxy_ccr_local_tier_hits_total descriptor is well-formed");
        registry
            .register(Box::new(c.clone()))
            .expect("proxy_ccr_local_tier_hits_total registers exactly once");
        c
    })
}

/// Record one block the CCR store missed that the requesting project's own
/// content index still held. Same expiry shape as a cross-project hit, but
/// kept separate: folding it in would drown the cross-project reach signal
/// this module's sibling counter exists to measure.
pub fn observe_local_tier_hit() {
    local_tier_hits(super::prometheus::registry()).inc();
}

/// Same-project recoveries so far. Used by tests.
pub fn local_tier_hits_get() -> u64 {
    local_tier_hits(super::prometheus::registry()).get()
}

pub fn observe_outcome(outcome: &str, count: u64) {
    outcomes(super::prometheus::registry())
        .with_label_values(&[outcome])
        .inc_by(count);
}

/// Retrievals recorded under `outcome` so far. Used by tests.
pub fn outcome_get(outcome: &str) -> u64 {
    outcomes(super::prometheus::registry())
        .with_label_values(&[outcome])
        .get()
}

/// Record one continuation POST re-sent after a retryable failure.
pub fn observe_continuation_retry() {
    retries(super::prometheus::registry()).inc();
}

/// Continuation retries so far. Used by tests.
pub fn continuation_retries_get() -> u64 {
    retries(super::prometheus::registry()).get()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The counters live in a process-global registry every test in this
    /// binary shares, so read a delta rather than an absolute.
    #[test]
    fn outcomes_accumulate_per_label() {
        let before = outcome_get(OUTCOME_SPLICED_MIXED);
        observe_outcome(OUTCOME_SPLICED_MIXED, 2);
        assert_eq!(outcome_get(OUTCOME_SPLICED_MIXED), before + 2);
    }

    #[test]
    fn retries_count_one_at_a_time() {
        let before = continuation_retries_get();
        observe_continuation_retry();
        observe_continuation_retry();
        assert_eq!(continuation_retries_get(), before + 2);
    }
}
