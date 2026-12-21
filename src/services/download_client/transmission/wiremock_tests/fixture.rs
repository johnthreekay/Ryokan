//! Shared Transmission wiremock fixture.
//!
//! The RPC lives at `/transmission/rpc`. Requests are
//! `{"method": ..., "arguments": {...}}`; responses are
//! `{"result": "success" | <error text>, "arguments": {...}}`.

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::services::download_client::transmission::TransmissionClient;

pub(super) const TEST_SESSION_ID: &str = "test-session-id-aabbcc";

/// The first request gets 409 + `X-Transmission-Session-Id`, as Transmission's
/// CSRF handshake does. `up_to_n_times(1)` stands in for a "header absent"
/// matcher, which wiremock lacks: later requests fall through to the
/// header-requiring mocks.
pub(super) async fn install_session_handshake(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .respond_with(
            ResponseTemplate::new(409).insert_header("X-Transmission-Session-Id", TEST_SESSION_ID),
        )
        .up_to_n_times(1)
        .mount(server)
        .await;
}

/// Answers `method_name` with `arguments` in a success envelope, only once the
/// session-id handshake is done.
pub(super) async fn install_rpc(server: &MockServer, method_name: &str, arguments: Value) {
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({"method": method_name})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": arguments,
            "tag": 0,
        })))
        .mount(server)
        .await;
}

/// Transmission reports errors in the top-level `result` of an HTTP 200.
pub(super) async fn install_rpc_error(server: &MockServer, method_name: &str, result: &str) {
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({"method": method_name})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": result,
            "arguments": {},
            "tag": 0,
        })))
        .mount(server)
        .await;
}

/// A mock server with the handshake installed and a client pointed at it.
pub(super) async fn new_fixture() -> (MockServer, TransmissionClient) {
    let server = MockServer::start().await;
    install_session_handshake(&server).await;
    let client = TransmissionClient::new(&server.uri(), "", "", "ryokan-test");
    (server, client)
}
