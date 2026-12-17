//! Upstream addressing and response inspection: overrides, URL joins,
//! beta headers, rate-limit and request-id capture, error descriptions,
//! and in-band SSE error peeking.
//!
//! Moved out of `proxy.rs` without behavior change. `use super::*` keeps
//! the parent's items and imports in reach; the parent re-exports this
//! module, so callers keep their paths.

use super::*;

/// Whether an upstream `reqwest` send error is a transient transport
/// failure worth retrying on a fresh connection.
///
/// Ports Python's broadening (commits 2ce19c2c + 5d14080c) from the
/// narrow `(ConnectError, Timeout)` set to any `httpx.TransportError`.
/// The `httpx` transport family includes h2 stream resets
/// (`RemoteProtocolError`/`StreamReset`) and pooled keep-alive
/// connections closed mid-response (`incomplete chunked read`). Under
/// concurrent load a single poisoned HTTP/2 connection would otherwise
/// cascade every in-flight request to a 502 with no reconnect.
///
/// In `reqwest` these surface as connect/timeout errors OR as
/// request/body-level errors (`is_request` covers a stream reset while
/// sending; `is_body` covers an incomplete response body read). We
/// deliberately exclude `is_status`/`is_decode`/`is_builder`, which are
/// not transport-transient and must not be retried.
///
/// A TLS error after the handshake (a corrupt record, a fatal alert) is the
/// exception (upstream `854a6965`). It does not say whether upstream got the
/// whole request, so Python retries it only when httpcore's trace shows the
/// request write failed. reqwest and hyper expose no write phase: hyper's
/// body-write error kind has no public predicate, and on HTTP/2 a failed body
/// write reaches the caller only as the stream's error. So such an error is
/// never retried here; a retry could bill a POST twice. A handshake failure
/// is a connect error and stays retryable, as httpcore maps it to
/// `ConnectError`.
pub(crate) fn is_retryable_transport_error(e: &reqwest::Error) -> bool {
    if e.is_timeout() || e.is_connect() {
        return true;
    }
    (e.is_request() || e.is_body()) && !is_tls_record_error(e)
}

