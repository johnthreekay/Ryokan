//! `delete` of an unfinished torrent, against a fake that keeps Deluge
//! 2.2.0's own bookkeeping: `is_finished`, and the `queued_torrents` set
//! that `core.remove_torrent` insists on.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::fixture::install_handshake;
use crate::handlers::grab::{GrabConfirmForm, GrabPreviewForm, grab_confirm, grab_preview};
use crate::models::pending_grabs;
use crate::services::download_client::deluge::DelugeClient;
use crate::services::download_client::{AddOutcome, DownloadClient, SelectiveOutcome};

const HASH: &str = "75c717c7000000000000000000000000000000aa";
const MAGNET: &str = "magnet:?xt=urn:btih:75c717c7000000000000000000000000000000aa";

struct FakeTorrent {
    in_client: bool,
    /// When its metadata is in. No file is listed before.
    lists_from: Instant,
    priorities: Vec<i64>,
    /// Which files are on disk.
    done: Vec<bool>,
    paused: bool,
    /// Deluge skips a resume of a finished torrent that is.
    at_stop_ratio: bool,
    is_finished: bool,
    queued: bool,
    checking: bool,
    /// Set by a removal that raised: Deluge answers no list after it.
    broken: bool,
    rechecks: usize,
}

impl FakeTorrent {
    fn nothing_left(&self) -> bool {
        self.priorities
            .iter()
            .zip(&self.done)
            .all(|(prio, done)| *prio == 0 || *done)
    }

    fn state(&self) -> &'static str {
        match () {
            _ if self.checking => "Checking",
            _ if self.paused => "Paused",
            _ if self.is_finished => "Seeding",
            _ => "Downloading",
        }
    }

    fn call(&mut self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "core.add_torrent_magnet" if self.in_client => {
                return Err(format!("Torrent already in session ({HASH})."));
            }
            "core.add_torrent_magnet" => {
                self.in_client = true;
                self.queued = true;
                return Ok(json!(HASH));
            }
            "core.get_torrent_status" => {
                let listed = if Instant::now() < self.lists_from {
                    0
                } else {
                    self.priorities.len()
                };
                let files: Vec<Value> = (0..listed)
                    .map(|i| json!({"path": format!("pack/{i:02}.mkv"), "size": 1000, "index": i}))
                    .collect();
                return Ok(json!({
                    "files": files,
                    "file_priorities": self.priorities[..listed],
                    "is_finished": self.is_finished,
                    "state": self.state(),
                }));
            }
            "core.set_torrent_options" => {
                let new: Vec<i64> =
                    serde_json::from_value(params[1]["file_priorities"].clone()).unwrap();
                let wanted_again = self
                    .priorities
                    .iter()
                    .zip(&new)
                    .any(|(old, new)| *old == 0 && *new > 0);
                self.priorities = new;
                if wanted_again {
                    self.is_finished = false;
                    // Only a torrent Deluge sees running goes back in.
                    self.queued |= !self.paused;
                }
                if self.nothing_left() {
                    self.is_finished = true;
                    self.queued = false;
                }
            }
            "core.pause_torrent" => self.paused = true,
            "core.resume_torrent" => self.paused &= self.is_finished && self.at_stop_ratio,
            "core.force_recheck" => {
                self.rechecks += 1;
                self.checking = true;
                self.is_finished = false;
                self.queued = true;
            }
            "core.remove_torrent" => {
                if !self.is_finished && !self.queued {
                    self.broken = true;
                    return Err(format!("{HASH} is not in queued torrents set."));
                }
                self.in_client = false;
                return Ok(json!(true));
            }
            "label.set_torrent" => {}
            other => panic!("the fake has no {other}"),
        }
        Ok(Value::Null)
    }
}

/// A pack of `done.len()` files, not in the client yet.
async fn fake_deluge(done: &[bool]) -> (MockServer, Arc<Mutex<FakeTorrent>>, DelugeClient) {
    let torrent = Arc::new(Mutex::new(FakeTorrent {
        in_client: false,
        lists_from: Instant::now(),
        priorities: vec![4; done.len()],
        done: done.to_vec(),
        paused: false,
        at_stop_ratio: false,
        is_finished: false,
        queued: false,
        checking: false,
        broken: false,
        rechecks: 0,
    }));
    let server = MockServer::start().await;
    install_handshake(&server).await;
    let state = torrent.clone();
    Mock::given(method("POST"))
        .and(path("/json"))
        .respond_with(move |req: &Request| {
            let body: Value = req.body_json().expect("a JSON-RPC body");
            let name = body["method"].as_str().unwrap_or_default();
            if name.starts_with("web.") {
                return ResponseTemplate::new(404);
            }
            let (result, error) = match state.lock().unwrap().call(name, &body["params"]) {
                Ok(v) => (v, Value::Null),
                Err(msg) => (Value::Null, json!({"message": msg, "code": 4})),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"result": result, "error": error, "id": 1}))
        })
        .mount(&server)
        .await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    (server, torrent, client)
}

#[tokio::test]
async fn a_picker_grab_removed_while_it_downloads_leaves_deluge_whole() {
    let (_server, torrent, client) = fake_deluge(&[false; 12]).await;
    let all: Vec<usize> = (0..12).collect();

    let added = client.add_torrent_paused(MAGNET, HASH).await.unwrap();
    assert_eq!(added, AddOutcome::Added);
    assert!(
        !torrent.lock().unwrap().is_finished,
        "a preview with nothing downloaded is not a finished torrent"
    );
    client.set_file_wanted(HASH, &all, true).await.unwrap();
    client.resume(HASH).await.unwrap();
    // Deluge's own Remove button makes the same call, with no recheck.
    assert!(torrent.lock().unwrap().queued);

    client.delete(HASH, true).await.expect("the Remove");
    let torrent = torrent.lock().unwrap();
    assert!(!torrent.in_client && !torrent.broken);
}

