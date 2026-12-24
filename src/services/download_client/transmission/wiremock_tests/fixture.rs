//! Shared Transmission wiremock fixture.
//!
//! The RPC lives at `/transmission/rpc`. Requests are
//! `{"method": ..., "arguments": {...}}`; responses are
//! `{"result": "success" | <error text>, "arguments": {...}}`.

use std::time::Duration;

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
/// `session-get`, which every add asks first, answers as a current daemon;
/// a test's own `session-get` mock wins over it.
pub(super) async fn new_fixture() -> (MockServer, TransmissionClient) {
    let server = MockServer::start().await;
    install_session_handshake(&server).await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({"method": "session-get"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {"version": "4.1.1", "rpc-version": 19},
            "tag": 0,
        })))
        .with_priority(u8::MAX)
        .mount(&server)
        .await;
    let client = TransmissionClient::new(&server.uri(), "", "", "ryokan-test");
    (server, client)
}

/// A one-file `.torrent` and its info-hash.
pub(super) fn torrent_file() -> (Vec<u8>, String) {
    let body = b"d4:infod6:lengthi5e4:name5:a.mkv12:piece lengthi16384e6:pieces0:ee".to_vec();
    let hash = crate::services::torrent_file::torrent_info_hash(&body).expect("a torrent");
    (body, hash)
}

/// Serves [`torrent_file`] as the release's link, after `delay`. Returns
/// the link and the info-hash.
pub(super) async fn serve_torrent(server: &MockServer, delay: Duration) -> (String, String) {
    let (body, hash) = torrent_file();
    Mock::given(method("GET"))
        .and(path("/release.torrent"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(body)
                .set_delay(delay),
        )
        .mount(server)
        .await;
    (format!("{}/release.torrent", server.uri()), hash)
}

/// The arguments of every `method_name` call `server` answered or was
/// left with, in order. The handshake's 409 is not one.
pub(super) async fn calls_to(server: &MockServer, method_name: &str) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|req| req.headers.contains_key("x-transmission-session-id"))
        .filter_map(|req| req.body_json::<Value>().ok())
        .filter(|body| body["method"] == method_name)
        .map(|body| body["arguments"].clone())
        .collect()
}
