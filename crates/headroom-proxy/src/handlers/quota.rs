//! `GET /quota`: is each model backend usable now, and if not, until when.
//!
//! On 2026-12-15 about ten Claude Code subagent launches went to Codex after
//! its weekly plan quota was spent, each one learning it again from a 429.
//! The proxy already knew: the `x-codex-secondary-used-percent: 100` header
//! and the `usage_limit_reached` body both name the reset. This endpoint
//! says it once, per backend, so a PreToolUse hook
//! (`contrib/claude/hooks/quota-guard.sh`) can refuse the launch before it
//! is made.
//!
//! Backends:
//! - `codex`: from the spent-quota 429s `routed::usage_limit` remembers and
//!   from the last `x-codex-*` snapshot (a window at 100% with its reset
//!   ahead is exhausted too). Both are trusted for `RECHECK_SECS` only, so a
//!   plan reset by hand is noticed.
//! - `opencode_go`: OpenCode Go's shared subscription allowance, read from
//!   `GET https://opencode.ai/inference/go/v1/usage` with the
//!   `OPENCODE_API_KEY` when a Go route is configured. The rolling 5h,
//!   weekly and monthly meters each report `status`, `percent` and
//!   `resetsAt`; a `rate-limited` or 100% meter marks the backend exhausted
//!   until its reset (the latest reset wins when more than one is spent).
//!   Cached briefly so the pre-launch hook does not hit the endpoint on
//!   every check; a Go 429 clears the cache.
//! - `antigravity`: `agy` talks to Google directly, never through this
//!   proxy, so its state comes from `<quota dir>/antigravity.json`, which
//!   the hook writes when an `agy` run prints `AGY_ERROR` with a 429.
//!
//! `<quota dir>` is `$HEADROOM_QUOTA_DIR`, else
//! `$XDG_STATE_HOME/headroom/quota` (`~/.local/state/headroom/quota`).
//! Account data, so gated like `/codex-limits`.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use crate::codex_rate_limits::CodexRateLimitSnapshot;
use crate::proxy::AppState;
use crate::routed::usage_limit::UsageLimit;

const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const OPENCODE_GO_USAGE_TIMEOUT: Duration = Duration::from_secs(2);
const OPENCODE_GO_USAGE_TTL_SECS: i64 = 15;
const OPENCODE_GO_USER_AGENT: &str = "opencode/2.6.0";

#[derive(Clone)]
struct OpenCodeGoSnapshot {
    observed_at: i64,
    usage: Value,
}

static OPENCODE_GO_SNAPSHOT: LazyLock<Mutex<Option<OpenCodeGoSnapshot>>> =
    LazyLock::new(|| Mutex::new(None));

pub async fn handle_quota(
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Json<Value> {
    let can_view = crate::forwarded_headers::can_view_dashboard_metadata(
        Some(addr.ip().to_string()).as_deref(),
        &headers,
        &state.trusted_gateway_cidrs,
        &state.trusted_dashboard_client_cidrs,
    );
    if !can_view {
        return Json(json!({"backends": {}}));
    }
    let now = crate::routed::usage_limit::now_unix();
    let mut backends = serde_json::Map::new();
    backends.insert(
        "codex".to_string(),
        codex_state(
            now,
            &crate::routed::usage_limit::active_all(now),
            state.codex_rate_limits.snapshot().as_ref(),
        ),
    );
    let opencode_go = if has_opencode_go_route(&state.config) {
        opencode_go_snapshot(&state, now).await
    } else {
        None
    };
    backends.insert(
        "opencode_go".to_string(),
        opencode_go_state(
            now,
            opencode_go
                .as_ref()
                .map(|snapshot| (snapshot.observed_at, &snapshot.usage)),
        ),
    );
    // Every Claude subscription turn carries the unified rate-limit family;
    // the store groups them by credential digest.
    backends.insert("claude".to_string(), claude_state(now));
    backends.insert("antigravity".to_string(), antigravity_state(now).await);
    Json(json!({"now": now, "now_utc": utc(now), "backends": backends}))
}

fn has_opencode_go_route(config: &crate::config::Config) -> bool {
    config.model_routes.iter().any(|route| {
        route
            .upstream
            .as_ref()
            .is_some_and(crate::routed::quirks::is_opencode_go_upstream)
    })
}

fn cached_opencode_go_snapshot() -> Option<OpenCodeGoSnapshot> {
    OPENCODE_GO_SNAPSHOT
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
}

async fn opencode_go_snapshot(state: &AppState, now: i64) -> Option<OpenCodeGoSnapshot> {
    let cached = cached_opencode_go_snapshot();
    if let Some(snapshot) = &cached
        && now.saturating_sub(snapshot.observed_at) < OPENCODE_GO_USAGE_TTL_SECS
    {
        return Some(snapshot.clone());
    }
    match fetch_opencode_go_usage(state).await {
        Some(usage) => {
            let snapshot = OpenCodeGoSnapshot {
                observed_at: now,
                usage,
            };
            if let Ok(mut guard) = OPENCODE_GO_SNAPSHOT.lock() {
                *guard = Some(snapshot.clone());
            }
            Some(snapshot)
        }
        None => cached,
    }
}

async fn fetch_opencode_go_usage(state: &AppState) -> Option<Value> {
    let key = std::env::var("OPENCODE_API_KEY").ok()?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return None;
    }
    let fetch = async {
        let resp = state
            .client
            .get(OPENCODE_GO_USAGE_URL)
            .bearer_auth(&key)
            .header("Accept", "application/json")
            .header("User-Agent", OPENCODE_GO_USER_AGENT)
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: Value = resp.json().await.ok()?;
        body.get("usage").and_then(Value::as_object)?;
        Some(body)
    };
    tokio::time::timeout(OPENCODE_GO_USAGE_TIMEOUT, fetch)
        .await
        .ok()
        .flatten()
}

