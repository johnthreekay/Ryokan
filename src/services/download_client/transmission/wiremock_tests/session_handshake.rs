//! CSRF session-id handshake: a request without a current session id gets a
//! 409 with `X-Transmission-Session-Id`, and the client retries with it. A
//! daemon restart rotates the id through the same path.

use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixture::{TEST_SESSION_ID, new_fixture};
use crate::services::download_client::DownloadClient;
use crate::services::download_client::transmission::TransmissionClient;

#[tokio::test]
async fn first_request_receives_409_and_retries_with_captured_header() {
    // The session-get mock requires the header, so a retry without it fails.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {"version": "4.0.5"},
            "tag": 0,
        })))
        .mount(&server)
        .await;
    let version = client.test().await.expect("test() should succeed");
    assert_eq!(version, "4.0.5");
}

#[tokio::test]
async fn missing_session_id_header_on_409_surfaces_as_error() {
    // 409 without the header: nothing to retry with, so a distinct error.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .respond_with(ResponseTemplate::new(409))
        .mount(&server)
        .await;
    let client = TransmissionClient::new(&server.uri(), "", "", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.contains("X-Transmission-Session-Id") || err.to_lowercase().contains("session"),
        "missing session-id header should be named in the error: {err}"
    );
}

#[tokio::test]
async fn repeated_409_after_retry_surfaces_as_error() {
    // One retry only: two 409s in a row are an error, not a loop.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .respond_with(
            ResponseTemplate::new(409).insert_header("X-Transmission-Session-Id", TEST_SESSION_ID),
        )
        .mount(&server)
        .await;
    let client = TransmissionClient::new(&server.uri(), "", "", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.to_lowercase().contains("409") || err.to_lowercase().contains("session"),
        "repeated 409 should surface: {err}"
    );
}

#[tokio::test]
async fn http_401_surfaces_as_auth_failure_not_session_rotation() {
    // Bad Basic-Auth credentials are a 401, reported as such, not as rotation.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let client = TransmissionClient::new(&server.uri(), "user", "wrong-pass", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.to_lowercase().contains("auth"),
        "401 should surface as auth failure: {err}"
    );
}
