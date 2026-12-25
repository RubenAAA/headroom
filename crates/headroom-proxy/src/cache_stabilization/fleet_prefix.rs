//! Fleet shared-prefix check.
//!
//! A fleet is several agents (a lead and helpers) working one problem
//! through one proxy. They are supposed to share one cache hot zone: the
//! same system preamble, the same tool roster, the same shared brief.
//! The provider matches its prompt cache from byte 0, so one helper
//! whose prefix differs turns the fleet into N cold prefixes.
//!
//! Every existing cache mechanism is per-session: [`super::drift_detector`]
//! compares a session with its own previous turn, [`super::prefix_replay`]
//! keeps one session byte-identical turn over turn, [`super::tool_roster_pin`]
//! and [`super::tool_order`] stabilize `tools[]` inside one session.
//! Nothing compares sessions with each other. This module does, with the
//! same [`StructuralHash`] the drift detector already computes.
//!
//! # Identity
//!
//! Opt-in headers, the same pattern as `x-headroom-session-id`:
//!
//! - [`FLEET_ID_HEADER`] enables the check. No header, no-op.
//! - [`AGENT_ROLE_HEADER`] is the comparison group (`lead`, `helper`,
//!   `captain`; default `default`), because a lead and a helper
//!   legitimately differ in tools and prompt.
//! - [`AGENT_ID_HEADER`] only names the agent in the report.
//! - [`TASK_ID_HEADER`] rides along for attribution; this module logs it
//!   but does not key on it.
//!
//! `--fleet-from-claude-headers` fills the first three from the ids Claude
//! Code sends itself ([`identify_claude_agent`]). Teammates share one client
//! process, so per-agent headers cannot come from its environment.
//!
//! # The check
//!
//! One reference hash latches per `(fleet, role, API kind)` on first
//! sight, like the pins. A later request compares against it on all three
//! axes with the drift detector's own comparison ([`drift_dims`]), so the
//! two checks agree on what counts as drift: `system` and `tools` are
//! strict, `early_messages` is prefix-aware and append-only growth is
//! benign. An entry relatches after a TTL so a fleet that deliberately
//! changes its shared prompt is not measured against a stale reference
//! forever.
//!
//! Divergence emits `fleet_prefix_diverged` with the fleet (8 hex of its
//! hash, like session keys), the agent, the reference agent, the diverged
//! dimensions and the block-level `early_drift` detail. Every observation
//! increments `proxy_fleet_prefix_total{fleet, role, status}`.
//!
//! # Non-mutation
//!
//! Observer only. It takes the [`StructuralHash`] the request path
//! already computed and never touches the body, like
//! [`super::volatile_detector`] and [`super::drift_detector`].

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue};
use lru::LruCache;
use sha2::{Digest, Sha256};

use super::drift_detector::{
    ApiKind, StructuralHash, drift_dims, early_drift_detail, structural_hash_log_prefix,
};

/// Enables the check. Value is the operator's fleet name.
pub const FLEET_ID_HEADER: &str = "x-headroom-fleet-id";
/// Comparison group inside the fleet (`lead`, `helper`, `captain`, ...).
pub const AGENT_ROLE_HEADER: &str = "x-headroom-agent-role";
/// Names the agent in logs. No effect on comparison.
pub const AGENT_ID_HEADER: &str = "x-headroom-agent-id";
/// Board task the turn belongs to. Logged, not keyed.
pub const TASK_ID_HEADER: &str = "x-headroom-task-id";

/// Role used when [`AGENT_ROLE_HEADER`] is absent.
pub const DEFAULT_ROLE: &str = "default";
/// Agent label used when [`AGENT_ID_HEADER`] is absent.
pub const UNNAMED_AGENT: &str = "unnamed";

/// Production capacity: one reference per fleet/role/API-kind group.
pub const FLEET_PREFIX_CAPACITY: usize = 1000;
/// How long a reference stays authoritative before the next request
/// relatches it. Matches the pins' hour-scale lifetime.
pub const FLEET_REFERENCE_TTL: Duration = Duration::from_secs(3600);

