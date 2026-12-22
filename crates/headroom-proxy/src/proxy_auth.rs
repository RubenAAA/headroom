//! Inbound authentication for the data-plane routes.
//!
//! `HEADROOM_PROXY_TOKEN` was parsed into [`crate::config::Config`] and then
//! read by nothing: the flag existed, the docs described it, and every `/v1/*`
//! route stayed open. A configured-but-unenforced credential is worse than no
//! flag at all, because an operator who sets it believes the proxy is closed.
//!
//! The trust boundary is the one the admin and debug routes already use
//! (`crate::loopback_guard`): a caller on loopback is the operator, anyone else
//! must present the token. Health probes stay open so an orchestrator can
//! check a container that binds a non-loopback interface.
//!
//! One gate covers both transports. A WebSocket upgrade reaches
//! `proxy::app::catch_all` as an ordinary HTTP GET and only becomes a
//! socket once `WebSocketUpgrade::from_request_parts` succeeds, so a router
//! layer sees the handshake like any other request. The Python proxy needed a
//! second, separate middleware here, because Starlette's `BaseHTTPMiddleware`
//! passes any non-`http` scope straight through and its `/v1/responses` and
//! `/v1/live` upgrades slipped past the HTTP gate — the POST on a path was
//! authenticated while the upgrade on that same path was not.

use axum::extract::{ConnectInfo, State};
use axum::http::{Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;

use crate::proxy::AppState;

/// Probe endpoints that answer without a token.
///
/// An orchestrator health-checking a container that binds `0.0.0.0` is not
/// authenticated and should not have to be. These return no request data.
const AUTH_EXEMPT_PATHS: &[&str] = &["/health", "/healthz", "/livez", "/readyz"];

/// The caller's token, from either accepted carrier.
///
/// `Authorization: Bearer` is what a programmatic client sends by default;
/// `x-headroom-proxy-token` exists for callers whose `Authorization` header is
/// already spoken for by the upstream provider's own credential. Never read
/// from the query string: that lands in access logs and browser history.
fn bearer_proxy_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())?;
    if auth.get(..7)?.eq_ignore_ascii_case("bearer ") {
        let token = auth[7..].trim();
        if !token.is_empty() {
            return Some(token);
        }
    }
    None
}