/// One file of a pack picked in the file picker, then the unfinished
/// torrent removed with Deluge's own Remove button, which readies nothing.
async fn picked_then_removed_in_deluge(metadata_takes: Duration) {
    // A confirm starts auto-expand, which asks the metadata providers.
    for base in [
        "RYOKAN_ANILIST_API_BASE",
        "JIKAN_API_BASE",
        "RYOKAN_KITSU_API_BASE",
    ] {
        unsafe { std::env::set_var(base, "http://127.0.0.1:9") };
    }
    let (_server, torrent, client) = fake_deluge(&[false; 3]).await;
    torrent.lock().unwrap().lists_from += metadata_takes;
    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 305, "Pack Series").await;
    let state = crate::test_support::build_test_app_state(db.clone(), Some(Arc::new(client)));

    let Json(created) = grab_preview(
        State(state.clone()),
        Json(GrabPreviewForm {
            url: MAGNET.into(),
            info_hash: HASH.into(),
            series_id: Some(series_id),
            release_metadata: json!({"title": "[Group] Pack Series [Batch]", "is_batch": true}),
            indexer_id: None,
        }),
    )
    .await
    .expect("the preview opens");
    let opened = Instant::now();
    loop {
        let row = pending_grabs::get(&db, &created.preview_id).await.unwrap();
        if !row.expect("the preview is open").file_list_json.is_empty() {
            break;
        }
        assert!(opened.elapsed() < Duration::from_secs(20), "no file list");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    {
        let torrent = torrent.lock().unwrap();
        assert!(torrent.paused, "nothing downloads while the picker is open");
        assert!(!torrent.is_finished, "Deluge would forget it is unfinished");
    }

    let Json(confirmed) = grab_confirm(
        State(state),
        Json(GrabConfirmForm {
            preview_id: created.preview_id,
            wanted_indices: vec![0],
            unblock: false,
        }),
    )
    .await
    .expect("the confirm");
    assert!(confirmed.ok);

    let mut torrent = torrent.lock().unwrap();
    assert_eq!(torrent.priorities, [4, 0, 0]);
    assert!(!torrent.paused);
    let removed = torrent.call("core.remove_torrent", &json!([HASH, true]));
    assert_eq!(removed, Ok(json!(true)));
    assert!(!torrent.broken);
}

#[tokio::test]
async fn a_picker_grab_can_be_removed_in_deluge_itself() {
    picked_then_removed_in_deluge(Duration::ZERO).await;
}

/// The metadata outlasts the wait inside the add (10 s).
#[tokio::test]
async fn a_picker_grab_whose_files_came_late_can_be_removed_in_deluge_itself() {
    picked_then_removed_in_deluge(Duration::from_millis(12_500)).await;
}

#[tokio::test]
async fn a_paused_pack_narrowed_again_can_be_removed_before_the_new_file_is_in() {
    // The first grab's file is done and the pack is paused at its ratio.
    let (_server, torrent, client) = fake_deluge(&[true, false, false]).await;
    let first = client
        .add_torrent_with_file_filter(MAGNET, HASH, &mut |_| Some(vec![0]))
        .await
        .unwrap();
    assert!(matches!(first, SelectiveOutcome::Filtered(_)));
    {
        let mut torrent = torrent.lock().unwrap();
        torrent.paused = true;
        torrent.at_stop_ratio = true;
    }
    client
        .add_torrent_with_file_filter(MAGNET, HASH, &mut |_| Some(vec![1]))
        .await
        .unwrap();
    {
        let torrent = torrent.lock().unwrap();
        assert!(!torrent.paused, "the new file downloads");
        assert!(!torrent.is_finished && !torrent.queued, "Deluge's own bug");
    }

    client.delete(HASH, false).await.expect("the Remove");
    let torrent = torrent.lock().unwrap();
    assert!(!torrent.in_client && !torrent.broken);
}

#[tokio::test]
async fn a_finished_torrent_is_removed_without_a_recheck() {
    let (_server, torrent, client) = fake_deluge(&[true, true]).await;
    client.add_torrent(MAGNET, HASH).await.unwrap();
    {
        let mut torrent = torrent.lock().unwrap();
        torrent.is_finished = true;
        torrent.queued = false;
    }
    client.delete(HASH, true).await.expect("the Remove");
    let torrent = torrent.lock().unwrap();
    assert!(!torrent.in_client);
    assert_eq!(torrent.rechecks, 0);
}

#[tokio::test]
async fn a_remove_deluge_could_not_be_readied_for_is_not_sent() {
    let server = MockServer::start().await;
    install_handshake(&server).await;
    super::fixture::install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"is_finished": false, "files": [{"path": "a.mkv", "size": 1}]}),
    )
    .await;
    super::fixture::install_rpc(&server, "core.pause_torrent", json!(null)).await;
    super::fixture::install_rpc_error(&server, "core.force_recheck", "boom").await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "core.remove_torrent"})))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    assert_eq!(client.delete(HASH, true).await.unwrap_err(), "boom");
}