/// Drop the cached usage snapshot so the next `/quota` reads fresh meters.
pub(crate) fn invalidate_opencode_go_cache() {
    if let Ok(mut guard) = OPENCODE_GO_SNAPSHOT.lock() {
        *guard = None;
    }
}

/// A 429 on the OpenCode Go subscription means the cached meters are spent:
/// drop them so the next turn answers from a fresh read.
pub(crate) fn note_opencode_go_status(is_go_subscription: bool, status: StatusCode) {
    if is_go_subscription && status == StatusCode::TOO_MANY_REQUESTS {
        invalidate_opencode_go_cache();
    }
}

// ── Claude subscriptions ────────────────────────────────────────────────
//
// The proxy sees Anthropic's `anthropic-ratelimit-unified-*` headers on every
// subscription turn, but it has no account identity beyond the credential the
// caller sent. Accounts are therefore labelled by a digest of that
// credential; the same login keeps its label for as long as its token does.

#[derive(Clone)]
struct ClaudeAccount {
    observed_at: i64,
    snapshot: crate::observability::UnifiedRateLimitSnapshot,
}

static CLAUDE_ACCOUNTS: LazyLock<Mutex<BTreeMap<String, ClaudeAccount>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

const CLAUDE_LABELS_FILE: &str = "claude-accounts.json";

fn claude_labels_path() -> std::path::PathBuf {
    quota_dir().join(CLAUDE_LABELS_FILE)
}