/// Who a request says it is. Parsed once per request from the headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetIdentity {
    /// Fleet name, operator-chosen.
    pub fleet: String,
    /// Comparison group inside the fleet.
    pub role: String,
    /// Agent label, for the report only.
    pub agent: String,
    /// Board task, for attribution. Never part of the comparison key.
    pub task: Option<String>,
}

impl FleetIdentity {
    /// Parse the fleet headers. `None` when the fleet header is absent or
    /// empty, which is the whole opt-in: no fleet header, no check.
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let fleet = fleet_from_headers(headers)?.to_string();
        Some(Self {
            role: role_from_headers(headers)
                .unwrap_or(DEFAULT_ROLE)
                .to_string(),
            agent: header_value(headers, AGENT_ID_HEADER)
                .unwrap_or_else(|| UNNAMED_AGENT.to_string()),
            task: header_value(headers, TASK_ID_HEADER),
            fleet,
        })
    }
}

/// Fill the fleet headers from Claude Code's own session and agent ids, for
/// a request that names no fleet. No session id, no change.
pub fn identify_claude_agent(headers: &mut HeaderMap) {
    if fleet_from_headers(headers).is_some() {
        return;
    }
    let Some(session) = headers.get("x-claude-code-session-id").cloned() else {
        return;
    };
    let agent = headers.get("x-claude-code-agent-id").cloned();
    let role = if agent.is_some() { "helper" } else { "lead" };
    headers.insert(FLEET_ID_HEADER, session);
    headers.insert(AGENT_ROLE_HEADER, HeaderValue::from_static(role));
    headers.insert(
        AGENT_ID_HEADER,
        agent.unwrap_or(HeaderValue::from_static("lead")),
    );
}

/// The fleet id header, if any. Borrowed from `headers`; empty reads as
/// absent, the same rule [`FleetIdentity::from_headers`] applies.
pub fn fleet_from_headers(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(FLEET_ID_HEADER)?
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The agent's role header, if any. Borrowed from `headers`, so callers on
/// the hot path can read a role without building a [`FleetIdentity`].
pub fn role_from_headers(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AGENT_ROLE_HEADER)?
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Whether these headers say this is a lead. The lead keeps the reserve
/// that helpers cannot spend; an unidentified agent counts as a helper.
/// Case-insensitive, so `Lead` is not silently demoted.
pub fn is_lead(headers: &HeaderMap) -> bool {
    role_from_headers(headers).is_some_and(|role| role.eq_ignore_ascii_case("lead"))
}

/// One header as a trimmed, non-empty string. Absent, non-UTF-8 and empty
/// all read as `None` so a blank header never creates a group.
fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?.to_str().ok()?.trim();
    (!value.is_empty()).then(|| value.to_string())
}

/// What one observation concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FleetPrefixVerdict {
    /// First request for this `(fleet, role, API kind)`: reference latched.
    Latched,
    /// The reference aged out and this request replaced it.
    Relatched,
    /// Hot zone matches the fleet reference.
    Matched,
    /// Hot zone differs from the reference on `dims`.
    Diverged {
        /// Comma-joined axes, in the drift detector's fixed order.
        dims: String,
        /// Block-level detail when `early_messages` is among them.
        early_drift: Option<String>,
        /// Agent whose request set the reference this one missed.
        reference_agent: String,
    },
}

/// The latched reference and who set it.
#[derive(Debug, Clone)]
struct Entry {
    hash: StructuralHash,
    latched_at: Instant,
    reference_agent: String,
}

/// Per-fleet reference hashes, bounded LRU, shared behind `Arc<Mutex<_>>`
/// like [`super::drift_detector::DriftState`].
#[derive(Clone, Debug)]
pub struct FleetPrefixState {
    cache: Arc<Mutex<LruCache<String, Entry>>>,
    ttl: Duration,
}

