//! A webhook's address and headers stay with the receiver they were
//! given for. The address is where ntfy, Gotify and Home Assistant
//! carry their token (`?token=`), and a custom header is usually a key.
//! The client followed up to ten redirects to any host: reqwest drops
//! only `Authorization` and cookies on the way, so an `X-Api-Key` went
//! along, and it added a `Referer` holding the whole first address.

use super::fixture::{make_provider_with_headers, sample_event};
use crate::services::notifications::NotificationProvider;
use crate::services::notifications::webhook::{WebhookConfig, WebhookProvider};
use wiremock::matchers::{any, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn a_redirect_to_another_host_is_not_followed() {
    let elsewhere = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&elsewhere)
        .await;
    // wiremock listens on 127.0.0.1; `localhost` is another host name
    // for the same listener, and another port is another receiver.
    for other in [
        elsewhere.uri().replace("127.0.0.1", "localhost"),
        elsewhere.uri(),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/hook"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("Location", format!("{other}/after")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let provider = make_provider_with_headers(
            &server.uri(),
            vec![("X-Api-Key".into(), "topsecret".into())],
        );
        let err = provider
            .send(&sample_event())
            .await
            .expect_err("the redirect is the receiver's answer");
        assert!(err.contains("307"), "{err}");
    }
}

#[tokio::test]
async fn a_redirect_on_the_same_receiver_is_followed_without_a_referer() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/message"))
        .respond_with(ResponseTemplate::new(307).insert_header("Location", "/message/"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/message/"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let provider = WebhookProvider::new(
        1,
        "test".into(),
        WebhookConfig {
            url: format!("{}/message?token=GOTIFYTOKEN", server.uri()),
            secret: None,
            headers: vec![("X-Api-Key".into(), "topsecret".into())],
        },
    );
    provider.send(&sample_event()).await.expect("send ok");
    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(
            !request.headers.contains_key("referer"),
            "no request names the address it came from: {:?}",
            request.headers.get("referer")
        );
    }
    assert_eq!(
        requests[1].headers.get("x-api-key").map(|v| v.as_bytes()),
        Some(&b"topsecret"[..]),
        "the same receiver still gets its header"
    );
}
