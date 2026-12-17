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
//!   ahead is exhausted too).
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

use std::net::SocketAddr;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use serde_json::{Value, json};

use crate::codex_rate_limits::CodexRateLimitSnapshot;
use crate::proxy::AppState;
use crate::routed::usage_limit::UsageLimit;

/// Backends that read their state from a file in the quota dir.
const FILE_BACKENDS: &[&str] = &["antigravity"];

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
    let dir = quota_dir();
    for name in FILE_BACKENDS {
        let contents = std::fs::read_to_string(dir.join(format!("{name}.json"))).ok();
        backends.insert(
            (*name).to_string(),
            file_state(now, name, contents.as_deref()),
        );
    }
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
    let from_headers = ["primary", "secondary"]
        .iter()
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
}