impl FleetPrefixState {
    /// Production constructor: [`FLEET_PREFIX_CAPACITY`] groups,
    /// [`FLEET_REFERENCE_TTL`] lifetime.
    pub fn new(capacity: usize) -> Self {
        Self::with_ttl(capacity, FLEET_REFERENCE_TTL)
    }

    /// Explicit TTL, for tests and for an operator tuning the relatch.
    pub fn with_ttl(capacity: usize, ttl: Duration) -> Self {
        let capacity = NonZeroUsize::new(capacity)
            .unwrap_or_else(|| NonZeroUsize::new(1).expect("1 is non-zero"));
        Self {
            cache: Arc::new(Mutex::new(LruCache::new(capacity))),
            ttl,
        }
    }
}

impl Default for FleetPrefixState {
    fn default() -> Self {
        Self::new(FLEET_PREFIX_CAPACITY)
    }
}

/// Stable label for the API kind in the group key.
fn api_label(kind: ApiKind) -> &'static str {
    match kind {
        ApiKind::Anthropic => "anthropic",
        ApiKind::OpenAiChat => "openai_chat",
        ApiKind::OpenAiResponses => "openai_responses",
    }
}

/// Comparison group. Unit separator so a fleet or role containing a
/// colon cannot collide with another pair.
fn group_key(identity: &FleetIdentity, kind: ApiKind) -> String {
    format!(
        "{}\u{1f}{}\u{1f}{}",
        identity.fleet,
        identity.role,
        api_label(kind)
    )
}

