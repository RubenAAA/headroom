//! WEB-01: a client-chosen upstream that resolves inward is refused with 400.
//!
//! `x-headroom-base-url` is client-controlled, so honouring a destination in
//! private or loopback space would let any caller read back whatever the proxy
//! can reach and it cannot — cloud metadata, an internal admin port. Python's
//! `headroom/proxy/upstream_guard.py` resolves the host and refuses; this
//! covers the Rust port of that policy on the request path.
//!
//! Refused, not ignored (upstream `491afe98` + `5023c84e`): falling back to
//! the configured upstream would send the prompt and the auth the client
//! meant for its own gateway to a host it did not name. So neither the
//! internal target nor the default upstream may see the request.
//!
//! Its own test binary on purpose. `HEADROOM_ALLOWED_BASE_URLS` is
//! process-global, and `integration_upstream_override_header.rs` sets it to
//! permit exactly the loopback destinations this file needs refused.

use super::common;

use common::start_proxy;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn messages_body() -> serde_json::Value {
    json!({
        "model": "glm-5.2",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}]
    })
}

/// An override pointing at loopback is a 400, and the configured upstream
/// never sees the client's key.
#[tokio::test]
async fn loopback_override_is_refused_not_sent_to_the_configured_upstream() {
    assert!(
        std::env::var("HEADROOM_ALLOWED_BASE_URLS").is_err(),
        "the allowlist must be unset here or the guard under test is bypassed"
    );

    let default_upstream = MockServer::start().await;
    let internal_target = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "default"})))
        .expect(0)
        .mount(&default_upstream)
        .await;
    // The stand-in for an internal service. It must never be reached.
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "internal"})))
        .expect(0)
        .mount(&internal_target)
        .await;

    let proxy = start_proxy(&default_upstream.uri()).await;

    let resp = reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("x-api-key", "gateway-key")
        .header("x-headroom-base-url", internal_target.uri())
        .json(&messages_body())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.text().await.unwrap(),
        "Rejected unsafe upstream base URL"
    );

    proxy.shutdown().await;
}

/// The cloud-metadata address, the case the guard exists for.
#[tokio::test]
async fn metadata_address_override_is_refused() {
    let default_upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "default"})))
        .expect(0)
        .mount(&default_upstream)
        .await;

    let proxy = start_proxy(&default_upstream.uri()).await;

    let resp = reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("x-api-key", "gateway-key")
        .header("x-headroom-base-url", "http://169.254.169.254")
        .json(&messages_body())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    proxy.shutdown().await;
}

/// A value that does not parse as a URL is refused too, as Python's generic
/// routes and our Gemini handler do; a blank one still means "no override"
/// (covered in `integration_upstream_override_header.rs`).
#[tokio::test]
async fn malformed_override_is_refused() {
    let default_upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "default"})))
        .expect(0)
        .mount(&default_upstream)
        .await;

    let proxy = start_proxy(&default_upstream.uri()).await;

    let resp = reqwest::Client::new()
        .post(format!("{}/v1/messages", proxy.url()))
        .header("x-api-key", "gateway-key")
        .header("x-headroom-base-url", "not a url")
        .json(&messages_body())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    proxy.shutdown().await;
}
