//! Auth failures in both shapes, HTTP 401 (Prowlarr) and HTTP 200 with
//! `<error code="100"/>`, surface as an error with a readable reason.

use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::indexers::{Indexer, SearchQuery};

#[tokio::test]
async fn http_401_surfaces_status_in_error_message() {
    // The status in the message tells a wrong key from a failed search.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(401).set_body_string("Unauthorized"))
        .mount(&server)
        .await;

    let result = client.search(&SearchQuery::default()).await;
    let err = result.expect_err("must be Err");
    assert!(err.contains("401"), "error must surface HTTP status: {err}");
}

#[tokio::test]
async fn http_500_surfaces_status_in_error_message() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(500).set_body_string("Internal Server Error"))
        .mount(&server)
        .await;

    let result = client.search(&SearchQuery::default()).await;
    let err = result.expect_err("must be Err");
    assert!(err.contains("500"), "error must surface HTTP status: {err}");
}

#[tokio::test]
async fn http_200_with_error_body_surfaces_error_code() {
    // Not an empty result: an error with the code in it.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<?xml version="1.0"?>
<error code="100" description="Invalid API Key"/>"#,
        ))
        .mount(&server)
        .await;

    let result = client.search(&SearchQuery::default()).await;
    let err = result.expect_err("must be Err");
    assert!(
        err.contains("100") && err.contains("credentials"),
        "error must surface code + category: {err}"
    );
}

#[tokio::test]
async fn a_failed_request_never_reports_the_api_key() {
    // reqwest's error text includes the URL, which carries `apikey=`,
    // and the error reaches notifications, the logs and the poll-error
    // column.
    let (_server, client) = super::fixture::new_fixture_with_row(|row| {
        row.url = "http://127.0.0.1:1/api".to_string();
    })
    .await;
    let err = crate::services::indexers::Indexer::caps(&client)
        .await
        .expect_err("nothing listens on port 1");
    assert!(err.starts_with("indexer request failed"), "{err}");
    assert!(!err.contains(super::fixture::TEST_API_KEY), "{err}");
    assert!(!err.contains("apikey"), "{err}");
}
