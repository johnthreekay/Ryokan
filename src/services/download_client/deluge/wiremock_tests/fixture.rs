//! Shared Deluge wiremock fixture: per-method RPC mocks on `/json` and a
//! pre-mounted connect handshake, so a test mounts only the method it
//! exercises.

use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::services::download_client::deluge::DelugeClient;

/// Mounts `method_name` answering `result` in the success envelope.
pub(super) async fn install_rpc(server: &MockServer, method_name: &str, result: Value) {
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": method_name})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": result,
            "error": null,
            "id": 1,
        })))
        .mount(server)
        .await;
}

/// Mounts `method_name` answering an error envelope. Deluge reports RPC
/// errors in `error.message` on an HTTP 200.
pub(super) async fn install_rpc_error(server: &MockServer, method_name: &str, error_message: &str) {
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": method_name})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": {
                "code": -32603,
                "message": error_message,
            },
            "id": 1,
        })))
        .mount(server)
        .await;
}

/// Mounts the connect handshake (Label already enabled),
/// `daemon.get_version`, which `test()` calls, and the tick counter of a
/// daemon that has run for hours, which `list_scoped` asks for.
///
/// Deliberately no `label.set_torrent` mock: wiremock answers with the
/// first matching mock, so a catch-all here would shadow a test's
/// `.expect(n)` one. The add only logs a failed labeling, so the 404 is
/// harmless.
pub(super) async fn install_handshake(server: &MockServer) {
    install_rpc(server, "auth.login", json!(true)).await;
    install_rpc(
        server,
        "web.get_hosts",
        // One host, shape `[host_id, host, port, user]`.
        json!([["host-abc", "127.0.0.1", 58846, "localclient"]]),
    )
    .await;
    install_rpc(server, "core.get_enabled_plugins", json!(["Label"])).await;
    install_rpc(server, "web.connect", json!(null)).await;
    install_rpc(server, "label.add", json!(null)).await;
    install_rpc(server, "daemon.get_version", json!("2.2.0")).await;
    install_rpc(
        server,
        "core.get_session_status",
        json!({"net.on_tick_counter": 50_000}),
    )
    .await;
    // What an empty list is checked against.
    install_rpc(
        server,
        "core.get_filter_tree",
        json!({"label": [["All", 0], ["ryokan-test", 0]]}),
    )
    .await;
}

/// A mock server with the handshake mounted and a client bound to it.
pub(super) async fn new_fixture() -> (MockServer, DelugeClient) {
    let server = MockServer::start().await;
    install_handshake(&server).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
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

/// The RPC methods `server` was asked for, in order.
pub(super) async fn methods_called(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter_map(|req| req.body_json::<Value>().ok())
        .filter_map(|body| Some(body["method"].as_str()?.to_string()))
        .collect()
}
