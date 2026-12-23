//! A routed upstream's spent plan quota, answered at once instead of retried.
//!
//! The ChatGPT backend answers a Codex turn whose plan quota is spent with a
//! 429 whose body says so (`error.type = "usage_limit_reached"`, with
//! `plan_type`, `limit_window_minutes`, `resets_at`, `resets_in_seconds`) and
//! no `Retry-After`. Treated as an ordinary 429, the proxy spent its own
//! backoff on it and handed back a bare 429 that Claude Code reads as
//! "Server is temporarily limiting requests" and retries for minutes: 101 of
//! them on 2026-12-15 across about ten subagent launches, for a limit that
//! lifted four days later.
//!
//! [`peek`] reads a non-Zen 429 body once in `send_with_retry`. A spent quota
//! (that type, or a reset further out than the proxy's own wait cap) is not
//! retried; the response carries a [`UsageLimit`] extension, and the error
//! arm answers with [`client_response`]: the Anthropic error shape,
//! `x-should-retry: false` (the Anthropic SDK stops on it) and `Retry-After`
//! until the reset. A short 429 without those markers keeps the backoff.
//!
//! The reset is also remembered per upstream route and account ([`remember`],
//! [`active`]), so later turns on that route get the same answer without an
//! upstream call until the reset passes. Every [`RECHECK_SECS`] one turn goes
//! upstream anyway: a plan reset by hand lifts the quota days before the reset
//! the 429 named, and nothing else would notice (2026-12-23). An accepted turn
//! drops the entry, another 429 renews it. State is process-global like
//! `upstream_gate::HOLDS`; keys include the upstream authority, so tests with
//! their own mock servers do not share entries.

use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// A spent plan quota, as the upstream described it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UsageLimit {
    /// Who to name in the message: `Codex` for the ChatGPT plan quota.
    pub(crate) family: String,
    pub(crate) plan_type: Option<String>,
    pub(crate) window_minutes: Option<u64>,
    /// Unix seconds when the quota resets.
    pub(crate) resets_at: i64,
}

/// How long a spent-quota answer is trusted before one turn re-checks it.
pub(crate) const RECHECK_SECS: i64 = 15 * 60;

