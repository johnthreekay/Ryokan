//! The connect handshake and the Label plugin enable-and-reconnect.

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixture::install_rpc;
use crate::services::download_client::DownloadClient;
use crate::services::download_client::deluge::DelugeClient;

#[tokio::test]
async fn test_connects_via_full_handshake_and_returns_ok_string() {
    let (_server, client) = super::fixture::new_fixture().await;
    let version = client.test().await.expect("test() should succeed");
    // `test()` answers the daemon version from `daemon.get_version`.
    assert!(
        version.contains("Ok") || !version.is_empty(),
        "test() returned unexpected: {version}"
    );
}

#[tokio::test]
async fn auth_login_returning_false_is_surfaced_as_error() {
    let server = MockServer::start().await;
    install_rpc(&server, "auth.login", json!(false)).await;
    install_rpc(&server, "web.get_hosts", json!([])).await;
    let client = DelugeClient::new(&server.uri(), "wrong-password", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.to_lowercase().contains("auth"),
        "auth failure should surface clearly: {err}"
    );
}

#[tokio::test]
async fn web_get_hosts_empty_returns_descriptive_error() {
    // A Deluge with no hosts configured.
    let server = MockServer::start().await;
    install_rpc(&server, "auth.login", json!(true)).await;
    install_rpc(&server, "web.get_hosts", json!([])).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.to_lowercase().contains("host"),
        "missing hosts should be named in the error: {err}"
    );
}

#[tokio::test]
async fn label_plugin_auto_enable_fires_when_plugin_not_enabled() {
    // A newly enabled plugin's methods aren't registered on the existing
    // web session until a reconnect: the enable must be followed by a
    // second `web.connect`.
    let server = MockServer::start().await;
    install_rpc(&server, "auth.login", json!(true)).await;
    install_rpc(
        &server,
        "web.get_hosts",
        json!([["host-abc", "127.0.0.1", 58846, "localclient"]]),
    )
    .await;
    install_rpc(
        &server,
        "web.get_plugins",
        json!({
            "enabled_plugins": [],
            "available_plugins": ["Label"],
        }),
    )
    .await;
    // The first connect and the one after the enable.
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "web.connect"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "core.enable_plugin"})))
        .and(body_partial_json(json!({"params": ["Label"]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    install_rpc(&server, "label.add", json!(null)).await;
    install_rpc(&server, "daemon.get_version", json!("2.2.0")).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("test() with auto-enable");
}

#[tokio::test]
async fn label_plugin_unavailable_returns_install_hint() {
    // No Label plugin at all: the error has to say to install it.
    let server = MockServer::start().await;
    install_rpc(&server, "auth.login", json!(true)).await;
    install_rpc(
        &server,
        "web.get_hosts",
        json!([["host-abc", "127.0.0.1", 58846, "localclient"]]),
    )
    .await;
    install_rpc(
        &server,
        "web.get_plugins",
        json!({
            "enabled_plugins": [],
            "available_plugins": [],
        }),
    )
    .await;
    install_rpc(&server, "web.connect", json!(null)).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.to_lowercase().contains("label"),
        "missing Label plugin should be named in the error: {err}"
    );
    assert!(
        err.contains("Install") || err.contains("install"),
        "error should guide the user to install: {err}"
    );
}

#[tokio::test]
async fn label_add_swallows_already_exists_error() {
    let server = MockServer::start().await;
    install_rpc(&server, "auth.login", json!(true)).await;
    install_rpc(
        &server,
        "web.get_hosts",
        json!([["host-abc", "127.0.0.1", 58846, "localclient"]]),
    )
    .await;
    install_rpc(
        &server,
        "web.get_plugins",
        json!({
            "enabled_plugins": ["Label"],
            "available_plugins": ["Label"],
        }),
    )
    .await;
    install_rpc(&server, "web.connect", json!(null)).await;
    super::fixture::install_rpc_error(
        &server,
        "label.add",
        "Failed: Label already exists (ryokan-test).",
    )
    .await;
    install_rpc(&server, "daemon.get_version", json!("2.2.0")).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    assert!(
        client.test().await.is_ok(),
        "label-already-exists must not break the connect chain"
    );
}

#[tokio::test]
async fn connect_is_serialized_under_concurrent_callers() {
    // Two calls on a fresh client both see `connected == false`;
    // `connect_lock` and the re-check inside it make `auth.login` run
    // once. The handshake is mounted by hand because `install_handshake`
    // has its own `auth.login` mock, which would take the calls.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "auth.login"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": true,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "web.get_hosts",
        json!([["host-abc", "127.0.0.1", 58846, "localclient"]]),
    )
    .await;
    install_rpc(
        &server,
        "web.get_plugins",
        json!({
            "enabled_plugins": ["Label"],
            "available_plugins": ["Label"],
        }),
    )
    .await;
    install_rpc(&server, "web.connect", json!(null)).await;
    install_rpc(&server, "label.add", json!(null)).await;
    install_rpc(&server, "daemon.get_version", json!("2.2.0")).await;

    let client = std::sync::Arc::new(DelugeClient::new(&server.uri(), "hunter2", "ryokan-test"));
    let c1 = client.clone();
    let c2 = client.clone();
    let (r1, r2) = tokio::join!(
        async move { c1.test().await },
        async move { c2.test().await }
    );
    assert!(r1.is_ok() && r2.is_ok(), "both calls should succeed");
}

/// Deluge's web process answers "Not authenticated" (code 1), not
/// "Unknown method", to a session it no longer knows while it is
/// connected to a daemon (as a real 2.2.0 does after `session_timeout`,
/// an hour with no call). The client logs in again and the call goes
/// through, instead of failing every call until Ryokan restarts.
#[tokio::test]
async fn a_session_deluge_no_longer_knows_is_logged_in_again() {
    let server = MockServer::start().await;
    // Two logins: the first connect, and the one after the session is gone.
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "auth.login"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": true, "error": null, "id": 1,
        })))
        .expect(2)
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "web.get_hosts",
        json!([["host-abc", "127.0.0.1", 58846, "localclient"]]),
    )
    .await;
    install_rpc(
        &server,
        "web.get_plugins",
        json!({"enabled_plugins": ["Label"], "available_plugins": ["Label"]}),
    )
    .await;
    install_rpc(&server, "web.connect", json!(null)).await;
    install_rpc(&server, "label.add", json!(null)).await;
    install_rpc(&server, "daemon.get_version", json!("2.2.0")).await;
    // The session is gone: one "Not authenticated", exactly as Deluge
    // sends it, then the list answers once logged in again.
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.get_torrents_status"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": {"message": "Not authenticated", "code": 1},
            "id": 1,
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    install_rpc(&server, "core.get_torrents_status", json!({})).await;

    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("first connect");
    let listed = client.list_scoped().await;
    assert!(
        listed.is_ok(),
        "an expired session must be logged in again, got: {listed:?}"
    );
}
