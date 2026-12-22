//! The reconnect after a lost daemon or session, and a daemon that has
//! only just started.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::services::download_client::DownloadClient;
use crate::services::download_client::deluge::DelugeClient;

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