/// Read a labels file: digest id → display name. A missing or unreadable
/// file is simply no labels.
pub fn read_claude_labels(path: &std::path::Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Write the labels file, creating its directory. Pretty JSON, so the file
/// stays hand-editable.
pub fn write_claude_labels(
    path: &std::path::Path,
    labels: &BTreeMap<String, String>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(labels).map_err(|e| e.to_string())?;
    std::fs::write(path, text + "\n")
        .map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// The user's names for Claude accounts, keyed by the digest id `/quota`
/// shows.
pub fn claude_labels() -> BTreeMap<String, String> {
    read_claude_labels(&claude_labels_path())
}

/// Set one account's display name, or clear it with `None`. The proxy reads
/// the file per request, so a rename shows on the next `/quota`.
pub fn set_claude_label(account: &str, label: Option<&str>) -> Result<(), String> {
    let mut labels = claude_labels();
    match label.map(str::trim).filter(|l| !l.is_empty()) {
        Some(label) => {
            labels.insert(account.to_string(), label.to_string());
        }
        None => {
            labels.remove(account);
        }
    }
    write_claude_labels(&claude_labels_path(), &labels)
}

/// Remember the subscription windows under the account that sent the turn.
pub(crate) fn record_claude_account(
    credential: Option<&str>,
    snapshot: &crate::observability::UnifiedRateLimitSnapshot,
    now: i64,
) {
    let Some(credential) = credential.map(str::trim).filter(|c| !c.is_empty()) else {
        // No credential: nothing that tells two subscriptions apart.
        return;
    };
    if let Ok(mut accounts) = CLAUDE_ACCOUNTS.lock() {
        accounts.insert(
            claude_account_id(credential),
            ClaudeAccount {
                observed_at: now,
                snapshot: snapshot.clone(),
            },
        );
    }
}

/// The id `/quota` shows for a credential: a digest, never the credential.
fn claude_account_id(credential: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(credential.as_bytes());
    let digest = hasher.finalize();
    let account: String = digest
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("claude-{account}")
}

/// Profile names for the tokens the profile dirs hold now
/// (`headroom_proxy::profiles`). The digest changes each time a token
/// rotates, so a hand-set label goes stale within hours; the profile a token
/// sits in does not.
fn profile_labels() -> BTreeMap<String, String> {
    let Ok(Some(profiles)) = crate::profiles::Profiles::load(&crate::profiles::config_path())
    else {
        return BTreeMap::new();
    };
    let mut labels = BTreeMap::new();
    for name in profiles.profiles.keys() {
        let path = profiles.dir(name).join(".credentials.json");
        let token = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|creds| {
                creds
                    .pointer("/claudeAiOauth/accessToken")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        // The proxy digests the whole `Authorization` value it was sent.
        if let Some(token) = token {
            labels.insert(claude_account_id(&format!("Bearer {token}")), name.clone());
        }
    }
    labels
}

/// One row per Claude account seen since the proxy started.
pub(crate) fn claude_state(now: i64) -> Value {
    let accounts = CLAUDE_ACCOUNTS
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    // A label set by hand wins over the profile name.
    let mut labels = profile_labels();
    labels.extend(claude_labels());
    claude_state_from(now, &accounts, &labels)
}

fn claude_state_from(
    now: i64,
    accounts: &BTreeMap<String, ClaudeAccount>,
    labels: &BTreeMap<String, String>,
) -> Value {
    if accounts.is_empty() {
        return json!({
            "state": "unknown",
            "source": "rate-limit headers",
            "message": "Claude subscription quota not observed yet",
            "accounts": [],
        });
    }
    let rows: Vec<Value> = accounts
        .iter()
        .map(|(account, observed)| {
            claude_account_state(
                now,
                account,
                observed,
                labels.get(account).map(String::as_str),
            )
        })
        .collect();
    let exhausted = rows.iter().any(|row| row["state"] == "exhausted");
    let warning = rows.iter().any(|row| row["warning"] == json!(true));
    json!({
        "state": if exhausted { "exhausted" } else { "ok" },
        "warning": warning,
        "source": "rate-limit headers",
        "message": if exhausted {
            "at least one Claude subscription is exhausted"
        } else {
            "Claude subscription quota ok"
        },
        "accounts": rows,
    })
}

fn claude_account_state(
    now: i64,
    account: &str,
    observed: &ClaudeAccount,
    label: Option<&str>,
) -> Value {
    let display = label.unwrap_or(account);
    let snapshot = &observed.snapshot;
    let mut until: Option<i64> = None;
    let mut warning = false;
    let mut windows = serde_json::Map::new();
    let mut summary: Vec<String> = Vec::new();
    for window in &snapshot.windows {
        let utilization = window.utilization.unwrap_or(0.0);
        let spent =
            utilization >= 1.0 || matches!(window.status.as_deref(), Some("rejected" | "blocked"));
        if spent && let Some(reset) = window.reset.filter(|reset| *reset > now) {
            until = Some(until.map_or(reset, |current: i64| current.max(reset)));
        }
        if utilization >= 0.9 || window.status.as_deref() == Some("allowed_warning") {
            warning = true;
        }
        summary.push(format!(
            "{} {:.0}% used",
            window.window,
            utilization * 100.0
        ));
        windows.insert(
            window.window.clone(),
            json!({
                "status": window.status,
                "utilization": window.utilization,
                "percent": window.utilization.map(|u| (u * 100.0).round()),
                "reset": window.reset,
                "reset_utc": window.reset.map(utc),
            }),
        );
    }
    if until.is_none()
        && matches!(
            snapshot.overall_status.as_deref(),
            Some("rejected" | "blocked")
        )
    {
        until = snapshot.overall_reset.filter(|reset| *reset > now);
    }
    let message = match until {
        Some(at) => format!("{display} exhausted until {}", utc(at)),
        None => format!("{display}: {}", summary.join(", ")),
    };
    json!({
        "account": account,
        "label": label,
        "state": if until.is_some() { "exhausted" } else { "ok" },
        "warning": warning,
        "exhausted_until": until,
        "exhausted_until_utc": until.map(utc),
        "last_seen": observed.observed_at,
        "last_seen_utc": utc(observed.observed_at),
        "age_seconds": now.saturating_sub(observed.observed_at),
        "source": "rate-limit headers",
        "message": message,
        "overall_status": snapshot.overall_status,
        "representative_claim": snapshot.representative_claim,
        "windows": Value::Object(windows),
    })
}

// ── Antigravity ────────────────────────────────────────────────────────

const ANTIGRAVITY_USAGE_TTL_SECS: i64 = 60;
const ANTIGRAVITY_USAGE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
struct AntigravitySnapshot {
    observed_at: i64,
    /// `None` when the last probe failed; kept so a failure is retried only
    /// after the TTL instead of on every request.
    usage: Option<Value>,
}

static ANTIGRAVITY_SNAPSHOT: LazyLock<Mutex<Option<AntigravitySnapshot>>> =
    LazyLock::new(|| Mutex::new(None));
static ANTIGRAVITY_REFRESHING: AtomicBool = AtomicBool::new(false);

/// Live `agy usage` when it is cached, a background refresh otherwise, and
/// the hook-written file as the fallback until the first probe lands.
/// `agy usage` takes seconds (it asks the account service), so it never runs
/// inline.
async fn antigravity_state(now: i64) -> Value {
    let cached = ANTIGRAVITY_SNAPSHOT
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    let fresh = cached
        .as_ref()
        .is_some_and(|s| now.saturating_sub(s.observed_at) < ANTIGRAVITY_USAGE_TTL_SECS);
    if !fresh && !ANTIGRAVITY_REFRESHING.swap(true, Ordering::AcqRel) {
        tokio::spawn(async move {
            let usage = fetch_agy_usage().await;
            if let Ok(mut guard) = ANTIGRAVITY_SNAPSHOT.lock() {
                *guard = Some(AntigravitySnapshot {
                    observed_at: crate::routed::usage_limit::now_unix(),
                    usage,
                });
            }
            ANTIGRAVITY_REFRESHING.store(false, Ordering::Release);
        });
    }
    match cached {
        Some(AntigravitySnapshot {
            observed_at,
            usage: Some(usage),
        }) => antigravity_live_state(now, observed_at, &usage),
        _ => antigravity_file_state(now),
    }
}

async fn fetch_agy_usage() -> Option<Value> {
    let mut command = tokio::process::Command::new("agy");
    command.arg("usage").kill_on_drop(true);
    let output = tokio::time::timeout(ANTIGRAVITY_USAGE_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_agy_usage(&String::from_utf8_lossy(&output.stdout))
}

/// Parse `agy usage`'s tab-separated table:
/// `Gemini Models<TAB>Weekly Limit Remaining<TAB>8%<TAB>2026-12-23T12:37:18Z`.
/// One family holds one entry per window; `percent` is used, `percent_remaining`
/// is what the CLI printed.
pub(crate) fn parse_agy_usage(text: &str) -> Option<Value> {
    let mut families: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').map(str::trim).collect();
        if fields.len() < 3 {
            continue;
        }
        let (family, label, value) = (fields[0], fields[1], fields[2]);
        if family.is_empty() {
            continue;
        }
        let window = if label.starts_with("Weekly") {
            "weekly"
        } else if label.starts_with("Five Hour") {
            "five_hour"
        } else {
            continue;
        };
        let Ok(remaining) = value.trim_end_matches('%').trim().parse::<f64>() else {
            continue;
        };
        let reset_raw = fields.get(3).copied().unwrap_or("");
        let reset = parse_utc_timestamp(reset_raw);
        families.entry(family.to_string()).or_default().insert(
            window.to_string(),
            json!({
                "percent_remaining": remaining,
                "percent": (100.0 - remaining).clamp(0.0, 100.0),
                "status": if remaining > 0.0 { "ok" } else { "rate-limited" },
                "resetsAt": if reset_raw.is_empty() { Value::Null } else { json!(reset_raw) },
                "reset": reset,
            }),
        );
    }
    if families.is_empty() {
        return None;
    }
    let families: serde_json::Map<String, Value> = families
        .into_iter()
        .map(|(family, windows)| {
            let until = windows
                .values()
                .filter(|w| w["status"] == json!("rate-limited"))
                .filter_map(|w| w["reset"].as_i64())
                .max();
            (
                family,
                json!({
                    "state": if until.is_some() { "exhausted" } else { "ok" },
                    "exhausted_until": until,
                    "windows": windows,
                }),
            )
        })
        .collect();
    Some(json!({ "families": families }))
}

fn antigravity_live_state(now: i64, observed_at: i64, usage: &Value) -> Value {
    let families = usage.get("families").cloned().unwrap_or(Value::Null);
    let all_spent = families
        .as_object()
        .is_some_and(|f| !f.is_empty() && f.values().all(|v| v["state"] == "exhausted"));
    let until = all_spent
        .then(|| {
            families
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(_, v)| v["exhausted_until"].as_i64())
                .max()
        })
        .flatten();
    entry(
        now,
        "antigravity",
        until,
        Some(observed_at),
        "agy usage",
        json!({ "families": families }),
    )
}

fn antigravity_file_state(now: i64) -> Value {
    let contents = std::fs::read_to_string(quota_dir().join("antigravity.json")).ok();
    file_state(now, "antigravity", contents.as_deref())
}

fn parse_utc_timestamp(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.timestamp())
}

/// OpenCode Go's rolling/weekly/monthly meters as one backend state. Any
/// meter at `rate-limited` or 100% with a reset ahead is exhausted until its
/// reset; the latest reset wins when several meters are spent.
pub(crate) fn opencode_go_state(now: i64, snapshot: Option<(i64, &Value)>) -> Value {
    let Some((observed_at, body)) = snapshot else {
        return entry(now, "opencode_go", None, None, "none", Value::Null);
    };
    let usage = body.get("usage").cloned().unwrap_or(Value::Null);
    let mut until: Option<i64> = None;
    if let Some(meters) = usage.as_object() {
        for meter in ["rolling", "weekly", "monthly"] {
            let Some(values) = meters.get(meter) else {
                continue;
            };
            let percent = values.get("percent").and_then(Value::as_f64).unwrap_or(0.0);
            let limited = values.get("status").and_then(Value::as_str) == Some("rate-limited")
                || percent >= 100.0;
            if limited
                && let Some(reset_at) = values
                    .get("resetsAt")
                    .and_then(Value::as_str)
                    .and_then(parse_utc_timestamp)
                && reset_at > now
            {
                until = Some(until.map_or(reset_at, |current| current.max(reset_at)));
            }
        }
    }
    entry(
        now,
        "opencode_go",
        until,
        Some(observed_at),
        "usage endpoint",
        json!({"windows": usage}),
    )
}

pub(crate) fn quota_dir() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var("HEADROOM_QUOTA_DIR")
        && dir.starts_with('/')
    {
        return std::path::PathBuf::from(dir);
    }
    let state = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|s| s.starts_with('/'))
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
            format!("{home}/.local/state")
        });
    std::path::PathBuf::from(state)
        .join("headroom")
        .join("quota")
}

