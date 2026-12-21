//! The `sha256=<hex>` signature (GitHub's shape) verifies over the
//! body bytes the receiver got.

use super::fixture::{make_provider_with_secret, sample_event};
use crate::services::notifications::NotificationProvider;
use ::hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn signature_header_emitted_when_secret_is_set() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header_exists("X-Ryokan-Signature"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let provider = make_provider_with_secret(&server.uri(), "shared-secret");
    provider.send(&sample_event()).await.expect("send ok");
}

#[tokio::test]
async fn signature_verifies_against_raw_body_bytes_with_configured_secret() {
    // Receivers verify against the bytes they received, so the body
    // must be signed exactly as sent.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let secret = "shared-secret-12345";
    let provider = make_provider_with_secret(&server.uri(), secret);
    provider.send(&sample_event()).await.expect("send ok");
    let received = server.received_requests().await.expect("recordings");
    assert_eq!(received.len(), 1);
    let req = &received[0];
    let sig_header = req
        .headers
        .iter()
        .find(|(n, _)| n.as_str().eq_ignore_ascii_case("x-ryokan-signature"))
        .map(|(_, v)| v.to_str().unwrap_or("").to_string())
        .expect("signature header present");
    let hex_sig = sig_header
        .strip_prefix("sha256=")
        .expect("sha256= prefix on signature");
    let sig_bytes = hex::decode(hex_sig).expect("signature is hex");

    type HmacSha256 = Hmac<Sha256>;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("any key length");
    mac.update(&req.body);
    mac.verify_slice(&sig_bytes)
        .expect("HMAC over raw body bytes must verify against the configured secret");
}

#[tokio::test]
async fn empty_secret_string_treated_as_no_secret() {
    // A cleared field saves an empty secret. Signing with an empty key
    // would send a forgeable signature.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let provider = make_provider_with_secret(&server.uri(), "");
    provider.send(&sample_event()).await.expect("send ok");
    let received = server.received_requests().await.expect("recordings");
    assert!(
        received[0]
            .headers
            .iter()
            .all(|(n, _)| !n.as_str().eq_ignore_ascii_case("x-ryokan-signature")),
        "empty secret must produce no signature header"
    );
}
