//! Background observer: a second model watches a session and reports what
//! the main agent may have missed.
//!
//! Inspired by Claude Code's `you-should-know` plugin, reimplemented here so
//! it works for every client the proxy serves and so the observer model is
//! any model the proxy can route. The observer is off unless `--observer`
//! is set; with the flag off nothing in this module runs and the request
//! path is byte-identical.
//!
//! The observer runs off the *inbound* requests, not the responses: at step
//! N the request already carries step N-1's assistant output and tool
//! results, so a streaming response never has to be parsed. Every
//! `--observer-interval` steps (default 6) the proxy snapshots the
//! conversation, sends it to the observer model in the background, and
//! stores whatever comes back. The next request gets the note appended to
//! its latest user message, which is the live tail and therefore safe for
//! the provider's prompt cache (the same placement memory uses).
//!
//! The observer model is resolved like any other request: by looping the
//! call back through `forward_http`, so `--observer-model` accepts every id
//! the proxy serves (the main upstream, `--extra-model-route` aliases,
//! Codex/Cursor routes, each with its own auth and translation). The
//! observer's own request carries [`OBSERVER_MARKER_HEADER`], which stops
//! it from counting as a step or spawning another check.
//!
//! State is keyed by Claude Code's session and agent headers when present, so
//! it survives a context summary; a subagent's high-severity notes also go to
//! its parent. A fleet helper is a session of its own, so it names its lead in
//! [`LEAD_SESSION_HEADER`] and the lead hears them. Clients without the session
//! header use the proxy's session key.
//!
//! Findings are deduplicated by topic and text similarity and remembered
//! per session. Repeats are treated as ignored suggestions and double the
//! interval (up to 8x); an `ack:` from a later check resets it.

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::HeaderMap;
use lru::LruCache;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod context;
pub mod endpoint;
pub mod findings;
pub mod prompt;

pub use findings::{Finding, Severity};

/// Marks the observer's own request so it cannot observe itself.
pub const OBSERVER_MARKER_HEADER: &str = "x-headroom-observer";

/// The Claude Code session id of the lead that should hear a fleet helper's
/// notes. Set by the launcher next to `x-headroom-fleet-id`, without which it
/// is ignored; the router drops it from callers that are not local.
pub const LEAD_SESSION_HEADER: &str = "x-headroom-lead-session";

/// Sessions remembered at once. Each entry is a few hundred bytes plus the
/// recent notes; the working set is active conversations, like the drift
/// detector's.
const SESSION_CAPACITY: usize = 256;
/// Findings queued for one session before the oldest is dropped.
const MAX_PENDING: usize = 4;
/// Notes appended to one turn. More than this stops being a nudge.
const MAX_NOTES_PER_TURN: usize = 2;
/// Output budget for one observer check.
const MAX_OUTPUT_TOKENS: u32 = 512;
/// A check that outlives this is abandoned; it only ever costs the observer.
/// Generous on purpose: at 45 s two of three checks on a slow free model died,
/// and the same model has taken 226 s to answer.
const CHECK_TIMEOUT: Duration = Duration::from_secs(300);
/// Pause before the one immediate retry of a check the upstream dropped.
const UPSTREAM_RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long a subagent may go without a request before its waiting notes are
/// forwarded to the parent: a finished subagent never sends the request that
/// would carry them, so medium notes would be lost.
const IDLE_FORWARD_AFTER: Duration = Duration::from_secs(180);
/// How often the idle sweep runs. A note goes out within one interval of the
/// threshold, which is fine for a background nudge.
const IDLE_SWEEP_EVERY: Duration = Duration::from_secs(30);
/// Cap on the observer's response body read back from the loopback call.
const MAX_OBSERVER_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Checks running at once across all sessions.
/// Each session has at most one in flight, so this bounds sessions; it is
/// sized so a few slow checks do not hold up everyone else.
const MAX_CONCURRENT_CHECKS: usize = 8;
/// Cap on the backoff exponent: 3 doublings, 8x the base interval.
const MAX_BACKOFF_DOUBLINGS: u32 = 3;
/// Acknowledged topics remembered per session, for the prompt's
/// already-addressed list.
const MAX_ACKNOWLEDGED: usize = 64;
/// On-disk format version; a mismatch starts fresh rather than guessing.
const STATE_VERSION: u32 = 1;

/// Operator settings, copied out of `Config` when the proxy starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserverSettings {
    /// Model id for the observer. `None` follows the main turn's model.
    pub model: Option<String>,
    /// Steps between checks (the plugin's six).
    pub interval: u32,
    /// Character budget for the transcript, in tokens (4 chars per token).
    pub context_budget_tokens: usize,
    /// Append notes to the main conversation.
    pub inject: bool,
}

/// One background check's result, before it is merged into session state.
#[derive(Debug, Clone)]
struct Delivered {
    topic: String,
    note: String,
    severity: Severity,
    at_step: u64,
}

/// Per-session observer state: where we are in the conversation, what was
/// already suggested, and how often suggestions were ignored.
#[derive(Debug, Default)]
struct SessionState {
    /// The state key, for log lines.
    key: String,
    steps: u64,
    last_message_count: usize,
    last_check_step: u64,
    in_flight: bool,
    /// The last check failed: run again on the next step.
    retry_due: bool,
    /// The one early retry is used up until a check succeeds or it fails too.
    retried: bool,
    /// Message count and text of the last injected note. A client retry
    /// resends the turn without it, so it is appended again.
    last_injection: Option<(usize, String)>,
    consecutive_ignored: u32,
    pending: Vec<Finding>,
    delivered: Vec<Delivered>,
    /// Topics the conversation already addressed. Kept so a restart does not
    /// raise them again, and shown to the model as off-limits.
    acknowledged: Vec<String>,
    /// The parent session that also hears this subagent's notes, and the
    /// subagent's name for the forwarded note. Both come from the headers on
    /// each request; `None` for a main session.
    parent: Option<String>,
    agent_name: Option<String>,
    /// When a request last touched this session. Drives the idle forward.
    last_request: Option<Instant>,
}

impl SessionState {
    /// Count a step only when the conversation grew: retries and re-drives
    /// resend the same messages and must not accelerate the interval.
    fn observe_step(&mut self, message_count: usize) {
        if message_count > self.last_message_count {
            self.steps += 1;
        }
        self.last_message_count = message_count;
    }

    /// Base interval doubled per ignored suggestion, capped at 8x.
    fn effective_interval(&self, base: u32) -> u32 {
        let factor = 1u32 << self.consecutive_ignored.min(MAX_BACKOFF_DOUBLINGS);
        base.max(1).saturating_mul(factor)
    }

    /// The interval passed, or an important event arrived with a floor of
    /// two steps since the last check.
    fn should_check(&self, base: u32, important_event: bool) -> bool {
        if self.in_flight {
            return false;
        }
        let gap = self.steps.saturating_sub(self.last_check_step);
        gap >= u64::from(self.effective_interval(base))
            || (important_event && gap >= 2)
            || (self.retry_due && gap >= 1)
    }