fn utc(unix: i64) -> String {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_default()
}

fn label(name: &str) -> &str {
    match name {
        "codex" => "Codex",
        "opencode_go" => "OpenCode Go",
        "antigravity" => "Antigravity",
        other => other,
    }
}

/// One backend's entry. `until` set means exhausted.
fn entry(
    now: i64,
    name: &str,
    until: Option<i64>,
    last_seen: Option<i64>,
    source: &str,
    detail: Value,
) -> Value {
    let (state, message) = match (until, last_seen) {
        (Some(at), _) => (
            "exhausted",
            format!(
                "{} quota exhausted until {}; use another family or wait",
                label(name),
                utc(at)
            ),
        ),
        (None, Some(_)) => ("ok", format!("{} quota ok", label(name))),
        (None, None) => ("unknown", format!("{} quota not observed yet", label(name))),
    };
    json!({
        "state": state,
        "exhausted_until": until,
        "exhausted_until_utc": until.map(utc),
        "last_seen": last_seen,
        "last_seen_utc": last_seen.map(utc),
        "age_seconds": last_seen.map(|t| now.saturating_sub(t)),
        "source": source,
        "message": message,
        "detail": detail,
    })
}

/// Codex: exhausted while a remembered spent-quota 429 or a 100% window in
/// the last header snapshot has its reset ahead; the later reset wins.
pub(crate) fn codex_state(
    now: i64,
    limits: &[UsageLimit],
    snapshot: Option<&CodexRateLimitSnapshot>,
) -> Value {
    let from_429 = limits
        .iter()
        .filter(|l| l.family == "Codex" && l.resets_at > now)
        .map(|l| l.resets_at)
        .max();
    let windows = snapshot
        .map(|s| s.to_json()["rate_limits"].clone())
        .unwrap_or(Value::Null);
    let fresh = snapshot
        .is_some_and(|s| now - (s.observed_at as i64) < crate::routed::usage_limit::RECHECK_SECS);
    let from_headers = ["primary", "secondary"]
        .iter()
        .filter(|_| fresh)
        .filter_map(|slot| windows.get(*slot))
        .filter(|w| w["used_percent"].as_f64().is_some_and(|p| p >= 100.0))
        .filter_map(|w| w["resets_at"].as_i64())
        .filter(|at| *at > now)
        .max();
    let until = from_429.max(from_headers);
    let source = match (from_429, from_headers) {
        (Some(a), Some(b)) if a >= b => "usage_limit_reached",
        (Some(_), None) => "usage_limit_reached",
        (_, Some(_)) => "x-codex headers",
        (None, None) if snapshot.is_some() => "x-codex headers",
        (None, None) => "none",
    };
    let last_seen = snapshot
        .map(|s| s.observed_at as i64)
        .max(from_429.map(|_| now));
    entry(
        now,
        "codex",
        until,
        last_seen,
        source,
        json!({"windows": windows}),
    )
}

