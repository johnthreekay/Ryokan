//! A webhook's address and headers stay with the receiver they were
//! given for: no redirect to another host or port, no `Referer`. ntfy,
//! Gotify and Home Assistant carry their token in the address, and a
//! custom header is usually a key.

use super::fixture::{make_provider_with_headers, sample_event};
use crate::services::notifications::NotificationProvider;
use crate::services::notifications::webhook::{WebhookConfig, WebhookProvider, send_test};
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
            .expect_err("the redirect is the receiver's answer")
            .to_string();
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

/// nginx's own redirects (`return 301 https://$host$request_uri;`, a
/// folder's trailing slash) are 301s. ntfy answers a GET of a topic with
/// its web app, so an event followed as a GET read as sent.
#[tokio::test]
async fn a_301_to_the_same_address_delivers_the_event() {
    for status in [301, 302] {
        let server = MockServer::start().await;
        Mock::given(any())
            .and(path("/mytopic"))
            .respond_with(ResponseTemplate::new(status).insert_header("Location", "/mytopic/"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/mytopic/"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<!DOCTYPE html>"))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/mytopic/"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let provider = WebhookProvider::new(
            1,
            "test".into(),
            WebhookConfig {
                url: format!("{}/mytopic", server.uri()),
                secret: Some("s3cret".into()),
                headers: vec![("Authorization".into(), "Bearer tk_x".into())],
            },
        );
        provider.send(&sample_event()).await.expect("send ok");
        let requests = server.received_requests().await.expect("recorded");
        assert_eq!(requests.len(), 2);
        assert!(!requests[0].body.is_empty());
        assert_eq!(requests[0].body, requests[1].body);
        for header in [
            "authorization",
            "x-ryokan-delivery",
            "x-ryokan-signature-v2",
        ] {
            assert!(requests[0].headers.contains_key(header), "{header}");
            assert_eq!(
                requests[0].headers.get(header),
                requests[1].headers.get(header),
                "one delivery, sent on whole"
            );
        }
    }
}

/// A sign-in page in front of the receiver takes a POST and answers 200.
/// The event is not sent there, and both the log and Send test say so
/// without the token in the address.
#[tokio::test]
async fn a_redirect_to_a_sign_in_page_is_reported_and_not_followed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", "/login?rd=/hook&token=SECRET")
                .set_body_string("<a href=\"/login?rd=/hook&token=SECRET\">Found</a>"),
        )
        .mount(&server)
        .await;
    Mock::given(any())
        .and(path("/login"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let provider = make_provider_with_headers(&server.uri(), Vec::new());
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("nothing was delivered")
        .to_string();
    let tested = send_test(&provider, &sample_event()).await.unwrap();
    assert_eq!(tested.status, 302);
    for said in [err, tested.body] {
        assert!(said.contains(&server.uri()), "names the host: {said}");
        assert!(said.contains("not delivered"), "{said}");
        assert!(!said.contains("SECRET"), "{said}");
    }
}