/// Whether `e`'s source chain holds a TLS failure. tokio-rustls hands rustls
/// failures to hyper as `io::Error(InvalidData, rustls::Error)`, and
/// `io::Error::source` skips its payload, so each `io::Error` is opened with
/// `get_ref`. On HTTP/2, h2 rebuilds that error as
/// `io::Error::new(kind, String)`, dropping the rustls type, so an
/// `InvalidData` kind counts too. Stale-pool failures (hyper's
/// `IncompleteMessage`/`ChannelClosed`, `BrokenPipe`, `ConnectionReset`,
/// `UnexpectedEof`) carry other kinds and stay retryable.
fn is_tls_record_error(e: &reqwest::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = cur {
        if err.is::<rustls::Error>() {
            return true;
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>()
            && (io.kind() == std::io::ErrorKind::InvalidData
                || io
                    .get_ref()
                    .is_some_and(|inner| inner.is::<rustls::Error>()))
        {
            return true;
        }
        cur = err.source();
    }
    false
}

/// Append a token to the `anthropic-beta` header, preserving existing tokens
/// and skipping if already present.
pub(super) fn append_anthropic_beta(headers: &mut http::HeaderMap, beta: &str) {
    const NAME: &str = "anthropic-beta";
    let existing = headers
        .get(NAME)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if existing.split(',').any(|t| t.trim() == beta) {
        return;
    }
    let merged = if existing.is_empty() {
        beta.to_string()
    } else {
        format!("{existing},{beta}")
    };
    if let Ok(val) = http::HeaderValue::from_str(&merged) {
        headers.insert(NAME, val);
    }
}

/// Per-request upstream base override, inserted into request
/// extensions by provider routes that forward to a different upstream
/// than `--upstream` (currently: the Azure AI Foundry route,
/// [`crate::foundry::handle_foundry_messages`], when
/// `Config::foundry_base_url` is configured). `forward_http` reads it
/// back out when building the upstream URL; absent extension means
/// `Config::upstream` as before.
#[derive(Clone, Debug)]
pub struct UpstreamOverride(pub url::Url);

/// The finished upstream URL for this request, path included.
///
/// [`UpstreamOverride`] names a base that the client's path is joined onto.
/// This names the URL to connect to verbatim. Route dispatch needs it: a
/// route's base may already carry the API version (`.../v1`, `.../v4`) that
/// the client path repeats, and a naive join would send `/v1/v1/...`
/// (upstream `92165d26`).
#[derive(Clone, Debug)]
pub struct UpstreamTarget(pub url::Url);

/// A chosen upstream and the only transport permitted to connect to it.
/// Keeping these together prevents later retry/continuation paths from
/// accidentally switching a caller-controlled URL back to the trusted client.
pub(super) struct SelectedUpstream {
    pub(super) base: url::Url,
    pub(super) client: reqwest::Client,
    pub(super) configured_http_proxy: bool,
    pub(super) allow_slow_path_probe: bool,
}

/// Resolve a per-request upstream override from the `x-headroom-base-url`
/// request header. Returns `Ok(None)` when the header is absent, empty, or
/// whitespace-only (after trimming); the caller then uses the default
/// upstream. The value is trimmed and a single trailing `/` is stripped,
/// matching the Python proxy's `.strip().rstrip("/")` contract.
///
/// A present value that does not parse, or that the upstream guard refuses
/// (private, loopback, link-local, metadata, off-allowlist), is
/// [`ProxyError::UnsafeUpstreamOverride`] (400). Falling back to the default
/// upstream would send the prompt and the auth the client meant for its own
/// gateway to a host it did not choose (upstream `491afe98` + `5023c84e`;
/// Python's generic routes in `proxy_routes.py` and our Gemini handler
/// refuse a malformed value the same way).
pub(super) async fn header_upstream_override(
    headers: &HeaderMap,
) -> Result<Option<crate::upstream_guard::ResolvedCallerUpstream>, ProxyError> {
    let Some(raw) = headers.get(crate::headers::UPSTREAM_OVERRIDE_HEADER) else {
        return Ok(None);
    };
    // Not visible ASCII, so no URL; still a value the client sent.
    let Ok(raw) = raw.to_str() else {
        return Err(ProxyError::UnsafeUpstreamOverride);
    };
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(None);
    }
    match url::Url::parse(trimmed) {
        Ok(url) => {
            let resolved =
                crate::upstream_guard::ResolvedCallerUpstream::resolve(url.clone()).await;
            if resolved.is_none() {
                tracing::warn!(
                    event = "upstream_override_rejected",
                    header = crate::headers::UPSTREAM_OVERRIDE_HEADER,
                    value = %loggable_url(&url),
                    "rejecting unsafe x-headroom-base-url"
                );
                return Err(ProxyError::UnsafeUpstreamOverride);
            }
            Ok(resolved)
        }
        Err(e) => {
            tracing::warn!(
                event = "upstream_override_parse_failed",
                header = crate::headers::UPSTREAM_OVERRIDE_HEADER,
                error = %e,
                "rejecting malformed x-headroom-base-url"
            );
            Err(ProxyError::UnsafeUpstreamOverride)
        }
    }
}

