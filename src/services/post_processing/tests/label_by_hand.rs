//! A label a person takes off a running torrent in Transmission, against
//! the real client and a daemon that restarts. A torrent whose label was
//! lost in a crash looks the same.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{grab_state, landed};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, write_sources};
use crate::models::grabbed_torrents;
use crate::services::download_client::transmission::TransmissionClient;
use crate::services::misgrab::{self, tests::sweep_once_with};
use crate::services::post_processing;

const HASH: &str = "640d6cd00829d60772a57b708e82bde28c955a34";
const RELEASE: &str = "[Group] Show Title - 01 (480p)";
const FILES: [&str; 1] = ["[Group] Show Title - 01 (480p).mkv"];
const LABEL: &str = "ryokan-anime";

struct Daemon {
    labels: Vec<String>,
    up_for_secs: i64,
    done: bool,
    there: bool,
    dir: String,
}

struct Rpc(Arc<Mutex<Daemon>>);

impl Respond for Rpc {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let mut daemon = self.0.lock().unwrap();
        let answer = match body["method"].as_str().unwrap() {
            "session-get" => json!({"version": "4.1.5", "rpc-version": 19}),
            "session-stats" => json!({"current-stats": {"secondsActive": daemon.up_for_secs}}),
            "torrent-set" => {
                if let Some(labels) = body["arguments"]["labels"].as_array() {
                    let labels = labels.iter().map(|l| l.as_str().unwrap().to_string());
                    daemon.labels = labels.collect();
                }
                json!({})
            }
            "torrent-remove" => {
                daemon.there = false;
                json!({})
            }
            "torrent-get" if daemon.there => {
                let (part, bytes, status) = if daemon.done {
                    (1.0, 13, 6)
                } else {
                    (0.3, 4, 4)
                };
                json!({"torrents": [{
                    "id": 1,
                    "hashString": HASH,
                    "name": FILES[0],
                    "totalSize": 13,
                    "percentDone": part,
                    "status": status,
                    "downloadDir": daemon.dir,
                    "labels": daemon.labels,
                    "files": [{"name": FILES[0], "length": 13, "bytesCompleted": bytes}],
                    "fileStats": [{"wanted": true}],
                }]})
            }
            "torrent-get" => json!({"torrents": []}),
            _ => json!({}),
        };
        ResponseTemplate::new(200)
            .insert_header("X-Transmission-Session-Id", "s")
            .set_body_json(json!({"result": "success", "arguments": answer}))
    }
}

struct World {
    fx: ImportFixture,
    daemon: Arc<Mutex<Daemon>>,
    _server: MockServer,
}

impl World {
    /// An hour-old grab in move mode, still downloading in a daemon that
    /// has been up for `up_for_secs`.
    async fn new(up_for_secs: i64) -> Self {
        let fx = seed_import_fixture(HASH, RELEASE, &[1], false, &FILES).await;
        write_sources(&fx, &FILES);
        let world = Self {
            daemon: Arc::new(Mutex::new(Daemon {
                labels: vec![LABEL.to_string()],
                up_for_secs,
                done: false,
                there: true,
                dir: fx.source_dir.to_string_lossy().into_owned(),
            })),
            _server: MockServer::start().await,
            fx,
        };
        world
            .set("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-1 hour')")
            .await;
        world
            .set("UPDATE config SET post_processing_mode = 'move'")
            .await;
        Mock::given(method("POST"))
            .respond_with(Rpc(world.daemon.clone()))
            .mount(&world._server)
            .await;
        let client = TransmissionClient::new(&world._server.uri(), "", "", LABEL);
        install_pool(&world.fx.state, vec![(1, Arc::new(client), true)]).await;
        world
    }

    async fn set(&self, sql: &'static str) {
        sqlx::query(sql).execute(&self.fx.db).await.unwrap();
    }

    fn change(&self, change: impl FnOnce(&mut Daemon)) {
        change(&mut self.daemon.lock().unwrap());
    }

    /// The grab's state and the torrent's label after an import pass.
    async fn after_a_pass(&self) -> (String, String) {
        post_processing::run_once(&self.fx.state).await;
        let state = grab_state(&self.fx, self.fx.grab_id).await;
        (state, self.daemon.lock().unwrap().labels.join(","))
    }
}

const LAST_SEEN_A_MINUTE_EARLIER: &str = "UPDATE grabbed_torrents SET label_seen_at = datetime(label_seen_at, '-1 minute') \
     WHERE label_seen_at != ''";

fn pending(label: &str) -> (String, String) {
    ("pending".to_string(), label.to_string())
}

/// It stays without one, and the torrent stays theirs: imported, not moved
/// out of its folder and not removed. Whether the daemon had been up since
/// before the grab makes no difference.
#[tokio::test]
async fn a_label_taken_off_by_hand_stays_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for up_for_secs in [86_400, 600] {
        let world = World::new(up_for_secs).await;
        assert_eq!(world.after_a_pass().await, pending(LABEL));

        world.change(|daemon| daemon.labels.clear());
        assert_eq!(world.after_a_pass().await, pending(""), "{up_for_secs}");

        // It restarts, and the torrent finishes.
        world.change(|daemon| daemon.up_for_secs = 20);
        assert_eq!(world.after_a_pass().await, pending(""), "{up_for_secs}");
        world.change(|daemon| daemon.done = true);
        for _ in 0..2 {
            let (state, label) = world.after_a_pass().await;
            assert_eq!((state.as_str(), label.as_str()), ("imported", ""));
        }
        assert_eq!(landed(&world.fx).len(), 1);
        assert!(world.fx.source_dir.join(FILES[0]).is_file());
        assert!(world.daemon.lock().unwrap().there);
    }
}

