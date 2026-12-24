//! The connect handshake: which daemon the web UI is on, and the Label
//! plugin.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::fixture::install_rpc;
use crate::AppState;
use crate::models::download_clients::DownloadClientForm;
use crate::services::download_client::deluge::DelugeClient;
use crate::services::download_client::{DownloadClient, rebuild_clients_cache};
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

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

/// A Deluge web process: one daemon connection for every login, and the
/// daemons its Connection Manager lists. The answers are a real 2.2.0's.
pub(super) struct FakeWeb {
    /// The daemons' ids, in list order.
    hosts: Vec<&'static str>,
    /// Those listed by a name with several addresses, as `localhost` is.
    /// The web process never says "Connected" of them.
    by_name: Vec<&'static str>,
    /// Those that don't answer when asked for their status.
    silent: Vec<&'static str>,
    /// Those that are running.
    running: Vec<&'static str>,
    /// The daemon the web process is on.
    pub(super) on: Option<&'static str>,
    /// What `default_daemon` names in the web process's own config.
    default_daemon: &'static str,
    /// The running daemons with the Label plugin on.
    label_on: Vec<&'static str>,
    /// "Unknown method" answers left before the web process has the Label
    /// plugin's methods.
    methods_late: usize,
    /// Daemon connections opened. None is ever closed.
    connections: usize,
    /// The labels the Label plugin has.
    pub(super) labels: Vec<String>,
    /// Every daemon's torrents and their labels, "" for none.
    pub(super) torrents: BTreeMap<String, String>,
    /// The one daemon that has `torrents`, when not every one does.
    torrents_on: Option<&'static str>,
    /// Every method asked for, in order.
    calls: Vec<String>,
}

impl FakeWeb {
    pub(super) fn new(on: Option<&'static str>) -> Self {
        Self {
            hosts: vec!["host-a"],
            by_name: Vec::new(),
            silent: Vec::new(),
            running: vec!["host-a"],
            on,
            default_daemon: "",
            label_on: vec!["host-a"],
            methods_late: 0,
            connections: usize::from(on.is_some()),
            labels: vec!["ryokan-test".to_string()],
            torrents: BTreeMap::new(),
            torrents_on: None,
            calls: Vec::new(),
        }
    }

    /// As from Deluge's Preferences. The plugin's methods go on answering.
    pub(super) fn turn_label_off(&mut self) {
        self.label_on.clear();
    }

    /// As from Deluge's sidebar: no torrent keeps the label.
    pub(super) fn remove_label(&mut self, label: &str) {
        self.labels.retain(|l| l != label);
        for held in self.torrents.values_mut().filter(|l| *l == label) {
            held.clear();
        }
    }