/// Build the upstream URL by joining the configured base with the incoming
/// path-and-query. Preserves '?' and the query string verbatim.
/// Scheme, host and port of a caller-supplied URL, for logs. Userinfo, path,
/// query and fragment can all carry a credential, so none of them is logged
/// (upstream `911c75ff`).
pub(crate) fn loggable_url(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or("<host>");
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

pub(crate) fn build_upstream_url(base: &url::Url, uri: &Uri) -> Result<url::Url, ProxyError> {
    join_upstream_path(base, uri.path(), uri.query())
}

/// Shared path-join helper used by HTTP and WebSocket handlers.
/// Appends `path` to `base`, preserving any base path prefix, then sets
/// `query`. Rejects (400) any path the URL parser would rewrite — dot
/// segments, backslashes — so the upstream always receives exactly the path
/// the client sent, under exactly the configured prefix. See
/// [`crate::upstream_path`].
pub(crate) fn join_upstream_path(
    base: &url::Url,
    path: &str,
    query: Option<&str>,
) -> Result<url::Url, ProxyError> {
    Ok(crate::upstream_path::join_request_path(base, path, query)?)
}

/// Assemble the client-bound upstream byte stream: re-prepend bytes peeked while
/// checking for a leading in-band error (`sse_prefix` is empty on paths that did
/// not peek, so that step is a no-op there), then wrap the stream so an early
/// drop retries from a held-back opening instead of reaching the client. The
/// retry loop above only ever saw the headers; this wrapper sits below CCR and
/// below the telemetry tee, so a discarded attempt is invisible to both.
pub(super) fn assemble_upstream_body(
    upstream_resp: reqwest::Response,
    sse_prefix: bytes::Bytes,
    retry_body: Option<bytes::Bytes>,
    is_sse: bool,
    status: StatusCode,
    retry: UpstreamBodyRetry,
    slow_upstream_probe: Option<crate::upstream_route_probe::SlowUpstreamProbe>,
) -> std::pin::Pin<Box<dyn futures_util::Stream<Item = reqwest::Result<bytes::Bytes>> + Send>> {
    let upstream_body = {
        let rest = upstream_resp.bytes_stream();
        let head =
            futures_util::stream::iter((!sse_prefix.is_empty()).then(|| Ok(sse_prefix.clone())));
        Box::pin(head.chain(rest))
    };
    let upstream_body =
        crate::upstream_route_probe::cancel_on_first_chunk(upstream_body, slow_upstream_probe);
    if let Some(body) = retry_body.filter(|_| {
        is_sse
            && status.is_success()
            && retry.enabled
            && retry.hold_bytes > 0
            && retry.max_attempts > 1
    }) {
        Box::pin(crate::sse::stream_retry::retry_on_early_drop(
            upstream_body,
            crate::sse::stream_retry::RetryContext {
                client: retry.client,
                method: retry.method,
                url: retry.url,
                headers: retry.headers,
                body,
                request_id: retry.request_id,
                max_attempts: retry.max_attempts,
                base_delay_ms: retry.base_delay_ms,
                max_delay_ms: retry.max_delay_ms,
                hold_bytes: retry.hold_bytes,
            },
        ))
    } else {
        Box::pin(upstream_body)
    }
}

/// By-value retry inputs for [`assemble_upstream_body`], cloned out of the live
/// request state at the call site so the stream wrapper owns what it needs.
pub(super) struct UpstreamBodyRetry {
    pub(super) enabled: bool,
    pub(super) hold_bytes: usize,
    pub(super) max_attempts: u32,
    pub(super) client: reqwest::Client,
    pub(super) method: reqwest::Method,
    pub(super) url: String,
    pub(super) headers: http::HeaderMap,
    pub(super) request_id: String,
    pub(super) base_delay_ms: u64,
    pub(super) max_delay_ms: u64,
}

/// Phase G PR-G3: extract upstream rate-limit headers from this response and
/// record them as gauges. The `provider` label comes from which upstream
/// `request-id` shape was seen (Anthropic vs OpenAI); when neither was detected
/// emission is skipped rather than guessed ("no silent fallbacks").
///
/// Also parses + records the Subscription/OAuth `unified-*` family, which the
/// `*-remaining` gauges never see on a Claude-subscription plan. A non-empty
/// unified snapshot is self-attributing, so no provider label is needed.
pub(super) fn record_upstream_rate_limits(
    headers: &http::HeaderMap,
    account_credential: Option<&str>,
    has_anthropic_request_id: bool,
    has_openai_request_id: bool,
    request_path: &str,
    request_id: &str,
) {
    let rate_limit_snapshot = crate::observability::extract_rate_limit_snapshot(headers);
    let rate_limit_provider: Option<&'static str> = if has_anthropic_request_id {
        Some(crate::observability::cache_hit_rate_provider::ANTHROPIC)
    } else if has_openai_request_id {
        // We can't distinguish chat vs responses purely from the
        // request-id header; the `request_path` is more specific.
        Some(if request_path.contains("/v1/responses") {
            crate::observability::cache_hit_rate_provider::OPENAI_RESPONSES
        } else {
            crate::observability::cache_hit_rate_provider::OPENAI_CHAT
        })
    } else {
        None
    };
    if let Some(provider) = rate_limit_provider {
        crate::observability::record_rate_limit_snapshot(
            provider,
            &rate_limit_snapshot,
            request_id,
        );
    } else if rate_limit_snapshot.remaining_requests.is_some()
        || rate_limit_snapshot.remaining_tokens.is_some()
        || rate_limit_snapshot.remaining_input_tokens.is_some()
        || rate_limit_snapshot.remaining_output_tokens.is_some()
    {
        // Headers present but provider unattributable. Log loud so
        // operators see the wire-format drift; do not emit unlabelled
        // metrics.
        tracing::debug!(
            event = "rate_limit_snapshot_unattributable",
            request_id = %request_id,
            path = %request_path,
            "rate-limit headers present but provider couldn't be inferred; skipping gauge emit"
        );
    }

    // Subscription / OAuth traffic carries the `anthropic-ratelimit-
    // unified-*` family instead of `*-remaining` — the headers above
    // stay None on a Claude-subscription plan, so the `*-remaining`
    // gauges never populate. Parse + record the unified family too so
    // subscription headroom (utilization per 5h/7d window) is visible.
    // Provider-agnostic: the unified prefix is Anthropic-specific, so a
    // non-empty snapshot is self-attributing.
    let unified_snapshot = crate::observability::extract_unified_rate_limit(headers);
    if !unified_snapshot.windows.is_empty()
        || unified_snapshot.overall_status.is_some()
        || unified_snapshot.fallback_percentage.is_some()
    {
        crate::observability::record_unified_rate_limit(&unified_snapshot, request_id);
        // Per-account view for GET /quota: the credential is the only stable
        // handle the proxy has on which subscription sent the turn.
        crate::handlers::quota::record_claude_account(
            account_credential,
            &unified_snapshot,
            crate::routed::usage_limit::now_unix(),
        );
    }
}