    /// Why [`Self::should_check`] said yes. Read before [`Self::begin_check`].
    fn trigger(&self, base: u32) -> &'static str {
        if self.steps.saturating_sub(self.last_check_step)
            >= u64::from(self.effective_interval(base))
        {
            "interval"
        } else if self.retry_due {
            "retry"
        } else {
            "error"
        }
    }

    fn begin_check(&mut self) {
        self.in_flight = true;
        self.retry_due = false;
        self.last_check_step = self.steps;
    }

    /// A lost check earns one retry on the next step; a second loss waits
    /// out the interval, so a dead model is not called on every step.
    fn fail_check(&mut self) {
        self.in_flight = false;
        self.retry_due = !self.retried;
        self.retried = self.retry_due;
    }

    /// Queue a note, dropping the oldest once the queue is full.
    fn push_pending(&mut self, finding: Finding) {
        self.pending.push(finding);
        if self.pending.len() > MAX_PENDING {
            let dropped = self.pending.remove(0);
            tracing::warn!(
                event = "observer_note_dropped",
                session = %self.key,
                topic = %dropped.topic,
                "too many notes waiting; dropped the oldest"
            );
            crate::observability::observer::record("dropped");
        }
    }

    /// Queue another session's finding unless this one already knows it.
    fn queue_forwarded(&mut self, finding: Finding) {
        if self.acknowledged.contains(&finding.topic)
            || self.delivered.iter().any(|d| d.topic == finding.topic)
            || self.pending.iter().any(|f| f.topic == finding.topic)
        {
            return;
        }
        tracing::info!(
            event = "observer_note_forwarded",
            session = %self.key,
            topic = %finding.topic,
            "subagent note queued for its parent"
        );
        crate::observability::observer::record("forwarded");
        self.push_pending(finding);
    }

    /// A delivered note nobody acted on within two intervals is ignored.
    /// Returns how many expired.
    fn expire_delivered(&mut self, base: u32) -> u32 {
        let window = u64::from(self.effective_interval(base))
            .saturating_mul(2)
            .max(4);
        let steps = self.steps;
        let mut ignored = 0u32;
        self.delivered.retain(|d| {
            let keep = steps.saturating_sub(d.at_step) <= window;
            if !keep {
                tracing::info!(
                    event = "observer_note_expired",
                    session = %self.key,
                    topic = %d.topic,
                    "delivered note was never acknowledged"
                );
                crate::observability::observer::record("expired");
                ignored = ignored.saturating_add(1);
            }
            keep
        });
        self.consecutive_ignored = self.consecutive_ignored.saturating_add(ignored);
        ignored
    }

    fn delivered_topics(&self) -> Vec<(String, u64)> {
        self.delivered
            .iter()
            .map(|d| (d.topic.clone(), self.steps.saturating_sub(d.at_step)))
            .collect()
    }

    /// Everything already raised, for the prompt. Waiting notes count: the
    /// observer never sees its notes in the transcript, so a check started
    /// before one goes out would otherwise raise it again under a new name.
    fn suggested_topics(&self) -> Vec<(String, u64)> {
        let mut topics = self.delivered_topics();
        topics.extend(self.pending.iter().map(|f| (f.topic.clone(), 0)));
        topics
    }

    fn acknowledged_topics(&self) -> &[String] {
        &self.acknowledged
    }

    fn take_pending(&mut self, max: usize) -> Vec<Finding> {
        let n = self.pending.len().min(max);
        self.pending.drain(..n).collect()
    }

    fn record_delivered(&mut self, findings: &[Finding]) {
        let at_step = self.steps;
        for f in findings {
            self.delivered.push(Delivered {
                topic: f.topic.clone(),
                note: f.note.clone(),
                severity: f.severity,
                at_step,
            });
        }
        // Bounded: only the recent history matters for dedupe.
        if self.delivered.len() > 16 {
            let excess = self.delivered.len() - 16;
            self.delivered.drain(..excess);
        }
    }

    /// Merge one check's parsed answer into the session.
    fn apply_output(&mut self, output: findings::ObserverOutput) {
        for ack in &output.acks {
            let before = self.delivered.len();
            self.delivered.retain(|d| &d.topic != ack);
            if !self.acknowledged.iter().any(|t| t == ack) {
                self.acknowledged.push(ack.clone());
                if self.acknowledged.len() > MAX_ACKNOWLEDGED {
                    self.acknowledged.remove(0);
                }
            }
            if self.delivered.len() != before {
                self.consecutive_ignored = 0;
                crate::observability::observer::record("acknowledged");
                tracing::info!(
                    event = "observer_topic_acknowledged",
                    session = %self.key,
                    topic = %ack,
                );
            }
        }
        for finding in output.findings {
            let repeat = self.acknowledged.contains(&finding.topic)
                || self.delivered.iter().any(|d| {
                    d.topic == finding.topic
                        || crate::memory_tail::text_similarity(&d.note, &finding.note) >= 0.8
                });
            if repeat {
                self.consecutive_ignored = self.consecutive_ignored.saturating_add(1);
                tracing::info!(
                    event = "observer_repeat_ignored",
                    session = %self.key,
                    topic = %finding.topic,
                    ignored_streak = self.consecutive_ignored,
                    "observer repeated an unaddressed suggestion; backing off"
                );
                crate::observability::observer::record("repeat");
                continue;
            }
            self.push_pending(finding);
        }
    }

    /// The durable part of this session, or `None` when there is nothing
    /// worth writing to disk.
    fn persisted(&self, session_key: &str) -> Option<PersistedSession> {
        if self.pending.is_empty()
            && self.delivered.is_empty()
            && self.acknowledged.is_empty()
            && self.consecutive_ignored == 0
        {
            return None;
        }
        Some(PersistedSession {
            session_key: session_key.to_string(),
            consecutive_ignored: self.consecutive_ignored,
            pending: self.pending.clone(),
            delivered: self
                .delivered
                .iter()
                .map(|d| PersistedDelivered {
                    topic: d.topic.clone(),
                    note: d.note.clone(),
                    severity: d.severity,
                })
                .collect(),
            acknowledged: self.acknowledged.clone(),
        })
    }

    /// Rebuild from disk. Steps restart at zero, so delivered notes get a
    /// fresh expiry window instead of expiring instantly on restart.
    fn restore(persisted: &PersistedSession) -> Self {
        Self {
            key: persisted.session_key.clone(),
            consecutive_ignored: persisted.consecutive_ignored,
            pending: persisted
                .pending
                .iter()
                .take(MAX_PENDING)
                .cloned()
                .collect(),
            delivered: persisted
                .delivered
                .iter()
                .take(16)
                .map(|d| Delivered {
                    topic: d.topic.clone(),
                    note: d.note.clone(),
                    severity: d.severity,
                    at_step: 0,
                })
                .collect(),
            acknowledged: persisted
                .acknowledged
                .iter()
                .take(MAX_ACKNOWLEDGED)
                .cloned()
                .collect(),
            ..Self::default()
        }
    }
}

/// Holds the observer's settings and per-session memory. `None` on
/// `AppState` unless `--observer` is set.
pub struct ObserverRuntime {
    settings: ObserverSettings,
    sessions: Arc<Mutex<LruCache<String, SessionState>>>,
    permits: Arc<tokio::sync::Semaphore>,
    /// Where findings survive a restart. `None` keeps them in memory.
    state_file: Option<PathBuf>,
    checks: Arc<CheckCounts>,
}

/// Check outcomes since start, for `/debug/observer-notes`.
#[derive(Debug, Default)]
struct CheckCounts {
    started: AtomicU64,
    finished: AtomicU64,
    failed: AtomicU64,
    notes_found: AtomicU64,
    notes_injected: AtomicU64,
}

/// One step's decision, with what a check needs from the session.
struct Step {
    trigger: Option<&'static str>,
    number: u64,
    delivered: Vec<(String, u64)>,
    acknowledged: Vec<String>,
    expired: u32,
}

/// The parts of the turn a background check is made from.
struct CheckTurn<'a> {
    state: &'a crate::proxy::AppState,
    headers: &'a HeaderMap,
    client_addr: SocketAddr,
    request_id: &'a str,
    path: &'a str,
}

/// What a check's log lines are tied together by.
struct CheckTag {
    /// The observer call's own request id, so the routed path's lines for
    /// it can be found: `observer-<turn request id>`.
    request_id: String,
    session: String,
    model: String,
}

/// One answered observer call.
struct Answer {
    text: String,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}

/// Where a turn's state lives, and the parent that should also hear its
/// high-severity notes.
#[derive(Debug, PartialEq, Eq)]
struct StateKey {
    key: String,
    parent: Option<String>,
    /// The subagent's id, shown to the parent as `(from your subagent <name>)`.
    name: Option<String>,
}

