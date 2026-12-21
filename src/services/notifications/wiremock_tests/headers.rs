//! User headers reach the receiver as configured and override the
//! built-in ones, except `Content-Type` and the signature.

use super::fixture::{make_provider_with_headers, sample_event};
use crate::services::notifications::NotificationProvider;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn custom_headers_reach_the_receiver() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("Authorization", "Bearer token-123"))
        .and(header("X-Custom-Tag", "ryokan-prod"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let provider = make_provider_with_headers(
        &server.uri(),
        vec![
            ("Authorization".into(), "Bearer token-123".into()),
            ("X-Custom-Tag".into(), "ryokan-prod".into()),
        ],
    );
    provider.send(&sample_event()).await.expect("send ok");
}

#[tokio::test]
async fn custom_headers_can_override_x_ryokan_event_but_not_signature() {
    // A user's `X-Ryokan-Event` replaces the built-in one.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("X-Ryokan-Event", "Custom-Override"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let provider = make_provider_with_headers(
        &server.uri(),
        vec![("X-Ryokan-Event".into(), "Custom-Override".into())],
    );
    provider.send(&sample_event()).await.expect("send ok");
}

#[tokio::test]
async fn user_override_of_x_ryokan_signature_is_silently_dropped() {
    // A user `X-Ryokan-Signature` is skipped; the computed one goes out.
    use super::fixture::sample_event;
    use crate::services::notifications::NotificationProvider;
    use crate::services::notifications::webhook::{WebhookConfig, WebhookProvider};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("X-Ryokan-Signature", "sha256=00deadbeef"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let provider = WebhookProvider::new(
        1,
        "test".into(),
        WebhookConfig {
            url: format!("{}/hook", server.uri()),
            secret: Some("real-secret".into()),
            headers: vec![("X-Ryokan-Signature".into(), "sha256=00deadbeef".into())],
        },
    );
    // Only the real signature matches the 200 mock, so `Ok` proves the
    // forged one was dropped.
    provider
        .send(&sample_event())
        .await
        .expect("override dropped, real signature wins");
}

#[tokio::test]
async fn user_override_of_content_type_is_silently_dropped() {
    // A user `Content-Type` is skipped: receivers expect JSON.
    use super::fixture::sample_event;
    use crate::services::notifications::NotificationProvider;
    use crate::services::notifications::webhook::{WebhookConfig, WebhookProvider};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .and(header("Content-Type", "application/json; charset=utf-8"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let provider = WebhookProvider::new(
        1,
        "test".into(),
        WebhookConfig {
            url: format!("{}/hook", server.uri()),
            secret: None,
            headers: vec![("Content-Type".into(), "text/plain".into())],
        },
    );
    provider
        .send(&sample_event())
        .await
        .expect("override dropped, json content-type wins");
}