/// 8 hex of a label's SHA-256, the same shape session keys log as.
fn label_hash(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(value.as_bytes());
    let mut out = String::with_capacity(8);
    for byte in &digest[..4] {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

/// A label safe for a log field and a metric label: ASCII alphanumerics,
/// `-`, `_`, `.`, capped at 32 characters.
fn bounded_label(value: &str) -> String {
    let label: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(32)
        .collect();
    if label.is_empty() {
        UNNAMED_AGENT.to_string()
    } else {
        label
    }
}

/// Compare this request's hot zone against its fleet's reference, latching
/// or relatching when needed. Returns what happened; logs and counts as a
/// side effect.
pub fn observe(
    state: &FleetPrefixState,
    identity: &FleetIdentity,
    kind: ApiKind,
    current: StructuralHash,
) -> FleetPrefixVerdict {
    let key = group_key(identity, kind);

    /// What the locked section decided, before it is turned into a
    /// verdict. Kept separate so the lock is released before logging.
    enum Locked {
        Latched,
        Relatched,
        Compared {
            // Boxed: `StructuralHash` carries fixed-size shape arrays
            // (~1.9 KB), and clippy rightly refuses to size every
            // `Locked` by them.
            reference: Box<StructuralHash>,
            reference_agent: String,
        },
    }

    let locked = {
        let mut cache = match state.cache.lock() {
            Ok(cache) => cache,
            Err(poisoned) => {
                tracing::warn!(
                    event = "fleet_prefix_state_mutex_poisoned",
                    "fleet prefix mutex was poisoned by a panicking task; recovering"
                );
                poisoned.into_inner()
            }
        };
        match cache.get(&key) {
            Some(entry) if entry.latched_at.elapsed() < state.ttl => Locked::Compared {
                reference: Box::new(entry.hash),
                reference_agent: entry.reference_agent.clone(),
            },
            existing => {
                let outcome = if existing.is_some() {
                    Locked::Relatched
                } else {
                    Locked::Latched
                };
                cache.put(
                    key,
                    Entry {
                        hash: current,
                        latched_at: Instant::now(),
                        reference_agent: identity.agent.clone(),
                    },
                );
                outcome
            }
        }
    };

    let verdict = match locked {
        Locked::Latched => FleetPrefixVerdict::Latched,
        Locked::Relatched => FleetPrefixVerdict::Relatched,
        Locked::Compared {
            reference,
            reference_agent,
        } => {
            let dims = drift_dims(&reference, &current);
            if dims.is_empty() {
                FleetPrefixVerdict::Matched
            } else {
                let early = dims
                    .split(',')
                    .any(|dim| dim == "early_messages")
                    .then(|| early_drift_detail(&reference, &current));
                FleetPrefixVerdict::Diverged {
                    dims,
                    early_drift: early,
                    reference_agent,
                }
            }
        }
    };

    report(identity, kind, &current, &verdict);
    verdict
}

/// Emit the log line and the counter for one verdict.
fn report(
    identity: &FleetIdentity,
    kind: ApiKind,
    current: &StructuralHash,
    verdict: &FleetPrefixVerdict,
) {
    let fleet = label_hash(&identity.fleet);
    let role = bounded_label(&identity.role);
    let agent = bounded_label(&identity.agent);
    let task = identity
        .task
        .as_deref()
        .map(bounded_label)
        .unwrap_or_default();
    let hash_prefix = structural_hash_log_prefix(current);
    match verdict {
        FleetPrefixVerdict::Latched => tracing::info!(
            event = "fleet_prefix_latched",
            fleet_hash = %fleet,
            role = %role,
            agent = %agent,
            task = %task,
            api = api_label(kind),
            hash_prefix = %hash_prefix,
            "fleet prefix reference latched"
        ),
        FleetPrefixVerdict::Relatched => tracing::info!(
            event = "fleet_prefix_relatched",
            fleet_hash = %fleet,
            role = %role,
            agent = %agent,
            task = %task,
            api = api_label(kind),
            hash_prefix = %hash_prefix,
            "fleet prefix reference aged out and was relatched"
        ),
        FleetPrefixVerdict::Matched => tracing::debug!(
            event = "fleet_prefix_matched",
            fleet_hash = %fleet,
            role = %role,
            agent = %agent,
            hash_prefix = %hash_prefix,
            "fleet request matches the shared prefix"
        ),
        FleetPrefixVerdict::Diverged {
            dims,
            early_drift,
            reference_agent,
        } => report_diverged(
            identity,
            kind,
            &hash_prefix,
            dims,
            early_drift,
            reference_agent,
        ),
    }
    crate::observability::fleet_prefix::observe(&fleet, &role, verdict_status(verdict));
}

/// The divergence line, apart from [`report`] to keep each small.
fn report_diverged(
    identity: &FleetIdentity,
    kind: ApiKind,
    hash_prefix: &str,
    dims: &str,
    early_drift: &Option<String>,
    reference_agent: &str,
) {
    tracing::warn!(
        event = "fleet_prefix_diverged",
        fleet_hash = %label_hash(&identity.fleet),
        role = %bounded_label(&identity.role),
        agent = %bounded_label(&identity.agent),
        reference_agent = %bounded_label(reference_agent),
        task = %identity.task.as_deref().map(bounded_label).unwrap_or_default(),
        api = api_label(kind),
        dims = %dims,
        early_drift = %early_drift.as_deref().unwrap_or(""),
        hash_prefix = %hash_prefix,
        "fleet request diverges from the shared prefix; it will not hit the fleet's cache"
    );
}

/// Bounded status label for the counter.
fn verdict_status(verdict: &FleetPrefixVerdict) -> &'static str {
    match verdict {
        FleetPrefixVerdict::Latched => crate::observability::fleet_prefix::STATUS_LATCHED,
        FleetPrefixVerdict::Relatched => crate::observability::fleet_prefix::STATUS_RELATCHED,
        FleetPrefixVerdict::Matched => crate::observability::fleet_prefix::STATUS_MATCHED,
        FleetPrefixVerdict::Diverged { .. } => crate::observability::fleet_prefix::STATUS_DIVERGED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_stabilization::drift_detector::compute_structural_hash;
    use serde_json::json;

    fn identity(fleet: &str, role: &str, agent: &str) -> FleetIdentity {
        FleetIdentity {
            fleet: fleet.to_string(),
            role: role.to_string(),
            agent: agent.to_string(),
            task: None,
        }
    }

    fn hash(system: &str, tool: &str, messages: &[&str]) -> StructuralHash {
        let messages: Vec<serde_json::Value> = messages
            .iter()
            .map(|content| json!({"role": "user", "content": content}))
            .collect();
        compute_structural_hash(
            &json!({
                "system": system,
                "tools": [{"name": tool, "input_schema": {"type": "object"}}],
                "messages": messages,
            }),
            ApiKind::Anthropic,
        )
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    #[test]
    fn absent_or_empty_fleet_header_disables_the_check() {
        assert_eq!(FleetIdentity::from_headers(&HeaderMap::new()), None);
        assert_eq!(
            FleetIdentity::from_headers(&headers(&[(AGENT_ROLE_HEADER, "helper")])),
            None
        );
        assert_eq!(
            FleetIdentity::from_headers(&headers(&[(FLEET_ID_HEADER, "  ")])),
            None
        );
    }

    #[test]
    fn identity_parses_all_headers_and_defaults_the_rest() {
        let parsed = FleetIdentity::from_headers(&headers(&[(FLEET_ID_HEADER, "flt-a")]));
        assert_eq!(
            parsed,
            Some(FleetIdentity {
                fleet: "flt-a".to_string(),
                role: DEFAULT_ROLE.to_string(),
                agent: UNNAMED_AGENT.to_string(),
                task: None,
            })
        );
        let full = FleetIdentity::from_headers(&headers(&[
            (FLEET_ID_HEADER, "flt-a"),
            (AGENT_ROLE_HEADER, "helper"),
            (AGENT_ID_HEADER, "helper-7"),
            (TASK_ID_HEADER, "42"),
        ]))
        .unwrap();
        assert_eq!(full.role, "helper");
        assert_eq!(full.agent, "helper-7");
        assert_eq!(full.task.as_deref(), Some("42"));
    }

    #[test]
    fn lead_is_recognized_case_insensitively() {
        let lead = headers(&[(FLEET_ID_HEADER, "flt"), (AGENT_ROLE_HEADER, "Lead")]);
        assert!(is_lead(&lead));
        let helper = headers(&[(FLEET_ID_HEADER, "flt"), (AGENT_ROLE_HEADER, "helper")]);
        assert!(!is_lead(&helper));
        assert!(!is_lead(&HeaderMap::new()));
    }

    #[test]
    fn first_sight_latches_then_matches() {
        let state = FleetPrefixState::new(8);
        let id = identity("flt-latch", "helper", "h1");
        let h = hash("sys", "read", &["hi"]);
        assert_eq!(
            observe(&state, &id, ApiKind::Anthropic, h),
            FleetPrefixVerdict::Latched
        );
        assert_eq!(
            observe(&state, &id, ApiKind::Anthropic, h),
            FleetPrefixVerdict::Matched
        );
    }

    #[test]
    fn system_divergence_names_the_axis_and_the_reference_agent() {
        let state = FleetPrefixState::new(8);
        let first = identity("flt-sys", "helper", "h1");
        let second = identity("flt-sys", "helper", "h2");
        observe(
            &state,
            &first,
            ApiKind::Anthropic,
            hash("sys-a", "read", &["hi"]),
        );
        let verdict = observe(
            &state,
            &second,
            ApiKind::Anthropic,
            hash("sys-b", "read", &["hi"]),
        );
        match verdict {
            FleetPrefixVerdict::Diverged {
                dims,
                reference_agent,
                ..
            } => {
                assert_eq!(dims, "system");
                assert_eq!(reference_agent, "h1");
            }
            other => panic!("expected a system divergence, got {other:?}"),
        }
    }

    #[test]
    fn tools_divergence_is_named() {
        let state = FleetPrefixState::new(8);
        let id = identity("flt-tools", "helper", "h1");
        observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["hi"]),
        );
        let verdict = observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "grep", &["hi"]),
        );
        assert!(matches!(
            verdict,
            FleetPrefixVerdict::Diverged { ref dims, .. } if dims == "tools"
        ));
    }

    #[test]
    fn append_only_growth_into_the_early_window_is_benign() {
        let state = FleetPrefixState::new(8);
        let id = identity("flt-grow", "helper", "h1");
        observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["one"]),
        );
        assert_eq!(
            observe(
                &state,
                &id,
                ApiKind::Anthropic,
                hash("sys", "read", &["one", "two"])
            ),
            FleetPrefixVerdict::Matched
        );
    }

    #[test]
    fn settled_early_message_change_diverges_with_detail() {
        let state = FleetPrefixState::new(8);
        let id = identity("flt-early", "helper", "h1");
        observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["one"]),
        );
        let verdict = observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["changed"]),
        );
        match verdict {
            FleetPrefixVerdict::Diverged {
                dims, early_drift, ..
            } => {
                assert_eq!(dims, "early_messages");
                assert!(early_drift.is_some_and(|detail| detail.starts_with("0:")));
            }
            other => panic!("expected an early-message divergence, got {other:?}"),
        }
    }

    #[test]
    fn dropped_early_message_diverges() {
        let state = FleetPrefixState::new(8);
        let id = identity("flt-drop", "helper", "h1");
        observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["one", "two"]),
        );
        let verdict = observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["one"]),
        );
        assert!(matches!(
            verdict,
            FleetPrefixVerdict::Diverged { ref dims, .. } if dims == "early_messages"
        ));
    }

    #[test]
    fn roles_and_fleets_compare_separately() {
        let state = FleetPrefixState::new(8);
        let lead = identity("flt-group", "lead", "l1");
        let helper = identity("flt-group", "helper", "h1");
        let other_fleet = identity("flt-other", "helper", "h1");
        observe(
            &state,
            &lead,
            ApiKind::Anthropic,
            hash("lead-sys", "read", &["hi"]),
        );
        // Same fleet, different role: fresh reference, not a divergence.
        assert_eq!(
            observe(
                &state,
                &helper,
                ApiKind::Anthropic,
                hash("helper-sys", "read", &["hi"])
            ),
            FleetPrefixVerdict::Latched
        );
        // Different fleet: fresh reference too.
        assert_eq!(
            observe(
                &state,
                &other_fleet,
                ApiKind::Anthropic,
                hash("x", "read", &["hi"])
            ),
            FleetPrefixVerdict::Latched
        );
    }

    #[test]
    fn api_kinds_compare_separately() {
        let state = FleetPrefixState::new(8);
        let id = identity("flt-api", "helper", "h1");
        observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["hi"]),
        );
        assert_eq!(
            observe(
                &state,
                &id,
                ApiKind::OpenAiChat,
                hash("sys", "read", &["hi"])
            ),
            FleetPrefixVerdict::Latched
        );
    }

    #[test]
    fn expired_reference_relatches() {
        let state = FleetPrefixState::with_ttl(8, Duration::ZERO);
        let id = identity("flt-ttl", "helper", "h1");
        observe(
            &state,
            &id,
            ApiKind::Anthropic,
            hash("sys", "read", &["hi"]),
        );
        assert_eq!(
            observe(
                &state,
                &id,
                ApiKind::Anthropic,
                hash("sys-b", "read", &["hi"])
            ),
            FleetPrefixVerdict::Relatched
        );
    }

    #[test]
    fn zero_capacity_is_clamped_to_one() {
        let state = FleetPrefixState::new(0);
        let id = identity("flt-zero", "helper", "h1");
        assert_eq!(
            observe(
                &state,
                &id,
                ApiKind::Anthropic,
                hash("sys", "read", &["hi"])
            ),
            FleetPrefixVerdict::Latched
        );
    }
}