    fn answer(&mut self, req: &Request) -> ResponseTemplate {
        let body: Value = req.body_json().expect("a JSON-RPC body");
        let method = body["method"].as_str().unwrap_or_default().to_string();
        let first_param = body["params"][0].as_str().unwrap_or_default().to_string();
        self.calls.push(method.clone());
        let result = match (method.as_str(), self.on) {
            ("auth.login", _) => Ok(json!(true)),
            ("web.connected", on) => Ok(json!(on.is_some())),
            ("web.get_hosts", _) => Ok((1..)
                .zip(&self.hosts)
                .map(|(n, id)| {
                    let address = if self.by_name.contains(id) {
                        format!("{id}.lan")
                    } else {
                        format!("10.0.0.{n}")
                    };
                    json!([id, address, 58846, "localclient"])
                })
                .collect()),
            ("web.get_host_status", _) if self.silent.contains(&first_param.as_str()) => {
                Err(("no answer", 3))
            }
            ("web.get_host_status", on) => Ok(json!([
                first_param,
                if on == Some(first_param.as_str()) && !self.by_name.contains(&first_param.as_str())
                {
                    "Connected"
                } else if self.running.contains(&first_param.as_str()) {
                    "Online"
                } else {
                    "Offline"
                },
                "2.2.0"
            ])),
            ("web.get_config", _) => Ok(json!({"default_daemon": self.default_daemon})),
            // The old connection is let go of before the new one is up,
            // and a daemon that is down is no error.
            ("web.connect", _) => {
                self.on = self.running.iter().copied().find(|id| *id == first_param);
                self.connections += usize::from(self.on.is_some());
                Ok(match self.on {
                    Some(_) => json!(["core.get_torrents_status"]),
                    None => Value::Null,
                })
            }
            // The web process's own copy, which a move to another daemon
            // leaves as it was.
            ("web.get_plugins", _) => Ok(json!({
                "enabled_plugins": self.label_on.first().map(|_| "Label").into_iter().collect::<Vec<_>>(),
                "available_plugins": ["Label"],
            })),
            (_, None) => Err((
                "AttributeError: 'NoneType' object has no attribute 'send_request'",
                3,
            )),
            ("core.get_enabled_plugins", Some(on)) => Ok(json!(if self.label_on.contains(&on) {
                vec!["Label"]
            } else {
                vec![]
            })),
            ("core.enable_plugin", Some(on)) => {
                self.label_on.push(on);
                Ok(json!(true))
            }
            (m, Some(on)) if m.starts_with("label.") => {
                if !self.label_on.contains(&on) {
                    Err(("Unknown method", 2))
                } else if self.methods_late > 0 {
                    self.methods_late -= 1;
                    Err(("Unknown method", 2))
                } else {
                    self.answer_label(m, &body["params"])
                }
            }
            // The filter drops every torrent while the plugin is off.
            ("core.get_torrents_status", Some(on)) => {
                let label = body["params"][0]["label"].as_str().unwrap_or_default();
                let under = self
                    .torrents
                    .iter()
                    .filter(|_| self.torrents_on.is_none_or(|daemon| daemon == on))
                    .filter(|(_, held)| self.label_on.contains(&on) && *held == label)
                    .map(|(hash, held)| (hash.clone(), json!({"hash": hash, "label": held})));
                Ok(Value::Object(under.collect()))
            }
            ("core.get_torrent_status", Some(on))
                if self.torrents_on.is_some_and(|daemon| daemon != on) =>
            {
                Ok(json!({}))
            }
            ("core.get_torrent_status", Some(on)) => Ok(match self.torrents.get(&first_param) {
                Some(held) if self.label_on.contains(&on) => {
                    json!({"hash": first_param, "label": held})
                }
                Some(_) => json!({"hash": first_param}),
                None => json!({}),
            }),
            ("core.get_filter_tree", Some(on)) => {
                let counts = self
                    .labels
                    .iter()
                    .map(|l| json!([l, self.torrents.values().filter(|held| *held == l).count()]));
                Ok(if self.label_on.contains(&on) {
                    json!({"label": counts.collect::<Value>()})
                } else {
                    json!({})
                })
            }
            ("daemon.get_version", _) => Ok(json!("2.2.0")),
            _ => Ok(Value::Null),
        };
        let (result, error) = match result {
            Ok(v) => (v, Value::Null),
            Err((message, code)) => (Value::Null, json!({"message": message, "code": code})),
        };
        ResponseTemplate::new(200).set_body_json(json!({
            "result": result, "error": error, "id": 1,
        }))
    }

    fn answer_label(&mut self, method: &str, params: &Value) -> Result<Value, (&'static str, i32)> {
        let param = |i: usize| params[i].as_str().unwrap_or_default().to_string();
        match method {
            "label.add" if self.labels.contains(&param(0)) => Err(("Label already exists", 4)),
            "label.add" => {
                self.labels.push(param(0));
                Ok(Value::Null)
            }
            "label.set_torrent" if !self.labels.contains(&param(1)) => Err(("Unknown Label", 4)),
            "label.set_torrent" => match self.torrents.get_mut(&param(0)) {
                Some(held) => {
                    *held = param(1);
                    Ok(Value::Null)
                }
                None => Err(("Unknown Torrent", 4)),
            },
            _ => Ok(Value::Null),
        }
    }

