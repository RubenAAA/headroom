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
//! Findings are deduplicated by topic and text similarity and remembered
//! per session. Repeats are treated as ignored suggestions and double the
//! interval (up to 8x); an `ack:` from a later check resets it.

use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
const CHECK_TIMEOUT: Duration = Duration::from_secs(45);
/// Cap on the observer's response body read back from the loopback call.
const MAX_OBSERVER_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
/// Checks running at once across all sessions.
const MAX_CONCURRENT_CHECKS: usize = 2;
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
    steps: u64,
    last_message_count: usize,
    last_check_step: u64,
    in_flight: bool,
    consecutive_ignored: u32,
    pending: Vec<Finding>,
    delivered: Vec<Delivered>,
    /// Topics the conversation already addressed. Kept so a restart does not
    /// raise them again, and shown to the model as off-limits.
    acknowledged: Vec<String>,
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
        gap >= u64::from(self.effective_interval(base)) || (important_event && gap >= 2)
    }

    fn begin_check(&mut self) {
        self.in_flight = true;
        self.last_check_step = self.steps;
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
                tracing::info!(event = "observer_topic_acknowledged", topic = %ack);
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
                    topic = %finding.topic,
                    ignored_streak = self.consecutive_ignored,
                    "observer repeated an unaddressed suggestion; backing off"
                );
                continue;
            }
            self.pending.push(finding);
            if self.pending.len() > MAX_PENDING {
                self.pending.remove(0);
            }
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
        Some(Arc::new(Self {
            settings,
            sessions: Arc::new(Mutex::new(sessions)),
            permits: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CHECKS)),
            state_file,
        }))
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
                    "session": key.chars().take(12).collect::<String>(),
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
    /// body changed. Used by the routed path, which holds a `Value` throughout.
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
        if headers.contains_key(OBSERVER_MARKER_HEADER) || session_key.is_empty() {
            return false;
        }
        let message_count = parsed
            .get("messages")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if message_count == 0 {
            return false;
        }

        let (should_check, delivered, acknowledged, expired) = {
            let mut sessions = self.lock_sessions();
            let entry = session_entry(&mut sessions, session_key);
            // Only errors that arrived with this turn count: an error still
            // sitting in the last messages would otherwise re-arm the early
            // check every two steps and defeat the interval and the backoff.
            let new_messages_start = entry.last_message_count.min(message_count);
            entry.observe_step(message_count);
            let important_event = findings::has_error_tool_result_since(parsed, new_messages_start);
            let expired = entry.expire_delivered(self.settings.interval);
            let should_check = entry.should_check(self.settings.interval, important_event);
            if should_check {
                entry.begin_check();
            }
            (
                should_check,
                entry.delivered_topics(),
                entry.acknowledged_topics().to_vec(),
                expired,
            )
        };

        if should_check {
            let main_model = parsed
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let model = self.settings.model.clone().unwrap_or(main_model);
            if model.is_empty() {
                self.with_session(session_key, |entry| entry.in_flight = false);
            } else {
                let user_message = context::build_user_message(
                    parsed,
                    &delivered,
                    &acknowledged,
                    self.settings.context_budget_tokens,
                );
                tracing::info!(
                    event = "observer_check_started",
                    request_id = %request_id,
                    observer_model = %model,
                    step = self.step_of(session_key),
                    "background observer check started"
                );
                self.spawn_check(
                    state.clone(),
                    headers.clone(),
                    client_addr,
                    path.to_string(),
                    model,
                    user_message,
                    session_key.to_string(),
                );
            }
        }

        if expired > 0 {
            self.persist();
        }
        if !self.settings.inject {
            return false;
        }
        let pending = self
            .with_session(session_key, |e| e.take_pending(MAX_NOTES_PER_TURN))
            .unwrap_or_default();
        if pending.is_empty() {
            return false;
        }
        let note = format_note(&pending);
        if !append_to_latest_user_tail(parsed, &note) {
            // Put them back at the front, newest last, so a turn with no live
            // user tail (an assistant/tool_use ending) does not eat the note.
            self.with_session(session_key, |entry| {
                for finding in pending.into_iter().rev() {
                    entry.pending.insert(0, finding);
                }
                while entry.pending.len() > MAX_PENDING {
                    entry.pending.pop();
                }
            });
            tracing::debug!(
                event = "observer_note_not_injected",
                request_id = %request_id,
                "observer: no eligible user tail; note kept for a later turn"
            );
            return false;
        }
        self.with_session(session_key, |entry| entry.record_delivered(&pending));
        self.persist();
        tracing::info!(
            event = "observer_note_injected",
            request_id = %request_id,
            topics = ?pending.iter().map(|f| f.topic.as_str()).collect::<Vec<_>>(),
            "observer note appended to the user tail"
        );
        true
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

    fn step_of(&self, key: &str) -> u64 {
        self.lock_sessions().peek(key).map_or(0, |s| s.steps)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_check(
        &self,
        state: crate::proxy::AppState,
        headers: HeaderMap,
        client_addr: SocketAddr,
        path: String,
        model: String,
        user_message: String,
        session_key: String,
    ) {
        let sessions = Arc::clone(&self.sessions);
        let permits = Arc::clone(&self.permits);
        let state_file = self.state_file.clone();
        tokio::spawn(async move {
            let Ok(_permit) = permits.acquire_owned().await else {
                clear_in_flight(&sessions, &session_key);
                return;
            };
            let answer = tokio::time::timeout(
                CHECK_TIMEOUT,
                call_observer(state, headers, client_addr, path, model, user_message),
            )
            .await
            .ok()
            .flatten();
            let Some(text) = answer else {
                clear_in_flight(&sessions, &session_key);
                return;
            };
            let output = findings::parse_output(&text);
            {
                let mut guard = sessions.lock().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = guard.get_mut(&session_key) else {
                    return;
                };
                entry.in_flight = false;
                tracing::info!(
                    event = "observer_check_finished",
                    findings = output.findings.len(),
                    acks = output.acks.len(),
                    "background observer check finished"
                );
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
        sessions.put(key.to_string(), SessionState::default());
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

/// Append `note` to the last user message, string or block content.
///
/// The latest user message is the live tail, so growing it cannot invalidate
/// the cached prefix. Returns false when the turn does not end in a user
/// message: the note then waits rather than landing in cached history.
fn append_to_latest_user_tail(parsed: &mut Value, note: &str) -> bool {
    let Some(messages) = parsed.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    let Some(last) = messages.last_mut() else {
        return false;
    };
    if last.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    match last.get_mut("content") {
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
    model: String,
    user_message: String,
) -> Option<String> {
    let body = serde_json::json!({
        "model": model,
        "max_tokens": MAX_OUTPUT_TOKENS,
        "stream": false,
        "system": prompt::SYSTEM_PROMPT,
        "messages": [{"role": "user", "content": user_message}],
    });
    let body = serde_json::to_vec(&body).ok()?;
    // A background review call needs credentials and the protocol version,
    // not the client's whole header map: cookies, origin and the like belong
    // to the main conversation, and must not follow its transcript to
    // another provider. When the observer's route carries its own key,
    // the caller's credentials are dropped too.
    let route_owns_auth = crate::routed::routing::find_route_target(&state.config, &model)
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
    let headers = forwarded;
    let uri = http::Uri::try_from(path.as_str()).ok()?;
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
        tracing::warn!(
            event = "observer_request_failed",
            status = response.status().as_u16(),
            model = %model,
            "observer model call failed"
        );
        return None;
    }
    let bytes = axum::body::to_bytes(response.into_body(), MAX_OBSERVER_RESPONSE_BYTES)
        .await
        .ok()?;
    extract_text(&bytes)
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
        let mut s = SessionState::default();
        s.steps = 10;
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
