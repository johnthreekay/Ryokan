//! The connect handshake, the Label plugin enable-and-reconnect, and
//! the reconnect after a lost daemon or session.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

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
    // sends it, to the list's first call, then the list answers once
    // logged in again.
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.get_session_status"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": {"message": "Not authenticated", "code": 1},
            "id": 1,
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "core.get_session_status",
        json!({"net.on_tick_counter": 50_000}),
    )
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

/// Deluge's two processes, as 2.2.0 behaves when only the daemon goes
/// away: `web.*` still answers, `web.connect` answers null and no error
/// while the daemon is down, and a daemon call is never answered.
struct FakeWeb {
    daemon_up: bool,
    connected: bool,
    session_known: bool,
    /// Every method asked for, in order.
    calls: Vec<String>,
    /// Daemon calls sent while there was no daemon connection.
    unanswered: usize,
    /// A daemon call Deluge accepts and never answers.
    hung_method: Option<&'static str>,
    /// What the daemon says of its tick counter.
    ticks: Value,
    /// The call the daemon restarts on, alone, instead of answering it.
    restarts_on: Option<&'static str>,
}

impl FakeWeb {
    fn answer(&mut self, req: &Request) -> ResponseTemplate {
        let body: Value = req.body_json().expect("a JSON-RPC body");
        let method = body["method"].as_str().unwrap_or_default().to_string();
        self.calls.push(method.clone());
        let ok = |result: Value| {
            ResponseTemplate::new(200)
                .set_body_json(json!({"result": result, "error": null, "id": 1}))
        };
        if method == "auth.login" {
            self.session_known = true;
            return ok(json!(true));
        }
        if !self.session_known {
            return ResponseTemplate::new(200).set_body_json(json!({
                "result": null,
                "error": {"message": "Not authenticated", "code": 1},
                "id": 1,
            }));
        }
        if self.restarts_on == Some(method.as_str()) {
            self.restarts_on = None;
            self.connected = false;
            self.ticks = json!({"net.on_tick_counter": 1});
        }
        match method.as_str() {
            "web.connected" => ok(json!(self.connected)),
            "web.get_hosts" => ok(json!([["host-abc", "127.0.0.1", 58846, "localclient"]])),
            "web.connect" if self.daemon_up => {
                self.connected = true;
                ok(json!(["core.get_torrents_status"]))
            }
            "web.connect" => ok(Value::Null),
            "web.get_plugins" => {
                ok(json!({"enabled_plugins": ["Label"], "available_plugins": ["Label"]}))
            }
            _ if !self.connected => {
                self.unanswered += 1;
                ok(Value::Null).set_delay(Duration::from_secs(60))
            }
            m if self.hung_method == Some(m) => ok(Value::Null).set_delay(Duration::from_secs(60)),
            "daemon.get_version" => ok(json!("2.2.0")),
            "core.get_session_status" => ok(self.ticks.clone()),
            "core.get_torrents_status" => ok(json!({})),
            _ => ok(Value::Null),
        }
    }

    fn lose_the_daemon(&mut self) {
        self.connected = false;
        self.calls.clear();
    }

    fn count(&self, method: &str) -> usize {
        self.calls.iter().filter(|m| *m == method).count()
    }
}

/// A fake with the daemon up, and a client that gives up on an unanswered
/// call after 300 ms.
async fn fake_web(web_already_connected: bool) -> (MockServer, Arc<Mutex<FakeWeb>>, DelugeClient) {
    let web = Arc::new(Mutex::new(FakeWeb {
        daemon_up: true,
        connected: web_already_connected,
        session_known: false,
        calls: Vec::new(),
        unanswered: 0,
        hung_method: None,
        ticks: json!({"net.on_tick_counter": 50_000}),
        restarts_on: None,
    }));
    let server = MockServer::start().await;
    let state = web.clone();
    Mock::given(method("POST"))
        .and(path("/json"))
        .respond_with(move |req: &Request| state.lock().unwrap().answer(req))
        .mount(&server)
        .await;
    let mut client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.request_timeout = Duration::from_millis(300);
    (server, web, client)
}

/// The last call is a minute back, as between two post-processing passes.
fn a_minute_passes(client: &DelugeClient) {
    *client.last_answer.lock().unwrap() = None;
}

#[tokio::test]
async fn a_daemon_that_restarted_alone_is_connected_again_before_the_next_call() {
    let (_server, web, client) = fake_web(false).await;
    client.list_scoped().await.expect("the first list");
    web.lock().unwrap().lose_the_daemon();
    a_minute_passes(&client);

    client.list_scoped().await.expect("the list after it");

    let web = web.lock().unwrap();
    assert_eq!(web.count("web.connect"), 1);
    assert_eq!(
        web.unanswered, 0,
        "a caller that waits less than the request timeout has to get its answer too"
    );
}

