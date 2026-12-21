//! 429 and `Retry-After`: the client stamps the indexer's cooldown and
//! refuses further calls until it lifts. Each fixture has its own row id
//! (`fixture::next_fixture_id`), so a cooldown here never reaches
//! another test's indexer.

use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::indexers::{Indexer, SearchQuery};

#[tokio::test]
async fn http_429_with_retry_after_surfaces_seconds_in_error() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "120")
                .set_body_string("Too Many Requests"),
        )
        .mount(&server)
        .await;

    let result = client.search(&SearchQuery::default()).await;
    let err = result.expect_err("must be Err");
    assert!(
        err.contains("rate-limited"),
        "must mention rate-limit: {err}"
    );
    assert!(
        err.contains("120"),
        "must surface retry_after seconds: {err}"
    );
}

#[tokio::test]
async fn http_429_without_retry_after_surfaces_unknown_retry() {
    // Still a rate-limit error, not a generic HTTP failure.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(429).set_body_string("Slow down"))
        .mount(&server)
        .await;

    let result = client.search(&SearchQuery::default()).await;
    let err = result.expect_err("must be Err");
    assert!(err.contains("rate-limited"), "must surface 429: {err}");
    assert!(err.contains("None"), "no retry-after → None: {err}");
}

#[tokio::test]
async fn http_429_stamps_cooldown_and_subsequent_call_short_circuits_without_upstream_hit() {
    let (server, client) = new_fixture().await;
    // `expect(1)`: the second search must not reach the wire.
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "60")
                .set_body_string("Too Many Requests"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let first = client.search(&SearchQuery::default()).await;
    assert!(
        first
            .as_ref()
            .err()
            .map(|e| e.contains("rate-limited"))
            .unwrap_or(false),
        "first call must surface 429: {first:?}"
    );

    // The message shape matches Jikan's "rate-limited (cooldown Ns
    // remaining)".
    let second = client.search(&SearchQuery::default()).await;
    let err = second.expect_err("second call must surface cooldown error");
    assert!(
        err.contains("cooldown") && err.contains("rate-limited"),
        "expected cooldown short-circuit error, got: {err}"
    );
    // `expect(1)` is checked when the server drops.
}