/// Per route: the limit and when upstream last named it (or a re-check began).
static LIMITS: LazyLock<Mutex<HashMap<String, (UsageLimit, i64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The model family a route's quota belongs to. The ChatGPT backend and any
/// body naming a plan are the Codex subscription; otherwise the host.
fn family_for(upstream_url: &str, has_plan: bool) -> String {
    let host = crate::routed::upstream_gate::upstream_host(upstream_url).unwrap_or_default();
    if host.ends_with("chatgpt.com") || has_plan {
        "Codex".to_string()
    } else if host.ends_with("openai.com") {
        "OpenAI".to_string()
    } else if host.is_empty() {
        "Upstream".to_string()
    } else {
        host
    }
}

/// Read a 429 body as a spent quota. `None` for anything else, including a
/// short rate limit whose reset falls inside `wait_cap_ms`.
pub(crate) fn parse(
    status: u16,
    body: &[u8],
    upstream_url: &str,
    now: i64,
    wait_cap_ms: u64,
) -> Option<UsageLimit> {
    if status != 429 {
        return None;
    }
    let json: Value = serde_json::from_slice(body).ok()?;
    let error = json.get("error").unwrap_or(&json);
    let typed = error.get("type").and_then(Value::as_str) == Some("usage_limit_reached")
        || error.get("code").and_then(Value::as_str) == Some("usage_limit_reached");
    let resets_at = error.get("resets_at").and_then(Value::as_i64).or_else(|| {
        error
            .get("resets_in_seconds")
            .and_then(Value::as_i64)
            .map(|s| now.saturating_add(s))
    });
    let far = resets_at
        .is_some_and(|at| at.saturating_sub(now).saturating_mul(1000) > wait_cap_ms as i64);
    if !typed && !far {
        return None;
    }
    let plan_type = error
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(UsageLimit {
        family: family_for(upstream_url, plan_type.is_some()),
        window_minutes: error.get("limit_window_minutes").and_then(Value::as_u64),
        plan_type,
        resets_at: resets_at.unwrap_or(now),
    })
}

/// Read a 429's body and hand the response back rebuilt, with a
/// [`UsageLimit`] extension when the body names a spent quota.
pub(crate) async fn peek(
    r: reqwest::Response,
    upstream_url: &str,
    wait_cap_ms: u64,
) -> (reqwest::Response, Option<UsageLimit>) {
    let (status, headers) = (r.status(), r.headers().clone());
    let text: Bytes = r.bytes().await.unwrap_or_default();
    let limit = parse(
        status.as_u16(),
        &text,
        upstream_url,
        now_unix(),
        wait_cap_ms,
    );
    let mut rebuilt = http::Response::new(text);
    *rebuilt.status_mut() = status;
    *rebuilt.headers_mut() = headers;
    if let Some(limit) = limit.clone() {
        rebuilt.extensions_mut().insert(limit);
    }
    (reqwest::Response::from(rebuilt), limit)
}

/// `send_with_retry`'s look at each answer: a non-Zen 429 naming a spent
/// quota comes back marked (see [`is_marked`]), remembered for its route and
/// logged. Everything else passes as it came. Zen's 429s belong to its lane
/// moves and hold.
pub(crate) async fn screen(
    result: Result<reqwest::Response, reqwest::Error>,
    is_zen: bool,
    upstream_url: &str,
    headers: &HeaderMap,
    wait_cap_ms: u64,
    (attempt, request_id): (u32, &str),
) -> Result<reqwest::Response, reqwest::Error> {
    let r = match result {
        Ok(r) if !is_zen && r.status() == StatusCode::TOO_MANY_REQUESTS => r,
        Ok(r) if !is_zen && r.status().is_success() => {
            forget(&route_key(upstream_url, headers));
            return Ok(r);
        }
        other => return other,
    };
    let (r, limit) = peek(r, upstream_url, wait_cap_ms).await;
    if let Some(limit) = limit {
        remember(&route_key(upstream_url, headers), &limit, now_unix());
        tracing::warn!(
            event = "routed_usage_limit_reached",
            family = %limit.family,
            plan_type = limit.plan_type.as_deref().unwrap_or_default(),
            window_minutes = limit.window_minutes.unwrap_or_default(),
            resets_at = limit.resets_at,
            attempt,
            request_id = %request_id,
            "upstream plan quota is spent; returning without retry"
        );
    }
    Ok(r)
}

/// Whether [`screen`] marked this response as a spent quota.
pub(crate) fn is_marked(r: &reqwest::Response) -> bool {
    r.extensions().get::<UsageLimit>().is_some()
}

/// The answer for a route whose quota is remembered as spent, while its
/// reset is ahead. `eligible` is false for Zen and for a turn the router
/// moved here, which falls back on the upstream's own answer instead.
pub(crate) fn answer_if_remembered(
    eligible: bool,
    upstream_url: &str,
    headers: &HeaderMap,
    request_id: &str,
) -> Option<Response> {
    if !eligible {
        return None;
    }
    let now = now_unix();
    let limit = active(&route_key(upstream_url, headers), now)?;
    tracing::info!(
        event = "routed_usage_limit_cached",
        family = %limit.family,
        resets_at = limit.resets_at,
        request_id = %request_id,
        "plan quota still spent; answering without an upstream call"
    );
    Some(client_response(&limit, now))
}

/// The quota's key: upstream authority plus the ChatGPT account, so two
/// accounts on one backend do not block each other.
pub(crate) fn route_key(upstream_url: &str, headers: &HeaderMap) -> String {
    let authority = url::Url::parse(upstream_url)
        .ok()
        .map(|u| {
            format!(
                "{}:{}",
                u.host_str().unwrap_or_default(),
                u.port_or_known_default().unwrap_or_default()
            )
        })
        .unwrap_or_else(|| upstream_url.to_string());
    let account = headers
        .get("chatgpt-account-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    format!("{authority}|{account}")
}

pub(crate) fn remember(key: &str, limit: &UsageLimit, now: i64) {
    if let Ok(mut map) = LIMITS.lock() {
        map.insert(key.to_string(), (limit.clone(), now));
    }
}

/// Upstream accepted a turn on `key`: its quota is not spent.
pub(crate) fn forget(key: &str) {
    if let Ok(mut map) = LIMITS.lock() {
        map.remove(key);
    }
}

/// The remembered limit for `key`, while its reset is still ahead. `None` also
/// for the one turn per [`RECHECK_SECS`] that should ask upstream again.
pub(crate) fn active(key: &str, now: i64) -> Option<UsageLimit> {
    let mut map = LIMITS.lock().ok()?;
    match map.get_mut(key) {
        Some((limit, seen)) if limit.resets_at > now => {
            if now - *seen >= RECHECK_SECS {
                *seen = now;
                return None;
            }
            Some(limit.clone())
        }
        Some(_) => {
            map.remove(key);
            None
        }
        None => None,
    }
}

/// Every remembered limit whose reset is still ahead, for `GET /quota`. One due
/// for a re-check is left out, so the launch guard lets that turn through.
pub(crate) fn active_all(now: i64) -> Vec<UsageLimit> {
    LIMITS
        .lock()
        .map(|map| {
            map.values()
                .filter(|(limit, seen)| limit.resets_at > now && now - seen < RECHECK_SECS)
                .map(|(limit, _)| limit.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn window_label(minutes: u64) -> String {
    if minutes > 0 && minutes.is_multiple_of(1440) {
        format!("{}-day window", minutes / 1440)
    } else if minutes > 0 && minutes.is_multiple_of(60) {
        format!("{}-hour window", minutes / 60)
    } else {
        format!("{minutes}-minute window")
    }
}

fn wait_label(secs: i64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    match (d, h) {
        (0, 0) => format!("{}m", m.max(1)),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// "Codex usage limit reached (team plan, 7-day window); resets 2026-12-19
/// 13:54 UTC (in 3d 20h). ..."
pub(crate) fn message(limit: &UsageLimit, now: i64) -> String {
    let mut detail = Vec::new();
    if let Some(plan) = &limit.plan_type {
        detail.push(format!("{plan} plan"));
    }
    if let Some(minutes) = limit.window_minutes {
        detail.push(window_label(minutes));
    }
    let detail = if detail.is_empty() {
        String::new()
    } else {
        format!(" ({})", detail.join(", "))
    };
    let when = chrono::DateTime::from_timestamp(limit.resets_at, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| "at an unknown time".to_string());
    format!(
        "{} usage limit reached{detail}; resets {when} (in {}). Not retried: choose another model until then.",
        limit.family,
        wait_label(limit.resets_at.saturating_sub(now).max(0)),
    )
}

/// The 429 the client gets: Anthropic error JSON, `x-should-retry: false`,
/// and `Retry-After` in whole seconds until the reset.
pub(crate) fn client_response(limit: &UsageLimit, now: i64) -> Response {
    let retry_after = limit.resets_at.saturating_sub(now).max(1);
    let body = serde_json::json!({
        "type": "error",
        "error": {
            "type": "rate_limit_error",
            "message": message(limit, now),
        }
    });
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header("content-type", "application/json")
        .header("x-should-retry", "false")
        .header(http::header::RETRY_AFTER, retry_after.to_string())
        .body(Body::from(body.to_string()))
        .expect("static response")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_797_355_000;
    const CHATGPT: &str = "https://chatgpt.com/backend-api/codex/responses";

    fn spent_body() -> Vec<u8> {
        json!({"error": {
            "type": "usage_limit_reached",
            "message": "The usage limit has been reached",
            "plan_type": "team",
            "resets_at": 1_797_688_470,
            "limit_window_minutes": 10080,
            "resets_in_seconds": 333_470,
        }})
        .to_string()
        .into_bytes()
    }

    #[test]
    fn the_logged_codex_body_is_a_spent_quota() {
        let limit = parse(429, &spent_body(), CHATGPT, NOW, 30_000).unwrap();
        assert_eq!(limit.family, "Codex");
        assert_eq!(limit.plan_type.as_deref(), Some("team"));
        assert_eq!(limit.window_minutes, Some(10080));
        assert_eq!(limit.resets_at, 1_797_688_470);
        let text = message(&limit, NOW);
        assert!(
            text.starts_with(
                "Codex usage limit reached (team plan, 7-day window); resets 2026-12-19 13:54 UTC (in 3d 20h)"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_type_alone_is_enough() {
        let body = json!({"error": {"type": "usage_limit_reached"}}).to_string();
        let limit = parse(429, body.as_bytes(), CHATGPT, NOW, 30_000).unwrap();
        assert_eq!(limit.resets_at, NOW);
        assert!(message(&limit, NOW).starts_with("Codex usage limit reached; resets "));
    }

    #[test]
    fn a_far_reset_without_the_type_is_a_spent_quota() {
        let body = json!({"error": {"type": "rate_limit_exceeded", "resets_in_seconds": 3600}})
            .to_string();
        let limit = parse(
            429,
            body.as_bytes(),
            "https://api.openai.com/v1",
            NOW,
            30_000,
        )
        .unwrap();
        assert_eq!(limit.family, "OpenAI");
        assert_eq!(limit.resets_at, NOW + 3600);
    }

    #[test]
    fn a_short_rate_limit_is_not() {
        let body =
            json!({"error": {"type": "rate_limit_exceeded", "resets_in_seconds": 5}}).to_string();
        assert_eq!(parse(429, body.as_bytes(), CHATGPT, NOW, 30_000), None);
        assert_eq!(parse(429, b"rate limited", CHATGPT, NOW, 30_000), None);
        assert_eq!(
            parse(
                429,
                br#"{"error":{"message":"rate limited"}}"#,
                CHATGPT,
                NOW,
                30_000
            ),
            None
        );
        assert_eq!(parse(500, &spent_body(), CHATGPT, NOW, 30_000), None);
    }

    #[test]
    fn the_client_response_refuses_retry_and_names_the_reset() {
        let limit = parse(429, &spent_body(), CHATGPT, NOW, 30_000).unwrap();
        let resp = client_response(&limit, NOW);
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers()["x-should-retry"], "false");
        assert_eq!(resp.headers()["retry-after"], "333470");
        assert_eq!(resp.headers()["content-type"], "application/json");
    }

    #[test]
    fn windows_and_waits_read_naturally() {
        assert_eq!(window_label(10080), "7-day window");
        assert_eq!(window_label(300), "5-hour window");
        assert_eq!(window_label(45), "45-minute window");
        assert_eq!(wait_label(30), "1m");
        assert_eq!(wait_label(3 * 3600 + 120), "3h 2m");
    }

    #[test]
    fn a_remembered_limit_expires_at_its_reset() {
        let mut headers = HeaderMap::new();
        headers.insert("chatgpt-account-id", "acct_unit".parse().unwrap());
        let key = route_key("https://unit-test.invalid/v1/responses", &headers);
        assert_eq!(key, "unit-test.invalid:443|acct_unit");
        let limit = UsageLimit {
            family: "Codex".into(),
            plan_type: None,
            window_minutes: None,
            resets_at: NOW + 60,
        };
        remember(&key, &limit, NOW);
        assert_eq!(active(&key, NOW), Some(limit));
        assert_eq!(active(&key, NOW + 60), None);
        assert_eq!(active(&key, NOW), None, "an expired entry is dropped");
        let other = route_key("https://unit-test.invalid/v1/responses", &HeaderMap::new());
        assert_eq!(active(&other, NOW), None);
    }

    #[test]
    fn one_turn_per_interval_rechecks_and_success_forgets() {
        let key = "recheck-test.invalid:443|";
        let limit = UsageLimit {
            family: "recheck-test".into(),
            plan_type: None,
            window_minutes: None,
            resets_at: NOW + 4 * 86_400,
        };
        let listed = |now| active_all(now).contains(&limit);
        remember(key, &limit, NOW);
        assert!(active(key, NOW + RECHECK_SECS - 1).is_some());
        let due = NOW + RECHECK_SECS;
        assert!(
            !listed(due),
            "the launch guard must let the re-check through"
        );
        assert_eq!(active(key, due), None, "one turn asks upstream");
        assert!(active(key, due).is_some(), "the next turn does not");
        assert!(listed(due));
        forget(key);
        assert_eq!(active(key, due), None);
    }
}