#[tokio::test]
async fn a_daemon_lost_moments_after_an_answer_costs_one_timeout_and_no_call() {
    let (_server, web, client) = fake_web(false).await;
    client.list_scoped().await.expect("the first list");
    web.lock().unwrap().lose_the_daemon();

    client.list_scoped().await.expect("the list after it");

    let web = web.lock().unwrap();
    assert_eq!(web.unanswered, 1);
    assert_eq!(web.count("web.connect"), 1);
}

#[tokio::test]
async fn a_daemon_that_is_still_down_is_named_and_tried_again_on_the_next_call() {
    let (_server, web, client) = fake_web(false).await;
    client.list_scoped().await.expect("the first list");
    {
        let mut web = web.lock().unwrap();
        web.lose_the_daemon();
        web.daemon_up = false;
    }
    a_minute_passes(&client);

    let err = client.list_scoped().await.unwrap_err();
    assert!(err.starts_with("Deluge daemon not connected"), "{err}");
    assert!(crate::services::upgrade::client_unreachable(&err));

    web.lock().unwrap().daemon_up = true;
    client.list_scoped().await.expect("the daemon is back");
}

#[tokio::test]
async fn a_call_deluge_holds_with_the_daemon_connected_is_not_sent_twice() {
    // A `.torrent` link Deluge is still fetching: sent again it would be
    // a second add.
    let (_server, web, client) = fake_web(false).await;
    client.list_scoped().await.expect("the first list");
    web.lock().unwrap().hung_method = Some("core.add_torrent_url");

    let err = client
        .add_torrent(
            "http://example.com/release.torrent",
            "aabbccddeeff00112233445566778899aabbccdd",
        )
        .await
        .unwrap_err();

    assert!(err.starts_with("Deluge request failed"), "{err}");
    let web = web.lock().unwrap();
    assert_eq!(web.count("core.add_torrent_url"), 1);
    assert_eq!(web.count("web.connect"), 1, "only the first handshake's");
}

#[tokio::test]
async fn a_web_ui_already_on_its_daemon_is_not_connected_again() {
    // Each `web.connect` over a live connection leaves one more open.
    let (_server, web, client) = fake_web(true).await;
    client.list_scoped().await.expect("the first list");
    // The session cookie expired: a new login, the same daemon.
    web.lock().unwrap().session_known = false;
    a_minute_passes(&client);
    client.list_scoped().await.expect("the list after it");

    let web = web.lock().unwrap();
    assert_eq!(web.count("auth.login"), 2);
    assert_eq!(web.count("web.connect"), 0);
}

#[tokio::test]
async fn a_daemon_that_just_started_is_not_listed_yet() {
    // Its list would be short, whoever connected the web UI to it.
    let (_server, web, client) = fake_web(true).await;
    for ticks in [0, 59] {
        web.lock().unwrap().ticks = json!({"net.on_tick_counter": ticks});
        let err = client.list_scoped().await.unwrap_err();
        assert!(
            crate::services::download_client::still_starting(&err),
            "{err}"
        );
        assert!(
            !crate::services::upgrade::client_unreachable(&err),
            "it takes a grab: {err}"
        );
    }
    client.test().await.expect("the connection is fine");
    client.pause("aabbcc").await.expect("so are other calls");
    assert_eq!(web.lock().unwrap().count("core.get_torrents_status"), 0);

    // Half a minute old, then a libtorrent without the counter.
    for ticks in [json!({"net.on_tick_counter": 60}), json!({})] {
        web.lock().unwrap().ticks = ticks;
        client.list_scoped().await.expect("a list to rely on");
    }
}

#[tokio::test]
async fn a_daemon_that_restarts_as_it_is_listed_is_not_listed_unchecked() {
    let (_server, web, client) = fake_web(true).await;
    client.list_scoped().await.expect("the first list");
    {
        // Between the age and the list.
        let mut web = web.lock().unwrap();
        web.calls.clear();
        web.restarts_on = Some("core.get_torrents_status");
    }

    client.list_scoped().await.unwrap_err();
    assert_eq!(
        web.lock().unwrap().count("core.get_torrents_status"),
        1,
        "not asked again of the daemon that is back"
    );
    let err = client.list_scoped().await.unwrap_err();
    assert!(
        crate::services::download_client::still_starting(&err),
        "{err}"
    );
}

/// A label Deluge refuses (`My Anime`: a space) fails the connection, so
/// Test says so, instead of connecting and leaving every download
/// unlabeled and unseen.
#[tokio::test]
async fn a_label_deluge_refuses_fails_the_connection() {
    let server = MockServer::start().await;
    super::fixture::install_handshake(&server).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "My Anime");
    let err = client.test().await.expect_err("an invalid label");
    assert!(
        err.starts_with("Deluge label 'my anime' is not valid"),
        "{err}"
    );
}
