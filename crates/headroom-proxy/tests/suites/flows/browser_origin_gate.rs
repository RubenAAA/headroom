//! A page open in the user's browser must not drive the proxy (upstream
//! `ab1d0292`).
//!
//! The harness binds `127.0.0.1`, so every request here arrives from a
//! loopback peer and skips the token check — the position a browser on the
//! user's own machine is in. A `text/plain` POST needs no CORS preflight, so
//! without this gate the proxy forwards it with the credentials it holds.

use super::common;

use common::start_proxy;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn upstream() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&upstream)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/files"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
        .mount(&upstream)
        .await;
    upstream
}

const BODY: &str = r#"{"model":"claude-3-5-haiku-20241022","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;

async fn upstream_hits(upstream: &MockServer) -> usize {
    upstream.received_requests().await.map_or(0, |r| r.len())
}

#[tokio::test]
async fn a_cross_site_text_plain_post_is_refused_before_upstream() {
    let upstream = upstream().await;
    let proxy = start_proxy(&upstream.uri()).await;
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("origin", "https://evil.example")
        .header("sec-fetch-site", "cross-site")
        .header("content-type", "text/plain")
        .body(BODY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "cross-origin request rejected");
    assert_eq!(upstream_hits(&upstream).await, 0);
    proxy.shutdown().await;
}

/// `<img src>` / `<script src>` GETs carry no `Origin`, but do carry
/// `Sec-Fetch-Site`.
#[tokio::test]
async fn a_cross_site_subresource_get_is_refused() {
    let upstream = upstream().await;
    let proxy = start_proxy(&upstream.uri()).await;
    let resp = reqwest::Client::new()
        .get(format!("{}/v1/files", proxy.url()))
        .header("sec-fetch-site", "cross-site")
        .header("sec-fetch-mode", "no-cors")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    assert_eq!(upstream_hits(&upstream).await, 0);
    proxy.shutdown().await;
}

/// Claude Code and Codex CLI send no `Origin`; they must keep working.
#[tokio::test]
async fn a_cli_client_without_origin_is_forwarded() {
    let upstream = upstream().await;
    let proxy = start_proxy(&upstream.uri()).await;
    let resp = reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("x-api-key", "sk-test")
        .body(BODY)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(upstream_hits(&upstream).await, 1);
    proxy.shutdown().await;
}

/// The dashboard is a loopback page and keeps its access.
#[tokio::test]
async fn a_loopback_page_is_forwarded() {
    let upstream = upstream().await;
    let proxy = start_proxy(&upstream.uri()).await;
    let resp = reqwest::Client::new()
        .get(format!("{}/v1/files", proxy.url()))
        .header("origin", proxy.url())
        .header("sec-fetch-site", "same-origin")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(upstream_hits(&upstream).await, 1);
    proxy.shutdown().await;
}