/// Within a minute of a restart that it had outlived.
#[tokio::test]
async fn a_label_taken_off_soon_after_a_restart_stays_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let world = World::new(86_400).await;
    assert_eq!(world.after_a_pass().await, pending(LABEL));

    // The next pass, a minute on.
    world.set(LAST_SEEN_A_MINUTE_EARLIER).await;
    world.change(|daemon| daemon.up_for_secs = 40);
    assert_eq!(world.after_a_pass().await, pending(LABEL));

    world.change(|daemon| {
        daemon.labels.clear();
        daemon.up_for_secs = 45;
    });
    assert_eq!(world.after_a_pass().await, pending(""));
}

/// With files picked by hand nothing of it is lost either, so the grab
/// does not end.
#[tokio::test]
async fn a_picked_grab_whose_label_was_taken_off_outlives_a_restart() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let world = World::new(86_400).await;
    grabbed_torrents::mark_files_picked(&world.fx.db, world.fx.grab_id, false)
        .await
        .unwrap();
    world.change(|daemon| daemon.labels.clear());
    assert_eq!(world.after_a_pass().await, pending(""));

    world.change(|daemon| daemon.up_for_secs = 20);
    assert_eq!(world.after_a_pass().await, pending(""));
}

/// Put back by hand it is Ryokan's again, and a crash that takes it after
/// that is repaired like any other.
#[tokio::test]
async fn a_label_lost_after_it_was_put_back_by_hand_is_given_back() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let world = World::new(86_400).await;
    world.change(|daemon| daemon.labels.clear());
    assert_eq!(world.after_a_pass().await, pending(""));
    world.change(|daemon| daemon.labels = vec![LABEL.to_string()]);
    assert_eq!(world.after_a_pass().await, pending(LABEL));

    world.set(LAST_SEEN_A_MINUTE_EARLIER).await;
    world.change(|daemon| {
        daemon.labels.clear();
        daemon.up_for_secs = 20;
    });
    assert_eq!(world.after_a_pass().await, pending(LABEL));
}

/// A misgrab that is held (auto-remove off), with its label still there.
async fn held_misgrab() -> World {
    let world = World::new(86_400).await;
    assert_eq!(world.after_a_pass().await, pending(LABEL));
    world
        .set("UPDATE grabbed_torrents SET verification = 'misgrab', misgrab_action = 'flagged'")
        .await;
    world
}

impl World {
    /// The grab's state and the label after a misgrab sweep.
    async fn after_a_sweep(&self) -> (String, String) {
        sweep_once_with(&self.fx.state, false).await.unwrap();
        let state = grab_state(&self.fx, self.fx.grab_id).await;
        (state, self.daemon.lock().unwrap().labels.join(","))
    }

    /// Dismiss: what it says it did, and whether the torrent is still there.
    async fn after_dismiss(&self) -> (&'static str, bool) {
        let grab = grabbed_torrents::get_by_id(&self.fx.db, self.fx.grab_id)
            .await
            .unwrap()
            .unwrap();
        let action =
            misgrab::remove_and_blocklist(&self.fx.state, &grab, misgrab::RemovedBy::Person).await;
        (action.unwrap().as_str(), self.daemon.lock().unwrap().there)
    }
}

/// No pass puts the label of a held one back. It is Ryokan's all the same.
#[tokio::test]
async fn a_held_misgrab_that_lost_its_label_in_a_crash_is_removed_by_dismiss() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let world = held_misgrab().await;
    world.set(LAST_SEEN_A_MINUTE_EARLIER).await;
    world.change(|daemon| {
        daemon.labels.clear();
        daemon.up_for_secs = 20;
    });
    assert_eq!(world.after_a_sweep().await, pending(""));

    assert_eq!(world.after_dismiss().await, ("removed", false));
}

/// Taken off before a restart, and long after one.
#[tokio::test]
async fn a_held_misgrab_whose_label_was_taken_off_is_left_by_dismiss() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for before_a_restart in [true, false] {
        let world = held_misgrab().await;
        world
            .set("UPDATE grabbed_torrents SET label_seen_at = datetime('now', '-50 minutes')")
            .await;
        if !before_a_restart {
            world.change(|daemon| daemon.up_for_secs = 600);
            assert_eq!(world.after_a_sweep().await, pending(LABEL));
        }
        world.change(|daemon| daemon.labels.clear());
        if before_a_restart {
            assert_eq!(world.after_a_sweep().await, pending(""));
            world.change(|daemon| daemon.up_for_secs = 20);
        }

        assert_eq!(
            world.after_dismiss().await,
            ("removed_no_delete", true),
            "{before_a_restart}"
        );
    }
}