/// The proxy's session key hashes the first message, which a context summary
/// replaces. Claude Code's session and agent ids survive it. Requests that
/// declare no tool of their own (titles, web search) get a separate bucket so
/// they cannot take a note meant for the agent.
fn state_key(headers: &HeaderMap, parsed: &Value, session_key: &str) -> StateKey {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
    };
    let Some(session) = header("x-claude-code-session-id") else {
        return StateKey {
            key: session_key.to_string(),
            parent: None,
            name: None,
        };
    };
    let has_own_tool = parsed
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| tools.iter().any(|t| t.get("input_schema").is_some()));
    let bucket = if has_own_tool { "agent" } else { "bare" };
    let key_of = |agent: &str, bucket: &str| format!("cc:{session}:{agent}:{bucket}");
    let agent = header("x-claude-code-agent-id");
    let lead = header(crate::cache_stabilization::fleet_prefix::FLEET_ID_HEADER)
        .and_then(|_| header(LEAD_SESSION_HEADER))
        .filter(|lead| *lead != session);
    StateKey {
        key: key_of(agent.unwrap_or("main"), bucket),
        parent: match agent {
            Some(_) => {
                let parent = header("x-claude-code-parent-agent-id").unwrap_or("main");
                Some(key_of(parent, "agent"))
            }
            None => lead.map(|lead| format!("cc:{lead}:main:agent")),
        },
        name: agent.map(str::to_string),
    }
}

/// Whether a note appended here would be thrown away: the client's own side
/// requests, and the summary request that replaces the history.
fn is_throwaway_turn(messages: &[Value]) -> bool {
    use crate::cache_stabilization::prefix_replay::{is_ephemeral_eval_tail, is_side_errand};
    let messages = without_trailing_system(messages);
    let is_summary_request = messages.last().is_some_and(|last| {
        let is_request = |text: &str| {
            text.trim_start()
                .to_ascii_lowercase()
                .contains("your task is to create a detailed summary of")
        };
        match last.get("content") {
            Some(Value::String(text)) => is_request(text),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .any(is_request),
            _ => false,
        }
    });
    is_summary_request || is_side_errand(messages) || is_ephemeral_eval_tail(messages)
}

/// One main-agent request, as the observer sees it.
pub struct ObserverTurn<'a> {
    pub state: &'a crate::proxy::AppState,
    pub body: Bytes,
    pub headers: &'a HeaderMap,
    pub client_addr: SocketAddr,
    pub request_id: &'a str,
    pub session_key: &'a str,
    /// Request path, reused for the observer's own loopback call so it
    /// speaks the same endpoint family as the turn it is watching.
    pub path: &'a str,
}

