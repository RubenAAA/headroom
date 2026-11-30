//! Browser provenance: which web pages may make the proxy act.
//!
//! The proxy adds credentials it holds (routed Codex auth, provider env keys,
//! extra headers) to what it forwards, and a loopback caller skips
//! `HEADROOM_PROXY_TOKEN`. A page open in the user's browser reaches the proxy
//! as a loopback caller and can POST a JSON body as `Content-Type: text/plain`,
//! which needs no CORS preflight. CORS only stops the page reading the answer;
//! the proxy has already sent the request. So the Origin rule the WebSocket
//! routes always had now covers every HTTP request too (upstream `ab1d0292`).
//!
//! Claude Code, Codex CLI and the SDKs send no `Origin`, and pass untouched.
//!
//! `*` in `HEADROOM_WS_ORIGINS` / `HEADROOM_CORS_ORIGINS` matches nothing here
//! (upstream `d9ae7ad7`). It is a CORS answer (which pages may read a
//! response), and loosening CORS for a remote dashboard must not let every
//! page drive the proxy.

use axum::http::HeaderMap;

use crate::forwarded_headers::{IpCidr, has_same_origin_or_no_provenance, peer_is_trusted_gateway};

const WS_ALLOWED_ORIGINS_ENV: &str = "HEADROOM_WS_ORIGINS";
const CORS_ALLOWED_ORIGINS_ENV: &str = "HEADROOM_CORS_ORIGINS";