/// PR-A8 / P5-57: capture the upstream request id BEFORE the caller moves
/// `upstream_resp.headers()` into the response filter. Anthropic emits
/// `request-id` (lowercase, no `x-`); OpenAI emits `x-request-id`.
/// Returns `(anthropic, openai, preferred)`; when both are present the
/// Anthropic one wins since it is the path-shape the cache invariants lock down.
pub(super) fn capture_upstream_request_ids(
    headers: &http::HeaderMap,
) -> (Option<String>, Option<String>, Option<String>) {
    let anthropic = headers
        .get("request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let openai = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    // Prefer the provider-specific id whichever was set. Both
    // present is unusual but legal; prefer Anthropic since it's the
    // path-shape we lockdown with cache invariants.
    let preferred = anthropic.clone().or_else(|| openai.clone());
    (anthropic, openai, preferred)
}

/// The provider's own words for why it refused a request, as
/// `(error type, message)`.
///
/// Reads the two error envelopes the proxy forwards to — Anthropic's
/// `{"error": {"type", "message"}}` and OpenAI's `{"error": {"code", "message"}}`
/// — and returns those fields only. The raw body never reaches the log: an
/// unrecognised shape yields empty strings rather than whatever bytes the
/// upstream happened to send, because this runs on every failed request and the
/// log is not a place to spill unknown payloads.
pub(super) fn describe_upstream_error(body: &[u8]) -> (String, String) {
    const MAX_MESSAGE_CHARS: usize = 400;
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (String::from("unparsed"), String::new());
    };
    let Some(error) = value.get("error") else {
        return (String::from("no_error_field"), String::new());
    };
    let kind = error
        .get("type")
        .or_else(|| error.get("code"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let message: String = error
        .get("message")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(MAX_MESSAGE_CHARS)
        .collect();
    (kind, message)
}

/// Error types Anthropic reports in-band that a retry can plausibly clear.
/// `invalid_request_error` and friends are excluded: resending an identical
/// body gets an identical refusal.
pub(super) const RETRYABLE_IN_BAND_ERRORS: &[&str] =
    &["overloaded_error", "rate_limit_error", "api_error"];

/// Read just far enough into a streamed body to see whether it opens with an
/// error event, and hand back every byte consumed so the caller can put them
/// in front of the rest of the stream.
///
/// Returns `(prefix, Some(error_type))` when the first complete SSE event is a
/// retryable error, `(prefix, None)` otherwise. The prefix is always the exact
/// bytes read — on the ordinary path that is one `message_start` chunk, which
/// then leads the client's stream unchanged.
///
/// Bounded twice over: it stops at the first event terminator and gives up
/// after `MAX_PEEK_BYTES`. A body that never produces a blank line is a body
/// this proxy should not be buffering.
pub(super) async fn peek_leading_sse_error(
    resp: &mut reqwest::Response,
) -> (bytes::Bytes, Option<&'static str>) {
    /// One SSE event is a few hundred bytes; 16 KiB is slack, not a budget.
    const MAX_PEEK_BYTES: usize = 16 * 1024;

    let is_sse = resp
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("text/event-stream"))
        .unwrap_or(false);
    if !is_sse {
        return (bytes::Bytes::new(), None);
    }

    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    loop {
        // A transport error here is not ours to classify — hand back what we
        // have and let the normal stream path surface it.
        let Ok(chunk) = resp.chunk().await else {
            return (bytes::Bytes::from(buf), None);
        };
        let Some(chunk) = chunk else {
            // Body ended before a complete event. Nothing to retry on.
            return (bytes::Bytes::from(buf), None);
        };
        buf.extend_from_slice(&chunk);

        if let Some(end) = find_event_end(&buf) {
            let kind = leading_event_error_type(&buf[..end]);
            return (bytes::Bytes::from(buf), kind);
        }
        if buf.len() >= MAX_PEEK_BYTES {
            return (bytes::Bytes::from(buf), None);
        }
    }
}

/// Offset just past the first event terminator, tolerating CRLF.
pub(super) fn find_event_end(buf: &[u8]) -> Option<usize> {
    buf.windows(2)
        .position(|w| w == b"\n\n")
        .map(|i| i + 2)
        .or_else(|| buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4))
}