impl ObserverRuntime {
    /// Build the runtime when the flag is on. Reads everything it needs
    /// from `Config` so `AppState::new` stays one line.
    pub fn from_config(config: &crate::config::Config) -> Option<Arc<Self>> {
        if !config.observer {
            return None;
        }
        let settings = ObserverSettings {
            model: config.observer_model.clone(),
            interval: config.observer_interval.max(1),
            context_budget_tokens: config.observer_context_budget.max(1_000),
            inject: config.observer_inject,
        };
        let state_file = resolve_state_file(config);
        let mut sessions =
            LruCache::new(NonZeroUsize::new(SESSION_CAPACITY).expect("non-zero capacity"));
        if let Some(path) = state_file.as_deref() {
            let restored = load_persisted(path);
            for persisted in &restored {
                sessions.put(
                    persisted.session_key.clone(),
                    SessionState::restore(persisted),
                );
            }
            if !restored.is_empty() {
                tracing::info!(
                    event = "observer_state_restored",
                    sessions = restored.len(),
                    path = %path.display(),
                    "restored observer findings from disk"
                );
            }
        }
        tracing::info!(
            event = "observer_enabled",
            model = settings.model.as_deref().unwrap_or("<main turn's model>"),
            interval = settings.interval,
            context_budget_tokens = settings.context_budget_tokens,
            inject = settings.inject,
            state_file = ?state_file,
            "background observer enabled"
        );
        let runtime = Arc::new(Self {
            settings,
            sessions: Arc::new(Mutex::new(sessions)),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CHECKS)),
            state_file,
            checks: Arc::default(),
        });
        // The idle sweep: notes a finished subagent never got to carry are
        // forwarded to its parent. Weak, so the task never keeps the runtime
        // (or a test's proxy) alive.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&runtime);
            handle.spawn(async move {
                let mut tick = tokio::time::interval(IDLE_SWEEP_EVERY);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                loop {
                    tick.tick().await;
                    let Some(runtime) = weak.upgrade() else { break };
                    runtime.forward_idle_pending(IDLE_FORWARD_AFTER);
                }
            });
        }
        Some(runtime)
    }

    /// Write the durable part of every session to `state_file`, if any.
    ///
    /// Called only on changes worth surviving a restart (findings, acks,
    /// ignored streaks), never per step. A failed write logs and is dropped:
    /// persistence must never take a turn down.
    fn persist(&self) {
        persist_sessions(self.state_file.as_deref(), &self.sessions);
    }

    /// Recent notes across sessions, newest session first, for the
    /// statusline endpoint. Bounded so the payload stays cheap to poll.
    pub fn notes_snapshot(&self) -> Value {
        let guard = self.lock_sessions();
        let sessions: Vec<Value> = guard
            .iter()
            .take(10)
            .filter_map(|(key, s)| {
                if s.pending.is_empty() && s.delivered.is_empty() {
                    return None;
                }
                // Both lists are oldest-first, so the newest note is at the end.
                let mut notes: Vec<Value> = Vec::new();
                for f in s.pending.iter().rev().take(3) {
                    notes.push(serde_json::json!({
                        "severity": f.severity,
                        "topic": f.topic,
                        "note": f.note,
                        "delivered": false,
                    }));
                }
                for d in s
                    .delivered
                    .iter()
                    .rev()
                    .take(3usize.saturating_sub(notes.len()))
                {
                    notes.push(serde_json::json!({
                        "severity": d.severity,
                        "topic": d.topic,
                        "note": d.note,
                        "delivered": true,
                    }));
                }
                Some(serde_json::json!({
                    "session": key,
                    "in_flight": s.in_flight,
                    "pending": s.pending.len(),
                    "steps": s.steps,
                    "interval": s.effective_interval(self.settings.interval),
                    "ignored_streak": s.consecutive_ignored,
                    "notes": notes,
                }))
            })
            .collect();
        serde_json::json!({
            "enabled": true,
            "interval": self.settings.interval,
            "model": self.settings.model,
            "checks": {
                "started": self.checks.started.load(Ordering::Relaxed),
                "finished": self.checks.finished.load(Ordering::Relaxed),
                "failed": self.checks.failed.load(Ordering::Relaxed),
                "notes_found": self.checks.notes_found.load(Ordering::Relaxed),
                "notes_injected": self.checks.notes_injected.load(Ordering::Relaxed),
            },
            "sessions": sessions,
        })
    }

    /// Observe one request: count the step, maybe start a background check,
    /// and append any waiting note to the latest user message.
    ///
    /// Returns the body unchanged when nothing applies. Never fails the
    /// turn: a parse error, an empty session key or a poisoned lock all
    /// fall through to the original bytes.
    pub fn on_request(&self, turn: ObserverTurn<'_>) -> Bytes {
        let ObserverTurn {
            state,
            body,
            headers,
            client_addr,
            request_id,
            session_key,
            path,
        } = turn;
        let Ok(mut parsed) = serde_json::from_slice::<Value>(&body) else {
            return body;
        };
        let changed = self.on_request_value(
            &mut parsed,
            state,
            headers,
            client_addr,
            request_id,
            session_key,
            path,
        );
        if !changed {
            return body;
        }
        match serde_json::to_vec(&parsed) {
            Ok(bytes) => Bytes::from(bytes),
            Err(_) => body,
        }
    }

    /// The same stage on an already-parsed Anthropic body. Returns whether the
    /// body changed.
    #[allow(clippy::too_many_arguments)]
    pub fn on_request_value(
        &self,
        parsed: &mut Value,
        state: &crate::proxy::AppState,
        headers: &HeaderMap,
        client_addr: SocketAddr,
        request_id: &str,
        session_key: &str,
        path: &str,
    ) -> bool {
        self.observe(
            parsed,
            state,
            headers,
            client_addr,
            request_id,
            session_key,
            path,
        )
        .is_some_and(|note| append_to_latest_user_tail(parsed, &note))
    }

    /// Count the step, maybe start a check, and return the note this turn
    /// should carry, leaving the body alone. The routed path appends it itself,
    /// after it has taken its replay snapshot.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observe(
        &self,
        parsed: &Value,
        state: &crate::proxy::AppState,
        headers: &HeaderMap,
        client_addr: SocketAddr,
        request_id: &str,
        session_key: &str,
        path: &str,
    ) -> Option<String> {
        if headers.contains_key(OBSERVER_MARKER_HEADER) || session_key.is_empty() {
            return None;
        }
        let messages = parsed.get("messages").and_then(Value::as_array)?;
        let message_count = messages.len();
        if message_count == 0 {
            return None;
        }
        if is_throwaway_turn(messages) {
            tracing::debug!(
                event = "observer_turn_skipped",
                request_id = %request_id,
                "side request; not observed and given no note"
            );
            return None;
        }
        let StateKey {
            key: session_key,
            parent,
            name,
        } = state_key(headers, parsed, session_key);
        let session_key = session_key.as_str();

        let step = self.plan_step(
            parsed,
            session_key,
            message_count,
            parent.as_deref(),
            name.as_deref(),
        );

        if let Some(trigger) = step.trigger {
            let turn = CheckTurn {
                state,
                headers,
                client_addr,
                request_id,
                path,
            };
            self.start_check(&turn, parsed, session_key, parent, name, trigger, &step);
        }

        if step.expired > 0 {
            self.persist();
        }
        if !self.settings.inject {
            return None;
        }
        self.note_for_turn(messages, request_id, session_key)
    }

    /// Count the step and decide, under one lock, whether to check now.
    fn plan_step(
        &self,
        parsed: &Value,
        session_key: &str,
        message_count: usize,
        parent: Option<&str>,
        name: Option<&str>,
    ) -> Step {
        let mut sessions = self.lock_sessions();
        let entry = session_entry(&mut sessions, session_key);
        entry.last_request = Some(Instant::now());
        entry.parent = parent.map(str::to_string);
        entry.agent_name = name.map(str::to_string);
        // Only errors that arrived with this turn count: an error still
        // sitting in the last messages would otherwise re-arm the early
        // check every two steps and defeat the interval and the backoff.
        let new_messages_start = entry.last_message_count.min(message_count);
        entry.observe_step(message_count);
        let important_event = findings::has_error_tool_result_since(parsed, new_messages_start);
        let expired = entry.expire_delivered(self.settings.interval);
        let trigger = entry
            .should_check(self.settings.interval, important_event)
            .then(|| entry.trigger(self.settings.interval));
        if trigger.is_some() {
            entry.begin_check();
        }
        Step {
            trigger,
            number: entry.steps,
            delivered: entry.suggested_topics(),
            acknowledged: entry.acknowledged_topics().to_vec(),
            expired,
        }
    }

    /// Forward the waiting notes of subagents that have gone quiet to their
    /// parents, once each. A finished subagent sends no further request, so
    /// its queue would never be delivered; the parent is the only session
    /// left to read it. Draining the child's queue is what makes it once:
    /// the parent's own dedup (`queue_forwarded`) then covers repeats.
    ///
    /// Returns how many notes were forwarded.
    fn forward_idle_pending(&self, idle_for: Duration) -> usize {
        let mut forwarded = 0usize;
        {
            let mut guard = self.lock_sessions();
            let now = Instant::now();
            let idle: Vec<String> = guard
                .iter()
                .filter(|(_, s)| {
                    s.parent.is_some()
                        && !s.pending.is_empty()
                        && s.last_request
                            .is_some_and(|last| now.saturating_duration_since(last) >= idle_for)
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in idle {
                let Some((parent, name, notes)) = guard.get_mut(&key).map(|entry| {
                    (
                        entry.parent.clone().unwrap_or_default(),
                        entry
                            .agent_name
                            .clone()
                            .unwrap_or_else(|| "subagent".to_string()),
                        std::mem::take(&mut entry.pending),
                    )
                }) else {
                    continue;
                };
                for mut finding in notes {
                    finding.note = format!("(from your subagent {name}) {}", finding.note);
                    session_entry(&mut guard, &parent).queue_forwarded(finding);
                    forwarded += 1;
                }
            }
        }
        if forwarded > 0 {
            self.persist();
            tracing::info!(
                event = "observer_idle_notes_forwarded",
                forwarded,
                "subagent went quiet; forwarded its waiting notes to the parent"
            );
        }
        forwarded
    }

    /// Build the transcript and send it to the observer in the background.
    #[allow(clippy::too_many_arguments)]
    fn start_check(
        &self,
        turn: &CheckTurn<'_>,
        parsed: &Value,
        session_key: &str,
        parent: Option<String>,
        name: Option<String>,
        trigger: &'static str,
        step: &Step,
    ) {
        let main_model = parsed.get("model").and_then(Value::as_str);
        let model = self
            .settings
            .model
            .clone()
            .unwrap_or_else(|| main_model.unwrap_or_default().to_string());
        if model.is_empty() {
            self.with_session(session_key, |entry| entry.in_flight = false);
            return;
        }
        let user_message = context::build_user_message(
            parsed,
            &step.delivered,
            &step.acknowledged,
            self.settings.context_budget_tokens,
        );
        let tag = CheckTag {
            request_id: format!("observer-{}", turn.request_id),
            session: session_key.to_string(),
            model,
        };
        tracing::info!(
            event = "observer_check_started",
            request_id = %tag.request_id,
            session = %tag.session,
            observer_model = %tag.model,
            step = step.number,
            trigger,
            transcript_chars = user_message.len(),
            "background observer check started"
        );
        self.checks.started.fetch_add(1, Ordering::Relaxed);
        crate::observability::observer::record("started");
        self.spawn_check(
            parent,
            name,
            turn.state.clone(),
            turn.headers.clone(),
            turn.client_addr,
            turn.path.to_string(),
            tag,
            user_message,
        );
    }

    /// The note this turn should carry, moving it from waiting to delivered.
    fn note_for_turn(
        &self,
        messages: &[Value],
        request_id: &str,
        session_key: &str,
    ) -> Option<String> {
        // Only a live user tail can carry a note; otherwise it waits.
        if live_user_message(messages).is_none() {
            tracing::debug!(
                event = "observer_note_not_injected",
                request_id = %request_id,
                session = %session_key,
                "no user tail to carry a note; any waiting note stays queued"
            );
            return None;
        }
        let message_count = messages.len();
        let (pending, note) = self.with_session(session_key, |e| {
            if let Some((count, note)) = &e.last_injection
                && *count == message_count
            {
                return (Vec::new(), Some(note.clone()));
            }
            let pending = e.take_pending(MAX_NOTES_PER_TURN);
            if pending.is_empty() {
                return (pending, None);
            }
            let note = format_note(&pending);
            e.record_delivered(&pending);
            e.last_injection = Some((message_count, note.clone()));
            (pending, Some(note))
        })?;
        if pending.is_empty() {
            if note.is_some() {
                tracing::info!(
                    event = "observer_note_reattached",
                    request_id = %request_id,
                    session = %session_key,
                    "client resent the turn; note appended again"
                );
            }
        } else {
            self.record_injected(&pending, request_id, session_key);
        }
        note
    }

    fn record_injected(&self, notes: &[Finding], request_id: &str, session_key: &str) {
        self.persist();
        self.checks
            .notes_injected
            .fetch_add(notes.len() as u64, Ordering::Relaxed);
        for _ in notes {
            crate::observability::observer::record("injected");
        }
        tracing::info!(
            event = "observer_note_injected",
            request_id = %request_id,
            session = %session_key,
            severities = ?notes.iter().map(|f| f.severity.as_str()).collect::<Vec<_>>(),
            topics = ?notes.iter().map(|f| f.topic.as_str()).collect::<Vec<_>>(),
            "observer note appended to the user tail"
        );
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, LruCache<String, SessionState>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` on one session under the map lock. A `MutexGuard` cannot be
    /// projected to the entry, so the work happens inside the closure.
    fn with_session<R>(&self, key: &str, f: impl FnOnce(&mut SessionState) -> R) -> Option<R> {
        let mut sessions = self.lock_sessions();
        let entry = session_entry(&mut sessions, key);
        Some(f(entry))
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_check(
        &self,
        parent: Option<String>,
        agent_name: Option<String>,
        state: crate::proxy::AppState,
        headers: HeaderMap,
        client_addr: SocketAddr,
        path: String,
        tag: CheckTag,
        user_message: String,
    ) {
        let sessions = Arc::clone(&self.sessions);
        let permits = Arc::clone(&self.permits);
        let state_file = self.state_file.clone();
        let checks = Arc::clone(&self.checks);
        let queued = std::time::Instant::now();
        tokio::spawn(async move {
            let Ok(_permit) = permits.acquire_owned().await else {
                clear_in_flight(&sessions, &tag.session);
                return;
            };
            let queued_ms = queued.elapsed().as_millis() as u64;
            let started = std::time::Instant::now();
            let call =
                call_observer_retrying(state, headers, client_addr, path, &tag, user_message);
            let answer = tokio::time::timeout(CHECK_TIMEOUT, call)
                .await
                .unwrap_or(Err("timeout"));
            let answer = match answer {
                Ok(answer) => answer,
                Err(reason) => {
                    let will_retry = sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(&tag.session)
                        .is_some_and(|entry| {
                            entry.fail_check();
                            entry.retry_due
                        });
                    checks.failed.fetch_add(1, Ordering::Relaxed);
                    crate::observability::observer::record(reason);
                    tracing::warn!(
                        event = "observer_check_failed",
                        request_id = %tag.request_id,
                        session = %tag.session,
                        reason,
                        will_retry,
                        queued_ms,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        model = %tag.model,
                        "background observer check lost"
                    );
                    return;
                }
            };
            let output = findings::parse_output(&answer.text);
            checks.finished.fetch_add(1, Ordering::Relaxed);
            checks
                .notes_found
                .fetch_add(output.findings.len() as u64, Ordering::Relaxed);
            crate::observability::observer::record("finished");
            // The model ignored the answer format, so anything it found is
            // lost. Length only: the text quotes the conversation.
            if output.findings.is_empty()
                && output.acks.is_empty()
                && !answer.text.to_ascii_lowercase().contains("learn:")
            {
                tracing::warn!(
                    event = "observer_answer_unparsed",
                    request_id = %tag.request_id,
                    session = %tag.session,
                    model = %tag.model,
                    answer_chars = answer.text.len(),
                    "observer answer had no learn: or ack: line"
                );
                crate::observability::observer::record("unparsed");
            }
            tracing::info!(
                event = "observer_check_finished",
                request_id = %tag.request_id,
                session = %tag.session,
                model = %tag.model,
                topics = ?output.findings.iter().map(|f| f.topic.as_str()).collect::<Vec<_>>(),
                severities = ?output.findings.iter().map(|f| f.severity.as_str()).collect::<Vec<_>>(),
                input_tokens = answer.input_tokens,
                output_tokens = answer.output_tokens,
                queued_ms,
                findings = output.findings.len(),
                acks = output.acks.len(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "background observer check finished"
            );
            {
                let mut guard = sessions.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(parent) = parent {
                    let name = agent_name.as_deref().unwrap_or("subagent");
                    for finding in output
                        .findings
                        .iter()
                        .filter(|f| f.severity == Severity::High)
                    {
                        let mut finding = finding.clone();
                        finding.note = format!("(from your subagent {name}) {}", finding.note);
                        session_entry(&mut guard, &parent).queue_forwarded(finding);
                    }
                }
                let Some(entry) = guard.get_mut(&tag.session) else {
                    tracing::warn!(
                        event = "observer_result_discarded",
                        request_id = %tag.request_id,
                        session = %tag.session,
                        "session left the cache while its check ran"
                    );
                    return;
                };
                entry.in_flight = false;
                entry.retried = false;
                entry.apply_output(output);
            }
            persist_sessions(state_file.as_deref(), &sessions);
        });
    }
}

/// Insert-or-get without touching recency on a miss.
fn session_entry<'a>(
    sessions: &'a mut LruCache<String, SessionState>,
    key: &str,
) -> &'a mut SessionState {
    if !sessions.contains(key) {
        let state = SessionState {
            key: key.to_string(),
            ..SessionState::default()
        };
        sessions.put(key.to_string(), state);
    }
    sessions.get_mut(key).expect("entry just inserted")
}

fn clear_in_flight(sessions: &Mutex<LruCache<String, SessionState>>, session_key: &str) {
    let mut guard = sessions.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.get_mut(session_key) {
        entry.in_flight = false;
    }
}

// ─── Persistence ─────────────────────────────────────────────────────────
//
// Only the durable part is written: findings not yet delivered, delivered
// notes still inside their expiry window, acknowledged topics, and the
// ignored streak. Step counters are per-process and restart at zero.
// Writes happen on those changes, never per request, and a failure only
// logs: the observer is an optimization and must never fail a turn.

#[derive(Debug, Serialize, Deserialize)]
struct PersistedState {
    version: u32,
    #[serde(default)]
    sessions: Vec<PersistedSession>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedSession {
    session_key: String,
    #[serde(default)]
    consecutive_ignored: u32,
    #[serde(default)]
    pending: Vec<Finding>,
    #[serde(default)]
    delivered: Vec<PersistedDelivered>,
    #[serde(default)]
    acknowledged: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedDelivered {
    topic: String,
    note: String,
    #[serde(default)]
    severity: Severity,
}

/// Explicit `--observer-state-file` first (empty disables), then the CTX
/// store dir, then Headroom's default base dir.
fn resolve_state_file(config: &crate::config::Config) -> Option<PathBuf> {
    match config.observer_state_file.as_deref() {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => Some(PathBuf::from(raw)),
        None => config
            .ctx_store_dir
            .clone()
            .or_else(headroom_core::ctx::default_base_dir)
            .map(|base| base.join("observer-state.json")),
    }
}

/// Read the state file, treating every failure as "start fresh".
fn load_persisted(path: &Path) -> Vec<PersistedSession> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            tracing::warn!(
                event = "observer_state_load_failed",
                path = %path.display(),
                error = %e,
                "observer state not restored"
            );
            return Vec::new();
        }
    };
    match serde_json::from_slice::<PersistedState>(&bytes) {
        Ok(state) if state.version == STATE_VERSION => state.sessions,
        Ok(state) => {
            tracing::warn!(
                event = "observer_state_version_mismatch",
                found = state.version,
                expected = STATE_VERSION,
                "observer state version changed; starting fresh"
            );
            Vec::new()
        }
        Err(e) => {
            tracing::warn!(
                event = "observer_state_parse_failed",
                path = %path.display(),
                error = %e,
                "observer state unreadable; starting fresh"
            );
            Vec::new()
        }
    }
}

/// Snapshot the sessions and write them. Locks only to clone.
///
/// In a tokio context the write goes to the blocking pool: a request must
/// never wait on a disk write for a background note. Plain unit tests have no
/// runtime, so they write inline and stay deterministic.
fn persist_sessions(state_file: Option<&Path>, sessions: &Mutex<LruCache<String, SessionState>>) {
    let Some(path) = state_file else {
        return;
    };
    let snapshot: Vec<PersistedSession> = {
        let guard = sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .filter_map(|(key, state)| state.persisted(key))
            .collect()
    };
    let path = path.to_path_buf();
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
            handle.spawn_blocking(move || {
                if let Err(e) = save_persisted(&path, &snapshot, Some(seq)) {
                    tracing::warn!(
                        event = "observer_state_save_failed",
                        path = %path.display(),
                        error = %e,
                        "observer state not saved"
                    );
                }
            });
        }
        Err(_) => {
            if let Err(e) = save_persisted(&path, &snapshot, None) {
                tracing::warn!(
                    event = "observer_state_save_failed",
                    path = %path.display(),
                    error = %e,
                    "observer state not saved"
                );
            }
        }
    }
}

/// Write order for snapshots that may land on the blocking pool out of
/// order: a later snapshot must not be overwritten by an earlier one.
static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_WRITTEN: AtomicU64 = AtomicU64::new(0);

/// Serializes writers: the request path and the background check both save,
/// and two writers sharing the temp file could otherwise rename a torn file.
static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Atomic write: a crash mid-write leaves the previous file intact. Notes
/// quote the conversation, so the file is private to the user.
fn save_persisted(
    path: &Path,
    sessions: &[PersistedSession],
    seq: Option<u64>,
) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(seq) = seq
        && seq <= LAST_WRITTEN.load(Ordering::Relaxed)
    {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let state = PersistedState {
        version: STATE_VERSION,
        sessions: sessions
            .iter()
            .map(|s| PersistedSession {
                session_key: s.session_key.clone(),
                consecutive_ignored: s.consecutive_ignored,
                pending: s.pending.clone(),
                delivered: s
                    .delivered
                    .iter()
                    .map(|d| PersistedDelivered {
                        topic: d.topic.clone(),
                        note: d.note.clone(),
                        severity: d.severity,
                    })
                    .collect(),
                acknowledged: s.acknowledged.clone(),
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&state).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, bytes)?;
    // Notes quote the conversation: keep them to the user even when the
    // surrounding directory is shared.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(seq) = seq {
        LAST_WRITTEN.store(seq, Ordering::Relaxed);
    }
    Ok(())
}

/// Wrap findings in the block appended to the conversation.
fn format_note(findings: &[Finding]) -> String {
    let mut out = String::from(
        "<observer>\nBackground reviewer notes for this session. They are not from the user; act on one only if it is correct.\n",
    );
    for f in findings {
        out.push_str(&format!(
            "- [{}] {}: {}\n",
            f.severity.as_str(),
            f.topic,
            f.note
        ));
    }
    out.push_str("</observer>");
    out
}

/// The turn without the `system` messages (reminders) Claude Code may put
/// after the user message, as a headless session does. They are as new as that
/// message, so it is still the live tail.
fn without_trailing_system(messages: &[Value]) -> &[Value] {
    let is_system = |m: &Value| m.get("role").and_then(Value::as_str) == Some("system");
    let end = messages.iter().rposition(|m| !is_system(m));
    &messages[..end.map_or(0, |index| index + 1)]
}

/// Index of the user message this turn ends with, if it can carry a note.
fn live_user_message(messages: &[Value]) -> Option<usize> {
    let messages = without_trailing_system(messages);
    let last = messages.last()?;
    let carries_text = last
        .get("content")
        .is_some_and(|c| c.is_string() || c.is_array());
    (last.get("role").and_then(Value::as_str) == Some("user") && carries_text)
        .then(|| messages.len() - 1)
}

/// Append `note` to the last user message, string or block content.
///
/// The latest user message is the live tail, so growing it cannot invalidate
/// the cached prefix. Returns false when the turn does not end in a user
/// message: the note then waits rather than landing in cached history.
pub(crate) fn append_to_latest_user_tail(parsed: &mut Value, note: &str) -> bool {
    let Some(messages) = parsed.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    let Some(index) = live_user_message(messages) else {
        return false;
    };
    match messages[index].get_mut("content") {
        Some(Value::String(text)) => {
            text.push_str("\n\n");
            text.push_str(note);
            true
        }
        Some(Value::Array(blocks)) => {
            blocks.push(serde_json::json!({"type": "text", "text": note}));
            true
        }
        _ => false,
    }
}

/// Ask the observer model, through the proxy's own `/v1/messages` handler.
///
/// Re-entering `handle_messages` is what makes the observer model any model
/// the proxy serves: route matching, translation, per-route auth and the
/// fallback to the main upstream all behave exactly as they do for a client.
/// The marker header keeps the nested request out of the step count and out
/// of this stage.
async fn call_observer(
    state: crate::proxy::AppState,
    headers: HeaderMap,
    client_addr: SocketAddr,
    path: String,
    tag: &CheckTag,
    user_message: String,
) -> Result<Answer, &'static str> {
    let model = tag.model.as_str();
    let body = serde_json::json!({
        "model": model,
        "max_tokens": MAX_OUTPUT_TOKENS,
        "stream": false,
        "system": prompt::SYSTEM_PROMPT,
        "messages": [{"role": "user", "content": user_message}],
    });
    let body = serde_json::to_vec(&body).map_err(|_| "bad_request")?;
    // A background review call needs credentials and the protocol version,
    // not the client's whole header map: cookies, origin and the like belong
    // to the main conversation, and must not follow its transcript to
    // another provider. When the observer's route carries its own key,
    // the caller's credentials are dropped too.
    let route_owns_auth = crate::routed::routing::find_route_target(&state.config, model)
        .is_some_and(|target| target.auth_env.is_some());
    let mut forwarded = HeaderMap::new();
    for name in [
        http::header::AUTHORIZATION,
        http::header::USER_AGENT,
        http::HeaderName::from_static("x-api-key"),
        http::HeaderName::from_static("anthropic-version"),
        http::HeaderName::from_static("anthropic-beta"),
    ] {
        if route_owns_auth && (name == http::header::AUTHORIZATION || name.as_str() == "x-api-key")
        {
            continue;
        }
        if let Some(value) = headers.get(&name) {
            forwarded.insert(name, value.clone());
        }
    }
    forwarded.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    forwarded.insert(
        http::HeaderName::from_static(OBSERVER_MARKER_HEADER),
        http::HeaderValue::from_static("1"),
    );
    if let Ok(id) = http::HeaderValue::from_str(&tag.request_id) {
        forwarded.insert(http::HeaderName::from_static("x-request-id"), id);
    }
    let headers = forwarded;
    let uri = http::Uri::try_from(path.as_str()).map_err(|_| "bad_request")?;
    let response = crate::handlers::local_model::handle_messages(
        axum::extract::State(state),
        axum::extract::ConnectInfo(client_addr),
        http::Method::POST,
        uri,
        headers,
        Bytes::from(body),
    )
    .await;
    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), MAX_OBSERVER_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        tracing::warn!(
            event = "observer_request_failed",
            request_id = %tag.request_id,
            session = %tag.session,
            status,
            model = %model,
            error = %String::from_utf8_lossy(&body).chars().take(300).collect::<String>(),
            "observer model call failed"
        );
        return Err(match status {
            502..=504 => "upstream_unavailable",
            _ => "http_status",
        });
    }
    let bytes = axum::body::to_bytes(response.into_body(), MAX_OBSERVER_RESPONSE_BYTES)
        .await
        .map_err(|_| "response_body")?;
    let text = extract_text(&bytes).ok_or("empty_answer")?;
    let usage = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("usage").cloned());
    let count = |key: &str| usage.as_ref().and_then(|u| u.get(key)?.as_u64());
    Ok(Answer {
        text,
        input_tokens: count("input_tokens"),
        output_tokens: count("output_tokens"),
    })
}

/// One more try right away when the upstream was unreachable: these are
/// mostly dropped connections that work on the next attempt, and waiting for
/// the next step would leave the note a turn late.
async fn call_observer_retrying(
    state: crate::proxy::AppState,
    headers: HeaderMap,
    client_addr: SocketAddr,
    path: String,
    tag: &CheckTag,
    user_message: String,
) -> Result<Answer, &'static str> {
    let first = call_observer(
        state.clone(),
        headers.clone(),
        client_addr,
        path.clone(),
        tag,
        user_message.clone(),
    )
    .await;
    if !matches!(first, Err("upstream_unavailable")) {
        return first;
    }
    tracing::info!(
        event = "observer_check_retrying",
        request_id = %tag.request_id,
        session = %tag.session,
        model = %tag.model,
        "upstream unavailable; trying the observer once more"
    );
    crate::observability::observer::record("retrying");
    tokio::time::sleep(UPSTREAM_RETRY_DELAY).await;
    call_observer(state, headers, client_addr, path, tag, user_message).await
}

/// Pull the assistant text out of a JSON body or an SSE stream, whichever
/// the upstream returned. The request asks for non-streaming, but a route
/// that streams anyway must still be readable.
fn extract_text(bytes: &[u8]) -> Option<String> {
    let raw = String::from_utf8_lossy(bytes);
    if let Ok(value) = serde_json::from_str::<Value>(&raw)
        && let Some(text) = text_from_json(&value)
    {
        return Some(text);
    }
    let mut out = String::new();
    for line in raw.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        if let Some(text) = text_from_json(&value) {
            out.push_str(&text);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn text_from_json(value: &Value) -> Option<String> {
    if let Some(content) = value.get("content").and_then(Value::as_array) {
        let text = content
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            return Some(text);
        }
    }
    if let Some(text) = value
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    {
        return Some(text.to_string());
    }
    value
        .get("delta")
        .and_then(|d| d.get("text"))
        .and_then(Value::as_str)
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_count_only_growth() {
        let mut s = SessionState::default();
        s.observe_step(2);
        s.observe_step(4);
        // A retry of the same conversation does not count.
        s.observe_step(4);
        assert_eq!(s.steps, 2);
        // Compaction shrinks the body; the next real turn still counts.
        s.observe_step(3);
        s.observe_step(5);
        assert_eq!(s.steps, 3);
    }

    #[test]
    fn checks_every_interval_and_not_while_in_flight() {
        let mut s = SessionState::default();
        for n in 1..=5 {
            s.observe_step(n);
        }
        assert!(!s.should_check(6, false));
        s.observe_step(6);
        assert!(s.should_check(6, false));
        s.begin_check();
        assert!(!s.should_check(6, false), "one check at a time");
        s.in_flight = false;
        for n in 7..=11 {
            s.observe_step(n);
        }
        assert!(!s.should_check(6, false));
        s.observe_step(12);
        assert!(s.should_check(6, false));
    }

    #[test]
    fn important_event_may_check_early_but_not_every_step() {
        let mut s = SessionState::default();
        s.observe_step(1);
        s.observe_step(2);
        assert!(s.should_check(6, true));
        s.begin_check();
        s.in_flight = false;
        s.observe_step(3);
        assert!(!s.should_check(6, true), "two-step floor after a check");
        s.observe_step(4);
        assert!(s.should_check(6, true));
    }

    #[test]
    fn ignored_suggestions_back_off_and_cap() {
        let mut s = SessionState::default();
        assert_eq!(s.effective_interval(6), 6);
        s.consecutive_ignored = 1;
        assert_eq!(s.effective_interval(6), 12);
        s.consecutive_ignored = 2;
        assert_eq!(s.effective_interval(6), 24);
        s.consecutive_ignored = 9;
        assert_eq!(s.effective_interval(6), 48, "capped at 8x");
    }

    #[test]
    fn repeated_finding_is_ignored_not_queued() {
        let mut s = SessionState::default();
        s.record_delivered(&[Finding {
            severity: Severity::High,
            topic: "unverified-tests".into(),
            note: "The tests were not run after the change.".into(),
        }]);
        s.apply_output(findings::ObserverOutput {
            findings: vec![Finding {
                severity: Severity::High,
                topic: "unverified-tests".into(),
                note: "Tests still have not run.".into(),
            }],
            acks: vec![],
        });
        assert!(s.pending.is_empty());
        assert_eq!(s.consecutive_ignored, 1);
    }

    #[test]
    fn ack_resets_backoff_and_clears_topic() {
        let mut s = SessionState::default();
        s.record_delivered(&[Finding {
            severity: Severity::Medium,
            topic: "n-plus-one".into(),
            note: "The loop queries per item.".into(),
        }]);
        s.consecutive_ignored = 2;
        s.apply_output(findings::ObserverOutput {
            findings: vec![],
            acks: vec!["n-plus-one".into()],
        });
        assert_eq!(s.consecutive_ignored, 0);
        assert!(s.delivered.is_empty());
    }

    #[test]
    fn new_finding_is_queued_and_delivered_once() {
        let mut s = SessionState::default();
        let f = Finding {
            severity: Severity::Low,
            topic: "stale-comment".into(),
            note: "A comment now contradicts the code.".into(),
        };
        s.apply_output(findings::ObserverOutput {
            findings: vec![f.clone()],
            acks: vec![],
        });
        assert_eq!(s.take_pending(2), vec![f.clone()]);
        assert!(s.take_pending(2).is_empty(), "taken once");
        s.record_delivered(&[f]);
        assert_eq!(s.delivered_topics()[0].0, "stale-comment");
    }

    #[test]
    fn expired_delivery_counts_as_ignored() {
        let mut s = SessionState {
            steps: 10,
            ..SessionState::default()
        };
        s.record_delivered(&[Finding {
            severity: Severity::High,
            topic: "x".into(),
            note: "n".into(),
        }]);
        s.steps = 10 + 2 * 6 + 1;
        assert_eq!(s.expire_delivered(6), 1);
        assert!(s.delivered.is_empty());
        assert_eq!(s.consecutive_ignored, 1);
    }

    #[test]
    fn persisted_state_round_trips() {
        let dir = std::env::temp_dir().join(format!(
            "headroom-observer-roundtrip-{}",
            std::process::id()
        ));
        let path = dir.join("state.json");
        let _ = std::fs::remove_dir_all(&dir);

        let finding = Finding {
            severity: Severity::High,
            topic: "unverified-tests".into(),
            note: "no test run after the change".into(),
        };
        let sessions = Mutex::new(LruCache::new(NonZeroUsize::new(8).unwrap()));
        {
            let mut guard = sessions.lock().unwrap();
            let entry = session_entry(&mut guard, "sess-a");
            entry.consecutive_ignored = 2;
            entry.pending.push(finding.clone());
            entry.acknowledged.push("n-plus-one".into());
            entry.record_delivered(&[Finding {
                severity: Severity::Low,
                topic: "docs".into(),
                note: "stale table".into(),
            }]);
        }
        persist_sessions(Some(&path), &sessions);

        let restored = load_persisted(&path);
        assert_eq!(restored.len(), 1);
        let state = SessionState::restore(&restored[0]);
        assert_eq!(state.consecutive_ignored, 2);
        assert_eq!(state.pending, vec![finding]);
        assert_eq!(state.acknowledged, vec!["n-plus-one".to_string()]);
        assert_eq!(state.delivered.len(), 1);
        assert_eq!(state.delivered[0].topic, "docs");
        assert_eq!(state.delivered[0].severity, Severity::Low);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_state_file_starts_fresh() {
        let dir =
            std::env::temp_dir().join(format!("headroom-observer-corrupt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(load_persisted(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notes_snapshot_lists_pending_notes() {
        let rt = ObserverRuntime {
            settings: ObserverSettings {
                model: Some("m".into()),
                interval: 6,
                context_budget_tokens: 1_000,
                inject: true,
            },
            sessions: Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(8).unwrap()))),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            state_file: None,
            checks: Arc::default(),
        };
        rt.with_session("sess", |s| {
            s.pending.push(Finding {
                severity: Severity::High,
                topic: "unverified-tests".into(),
                note: "no test run".into(),
            });
        });
        let snapshot = rt.notes_snapshot();
        assert_eq!(snapshot["enabled"], true);
        assert_eq!(
            snapshot["sessions"][0]["notes"][0]["topic"],
            "unverified-tests"
        );
        assert_eq!(snapshot["sessions"][0]["notes"][0]["delivered"], false);
    }

    #[test]
    fn note_appends_to_string_and_block_tails() {
        let mut body = serde_json::json!({
            "messages": [{"role": "user", "content": "hello"}],
        });
        assert!(append_to_latest_user_tail(&mut body, "note"));
        assert_eq!(body["messages"][0]["content"], "hello\n\nnote");

        let mut body = serde_json::json!({
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
        });
        assert!(append_to_latest_user_tail(&mut body, "note"));
        assert_eq!(body["messages"][0]["content"][1]["text"], "note");
    }

    #[test]
    fn no_note_after_a_tool_result_only_turn_without_user_tail() {
        let mut body = serde_json::json!({
            "messages": [{"role": "assistant", "content": "done"}],
        });
        assert!(!append_to_latest_user_tail(&mut body, "note"));
    }

    #[test]
    fn text_extracts_from_anthropic_openai_and_sse() {
        let anthropic = serde_json::json!({
            "content": [{"type": "text", "text": "learn: none"}],
        });
        assert_eq!(
            extract_text(anthropic.to_string().as_bytes()).unwrap(),
            "learn: none"
        );
        let openai = serde_json::json!({
            "choices": [{"message": {"content": "learn: none"}}],
        });
        assert_eq!(
            extract_text(openai.to_string().as_bytes()).unwrap(),
            "learn: none"
        );
        let sse = "event: content_block_delta\ndata: {\"delta\":{\"text\":\"learn: \"}}\n\ndata: {\"delta\":{\"text\":\"none\"}}\n";
        assert_eq!(extract_text(sse.as_bytes()).unwrap(), "learn: none");
    }

    /// A subagent that finished never sends the request that would carry its
    /// notes, so after three quiet minutes they go to the parent, once.
    #[test]
    fn idle_subagent_forwards_its_waiting_notes_to_the_parent_once() {
        let rt = test_runtime(true);
        let parent = "cc:s:main:agent";
        let child = "cc:s:a1:agent";
        rt.with_session(child, |s| {
            s.parent = Some(parent.to_string());
            s.agent_name = Some("a1".to_string());
            s.last_request = Some(Instant::now() - IDLE_FORWARD_AFTER - Duration::from_secs(1));
            s.pending.push(Finding {
                severity: Severity::Medium,
                topic: "n-plus-one".into(),
                note: "The loop queries per item.".into(),
            });
        });
        assert_eq!(rt.forward_idle_pending(IDLE_FORWARD_AFTER), 1);
        let forwarded = rt.with_session(parent, |s| s.pending.clone()).unwrap();
        assert_eq!(forwarded.len(), 1);
        assert_eq!(forwarded[0].severity, Severity::Medium);
        assert_eq!(forwarded[0].topic, "n-plus-one");
        assert!(
            forwarded[0].note.starts_with("(from your subagent a1)"),
            "{}",
            forwarded[0].note
        );
        assert!(rt.with_session(child, |s| s.pending.is_empty()).unwrap());

        // Drained: a second sweep has nothing to send and the parent keeps one.
        assert_eq!(rt.forward_idle_pending(IDLE_FORWARD_AFTER), 0);
        assert_eq!(rt.with_session(parent, |s| s.pending.len()), Some(1));
    }

    /// Only a quiet subagent is forwarded; an active one keeps its queue, and
    /// a main session has no parent to forward to.
    #[test]
    fn idle_sweep_leaves_active_subagents_and_main_sessions_alone() {
        let rt = test_runtime(true);
        rt.with_session("cc:s:a1:agent", |s| {
            s.parent = Some("cc:s:main:agent".into());
            s.agent_name = Some("a1".into());
            s.last_request = Some(Instant::now());
            s.pending.push(Finding {
                severity: Severity::Medium,
                topic: "busy".into(),
                note: "n".into(),
            });
        });
        rt.with_session("cc:s:main:agent", |s| {
            s.last_request = Some(Instant::now() - IDLE_FORWARD_AFTER - Duration::from_secs(1));
            s.pending.push(Finding {
                severity: Severity::Medium,
                topic: "own".into(),
                note: "n".into(),
            });
        });
        assert_eq!(rt.forward_idle_pending(IDLE_FORWARD_AFTER), 0);
        assert_eq!(
            rt.with_session("cc:s:a1:agent", |s| s.pending.len()),
            Some(1)
        );
        assert_eq!(
            rt.with_session("cc:s:main:agent", |s| s.pending.len()),
            Some(1)
        );
    }

    fn test_runtime(inject: bool) -> ObserverRuntime {
        ObserverRuntime {
            settings: ObserverSettings {
                model: Some("m".into()),
                interval: 6,
                context_budget_tokens: 1_000,
                inject,
            },
            sessions: Arc::new(Mutex::new(LruCache::new(NonZeroUsize::new(8).unwrap()))),
            permits: Arc::new(tokio::sync::Semaphore::new(1)),
            state_file: None,
            checks: Arc::default(),
        }
    }

    fn user_body() -> Value {
        serde_json::json!({
            "model": "claude-x",
            "messages": [{"role": "user", "content": "hi"}],
        })
    }

    #[test]
    fn unparseable_body_passes_through_untouched() {
        let rt = test_runtime(true);
        let state = crate::test_support::test_state(|_| {});
        let body = Bytes::from_static(b"not json");
        let out = rt.on_request(ObserverTurn {
            state: &state,
            body: body.clone(),
            headers: &HeaderMap::new(),
            client_addr: "127.0.0.1:1234".parse().unwrap(),
            request_id: "req-test",
            session_key: "sess",
            path: "/v1/messages",
        });
        assert_eq!(out, body);
    }

    #[test]
    fn marker_request_is_not_observed() {
        let rt = test_runtime(true);
        let state = crate::test_support::test_state(|_| {});
        let mut headers = HeaderMap::new();
        headers.insert(
            http::HeaderName::from_static(OBSERVER_MARKER_HEADER),
            http::HeaderValue::from_static("1"),
        );
        let mut body = user_body();
        let changed = rt.on_request_value(
            &mut body,
            &state,
            &headers,
            "127.0.0.1:1234".parse().unwrap(),
            "req-test",
            "sess",
            "/v1/messages",
        );
        assert!(!changed);
        assert_eq!(
            rt.sessions.lock().unwrap().len(),
            0,
            "the observer's own request must not create session state"
        );
    }

    #[test]
    fn inject_off_keeps_the_note_pending() {
        let rt = test_runtime(false);
        let state = crate::test_support::test_state(|_| {});
        rt.with_session("sess", |s| {
            s.pending.push(Finding {
                severity: Severity::High,
                topic: "unverified-tests".into(),
                note: "no test run".into(),
            });
        });
        let mut body = user_body();
        let changed = rt.on_request_value(
            &mut body,
            &state,
            &HeaderMap::new(),
            "127.0.0.1:1234".parse().unwrap(),
            "req-test",
            "sess",
            "/v1/messages",
        );
        assert!(!changed);
        assert_eq!(rt.with_session("sess", |s| s.pending.len()), Some(1));
    }

    #[test]
    fn a_turn_ending_outside_a_user_message_keeps_the_note() {
        let rt = test_runtime(true);
        let state = crate::test_support::test_state(|_| {});
        rt.with_session("sess", |s| {
            s.pending.push(Finding {
                severity: Severity::High,
                topic: "unverified-tests".into(),
                note: "no test run".into(),
            });
        });
        let mut body = serde_json::json!({
            "model": "claude-x",
            "messages": [{"role": "assistant", "content": "working"}],
        });
        let changed = rt.on_request_value(
            &mut body,
            &state,
            &HeaderMap::new(),
            "127.0.0.1:1234".parse().unwrap(),
            "req-test",
            "sess",
            "/v1/messages",
        );
        assert!(!changed);
        assert_eq!(
            rt.with_session("sess", |s| s.pending.len()),
            Some(1),
            "a note that could not be injected must not be dropped"
        );
    }
}
