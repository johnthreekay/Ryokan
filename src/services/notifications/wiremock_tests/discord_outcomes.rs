//! Discord send outcomes: 204, 429 with and without Retry-After, and
//! error bodies truncated.

use crate::services::notifications::discord::DiscordProvider;
use crate::services::notifications::{NotificationProvider, SendError};
use sqlx::SqlitePool;
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn make_provider(server: &MockServer) -> DiscordProvider {
    // `new` skips `validate_url`, which would require a Discord host.
    let webhook_url = format!("{}/api/webhooks/123/abc", server.uri());
    let pool = SqlitePool::connect_lazy("sqlite::memory:").expect("lazy pool");
    DiscordProvider::new(1, "test".into(), webhook_url, pool)
}

fn sample_event() -> crate::services::notifications::NotificationEvent {
    crate::services::notifications::NotificationEvent::Grabbed {
        series_id: 1,
        series_title: "Test".into(),
        episode_number: 7,
        release_title: "Test - 07 [WEB]".into(),
        indexer: Some("nyaa".into()),
        score: Some(125),
        client_kind: Some("qbittorrent".into()),
    }
}

#[tokio::test]
async fn discord_happy_path_returns_ok_on_204() {
    // Discord webhooks return 204 No Content on success.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhooks/123/abc"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let provider = make_provider(&server).await;
    provider.send(&sample_event()).await.expect("send ok");
}

#[tokio::test]
async fn discord_429_includes_retry_after_in_error_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhooks/123/abc"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "2")
                .set_body_string(r#"{"message":"You are being rate limited.","retry_after":2}"#),
        )
        .expect(1)
        .mount(&server)
        .await;
    let provider = make_provider(&server).await;
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("429 must surface as Err")
        .to_string();
    assert!(err.contains("429"), "got: {err}");
    assert!(
        err.contains("retry-after=2"),
        "Retry-After must be parsed and surfaced; got: {err}"
    );
}

/// Both times as a real webhook answered them.
#[tokio::test]
async fn discord_429_takes_the_time_in_the_body_over_the_header() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhooks/123/abc"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "1755")
                .set_body_string(
                    r#"{"message": "You are being rate limited.", "retry_after": 0.3, "global": false}"#,
                ),
        )
        .mount(&server)
        .await;
    let provider = make_provider(&server).await;
    match provider.send(&sample_event()).await {
        Err(SendError::RateLimited {
            retry_after,
            reason,
        }) => {
            assert_eq!(retry_after, Some(Duration::from_millis(300)));
            assert!(reason.contains("retry-after=0.3s"), "got: {reason}");
        }
        other => panic!("a 429 is a rate limit, got {other:?}"),
    }
}

#[tokio::test]
async fn discord_429_without_retry_after_still_returns_err() {
    // Discord may omit the header on the global rate limit; the
    // provider must still return Err with a sane retry-after fallback.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhooks/123/abc"))
        .respond_with(ResponseTemplate::new(429).set_body_string("rate limited"))
        .mount(&server)
        .await;
    let provider = make_provider(&server).await;
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("429 must surface as Err")
        .to_string();
    assert!(err.contains("429"), "got: {err}");
}

#[tokio::test]
async fn discord_429_with_infinity_retry_after_does_not_panic() {
    // `Duration::from_secs_f64(INFINITY)` panics; the value reads as none
    // given.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhooks/123/abc"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "Infinity")
                .set_body_string("rate limited with bogus retry-after"),
        )
        .mount(&server)
        .await;
    let provider = make_provider(&server).await;
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("429 still surfaces as Err on Infinity retry-after")
        .to_string();
    assert!(err.contains("429"), "got: {err}");
    assert!(err.contains("retry-after=not given"), "got: {err}");
}

#[tokio::test]
async fn discord_5xx_returns_err_with_status_in_message() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/webhooks/123/abc"))
        .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
        .mount(&server)
        .await;
    let provider = make_provider(&server).await;
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("5xx must surface as Err")
        .to_string();
    assert!(err.contains("503"), "got: {err}");
    assert!(err.contains("upstream down"), "got: {err}");
}

#[tokio::test]
async fn discord_4xx_with_huge_body_truncates_in_error_message() {
    // A proxy in front of the webhook can return tens of KB of HTML.
    let server = MockServer::start().await;
    let huge = "X".repeat(50_000);
    Mock::given(method("POST"))
        .and(path("/api/webhooks/123/abc"))
        .respond_with(ResponseTemplate::new(400).set_body_string(huge))
        .mount(&server)
        .await;
    let provider = make_provider(&server).await;
    let err = provider
        .send(&sample_event())
        .await
        .expect_err("4xx must surface as Err")
        .to_string();
    assert!(
        err.len() < 1_000,
        "error must be truncated; got {} chars",
        err.len()
    );
    assert!(err.contains('…'), "truncation marker must be present");
}