/// Normalize an origin to `scheme://host[:port]` with default ports elided.
/// Port of `openai.py::_normalize_origin`.
pub(crate) fn normalize_origin(origin: &str) -> Option<String> {
    let parsed = url::Url::parse(origin.trim()).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    // `Url::port()` already elides the scheme-default port for
    // http/https/ws/wss, matching the Python default-port logic.
    match parsed.port() {
        Some(p) => Some(format!("{scheme}://{host}:{p}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

/// Loopback-origin check. Port of `openai.py::_is_loopback_ws_origin`.
fn is_loopback_origin(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    // `host_str` keeps IPv6 brackets (`[::1]`), which no IP parser accepts.
    let host = parsed
        .host_str()
        .map(|h| h.trim_start_matches('[').trim_end_matches(']'));
    crate::loopback_guard::is_loopback_host(host)
}

fn is_listed(origin: &str, listed: &[String]) -> bool {
    let Some(normalized) = normalize_origin(origin) else {
        // Not http(s)/ws(s) (`vscode-webview://…`, `app://…`): only an exact
        // listing can allow it.
        let origin = origin.trim();
        return listed.iter().any(|a| a.trim().eq_ignore_ascii_case(origin));
    };
    listed
        .iter()
        .filter_map(|a| normalize_origin(a))
        .any(|a| a == normalized)
}

/// Split an origin list, dropping blanks and `*`.
fn parse_origin_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "*")
        .map(str::to_string)
        .collect()
}

fn env_nonblank(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.trim().is_empty())
}

/// WebSocket origin policy. Port of `openai.py::_is_allowed_websocket_origin`:
/// missing Origin → allowed; present → loopback-only unless the allowlist
/// matches. A `*` never reaches `allowed` (see [`allowed_ws_origins_from_env`]).
pub(crate) fn is_allowed_websocket_origin(
    origin: Option<&str>,
    allowed: Option<&[String]>,
) -> bool {
    let Some(origin) = origin.filter(|o| !o.is_empty()) else {
        return true;
    };
    match allowed {
        None => is_loopback_origin(origin),
        Some(allowed) => is_listed(origin, allowed),
    }
}

/// Read `HEADROOM_WS_ORIGINS` (fallback `HEADROOM_CORS_ORIGINS`) into a list.
/// `*` is dropped; a list left empty means the loopback default (`None`).
pub(crate) fn allowed_ws_origins_from_env() -> Option<Vec<String>> {
    let raw =
        env_nonblank(WS_ALLOWED_ORIGINS_ENV).or_else(|| env_nonblank(CORS_ALLOWED_ORIGINS_ENV))?;
    Some(parse_origin_list(&raw)).filter(|l| !l.is_empty())
}

/// Every origin an operator listed in either variable, `*` excluded.
fn listed_origins_from_env() -> Vec<String> {
    [WS_ALLOWED_ORIGINS_ENV, CORS_ALLOWED_ORIGINS_ENV]
        .into_iter()
        .filter_map(env_nonblank)
        .flat_map(|raw| parse_origin_list(&raw))
        .collect()
}

/// A loopback `Host`, counting `*.localhost` names (RFC 6761: they always
/// resolve to loopback, so no page can rebind one).
fn is_loopback_name(host: Option<&str>) -> bool {
    if crate::loopback_guard::is_loopback_host_header(host) {
        return true;
    }
    let Some(host) = host.map(str::trim) else {
        return false;
    };
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    name.to_ascii_lowercase()
        .trim_end_matches('.')
        .ends_with(".localhost")
}

/// True for a browser request from a page the proxy does not trust.
///
/// Port of upstream `_is_refused_browser_request`. With a non-empty `Origin`,
/// these pass: loopback pages (the dashboard), origins listed in
/// `HEADROOM_WS_ORIGINS` / `HEADROOM_CORS_ORIGINS`, and, for a non-loopback
/// peer only, a page served from this proxy's own address (a remote
/// dashboard). A loopback peer gets no same-origin pass: there a non-loopback
/// `Host` means a page's hostname was pointed at 127.0.0.1. Without `Origin`,
/// a cross-site subresource load (`<img>`, `<script>`) still announces itself
/// with `Sec-Fetch-Site: cross-site`, refused unless it is a top-level
/// navigation.
fn is_refused_browser_request(
    headers: &HeaderMap,
    peer_host: Option<&str>,
    gateway_cidrs: &[IpCidr],
    listed: &[String],
) -> bool {
    let header_str = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(origin) = headers.get("origin").filter(|v| !v.is_empty()) {
        // Non-UTF8 bytes cannot name an allowed origin.
        let Ok(origin) = origin.to_str() else {
            return true;
        };
        if is_loopback_origin(origin) || is_listed(origin, listed) {
            return false;
        }
        let Some(host) = header_str("host").filter(|h| !h.is_empty()) else {
            return true;
        };
        if crate::loopback_guard::is_loopback_host(peer_host) {
            return true;
        }
        // Same scheme rule as `can_view_dashboard_metadata`: the forwarded
        // proto counts only from a trusted gateway.
        let scheme = if peer_is_trusted_gateway(peer_host, gateway_cidrs) {
            header_str("x-forwarded-proto").unwrap_or("http")
        } else {
            "http"
        };
        return !has_same_origin_or_no_provenance(
            host,
            Some(origin),
            header_str("referer"),
            scheme,
        );
    }
    // DNS rebinding: once a page's hostname resolves to 127.0.0.1 its fetches
    // are same-origin, so a GET carries no Origin and would pass. Browsers
    // still send `Sec-Fetch-Site` and `Sec-Fetch-Dest`, and the page's `Host`
    // is its own hostname, not a loopback one. Node's fetch sends only
    // `Sec-Fetch-Mode`, so SDK clients dialling a loopback alias still pass.
    // A same-host gateway that keeps a public `Host` must rewrite it.
    let from_browser =
        headers.contains_key("sec-fetch-site") || headers.contains_key("sec-fetch-dest");
    if from_browser
        && crate::loopback_guard::is_loopback_host(peer_host)
        && !is_loopback_name(header_str("host"))
    {
        return true;
    }
    let lower = |name: &str| header_str(name).unwrap_or("").to_ascii_lowercase();
    lower("sec-fetch-site") == "cross-site" && lower("sec-fetch-mode") != "navigate"
}

/// The HTTP gate: a 403 for an untrusted browser request, `None` otherwise.
pub(crate) fn refuse_untrusted_browser(
    method: &axum::http::Method,
    path: &str,
    headers: &HeaderMap,
    peer_host: Option<&str>,
    gateway_cidrs: &[IpCidr],
) -> Option<axum::response::Response> {
    use axum::response::IntoResponse;

    if !is_refused_browser_request(
        headers,
        peer_host,
        gateway_cidrs,
        &listed_origins_from_env(),
    ) {
        return None;
    }
    tracing::warn!(
        event = "proxy_browser_origin_rejected",
        method = %method,
        path = %path,
        origin = ?headers.get("origin"),
        sec_fetch_site = ?headers.get("sec-fetch-site"),
        "refused a request from an untrusted browser origin"
    );
    Some(
        (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(serde_json::json!({
                "error": "cross-origin request rejected",
                "hint": "add this page's origin to HEADROOM_WS_ORIGINS to allow it",
            })),
        )
            .into_response(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hm(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(v).unwrap(),
            );
        }
        m
    }

    fn refused(pairs: &[(&str, &str)], peer: &str, listed: &[&str]) -> bool {
        let listed: Vec<String> = listed.iter().map(|s| s.to_string()).collect();
        is_refused_browser_request(&hm(pairs), Some(peer), &[], &listed)
    }

    #[test]
    fn origin_missing_is_allowed() {
        assert!(is_allowed_websocket_origin(None, None));
        assert!(is_allowed_websocket_origin(Some(""), None));
    }

    #[test]
    fn origin_loopback_allowed_without_env() {
        assert!(is_allowed_websocket_origin(
            Some("http://localhost:3000"),
            None
        ));
        assert!(is_allowed_websocket_origin(Some("http://127.0.0.1"), None));
        assert!(!is_allowed_websocket_origin(
            Some("https://evil.example.com"),
            None
        ));
    }

    #[test]
    fn origin_env_allowlist() {
        let allowed = vec!["https://app.example.com".to_string()];
        assert!(is_allowed_websocket_origin(
            Some("https://app.example.com"),
            Some(&allowed)
        ));
        assert!(is_allowed_websocket_origin(
            // default port elided on both sides
            Some("https://app.example.com:443"),
            Some(&allowed)
        ));
        assert!(!is_allowed_websocket_origin(
            Some("https://other.example.com"),
            Some(&allowed)
        ));
    }

    /// Upstream `d9ae7ad7`: `*` matches nothing, and a list holding only `*`
    /// keeps the loopback default.
    #[test]
    fn wildcard_waives_nothing() {
        assert!(parse_origin_list("*").is_empty());
        assert!(parse_origin_list(" * , ").is_empty());
        assert_eq!(
            parse_origin_list("*, https://app.example.com"),
            vec!["https://app.example.com".to_string()]
        );
        let wild = vec!["*".to_string()];
        assert!(!is_allowed_websocket_origin(
            Some("https://anything.example.com"),
            Some(&wild)
        ));
        assert!(refused(
            &[
                ("origin", "https://anything.example.com"),
                ("host", "127.0.0.1:8787")
            ],
            "127.0.0.1",
            &["*"],
        ));
    }

    #[test]
    fn normalize_origin_cases() {
        assert_eq!(
            normalize_origin("HTTPS://App.Example.COM:443").as_deref(),
            Some("https://app.example.com")
        );
        assert_eq!(
            normalize_origin("http://h:8080").as_deref(),
            Some("http://h:8080")
        );
        assert_eq!(normalize_origin("ftp://x"), None);
        assert_eq!(normalize_origin("not a url"), None);
    }

    #[test]
    fn http_gate_passes_clients_without_browser_provenance() {
        assert!(!refused(&[("host", "127.0.0.1:8787")], "127.0.0.1", &[]));
        assert!(!refused(
            &[("origin", ""), ("host", "127.0.0.1:8787")],
            "127.0.0.1",
            &[]
        ));
        // Same-site fetches and top-level navigations carry Sec-Fetch-Site too.
        let host = ("host", "localhost:8787");
        assert!(!refused(
            &[("sec-fetch-site", "same-origin"), host],
            "127.0.0.1",
            &[]
        ));
        assert!(!refused(
            &[("sec-fetch-site", "none"), host],
            "127.0.0.1",
            &[]
        ));
        assert!(!refused(
            &[
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "navigate"),
                host
            ],
            "127.0.0.1",
            &[],
        ));
    }

    /// A rebound hostname makes the page same-origin: its GET carries no
    /// Origin, but its `Host` is the page's own name and the browser still
    /// sends `Sec-Fetch-*`.
    #[test]
    fn http_gate_refuses_a_rebound_hostname() {
        let fetch = ("sec-fetch-site", "same-origin");
        assert!(refused(
            &[fetch, ("host", "rebind.example:8787")],
            "127.0.0.1",
            &[]
        ));
        assert!(refused(&[fetch], "127.0.0.1", &[]));
        assert!(!refused(&[fetch, ("host", "[::1]:8787")], "::1", &[]));
        // A CLI sends no Sec-Fetch-*, whatever name it dialled; Node's fetch
        // sends only Sec-Fetch-Mode.
        assert!(!refused(&[("host", "my-box.local:8787")], "127.0.0.1", &[]));
        let node = [("sec-fetch-mode", "cors"), ("host", "my-box:8787")];
        assert!(!refused(&node, "127.0.0.1", &[]));
        // `*.localhost` always resolves to loopback.
        let dash = [fetch, ("host", "dash.localhost:8787")];
        assert!(!refused(&dash, "127.0.0.1", &[]));
        // A browser navigation sends Sec-Fetch-Dest without Sec-Fetch-Site.
        let nav = [("sec-fetch-dest", "document"), ("host", "rebind.example")];
        assert!(refused(&nav, "127.0.0.1", &[]));
    }

    #[test]
    fn non_web_origins_pass_only_when_listed_exactly() {
        let origin = ("origin", "vscode-webview://abc123");
        let host = ("host", "127.0.0.1:8787");
        assert!(refused(&[origin, host], "127.0.0.1", &[]));
        assert!(!refused(
            &[origin, host],
            "127.0.0.1",
            &["vscode-webview://ABC123"]
        ));
        assert!(refused(
            &[origin, host],
            "127.0.0.1",
            &["vscode-webview://other"]
        ));
    }

    #[test]
    fn http_gate_refuses_cross_site_pages() {
        let host = ("host", "127.0.0.1:8787");
        assert!(refused(
            &[("origin", "https://evil.example"), host],
            "127.0.0.1",
            &[]
        ));
        assert!(refused(&[("origin", "null"), host], "127.0.0.1", &[]));
        assert!(refused(
            &[
                ("sec-fetch-site", "Cross-Site"),
                ("sec-fetch-mode", "no-cors")
            ],
            "127.0.0.1",
            &[],
        ));
    }

    #[test]
    fn http_gate_passes_loopback_and_listed_pages() {
        let host = ("host", "127.0.0.1:8787");
        assert!(!refused(
            &[("origin", "http://localhost:8787"), host],
            "127.0.0.1",
            &[]
        ));
        assert!(!refused(
            &[("origin", "http://[::1]:3000"), host],
            "127.0.0.1",
            &[]
        ));
        assert!(!refused(
            &[("origin", "https://dash.example.com"), host],
            "127.0.0.1",
            &["https://dash.example.com"],
        ));
    }

    /// A remote dashboard served from the proxy's own address passes; the
    /// same headers from a loopback peer mean DNS rebinding, and do not.
    #[test]
    fn same_origin_pass_is_for_remote_peers_only() {
        let pairs = [
            ("origin", "http://10.0.0.5:8787"),
            ("host", "10.0.0.5:8787"),
        ];
        assert!(!refused(&pairs, "10.0.0.9", &[]));
        assert!(refused(&pairs, "127.0.0.1", &[]));
        assert!(refused(
            &[("origin", "http://evil.example"), ("host", "10.0.0.5:8787")],
            "10.0.0.9",
            &[],
        ));
        assert!(refused(
            &[("origin", "http://10.0.0.5:8787")],
            "10.0.0.9",
            &[]
        ));
    }
}
