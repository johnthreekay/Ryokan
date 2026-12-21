//! `SabClient::test()`: the version probe, HTTP and parse errors, the
//! `apikey` on every call, and a 403 from the keyed queue probe.

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::download_client::DownloadClient;

#[tokio::test]
async fn test_returns_version_string_on_success() {
    // `test()` asks `version`, `queue` (needs the key) and `get_cats`.
    // The category already exists, so the answer is the bare version.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "version": "4.3.2",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"queue": {"slots": []}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*", "ryokan-test"],
        })))
        .mount(&server)
        .await;

    let result = client.test().await.expect("test should succeed");
    assert_eq!(
        result, "4.3.2",
        "test() returns the bare version string when the configured category already exists in SAB; the kind prefix is the UI's job (status pill prepends \"SABnzbd \" itself, the toast says \"Connected: <version>\"). Doubling the prefix here was the bug fix that motivated this regression test."
    );
}

#[tokio::test]
async fn test_returns_http_error_when_server_500s() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "version"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let err = client.test().await.expect_err("test should fail on 500");
    assert!(
        err.contains("HTTP 500"),
        "error must surface the HTTP status; got: {err}"
    );
}

#[tokio::test]
async fn test_returns_parse_error_when_body_is_not_version_json() {
    // Not `{"version": ...}`: probably the wrong service at this URL.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "version"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<html>not sab</html>"))
        .mount(&server)
        .await;

    let err = client.test().await.expect_err("non-JSON must fail");
    assert!(
        err.contains("parse failed"),
        "parse failure must be tagged `parse failed`; got: {err}"
    );
}

#[tokio::test]
async fn test_sends_apikey_query_param() {
    // Without `apikey` SAB answers 200 with `{"error":"API Key
    // Required"}` or a 403, depending on version.
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "version"))
        .and(query_param("apikey", super::fixture::TEST_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "version": "4.3.2",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .and(query_param("apikey", super::fixture::TEST_API_KEY))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"queue": {"slots": []}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "get_cats"))
        .and(query_param("apikey", super::fixture::TEST_API_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "categories": ["*", "ryokan-test"],
        })))
        .mount(&server)
        .await;

    client
        .test()
        .await
        .expect("apikey query param must be sent on every request");
}

/// `mode=version` needs no key, so a bad key shows only on the queue
/// probe; the error must name the API key.
#[tokio::test]
async fn test_returns_api_key_error_when_queue_probe_returns_403() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "version"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "version": "4.3.2",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api"))
        .and(query_param("mode", "queue"))
        .respond_with(ResponseTemplate::new(403).set_body_string("API Key Incorrect"))
        .mount(&server)
        .await;

    let err = client
        .test()
        .await
        .expect_err("queue probe 403 must fail the test");
    assert!(
        err.contains("API key"),
        "diagnostic must mention API key explicitly so the user knows which field to fix; got: {err}"
    );
    assert!(
        err.contains("API Key Incorrect"),
        "SAB's body text must be surfaced so the user sees SAB's exact reason; got: {err}"
    );
}
