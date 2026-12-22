//! Fleet shared-prefix check outcomes.
//!
//! One counter per observed fleet request: did its cache hot zone match
//! the fleet's latched reference, diverge from it, or latch a new one.
//! The check itself lives in
//! [`crate::cache_stabilization::fleet_prefix`]; this module only owns
//! the metric so the label vocabulary stays in one place.
//!
//! Labels are bounded by construction: `fleet` is 8 hex of the fleet id's
//! hash (the same shape session keys log as), `role` is sanitized and
//! capped at 32 characters, and `status` is one of the four constants
//! below.

use std::sync::OnceLock;

use prometheus::{IntCounterVec, Opts, Registry};

use super::metric_names::{
    LABEL_FLEET, LABEL_ROLE, LABEL_STATUS, METRIC_PROXY_FLEET_PREFIX_TOTAL,
    METRIC_PROXY_FLEET_PREFIX_TOTAL_HELP,
};

/// First request for a `(fleet, role, API kind)` group.
pub const STATUS_LATCHED: &str = "latched";
/// The reference aged out and this request replaced it.
pub const STATUS_RELATCHED: &str = "relatched";
/// Hot zone matches the fleet reference.
pub const STATUS_MATCHED: &str = "matched";
/// Hot zone differs from the reference.
pub const STATUS_DIVERGED: &str = "diverged";

fn requests(registry: &Registry) -> &'static IntCounterVec {
    static COUNTER: OnceLock<IntCounterVec> = OnceLock::new();
    COUNTER.get_or_init(|| {
        let counter = IntCounterVec::new(
            Opts::new(
                METRIC_PROXY_FLEET_PREFIX_TOTAL,
                METRIC_PROXY_FLEET_PREFIX_TOTAL_HELP,
            ),
            &[LABEL_FLEET, LABEL_ROLE, LABEL_STATUS],
        )
        .expect("proxy_fleet_prefix_total descriptor is well-formed");
        registry
            .register(Box::new(counter.clone()))
            .expect("proxy_fleet_prefix_total registers exactly once");
        counter
    })
}

/// Record one fleet prefix observation.
pub fn observe(fleet: &str, role: &str, status: &str) {
    requests(super::prometheus::registry())
        .with_label_values(&[fleet, role, status])
        .inc();
}

/// Observations recorded under these labels so far. Used by tests.
pub fn get(fleet: &str, role: &str, status: &str) -> u64 {
    requests(super::prometheus::registry())
        .with_label_values(&[fleet, role, status])
        .get()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The counters live in a process-global registry every test in this
    /// binary shares, so read a delta rather than an absolute.
    #[test]
    fn outcomes_accumulate_per_label() {
        let fleet = "f1e2d3c4";
        let before = get(fleet, "helper", STATUS_DIVERGED);
        observe(fleet, "helper", STATUS_DIVERGED);
        observe(fleet, "helper", STATUS_DIVERGED);
        assert_eq!(get(fleet, "helper", STATUS_DIVERGED), before + 2);
        // Another status on the same labels is counted separately.
        assert_eq!(get(fleet, "helper", STATUS_MATCHED), 0);
    }
}