fn dedicated_proxy_token(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get("x-headroom-proxy-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

pub fn read_proxy_token(headers: &axum::http::HeaderMap) -> Option<String> {
    // Prefer the dedicated carrier because Authorization is commonly already
    // occupied by the provider's own bearer credential.
    dedicated_proxy_token(headers)
        .or_else(|| bearer_proxy_token(headers))
        .map(str::to_string)
}

/// Compare without letting the time taken reveal how much of the token matched.
///
/// A byte-by-byte `==` returns as soon as it finds a difference, which turns a
/// secret into a per-character guessing game against a remote timer. Length is
/// not hidden — it is not the secret.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Whether an `Authorization` value carries `expected` as its bearer token.
///
/// Parsing matches [`bearer_proxy_token`] (case-insensitive scheme, trimmed
/// credential) and the comparison is constant-time. Any other value — a
/// provider credential, a non-bearer scheme, non-UTF8 bytes — is kept.
fn is_proxy_bearer(value: &axum::http::HeaderValue, expected: &str) -> bool {
    let Ok(auth) = value.to_str() else {
        return false;
    };
    let Some(token) = auth
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("bearer "))
        .map(|_| auth[7..].trim())
    else {
        return false;
    };
    !token.is_empty() && constant_time_eq(token.as_bytes(), expected.as_bytes())
}

/// Remove the proxy credential from headers about to travel further in.
///
/// Port of upstream `0147cf02` (`scrub_proxy_token_headers`): the provider
/// handlers build their upstream headers from the inbound request, so a
/// token sent as `Authorization: Bearer <token>` was forwarded verbatim to
/// Anthropic/OpenAI and ended up in a third party's request logs (and could
/// flip Anthropic auth-mode classification). `X-Headroom-Proxy-Token` is
/// always dropped; `Authorization` is dropped only when it is the configured
/// token — any other value is a provider credential and is kept.
fn scrub_proxy_token_headers(headers: &mut axum::http::HeaderMap, expected: &str) {
    headers.remove("x-headroom-proxy-token");
    if !headers.contains_key(axum::http::header::AUTHORIZATION) {
        return;
    }
    let kept: Vec<axum::http::HeaderValue> = headers
        .get_all(axum::http::header::AUTHORIZATION)
        .into_iter()
        .filter(|v| !is_proxy_bearer(v, expected))
        .cloned()
        .collect();
    headers.remove(axum::http::header::AUTHORIZATION);
    for v in kept {
        headers.append(axum::http::header::AUTHORIZATION, v);
    }
}

/// Set on the request by [`proxy_auth_gate`] when the caller presented a
/// valid proxy token. Downstream gates (rate-limit identity, operator reads)
/// treat its presence as "authenticated at the gate": the token headers are
/// scrubbed by then, so they cannot re-verify. Loopback-exempt and
/// health-probe-exempt requests never carry it. Port of upstream's
/// `request.state.proxy_authenticated` (commit `6fb7cadf`).
#[derive(Clone, Copy, Debug)]
pub struct ProxyTokenAuthenticated;

/// Proof, sent upstream, that this front authenticated the caller with the
/// token. Same name and derivation as Python's `FRONT_RELAY_PROOF_HEADER` /
/// `front_relay_proof`: the Python proxy behind the front accepts it in
/// place of the token this front strips. Removed from every inbound request.
pub const RELAY_PROOF_HEADER: &str = "x-headroom-front-proof";

/// Set to `1` on every request relayed for a [`NonLocalCaller`], whatever
/// `Host` is sent and in every mode, and removed from what clients send.
/// Not a secret: it only takes trust away. The Python proxy never treats a
/// request carrying it as local (loopback or container-alias `Host`), so a
/// remote caller cannot borrow a local name it would trust from this
/// process's loopback connection.
pub const FRONT_REMOTE_HEADER: &str = "x-headroom-front-remote";
const RELAY_PROOF_CONTEXT: &[u8] = b"headroom-front-relay-v1\0";

/// Request extension: the caller is not local (not a loopback peer with a
/// loopback `Host`). The forward path then never sends it upstream with a
/// loopback `Host`, so the upstream's local-only routes (`/admin`, `/debug`,
/// `/settings`, ...) do not treat a relayed caller as local.
#[derive(Clone, Copy, Debug)]
pub struct NonLocalCaller;

/// Request extension: the [`RELAY_PROOF_HEADER`] value to send upstream,
/// set only for a non-local caller that presented the token here.
#[derive(Clone, Debug)]
pub struct RelayProof(pub axum::http::HeaderValue);

/// `Host` sent upstream in place of one that may name loopback, for a
/// [`NonLocalCaller`]. A reserved name (RFC 2606), never the caller's own
/// value.
pub const NON_LOCAL_HOST: &str = "headroom-remote.invalid";

fn peer_is_loopback(addr: &SocketAddr) -> bool {
    addr.ip().to_canonical().is_loopback()
}

/// Lowercase hex SHA-256 of a fixed context and the token: the
/// [`RELAY_PROOF_HEADER`] value. Derived, so the token itself never leaves
/// this process. Matches Python's `front_relay_proof`.
pub fn relay_proof(token: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(RELAY_PROOF_CONTEXT);
    hasher.update(token.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Conservative superset of what the Python proxy treats as a loopback
/// `Host`: anything [`crate::loopback_guard::is_loopback_host_header`]
/// accepts, an unreadable value, and any value with an IPv6 zone (`%`),
/// since Python's `ipaddress` accepts scoped literals such as `[::1%lo]`.
fn may_name_loopback(value: Option<&str>) -> bool {
    match value {
        None => true,
        Some(v) => v.contains('%') || crate::loopback_guard::is_loopback_host_header(Some(v)),
    }
}

/// Python's `_CONTAINER_HOST_ALIASES`, on any port; case and a trailing
/// dot ignored. The Python proxy trusts them from a loopback peer (Docker
/// Desktop delivers container callers to the host from 127.0.0.1); this
/// front does not, they only decide which caller-chosen `Host` it relays.
pub(crate) fn names_container_host_alias(value: &str) -> bool {
    let host = value.trim();
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    let host = host.strip_suffix('.').unwrap_or(host);
    ["host.docker.internal", "host.containers.internal"]
        .iter()
        .any(|alias| host.eq_ignore_ascii_case(alias))
}

/// What the front tells its upstream about a caller it relays, on HTTP and
/// WebSocket alike: the remote marker for a [`NonLocalCaller`], and, when
/// that caller presented the token and the upstream is a
/// `--python-upstream` address that may take it, the relay proof standing
/// in for the stripped token. A local caller's request is left as it is.
pub(crate) fn insert_relay_identity(
    headers: &mut axum::http::HeaderMap,
    extensions: &axum::http::Extensions,
    upstream: &url::Url,
    python_upstream: bool,
) {
    if extensions.get::<NonLocalCaller>().is_none() {
        return;
    }
    headers.insert(
        FRONT_REMOTE_HEADER,
        axum::http::HeaderValue::from_static("1"),
    );
    if let Some(proof) = extensions.get::<RelayProof>()
        && python_upstream
        && upstream_takes_relay_proof(upstream)
    {
        headers.insert(RELAY_PROOF_HEADER, proof.0.clone());
    }
}

/// Whether a `--python-upstream` upstream may receive the relay proof: the
/// Python proxy on this machine, addressed as a loopback IP literal,
/// `localhost`, or (from a container) a container host alias.
pub(crate) fn upstream_takes_relay_proof(upstream: &url::Url) -> bool {
    match upstream.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.to_canonical().is_loopback(),
        Some(url::Host::Domain(name)) => {
            name.eq_ignore_ascii_case("localhost") || names_container_host_alias(name)
        }
        None => false,
    }
}

/// For a [`NonLocalCaller`]: [`NON_LOCAL_HOST`] when the upstream is the
/// Python proxy (`--python-upstream`), which tells relayed callers apart by
/// that name, or when the `Host` that would be sent may name loopback; else
/// `None` (keep it, so a generic backend can route on the caller's `Host`).
/// That `Host` is the explicit outgoing one (`--no-rewrite-host`), else the
/// upstream URL's authority. Judged on the value, not on the upstream
/// address, so an upstream name that resolves to loopback cannot be paired
/// with a loopback `Host`.
pub(crate) fn host_override_for_non_local(
    outgoing: Option<&axum::http::HeaderValue>,
    upstream: &url::Url,
    python_upstream: bool,
) -> Option<axum::http::HeaderValue> {
    if python_upstream {
        return Some(axum::http::HeaderValue::from_static(NON_LOCAL_HOST));
    }
    let replace = match outgoing {
        // A Host the caller chose (`--no-rewrite-host`): never one the
        // Python proxy would trust as local, container aliases included.
        Some(h) => {
            let value = h.to_str().ok();
            may_name_loopback(value) || value.is_some_and(names_container_host_alias)
        }
        // The upstream URL's own authority: a generic backend configured as
        // `http://host.docker.internal:4000` keeps the name it routes on.
        None => may_name_loopback(
            upstream
                .host_str()
                .map(|h| match upstream.port() {
                    Some(port) => format!("{h}:{port}"),
                    None => h.to_owned(),
                })
                .as_deref(),
        ),
    };
    replace.then(|| axum::http::HeaderValue::from_static(NON_LOCAL_HOST))
}

/// Port of upstream `d99779da`: only GET health probes skip the token.
fn health_probe_exempt(method: &Method, path: &str) -> bool {
    *method == Method::GET && AUTH_EXEMPT_PATHS.contains(&path)
}

/// `GET`/`HEAD /api/hello`, also under a `/p/<project>` prefix.
fn is_hello_probe(method: &Method, path: &str) -> bool {
    (*method == Method::GET || *method == Method::HEAD)
        && crate::project_context::split_project_path(path).1 == "/api/hello"
}

/// The loopback listener's rules when no token is configured. A loopback peer
/// under a foreign `Host` is refused. A caller a trusted gateway relays may use
/// the proxy, but not under a loopback `Host`: the operator routes trust the
/// TCP peer and `Host`, and the peer is the gateway.
fn gate_without_token(
    req: &mut Request<axum::body::Body>,
    peer: Option<SocketAddr>,
    local: bool,
    loopback_host: bool,
    health_probe: bool,
) -> Option<Response> {
    if local || !peer.as_ref().is_some_and(peer_is_loopback) {
        return None;
    }
    if loopback_host {
        req.headers_mut().insert(
            axum::http::header::HOST,
            axum::http::HeaderValue::from_static(NON_LOCAL_HOST),
        );
        return None;
    }
    if health_probe {
        return None;
    }
    tracing::warn!(
        event = "proxy_loopback_host_rejected",
        method = %req.method(),
        path = %req.uri().path(),
        peer = ?peer,
        "refused a loopback peer under a non-loopback Host"
    );
    Some(
        (
            StatusCode::FORBIDDEN,
            "request to a loopback listener under a non-loopback Host rejected: \
             use 127.0.0.1 or localhost, or set HEADROOM_PROXY_TOKEN and send it",
        )
            .into_response(),
    )
}

/// Refuse untrusted browser pages, then require `HEADROOM_PROXY_TOKEN` from
/// non-loopback callers.
///
/// The token check declines to act when no token is configured, which keeps
/// the default single-user setup working exactly as before. The browser check
/// always runs (see [`crate::browser_origin`]).
pub async fn proxy_auth_gate(
    State(state): State<AppState>,
    mut req: Request<axum::body::Body>,
    next: Next,
) -> Response {
    // Only this process may vouch for a caller upstream, or mark it remote.
    req.headers_mut().remove(RELAY_PROOF_HEADER);
    req.headers_mut().remove(FRONT_REMOTE_HEADER);

    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    let loopback_peer = peer.as_ref().is_some_and(peer_is_loopback);

    // A loopback peer under a `Host` that does not name loopback is the
    // shape of a browser page whose hostname was pointed at 127.0.0.1, so it
    // is treated like a remote peer: with a token configured it must present
    // it (401 otherwise), and without one it is refused (403). A browser
    // always sends a Host, so a loopback peer with neither a Host header nor
    // a URI authority is a raw client on this machine: local, whatever the
    // HTTP version.
    let host_header = req.headers().get(axum::http::header::HOST);
    let authority = req.uri().authority().map(|a| a.as_str());
    let host = match host_header {
        Some(h) => h.to_str().ok(),
        None => authority,
    };
    let hostless = host_header.is_none() && authority.is_none();
    // A trusted gateway in front of this listener forwards the real client in
    // `X-Forwarded-For`: a remote caller must not inherit the gateway's
    // loopback exemption by choosing a loopback `Host`.
    let peer_ip = peer.map(|p| p.ip().to_string());
    let client_ip = crate::forwarded_headers::resolve_client_ip(
        peer_ip.as_deref(),
        req.headers(),
        &state.trusted_gateway_cidrs,
    );
    let loopback_host = hostless || crate::loopback_guard::is_loopback_host_header(host);
    let local =
        loopback_peer && crate::loopback_guard::is_loopback_host(Some(&client_ip)) && loopback_host;

    // Before the token check: loopback callers skip it, and a page in the
    // user's browser reaches the proxy as a loopback caller (upstream
    // `ab1d0292`).
    let peer_ip = peer.map(|p| p.ip().to_string());
    if let Some(refusal) = crate::browser_origin::refuse_untrusted_browser(
        req.method(),
        req.uri().path(),
        req.headers(),
        peer_ip.as_deref(),
        &state.trusted_gateway_cidrs,
    ) {
        return refusal;
    }

    let path = req.uri().path();
    // Health probes are exempt, but only plain GETs: a load balancer asks;
    // anything else on these paths still proves the token first.
    let health_probe = health_probe_exempt(req.method(), path);
    let token = state.config.proxy_token.as_deref();
    let mut authenticated = false;

    if let Some(expected) = token {
        if !local && !health_probe {
            // Claude Code's `HEAD /api/hello` reachability probe never
            // carries the proxy token, so every remote client logged one
            // rejection per process. Answer it here with an empty 200: no
            // log line, and never relayed upstream anonymously (upstream
            // `673831a4`).
            if is_hello_probe(req.method(), path) {
                return StatusCode::OK.into_response();
            }

            // Accept either carrier independently. In particular, a provider
            // bearer token in Authorization must not shadow a correct
            // dedicated proxy token.
            let candidates = [
                dedicated_proxy_token(req.headers()),
                bearer_proxy_token(req.headers()),
            ];
            let presented = candidates.iter().any(Option::is_some);
            let ok = candidates
                .into_iter()
                .flatten()
                .any(|token| constant_time_eq(token.as_bytes(), expected.as_bytes()));

            if !ok {
                // Reason distinguishes "sent nothing" from "sent something
                // wrong" for the operator reading logs; neither branch echoes
                // what was sent.
                let reason = if !presented { "missing" } else { "invalid" };
                tracing::warn!(
                    event = "proxy_auth_rejected",
                    path = %path,
                    peer = ?peer,
                    reason = reason,
                    "rejected an unauthenticated non-loopback request"
                );
                return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
            }
            authenticated = true;
        }
        // Still scrub a local caller: a token sent in `Authorization` on a
        // route that forwards client headers would otherwise leak it
        // upstream exactly like a remote caller's.
        scrub_proxy_token_headers(req.headers_mut(), expected);
    } else if let Some(refusal) =
        gate_without_token(&mut req, peer, local, loopback_host, health_probe)
    {
        return refusal;
    }

    // Authenticated at the gate: downstream gates (rate-limit identity,
    // operator reads) treat its presence as proof. The token headers are
    // scrubbed by then, so they cannot re-verify.
    if authenticated {
        req.extensions_mut().insert(ProxyTokenAuthenticated);
    }
    if !local {
        req.extensions_mut().insert(NonLocalCaller);
        if authenticated
            && let Some(expected) = token
            && let Ok(proof) = axum::http::HeaderValue::from_str(&relay_proof(expected))
        {
            req.extensions_mut().insert(RelayProof(proof));
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    #[test]
    fn bearer_token_is_read() {
        assert_eq!(
            read_proxy_token(&headers(&[("authorization", "Bearer s3cret")])).as_deref(),
            Some("s3cret")
        );
    }

    /// Header names are case-insensitive over the wire, and so is the scheme
    /// token in `Authorization` — a client sending `bearer` must not be told
    /// its credential is missing.
    #[test]
    fn bearer_scheme_is_case_insensitive() {
        assert_eq!(
            read_proxy_token(&headers(&[("authorization", "bearer s3cret")])).as_deref(),
            Some("s3cret")
        );
    }

    #[test]
    fn dedicated_header_is_read() {
        assert_eq!(
            read_proxy_token(&headers(&[("x-headroom-proxy-token", "s3cret")])).as_deref(),
            Some("s3cret")
        );
    }

    /// An `Authorization` header carrying the upstream provider's own key is
    /// not a proxy token, and must not be mistaken for one.
    #[test]
    fn non_bearer_authorization_is_not_a_token() {
        assert_eq!(
            read_proxy_token(&headers(&[("authorization", "Basic abc")])),
            None
        );
    }

    #[test]
    fn empty_bearer_is_not_a_token() {
        assert_eq!(
            read_proxy_token(&headers(&[("authorization", "Bearer   ")])),
            None
        );
    }

    #[test]
    fn missing_headers_yield_nothing() {
        assert_eq!(read_proxy_token(&headers(&[])), None);
    }

    #[test]
    fn constant_time_eq_matches_only_identical_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    /// Port of upstream `0147cf02` (`TestScrubProxyTokenHeaders`): the proxy
    /// credential must never travel further, while a provider credential in
    /// the same carrier must survive.
    #[test]
    fn scrub_removes_matching_bearer_case_insensitive() {
        for scheme in ["Bearer", "bearer", "BEARER"] {
            let mut h = headers(&[("authorization", &format!("{scheme} s3cret"))]);
            scrub_proxy_token_headers(&mut h, "s3cret");
            assert!(!h.contains_key("authorization"), "scheme {scheme}");
        }
    }

    #[test]
    fn scrub_keeps_a_provider_bearer() {
        let mut h = headers(&[("authorization", "Bearer sk-ant-real-key")]);
        scrub_proxy_token_headers(&mut h, "s3cret");
        assert_eq!(
            h.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer sk-ant-real-key")
        );
    }

    #[test]
    fn scrub_keeps_non_bearer_schemes() {
        let mut h = headers(&[("authorization", "Basic abc")]);
        scrub_proxy_token_headers(&mut h, "s3cret");
        assert!(h.contains_key("authorization"));
    }

    #[test]
    fn scrub_handles_duplicate_authorization_per_value() {
        let mut h = HeaderMap::new();
        h.append("authorization", "Bearer s3cret".parse().unwrap());
        h.append("authorization", "Bearer sk-ant-real-key".parse().unwrap());
        scrub_proxy_token_headers(&mut h, "s3cret");
        let kept: Vec<_> = h
            .get_all("authorization")
            .into_iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(kept, vec!["Bearer sk-ant-real-key"]);
    }

    #[test]
    fn scrub_always_drops_the_dedicated_header() {
        let mut h = headers(&[
            ("x-headroom-proxy-token", "s3cret"),
            ("authorization", "Bearer sk-ant-real-key"),
        ]);
        scrub_proxy_token_headers(&mut h, "s3cret");
        assert!(!h.contains_key("x-headroom-proxy-token"));
        assert!(h.contains_key("authorization"));
    }

    #[test]
    fn scrub_keeps_non_utf8_authorization() {
        let mut h = HeaderMap::new();
        h.insert(
            "authorization",
            axum::http::HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
        );
        scrub_proxy_token_headers(&mut h, "s3cret");
        assert!(h.contains_key("authorization"));
    }

    #[test]
    fn scrub_empty_bearer_is_not_a_token() {
        let mut h = headers(&[("authorization", "Bearer   ")]);
        scrub_proxy_token_headers(&mut h, "s3cret");
        assert!(h.contains_key("authorization"));
    }

    /// Only GET health probes skip the token (upstream `d99779da`): a POST
    /// to the same path must still prove the token.
    #[test]
    fn only_get_health_probes_are_exempt() {
        for path in ["/health", "/healthz", "/livez", "/readyz"] {
            assert!(health_probe_exempt(&Method::GET, path), "{path}");
            assert!(!health_probe_exempt(&Method::POST, path), "{path}");
            assert!(!health_probe_exempt(&Method::PUT, path), "{path}");
            assert!(!health_probe_exempt(&Method::DELETE, path), "{path}");
        }
        assert!(!health_probe_exempt(&Method::GET, "/v1/messages"));
        assert!(!health_probe_exempt(&Method::GET, "/metrics"));
    }

    #[test]
    fn relay_proof_matches_python() {
        // headroom.proxy.server.front_relay_proof("abc")
        assert_eq!(
            relay_proof("abc"),
            "33d9db219abd5b185118a8980948fe91930384fdf1a44fa3a964fcdb670be2e3"
        );
    }

    #[test]
    fn loopback_host_header_matches_python() {
        for ok in [
            "127.0.0.1:8787",
            "localhost",
            "LOCALHOST:1",
            "[::1]:8787",
            "::1",
            "127.1.2.3",
        ] {
            assert!(
                crate::loopback_guard::is_loopback_host_header(Some(ok)),
                "{ok}"
            );
        }
        for bad in [
            "",
            "evil.example",
            "evil.example:8787",
            "10.0.0.1:8787",
            "[::1",
            "localhost.evil.example",
        ] {
            assert!(
                !crate::loopback_guard::is_loopback_host_header(Some(bad)),
                "{bad}"
            );
        }
        assert!(!crate::loopback_guard::is_loopback_host_header(None));
    }

    #[test]
    fn non_local_caller_never_gets_a_loopback_host_upstream() {
        let up = |u: &str| url::Url::parse(u).unwrap();
        let hv = |h: &str| axum::http::HeaderValue::from_str(h).unwrap();
        let alias = up("http://headroom-upstream.internal:8788");
        let loopback = up("http://127.0.0.1:8788");
        // --no-rewrite-host: the caller's Host is what would be sent.
        for host in [
            "localhost",
            "127.0.0.1:8787",
            "[::1]:8787",
            "[::1%lo]:8787",
            "::1%lo",
        ] {
            assert_eq!(
                host_override_for_non_local(Some(&hv(host)), &alias, false).unwrap(),
                NON_LOCAL_HOST,
                "{host}"
            );
        }
        // Rewritten Host on a loopback upstream: the reserved name.
        assert_eq!(
            host_override_for_non_local(None, &loopback, false).unwrap(),
            NON_LOCAL_HOST
        );
        // Not loopback: left alone.
        assert!(host_override_for_non_local(None, &alias, false).is_none());
        // The container host aliases the Python proxy trusts from loopback.
        for host in [
            "host.docker.internal",
            "HOST.DOCKER.INTERNAL.:8787",
            "host.containers.internal:443",
        ] {
            assert_eq!(
                host_override_for_non_local(Some(&hv(host)), &loopback, false).unwrap(),
                NON_LOCAL_HOST,
                "{host}"
            );
        }
        // A generic upstream addressed by a container name keeps it (default
        // Host rewriting); only a caller-chosen alias is replaced.
        let container = up("http://host.docker.internal:4000");
        assert!(host_override_for_non_local(None, &container, false).is_none());
        // A generic loopback backend keeps a public Host it may route on.
        assert!(
            host_override_for_non_local(Some(&hv("proxy.example")), &loopback, false).is_none()
        );
        // The Python proxy (--python-upstream) always gets the reserved name.
        assert_eq!(
            host_override_for_non_local(Some(&hv("proxy.example")), &loopback, true).unwrap(),
            NON_LOCAL_HOST
        );
    }

    #[test]
    fn relay_identity_only_goes_to_a_trusted_upstream() {
        let proof = axum::http::HeaderValue::from_str(&relay_proof("abc")).unwrap();
        let identity = |upstream: &str, python: bool, remote: bool, proved: bool| {
            let mut ext = axum::http::Extensions::new();
            if remote {
                ext.insert(NonLocalCaller);
            }
            if proved {
                ext.insert(RelayProof(proof.clone()));
            }
            let mut headers = HeaderMap::new();
            insert_relay_identity(&mut headers, &ext, &upstream.parse().unwrap(), python);
            (
                headers.get(FRONT_REMOTE_HEADER).cloned(),
                headers.get(RELAY_PROOF_HEADER).cloned(),
            )
        };
        let marker = Some(axum::http::HeaderValue::from_static("1"));
        for upstream in [
            "http://host.docker.internal:8788",
            "http://host.containers.internal:8788",
            "http://127.0.0.1:8788",
            "http://localhost:8788",
        ] {
            assert_eq!(
                identity(upstream, true, true, true),
                (marker.clone(), Some(proof.clone()))
            );
            // Without --python-upstream the marker still goes, the proof never.
            assert_eq!(
                identity(upstream, false, true, true),
                (marker.clone(), None)
            );
            // A remote caller that did not present the token: marker only.
            assert_eq!(
                identity(upstream, true, true, false),
                (marker.clone(), None)
            );
            // A local caller: nothing.
            assert_eq!(identity(upstream, true, false, false), (None, None));
        }
        assert_eq!(
            identity("http://proxy.internal.example:8788", true, true, true),
            (marker, None)
        );
    }
}