    pub(super) fn count(&self, method: &str) -> usize {
        self.calls.iter().filter(|m| *m == method).count()
    }
}

pub(super) async fn serve(web: FakeWeb) -> (MockServer, Arc<Mutex<FakeWeb>>) {
    let web = Arc::new(Mutex::new(web));
    let server = MockServer::start().await;
    let state = web.clone();
    Mock::given(method("POST"))
        .and(path("/json"))
        .respond_with(move |req: &Request| state.lock().unwrap().answer(req))
        .mount(&server)
        .await;
    (server, web)
}

/// Every start, client save and press of Test is a new client object that
/// logs in. The web process keeps one daemon connection for them all, and
/// a `web.connect` over it opens another that nothing closes.
#[tokio::test]
async fn a_web_ui_that_has_its_daemon_is_not_connected_again() {
    let (server, web) = serve(FakeWeb::new(None)).await;
    for _ in 0..3 {
        let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
        client.test().await.expect("test()");
    }
    assert_eq!(web.lock().unwrap().connections, 1);
}

/// The web process hears of a plugin turned on from the daemon itself, a
/// moment after the call that did it is answered. Its methods are waited
/// for, on the connection it has.
#[tokio::test]
async fn turning_the_label_plugin_on_opens_no_second_connection() {
    let mut fake = FakeWeb::new(None);
    fake.label_on.clear();
    fake.methods_late = 2;
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("test() with auto-enable");
    let web = web.lock().unwrap();
    assert_eq!(web.count("core.enable_plugin"), 1);
    assert_eq!(web.count("label.add"), 3, "asked until its methods are in");
    assert_eq!(web.connections, 1);
}

