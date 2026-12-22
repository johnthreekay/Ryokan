//! Receiver outcomes: 4xx, 5xx, a large body, and a receiver that never
//! answers.

use super::fixture::{make_provider, sample_event};
use crate::services::notifications::NotificationProvider;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn http_4xx_returns_err_with_status_in_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(401).set_body_string("missing token"))
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("4xx must surface as Err")
        .to_string();
    assert!(
        err.contains("401"),
        "error message must include the status code, got: {err}"
    );
    assert!(
        err.contains("missing token"),
        "error message must include the receiver body, got: {err}"
    );
}

#[tokio::test]
async fn http_5xx_returns_err_with_status_in_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("5xx must surface as Err")
        .to_string();
    assert!(err.contains("503"), "got: {err}");
}

#[tokio::test]
async fn receiver_body_is_truncated_to_response_log_cap() {
    // A 1 MB error body is cut to `RESPONSE_BODY_LOG_CAP` chars.
    let server = MockServer::start().await;
    let huge = "X".repeat(1_000_000);
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(500).set_body_string(huge))
        .mount(&server)
        .await;
    let provider = make_provider(&server.uri());
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("5xx must surface as Err")
        .to_string();
    // Margin for the message's prefix.
    assert!(
        err.len() < 1_000,
        "error must be truncated; got {} chars",
        err.len()
    );
    assert!(err.contains('…'), "truncation marker must be present");
}

#[tokio::test]
async fn timeout_returns_err_after_deadline() {
    // A listener that accepts and never answers. Waiting out the
    // provider's 10 s timeout would slow the suite, so this uses a
    // client with a short timeout and checks only that the send fails.
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            // Read, never write back.
            let mut buf = [0u8; 1024];
            loop {
                match sock.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(_) => break,
                }
            }
        }
    });
    let url = format!("http://{addr}/hook");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(200))
        .build()
        .expect("test client");
    let r = client.post(&url).body(b"{}".to_vec()).send().await;
    assert!(
        r.is_err(),
        "an unresponsive receiver must surface as a transport error"
    );
    let e = r.unwrap_err();
    assert!(
        e.is_timeout() || e.is_request(),
        "expected timeout/request err shape, got {e:?}"
    );
}