/// The retryable error type carried by one framed SSE event, if any.
pub(super) fn leading_event_error_type(event: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(event).ok()?;
    let data = text
        .lines()
        .find_map(|l| l.strip_prefix("data:"))
        .map(str::trim)?;
    let parsed: serde_json::Value = serde_json::from_str(data).ok()?;
    if parsed.get("type").and_then(serde_json::Value::as_str) != Some("error") {
        return None;
    }
    let kind = parsed
        .get("error")
        .and_then(|e| e.get("type"))
        .and_then(serde_json::Value::as_str)?;
    RETRYABLE_IN_BAND_ERRORS
        .iter()
        .find(|known| **known == kind)
        .copied()
}

/// Leading bytes of an upstream error body, for a log line that has to stay
/// one line. Upstream puts the useful part first.
pub(super) fn first_bytes(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.replace('\n', " ");
    }
    let mut end = limit;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}…[{} more bytes]",
        &s[..end].replace('\n', " "),
        s.len() - end
    )
}

/// The item an upstream 400 points at (`input[N]` / `messages[N]` in the
/// error text), with string values cut to 80 chars, or `-` when the error
/// names no index or the index is out of range.
pub(super) fn rejected_item_summary(
    detail: &str,
    request: &serde_json::Value,
    items_field: &str,
) -> String {
    let idx = detail
        .find(&format!("{items_field}["))
        .map(|start| start + items_field.len() + 1)
        .and_then(|start| {
            let digits: String = detail[start..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            digits.parse::<usize>().ok()
        });
    let Some(item) = idx.and_then(|i| request.get(items_field)?.get(i)) else {
        return "-".to_string();
    };
    fn shorten(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::String(s) if s.chars().count() > 80 => {
                serde_json::Value::String(format!("{}…", s.chars().take(80).collect::<String>()))
            }
            serde_json::Value::Array(a) => {
                serde_json::Value::Array(a.iter().map(shorten).collect())
            }
            serde_json::Value::Object(o) => {
                serde_json::Value::Object(o.iter().map(|(k, v)| (k.clone(), shorten(v))).collect())
            }
            other => other.clone(),
        }
    }
    format!("{}[{}]={}", items_field, idx.unwrap_or(0), shorten(item))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls_pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A real post-handshake TLS failure: the server reads the whole POST,
    /// then writes an application-data record that cannot decrypt. That is
    /// the case `854a6965` must not retry: upstream had the full request.
    async fn tls_error_after_request_written() -> reqwest::Error {
        crate::tls::install_process_crypto_provider();
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = ck.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key)
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            while !seen.ends_with(b"END-OF-BODY") {
                let n = tls.read(&mut buf).await.unwrap();
                assert!(n > 0, "client closed before the body arrived");
                seen.extend_from_slice(&buf[..n]);
            }
            // A TLS 1.3 application-data record of garbage, on the raw socket.
            let mut record = vec![0x17, 0x03, 0x03, 0x00, 0x20];
            record.extend_from_slice(&[0xAB; 32]);
            tls.get_mut().0.write_all(&record).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        });

        let client = crate::ssl_context::client_builder()
            .tls_certs_only([reqwest::Certificate::from_der(cert_der.as_ref()).unwrap()])
            .build()
            .unwrap();
        client
            .post(format!("https://localhost:{port}/v1/messages"))
            .body("{\"x\":1}END-OF-BODY")
            .send()
            .await
            .expect_err("a corrupt record must fail the request")
    }

    #[tokio::test]
    async fn tls_error_after_the_request_was_written_is_not_retried() {
        let e = tls_error_after_request_written().await;
        assert!(
            !e.is_connect() && e.is_request(),
            "expected a post-handshake request error, got {e:?}"
        );
        assert!(super::is_tls_record_error(&e), "no rustls error in {e:?}");
        assert!(!super::is_retryable_transport_error(&e));
    }

    /// The same failure over HTTP/2, which production upstreams negotiate.
    /// h2 rebuilds the io error as `io::Error::new(kind, String)`, so the
    /// `rustls::Error` is gone from the chain; only the `InvalidData` kind
    /// survives.
    async fn h2_tls_error_after_request_written() -> reqwest::Error {
        crate::tls::install_process_crypto_provider();
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_der = ck.cert.der().clone();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
        let mut config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der.clone()], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            // A second handle on the same socket, for the raw garbage write
            // while h2 owns the TLS stream.
            let std_tcp = tcp.into_std().unwrap();
            let raw = tokio::net::TcpStream::from_std(std_tcp.try_clone().unwrap()).unwrap();
            let tcp = tokio::net::TcpStream::from_std(std_tcp).unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
            let mut conn = h2::server::handshake(tls).await.unwrap();
            let (req, respond) = conn.accept().await.unwrap().unwrap();
            tokio::spawn(async move { while conn.accept().await.is_some() {} });
            let mut body = req.into_body();
            let mut seen = Vec::new();
            while let Some(chunk) = body.data().await {
                let chunk = chunk.unwrap();
                let _ = body.flow_control().release_capacity(chunk.len());
                seen.extend_from_slice(&chunk);
            }
            assert!(seen.ends_with(b"END-OF-BODY"), "body cut short");
            let mut record = vec![0x17, 0x03, 0x03, 0x00, 0x20];
            record.extend_from_slice(&[0xAB; 32]);
            let mut raw = raw;
            raw.write_all(&record).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            drop(respond);
        });

        let client = crate::ssl_context::client_builder()
            .tls_certs_only([reqwest::Certificate::from_der(cert_der.as_ref()).unwrap()])
            .build()
            .unwrap();
        let resp = client
            .post(format!("https://localhost:{port}/v1/messages"))
            .body("{\"x\":1}END-OF-BODY")
            .send()
            .await;
        resp.expect_err("a corrupt record must fail the request")
    }

    #[tokio::test]
    async fn h2_tls_error_after_the_request_was_written_is_not_retried() {
        let e = h2_tls_error_after_request_written().await;
        assert!(
            !e.is_connect() && e.is_request(),
            "expected a post-handshake request error, got {e:?}"
        );
        assert!(super::is_tls_record_error(&e), "no TLS error in {e:?}");
        assert!(!super::is_retryable_transport_error(&e));
    }

    /// Upstream `854a6965`: a TLS error after the request was written ends
    /// as 502 with no `Retry-After`. A 503 would tell the client to re-send a
    /// POST the provider may already be running.
    #[tokio::test]
    async fn tls_error_after_the_request_was_written_answers_502_without_retry_after() {
        use axum::response::IntoResponse;
        let errors = [
            tls_error_after_request_written().await,
            h2_tls_error_after_request_written().await,
        ];
        for e in errors {
            let resp = crate::error::ProxyError::Upstream(e).into_response();
            assert_eq!(resp.status(), http::StatusCode::BAD_GATEWAY);
            assert!(resp.headers().get(http::header::RETRY_AFTER).is_none());
            assert!(resp.headers().get("x-headroom-retryable").is_none());
        }
    }

    /// A pooled connection the server closed after reading the request:
    /// hyper's `IncompleteMessage`, the stale-pool case retries exist for.
    #[tokio::test]
    async fn a_connection_closed_before_the_response_is_still_retried() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 4096];
            while !seen.ends_with(b"END-OF-BODY") {
                let n = tcp.read(&mut buf).await.unwrap();
                assert!(n > 0);
                seen.extend_from_slice(&buf[..n]);
            }
        });
        let e = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/"))
            .body("END-OF-BODY")
            .send()
            .await
            .unwrap_err();
        assert!(e.is_request(), "expected a request error, got {e:?}");
        assert!(!super::is_tls_record_error(&e), "{e:?}");
        assert!(super::is_retryable_transport_error(&e));
        // And it still reaches the client as 503 + Retry-After.
        use axum::response::IntoResponse;
        let resp = crate::error::ProxyError::Upstream(e).into_response();
        assert_eq!(resp.status(), http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(resp.headers().get(http::header::RETRY_AFTER).is_some());
    }

    #[tokio::test]
    async fn a_refused_connection_is_still_retried() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let e = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{port}/"))
            .send()
            .await
            .unwrap_err();
        assert!(super::is_retryable_transport_error(&e));
    }
}