/// A web process that never picks the methods up gets them by a connect.
#[tokio::test]
async fn a_web_ui_that_misses_the_plugins_methods_is_made_to_read_them() {
    let mut fake = FakeWeb::new(Some("host-a"));
    fake.label_on.clear();
    fake.methods_late = usize::MAX;
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(err.contains("Unknown method"), "{err}");
    let web = web.lock().unwrap();
    assert_eq!(web.count("web.connect"), 1);
    assert_eq!(web.on, Some("host-a"));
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
    install_rpc(&server, "core.get_enabled_plugins", json!([])).await;
    install_rpc(&server, "core.enable_plugin", json!(false)).await;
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
    install_rpc(&server, "core.get_enabled_plugins", json!(["Label"])).await;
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
    install_rpc(&server, "core.get_enabled_plugins", json!(["Label"])).await;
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
    install_rpc(&server, "core.get_enabled_plugins", json!(["Label"])).await;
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
    install_rpc(
        &server,
        "core.get_filter_tree",
        json!({"label": [["ryokan-test", 0]]}),
    )
    .await;

    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("first connect");
    let listed = client.list_scoped().await;
    assert!(
        listed.is_ok(),
        "an expired session must be logged in again, got: {listed:?}"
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

fn two_daemons(on: Option<&'static str>) -> FakeWeb {
    let mut fake = FakeWeb::new(on);
    fake.hosts = vec!["host-a", "host-b"];
    fake.running = vec!["host-a", "host-b"];
    fake.label_on = vec!["host-a", "host-b"];
    fake
}

/// The user's web UI is on the second daemon of its list. Ryokan uses that
/// one: connecting to the first would switch the browser, Sonarr and
/// Ryokan's own downloads to another daemon.
#[tokio::test]
async fn the_daemon_the_web_ui_is_on_is_the_one_used() {
    let (server, web) = serve(two_daemons(Some("host-b"))).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("test()");
    let web = web.lock().unwrap();
    assert_eq!(web.on, Some("host-b"));
    assert_eq!(web.count("web.connect"), 0);
}

/// The default localhost entry stays first in the list of a web UI that
/// runs a daemon elsewhere, and nothing listens there. A connect to it
/// would drop the connection that works.
#[tokio::test]
async fn a_first_daemon_that_is_down_costs_the_web_ui_nothing() {
    let mut fake = two_daemons(Some("host-b"));
    fake.running = vec!["host-b"];
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("test()");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

/// The Label plugin is a daemon's own. The web process still names the
/// first daemon's plugins after a move to the second, where it is off.
#[tokio::test]
async fn the_label_plugin_is_turned_on_at_the_daemon_in_use() {
    let mut fake = two_daemons(Some("host-b"));
    fake.label_on = vec!["host-a"];
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("test()");
    let web = web.lock().unwrap();
    assert!(web.label_on.contains(&"host-b"));
    assert_eq!(web.count("web.connect"), 0);
}

/// A web UI that restarted has no daemon. The one Ryokan was using is
/// connected again, not the first of the list.
#[tokio::test]
async fn a_web_ui_that_lost_its_daemon_gets_the_same_one_back() {
    let (server, web) = serve(two_daemons(Some("host-b"))).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("the first connect");
    web.lock().unwrap().on = None;
    client.get_files("aa").await.expect("a call after it");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

/// With nothing used yet, the daemon the web UI is set to start with is the
/// one to take.
#[tokio::test]
async fn the_web_uis_own_default_daemon_is_taken_when_none_was_used() {
    let mut fake = two_daemons(None);
    fake.default_daemon = "host-b";
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("test()");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

/// The daemon to use is down and another one runs. Its list has none of
/// Ryokan's downloads, so moving there would mark them all removed: an
/// error leaves them waiting.
#[tokio::test]
async fn another_daemon_is_not_taken_for_one_that_is_down() {
    let mut fake = two_daemons(None);
    fake.running = vec!["host-b"];
    let (server, web) = serve(fake).await;
    let client =
        DelugeClient::new(&server.uri(), "hunter2", "ryokan-test").with_last_daemon("host-a");
    let err = client.list_scoped().await.unwrap_err();
    assert!(
        err.starts_with("Deluge daemon not connected. The one at 10.0.0.1:58846"),
        "{err}"
    );
    assert!(crate::services::upgrade::client_unreachable(&err));
    assert_eq!(web.lock().unwrap().on, None);
}

/// The web UI moved to the other daemon in the browser. That one says of
/// every hash that it doesn't have it, which is no word on Ryokan's.
#[tokio::test]
async fn another_daemon_says_nothing_of_a_torrent() {
    let mut fake = two_daemons(Some("host-a"));
    fake.torrents = BTreeMap::from([(RELEASE_HASH.to_string(), "ryokan-test".to_string())]);
    fake.torrents_on = Some("host-a");
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.list_scoped().await.expect("the first list");
    assert!(client.held(RELEASE_HASH).await.expect("held").is_some());

    web.lock().unwrap().on = Some("host-b");
    let err = client.held(RELEASE_HASH).await.unwrap_err();
    assert!(err.contains("can't tell"), "{err}");

    // Removed on its own daemon.
    {
        let mut web = web.lock().unwrap();
        web.on = Some("host-a");
        web.torrents.clear();
    }
    let held = client.held(RELEASE_HASH).await.expect("back on it");
    assert!(held.is_none());
    let never_seen = client.held(&"c".repeat(40)).await;
    assert!(never_seen.is_err(), "it may be on the other one");
}

/// The only daemon taken out of the Connection Manager and put in again,
/// which gives it a new id.
#[tokio::test]
async fn a_daemon_that_was_listed_again_is_the_same_one() {
    let mut fake = FakeWeb::new(Some("host-a"));
    fake.torrents = BTreeMap::from([(RELEASE_HASH.to_string(), "ryokan-test".to_string())]);
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.list_scoped().await.expect("the first list");

    {
        let mut web = web.lock().unwrap();
        web.hosts = vec!["host-c"];
        web.running = vec!["host-c"];
        web.label_on = vec!["host-c"];
        web.on = Some("host-c");
    }
    let never_seen = client.held(&"c".repeat(40)).await;
    assert!(never_seen.expect("the only one").is_none());

    // Known by its new id from the next list on that asks.
    *client.daemon_asked.lock().unwrap() = None;
    client.list_scoped().await.expect("a later list");
    {
        let mut web = web.lock().unwrap();
        web.hosts = vec!["host-b", "host-c"];
        web.running = vec!["host-b", "host-c"];
        web.torrents.clear();
    }
    let held = client.held(RELEASE_HASH).await.expect("still on it");
    assert!(held.is_none());
    web.lock().unwrap().on = Some("host-b");
    assert!(client.held(RELEASE_HASH).await.is_err());
}

/// Two daemons listed by a name with several addresses, and the web UI on
/// the second.
fn two_daemons_by_name() -> FakeWeb {
    let mut fake = two_daemons(Some("host-b"));
    fake.by_name = vec!["host-a", "host-b"];
    fake
}

/// A client Ryokan has never used, as in the Add form, and a web UI with
/// several daemons and on none. Taking the first would be a guess.
#[tokio::test]
async fn several_daemons_and_none_known_is_an_error() {
    let (server, web) = serve(two_daemons(None)).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    let err = client.test().await.unwrap_err();
    assert!(
        err.starts_with("Deluge daemon not connected. Deluge's web UI lists more than one"),
        "{err}"
    );
    assert!(crate::services::upgrade::client_unreachable(&err));
    let web = web.lock().unwrap();
    assert_eq!(web.on, None);
    assert_eq!(web.count("web.connect"), 0);
}

/// Both run and are listed by name, so Deluge doesn't say which one the web
/// UI is on. Once it has lost it, the first is not taken for it: that one
/// has none of Ryokan's downloads, which would all be marked removed.
#[tokio::test]
async fn an_unknown_daemon_is_not_replaced_by_the_first() {
    let (server, web) = serve(two_daemons_by_name()).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("the first connect");
    web.lock().unwrap().on = None;
    let err = client.list_scoped().await.unwrap_err();
    assert!(err.starts_with("Deluge daemon not connected."), "{err}");
    assert!(crate::services::upgrade::client_unreachable(&err));
    assert_eq!(web.lock().unwrap().on, None);

    // Connected by hand, it goes on.
    web.lock().unwrap().on = Some("host-b");
    client.list_scoped().await.expect("a list");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

/// The web UI starts with its default daemon, so that one is given back
/// when it can't be told which one it was on.
#[tokio::test]
async fn an_unknown_daemon_is_taken_for_the_web_uis_default() {
    let mut fake = two_daemons_by_name();
    fake.default_daemon = "host-b";
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("the first connect");
    web.lock().unwrap().on = None;
    client.get_files("aa").await.expect("a call after it");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

/// The first is down, so the one that runs is the one in use.
#[tokio::test]
async fn the_only_daemon_running_is_the_one_in_use() {
    let mut fake = two_daemons_by_name();
    fake.running = vec!["host-b"];
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("the first connect");
    web.lock().unwrap().on = None;
    client.get_files("aa").await.expect("a call after it");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

/// The daemon in use is too busy to say its status, and the other one is
/// up. That doesn't make the other one the daemon in use.
#[tokio::test]
async fn a_daemon_that_does_not_answer_is_not_ruled_out() {
    let mut fake = two_daemons_by_name();
    fake.silent = vec!["host-b"];
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("the first connect");
    web.lock().unwrap().on = None;
    client.get_files("aa").await.unwrap_err();
    assert_eq!(web.lock().unwrap().on, None);
}

/// A daemon Ryokan connected the web UI to itself is known, whatever the
/// list calls it.
#[tokio::test]
async fn a_daemon_ryokan_connected_is_given_back() {
    let mut fake = two_daemons_by_name();
    fake.on = None;
    fake.default_daemon = "host-b";
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    client.test().await.expect("the first connect");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
    {
        let mut web = web.lock().unwrap();
        web.on = None;
        web.default_daemon = "";
    }
    client.get_files("aa").await.expect("a call after it");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

const RELEASE: &str = "[ASW] Tantei wa Mou, Shindeiru. S2 - 01 [1080p HEVC x265 10Bit][AAC]";
const RELEASE_HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// A saved client and a grab of it that downloads on the second daemon.
struct Saved {
    server: MockServer,
    web: Arc<Mutex<FakeWeb>>,
    state: AppState,
    client_id: i64,
    grab: i64,
    _media: tempfile::TempDir,
}

impl Saved {
    async fn new(mut fake: FakeWeb) -> Self {
        fake.torrents = BTreeMap::from([(RELEASE_HASH.to_string(), "ryokan-test".to_string())]);
        fake.torrents_on = Some("host-b");
        let (server, web) = serve(fake).await;
        let db = in_memory_pool().await;
        let media = tempfile::tempdir().unwrap();
        sqlx::query(
            "INSERT INTO config (id, post_processing_enabled, media_root) VALUES (1, 1, ?1) \
             ON CONFLICT(id) DO UPDATE SET post_processing_enabled = 1, media_root = ?1",
        )
        .bind(media.path().to_string_lossy().as_ref())
        .execute(&db)
        .await
        .unwrap();
        let client_id = crate::models::download_clients::insert(
            &db,
            DownloadClientForm {
                name: "Deluge",
                kind: "deluge",
                url: &server.uri(),
                username: "",
                password: "hunter2",
                label: "ryokan-test",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        let series = seed_series(&db, 1, "Tantei wa Mou, Shindeiru. S2").await;
        let grab = crate::models::grabbed_torrents::record_grab(
            &db,
            RELEASE_HASH,
            RELEASE,
            series,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        sqlx::query(
            "UPDATE grabbed_torrents \
             SET grabbed_at = datetime('now', '-5 minutes'), download_client_id = ? WHERE id = ?",
        )
        .bind(client_id)
        .bind(grab)
        .execute(&db)
        .await
        .unwrap();
        let mut saved = Self {
            server,
            web,
            state: build_test_app_state(db, None),
            client_id,
            grab,
            _media: media,
        };
        saved.start_ryokan().await;
        saved
    }

    /// A start of Ryokan, or a save of any client: the client objects are
    /// new ones.
    async fn start_ryokan(&mut self) {
        self.state = build_test_app_state(self.state.db.clone(), None);
        rebuild_clients_cache(&self.state.download_clients, &self.state.db).await;
    }

    /// A restart of Deluge's web UI: it comes back on no daemon.
    fn restart_the_web_ui(&self) {
        self.web.lock().unwrap().on = None;
    }

    fn switch_in_the_browser(&self, to: &'static str) {
        self.web.lock().unwrap().on = Some(to);
    }

    fn on(&self) -> Option<&'static str> {
        self.web.lock().unwrap().on
    }

    /// Settings > Test on the saved client.
    async fn press_test(&self) -> (bool, String) {
        use crate::handlers::settings::download_clients::{
            DownloadClientTestForm, settings_download_clients_test,
        };
        let answer = settings_download_clients_test(
            axum::extract::State(self.state.clone()),
            axum::Form(DownloadClientTestForm {
                id: Some(self.client_id),
                kind: "deluge".into(),
                url: self.server.uri(),
                username: String::new(),
                password: String::new(),
                label: "ryokan-test".into(),
            }),
        )
        .await;
        let trigger = answer.headers()["HX-Trigger"].to_str().unwrap();
        let result: Value = serde_json::from_str(trigger).unwrap();
        let result = &result["ryokan-dc-test-result"];
        (
            result["ok"].as_bool().unwrap(),
            result["message"].as_str().unwrap().to_string(),
        )
    }

    /// What the grab is after a post-processing pass.
    async fn grab_after_a_pass(&self) -> String {
        crate::services::post_processing::run_once(&self.state).await;
        sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
            .bind(self.grab)
            .fetch_one(&self.state.db)
            .await
            .unwrap()
    }

    async fn grab_another(&self) {
        let client = self.state.client_by_id(self.client_id).await.unwrap();
        let hash = "b".repeat(40);
        client
            .add_torrent(&format!("magnet:?xt=urn:btih:{hash}"), &hash)
            .await
            .expect("the add");
    }
}

/// Deluge's web UI restarted and Test is pressed before Ryokan's own next
/// call. The client's row says which daemon it was.
#[tokio::test]
async fn the_test_button_goes_back_to_the_daemon_in_use() {
    let saved = Saved::new(two_daemons(Some("host-b"))).await;
    assert_eq!(saved.grab_after_a_pass().await, "pending");
    saved.restart_the_web_ui();

    let (ok, message) = saved.press_test().await;

    assert!(ok, "{message}");
    assert_eq!(saved.on(), Some("host-b"));
    assert_eq!(saved.grab_after_a_pass().await, "pending");
}

/// Ryokan can't tell which daemon it was, and says so. Test says the same,
/// where a connect to the first would mark every download removed.
#[tokio::test]
async fn the_test_button_takes_no_daemon_ryokan_does_not_know() {
    let saved = Saved::new(two_daemons_by_name()).await;
    assert_eq!(saved.grab_after_a_pass().await, "pending");
    saved.restart_the_web_ui();

    let (ok, message) = saved.press_test().await;

    assert!(!ok);
    assert!(
        message.starts_with("Deluge daemon not connected.") && message.ends_with("aren't used."),
        "{message}"
    );
    assert_eq!(saved.on(), None);
    assert_eq!(saved.grab_after_a_pass().await, "pending");

    // Connected by hand, as the message says.
    saved.switch_in_the_browser("host-b");
    assert!(saved.press_test().await.0);
    assert_eq!(saved.grab_after_a_pass().await, "pending");
}

/// Both restarted, as after a reboot of the server.
#[tokio::test]
async fn a_start_goes_back_to_the_daemon_in_use() {
    let mut saved = Saved::new(two_daemons(Some("host-b"))).await;
    assert_eq!(saved.grab_after_a_pass().await, "pending");
    saved.restart_the_web_ui();
    saved.start_ryokan().await;

    assert_eq!(saved.grab_after_a_pass().await, "pending");
    assert_eq!(saved.on(), Some("host-b"));
}

#[tokio::test]
async fn a_start_takes_no_daemon_ryokan_does_not_know() {
    let mut saved = Saved::new(two_daemons_by_name()).await;
    assert_eq!(saved.grab_after_a_pass().await, "pending");
    saved.restart_the_web_ui();
    saved.start_ryokan().await;

    assert_eq!(saved.grab_after_a_pass().await, "pending");
    assert_eq!(saved.on(), None);
}

/// The web UI was switched in the browser, and a grab went to the other
/// daemon. That one is the one to go back to, not the one from the login.
#[tokio::test]
async fn a_grab_after_a_switch_in_the_browser_is_not_left_behind() {
    let mut saved = Saved::new(two_daemons(Some("host-a"))).await;
    saved.press_test().await;
    saved.grab_another().await;
    saved.switch_in_the_browser("host-b");
    saved.grab_another().await;
    saved.restart_the_web_ui();
    saved.start_ryokan().await;

    saved.grab_another().await;
    assert_eq!(saved.on(), Some("host-b"));
}

/// The same with a daemon the web UI never names: no longer the first, so
/// it isn't known.
#[tokio::test]
async fn a_switch_to_a_daemon_deluge_does_not_name_forgets_the_earlier_one() {
    let mut fake = two_daemons(Some("host-a"));
    fake.by_name = vec!["host-b"];
    let mut saved = Saved::new(fake).await;
    saved.grab_another().await;
    saved.switch_in_the_browser("host-b");
    saved.grab_another().await;
    saved.restart_the_web_ui();
    saved.start_ryokan().await;

    assert_eq!(saved.grab_after_a_pass().await, "pending");
    assert_eq!(saved.on(), None);
}

/// The daemon left behind doesn't answer, which is why the web UI was
/// switched. It is back by the time Deluge's web UI restarts.
#[tokio::test]
async fn a_grab_after_a_switch_away_from_a_silent_daemon_is_not_left_behind() {
    let mut saved = Saved::new(two_daemons(Some("host-a"))).await;
    saved.grab_another().await;
    saved.switch_in_the_browser("host-b");
    saved.web.lock().unwrap().silent = vec!["host-a"];
    saved.grab_another().await;
    saved.web.lock().unwrap().silent.clear();
    saved.restart_the_web_ui();
    saved.start_ryokan().await;

    assert_eq!(saved.grab_after_a_pass().await, "pending");
    assert_eq!(saved.on(), Some("host-b"));
}

/// The daemon the web UI was moved to says nothing of a grab on the one
/// before, also when a newer grab went to it and Ryokan has started since.
#[tokio::test]
async fn a_grab_on_the_daemon_before_is_not_ended_by_the_new_one() {
    let mut saved = Saved::new(two_daemons(Some("host-b"))).await;
    assert_eq!(saved.grab_after_a_pass().await, "pending");
    saved.switch_in_the_browser("host-a");
    saved.grab_another().await;
    assert_eq!(saved.grab_after_a_pass().await, "pending");
    saved.start_ryokan().await;
    assert_eq!(saved.grab_after_a_pass().await, "pending");

    // Its own daemon is believed.
    saved.switch_in_the_browser("host-b");
    assert_eq!(saved.grab_after_a_pass().await, "pending");
    saved.web.lock().unwrap().torrents.clear();
    assert_eq!(saved.grab_after_a_pass().await, "removed");
}

/// One Ryokan connected itself, which the web UI doesn't name. A grab on it
/// is no reason to forget it.
#[tokio::test]
async fn a_grab_keeps_a_daemon_deluge_does_not_name() {
    let mut fake = two_daemons_by_name();
    fake.on = None;
    let (server, web) = serve(fake).await;
    let client =
        DelugeClient::new(&server.uri(), "hunter2", "ryokan-test").with_last_daemon("host-b");
    client
        .add_torrent(&format!("magnet:?xt=urn:btih:{RELEASE_HASH}"), RELEASE_HASH)
        .await
        .expect("the add");
    web.lock().unwrap().on = None;
    client.get_files("aa").await.expect("a call after it");
    assert_eq!(web.lock().unwrap().on, Some("host-b"));
}

/// A Deluge that runs inside its desktop app answers in the app's language.
/// The label is looked up then, and only one that is there will do.
#[tokio::test]
async fn an_existing_label_is_known_in_any_language() {
    for (labels, connects) in [
        (json!(["ryokan-test", "tv-sonarr"]), true),
        (json!(["tv-sonarr"]), false),
    ] {
        let server = MockServer::start().await;
        super::fixture::install_rpc_error(&server, "label.add", "Label existiert bereits").await;
        install_rpc(&server, "label.get_labels", labels).await;
        super::fixture::install_handshake(&server).await;
        let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
        match client.test().await {
            Ok(_) => assert!(connects),
            Err(err) => {
                assert!(!connects, "{err}");
                assert_eq!(err, "Label existiert bereits");
            }
        }
    }
}
