//! Counter for the background observer, so its health can be tracked without
//! reading logs.

use std::sync::OnceLock;

use prometheus::{IntCounterVec, Opts, Registry};

use super::metric_names::{
    LABEL_KIND, METRIC_PROXY_OBSERVER_TOTAL, METRIC_PROXY_OBSERVER_TOTAL_HELP,
};

fn events(registry: &Registry) -> &'static IntCounterVec {
    static COUNTER: OnceLock<IntCounterVec> = OnceLock::new();
    COUNTER.get_or_init(|| {
        let c = IntCounterVec::new(
            Opts::new(
                METRIC_PROXY_OBSERVER_TOTAL,
                METRIC_PROXY_OBSERVER_TOTAL_HELP,
            ),
            &[LABEL_KIND],
        )
        .expect("proxy_observer_total descriptor is well-formed");
        registry
            .register(Box::new(c.clone()))
            .expect("proxy_observer_total registers exactly once");
        c
    })
}

/// Count one observer event.
pub fn record(kind: &str) {
    events(super::prometheus::registry())
        .with_label_values(&[kind])
        .inc();
}