/// A backend whose state a hook wrote: `{"exhausted_until": unix,
/// "observed_at": unix, "message": "..."}`. A past reset reads as ok.
pub(crate) fn file_state(now: i64, name: &str, contents: Option<&str>) -> Value {
    let parsed: Option<Value> = contents.and_then(|c| serde_json::from_str(c).ok());
    let Some(file) = parsed else {
        return entry(now, name, None, None, "none", Value::Null);
    };
    let until = file["exhausted_until"].as_i64().filter(|at| *at > now);
    let last_seen = file["observed_at"].as_i64();
    entry(
        now,
        name,
        until,
        last_seen,
        "hook",
        json!({"message": file["message"]}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const NOW: i64 = 1_797_355_000;

    fn snapshot(secondary_pct: &str, reset: i64) -> CodexRateLimitSnapshot {
        let mut headers = BTreeMap::new();
        for (k, v) in [
            ("x-codex-primary-used-percent", "79".to_string()),
            ("x-codex-primary-window-minutes", "300".to_string()),
            ("x-codex-primary-reset-at", (NOW + 600).to_string()),
            ("x-codex-secondary-used-percent", secondary_pct.to_string()),
            ("x-codex-secondary-window-minutes", "10080".to_string()),
            ("x-codex-secondary-reset-at", reset.to_string()),
        ] {
            headers.insert(k.to_string(), v);
        }
        CodexRateLimitSnapshot {
            observed_at: (NOW - 60) as u64,
            model: "claude-codex-6-sol".into(),
            headers,
            rate_limits: None,
        }
    }

    #[test]
    fn an_old_full_window_no_longer_blocks_launches() {
        let mut old = snapshot("100", 1_797_688_470);
        old.observed_at = (NOW - crate::routed::usage_limit::RECHECK_SECS) as u64;
        assert_eq!(codex_state(NOW, &[], Some(&old))["state"], "ok");
    }

    #[test]
    fn a_full_weekly_window_is_exhausted_until_its_reset() {
        let out = codex_state(NOW, &[], Some(&snapshot("100", 1_797_688_470)));
        assert_eq!(out["state"], "exhausted");
        assert_eq!(out["exhausted_until"], 1_797_688_470);
        assert_eq!(out["source"], "x-codex headers");
        assert_eq!(
            out["message"],
            "Codex quota exhausted until 2026-12-19 13:54 UTC; use another family or wait"
        );
        assert_eq!(out["last_seen"], NOW - 60);
    }

    #[test]
    fn windows_under_100_are_ok_and_a_past_reset_does_not_count() {
        let out = codex_state(NOW, &[], Some(&snapshot("99", NOW + 3600)));
        assert_eq!(out["state"], "ok");
        let out = codex_state(NOW, &[], Some(&snapshot("100", NOW - 1)));
        assert_eq!(out["state"], "ok");
        assert_eq!(codex_state(NOW, &[], None)["state"], "unknown");
    }

    #[test]
    fn a_remembered_429_is_exhausted_without_a_snapshot() {
        let limit = UsageLimit {
            family: "Codex".into(),
            plan_type: Some("team".into()),
            window_minutes: Some(10080),
            resets_at: NOW + 7200,
        };
        let out = codex_state(NOW, &[limit], None);
        assert_eq!(out["state"], "exhausted");
        assert_eq!(out["exhausted_until"], NOW + 7200);
        assert_eq!(out["source"], "usage_limit_reached");
    }

    #[test]
    fn opencode_go_usage_reports_rate_limited_meters_and_ok_or_unknown() {
        let iso = |at: i64| {
            chrono::DateTime::from_timestamp(at, 0)
                .expect("valid timestamp")
                .to_rfc3339()
        };
        let rolling_reset = NOW + 3_600;
        let weekly_reset = NOW + 7_200;
        let body = json!({
            "usage": {
                "rolling": {"status": "rate-limited", "percent": 100, "resetsAt": iso(rolling_reset)},
                "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": iso(weekly_reset)},
                "monthly": {"status": "ok", "percent": 50, "resetsAt": iso(NOW + 86_400)},
            }
        });
        let out = opencode_go_state(NOW, Some((NOW - 5, &body)));
        assert_eq!(out["state"], "exhausted");
        assert_eq!(out["exhausted_until"], weekly_reset);
        assert_eq!(out["last_seen"], NOW - 5);
        assert_eq!(out["source"], "usage endpoint");
        assert!(
            out["message"]
                .as_str()
                .unwrap()
                .starts_with("OpenCode Go quota exhausted until ")
        );

        let ok = json!({
            "usage": {
                "rolling": {"status": "ok", "percent": 30, "resetsAt": iso(NOW + 3_600)},
                "weekly": {"status": "ok", "percent": 50, "resetsAt": iso(NOW + 86_400)},
                "monthly": {"status": "ok", "percent": 50, "resetsAt": iso(NOW + 864_000)},
            }
        });
        assert_eq!(opencode_go_state(NOW, Some((NOW - 5, &ok)))["state"], "ok");
        let past = json!({
            "usage": {
                "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": iso(NOW - 1)},
            }
        });
        assert_eq!(
            opencode_go_state(NOW, Some((NOW - 5, &past)))["state"],
            "ok"
        );
        assert_eq!(opencode_go_state(NOW, None)["state"], "unknown");
    }

    #[test]
    fn the_antigravity_file_reads_as_exhausted_ok_or_unknown() {
        let body = format!(
            r#"{{"exhausted_until": {}, "observed_at": {}, "message": "Individual quota reached"}}"#,
            NOW + 100,
            NOW - 5
        );
        let out = file_state(NOW, "antigravity", Some(&body));
        assert_eq!(out["state"], "exhausted");
        assert!(
            out["message"]
                .as_str()
                .unwrap()
                .starts_with("Antigravity quota exhausted until ")
        );
        assert_eq!(
            file_state(NOW + 200, "antigravity", Some(&body))["state"],
            "ok"
        );
        assert_eq!(file_state(NOW, "antigravity", None)["state"], "unknown");
        assert_eq!(
            file_state(NOW, "antigravity", Some("not json"))["state"],
            "unknown"
        );
    }

    fn unified(
        windows: Vec<(&str, f64, &str, Option<i64>)>,
        overall: Option<&str>,
    ) -> crate::observability::UnifiedRateLimitSnapshot {
        crate::observability::UnifiedRateLimitSnapshot {
            windows: windows
                .into_iter()
                .map(
                    |(window, utilization, status, reset)| crate::observability::UnifiedWindow {
                        window: window.to_string(),
                        utilization: Some(utilization),
                        status: Some(status.to_string()),
                        reset,
                    },
                )
                .collect(),
            overall_status: overall.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn claude_accounts_group_by_credential_and_flag_exhaustion() {
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "claude-aaaa".to_string(),
            ClaudeAccount {
                observed_at: NOW - 5,
                snapshot: unified(
                    vec![
                        ("5h", 0.4, "allowed", Some(NOW + 1000)),
                        ("7d", 0.1, "allowed", None),
                    ],
                    Some("allowed"),
                ),
            },
        );
        accounts.insert(
            "claude-bbbb".to_string(),
            ClaudeAccount {
                observed_at: NOW,
                snapshot: unified(
                    vec![("5h", 1.0, "rejected", Some(NOW + 500))],
                    Some("rejected"),
                ),
            },
        );
        let labels = BTreeMap::from([("claude-bbbb".to_string(), "work".to_string())]);
        let out = claude_state_from(NOW, &accounts, &labels);
        assert_eq!(out["state"], json!("exhausted"));
        assert_eq!(out["accounts"].as_array().unwrap().len(), 2);
        let first = &out["accounts"][0];
        assert_eq!(first["state"], json!("ok"));
        assert_eq!(first["label"], Value::Null);
        assert_eq!(first["warning"], json!(false));
        assert_eq!(first["age_seconds"], json!(5));
        assert_eq!(first["windows"]["5h"]["percent"], json!(40.0));
        let second = &out["accounts"][1];
        assert_eq!(second["state"], json!("exhausted"));
        assert_eq!(second["label"], json!("work"));
        assert!(
            second["message"]
                .as_str()
                .unwrap()
                .starts_with("work exhausted until ")
        );
        assert_eq!(second["exhausted_until"], json!(NOW + 500));
        assert_eq!(second["windows"]["5h"]["percent"], json!(100.0));
    }

    #[test]
    fn labels_round_trip_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claude-accounts.json");
        assert!(read_claude_labels(&path).is_empty());
        let mut labels = BTreeMap::new();
        labels.insert("claude-aaaa".to_string(), "personal".to_string());
        labels.insert("claude-bbbb".to_string(), "work".to_string());
        write_claude_labels(&path, &labels).unwrap();
        assert_eq!(read_claude_labels(&path), labels);
        // An unreadable file is no labels, not an error.
        std::fs::write(&path, "not json").unwrap();
        assert!(read_claude_labels(&path).is_empty());
    }

    #[test]
    fn claude_empty_store_is_unknown() {
        assert_eq!(
            claude_state_from(NOW, &BTreeMap::new(), &BTreeMap::new())["state"],
            json!("unknown")
        );
    }

    #[test]
    fn agy_usage_parses_families_and_windows() {
        let text = concat!(
            "Gemini Models\tWeekly Limit Remaining\t8%\t2026-12-23T12:37:18Z\n",
            "Gemini Models\tFive Hour Limit Remaining\t50%\t2026-12-17T18:05:33Z\n",
            "Claude and GPT models\tWeekly Limit Remaining\t100%\t\n",
        );
        let usage = parse_agy_usage(text).expect("parses");
        let gemini = &usage["families"]["Gemini Models"];
        assert_eq!(gemini["state"], json!("ok"));
        assert_eq!(gemini["windows"]["weekly"]["percent"], json!(92.0));
        assert_eq!(gemini["windows"]["weekly"]["percent_remaining"], json!(8.0));
        assert!(gemini["windows"]["weekly"]["reset"].as_i64().is_some());
        assert_eq!(gemini["windows"]["five_hour"]["percent"], json!(50.0));
        assert_eq!(
            usage["families"]["Claude and GPT models"]["windows"]["weekly"]["percent"],
            json!(0.0)
        );
        assert!(parse_agy_usage("no table here").is_none());
    }

    #[test]
    fn agy_spent_window_marks_the_family_exhausted() {
        let text = "Gemini Models\tWeekly Limit Remaining\t0%\t2026-12-23T12:37:18Z\n";
        let usage = parse_agy_usage(text).expect("parses");
        assert_eq!(
            usage["families"]["Gemini Models"]["state"],
            json!("exhausted")
        );
        let state = antigravity_live_state(NOW, NOW - 5, &usage);
        assert_eq!(state["state"], json!("exhausted"));
        assert_eq!(state["source"], json!("agy usage"));
        assert_eq!(state["age_seconds"], json!(5));
    }
}
