//! `add_torrent_paused` behind qBittorrent's download queue: a queued magnet
//! is not started, so its file list never comes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::fixture::new_fixture;
use super::narrowing::{names, posts};
use crate::services::download_client::qbittorrent::QbitClient;
use crate::services::download_client::{AddOutcome, DownloadClient};

const HASH: &str = "c03c0cca9f73fb1653beed1d5ad2b5c6e17f0839";

/// A session with or without a free download slot. The magnet's list comes
/// once it has run, unless nobody seeds it.
struct Session {
    slot_free: bool,
    seeded: bool,
    added: AtomicBool,
    forced: Arc<Mutex<Vec<bool>>>,
}

impl Respond for Session {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let ok = ResponseTemplate::new(200);
        let ran = self.slot_free || self.forced.lock().unwrap().contains(&true);
        match req.url.path().rsplit('/').next().unwrap_or_default() {
            "add" => {
                self.added.store(true, Ordering::SeqCst);
                ok.set_body_string("Ok.")
            }
            "setForceStart" => {
                let body = String::from_utf8_lossy(&req.body).into_owned();
                let on = body.contains("value=true");
                self.forced.lock().unwrap().push(on);
                ok
            }
            "info" if self.added.load(Ordering::SeqCst) => {
                let state = match self.forced.lock().unwrap().last() {
                    Some(true) => "forcedMetaDL",
                    _ if self.slot_free => "metaDL",
                    _ => "queuedDL",
                };
                ok.set_body_json(serde_json::json!([{
                    "hash": HASH, "name": "Pack", "size": 0, "progress": 0.0, "dlspeed": 0,
                    "state": state, "category": "ryokan-test", "eta": 8640000
                }]))
            }
            "info" => ok.set_body_json(serde_json::json!([])),
            "files" if ran && self.seeded => ok.set_body_json(serde_json::json!([
                {"name": "Pack/01.mkv", "size": 1, "progress": 0.0, "priority": 1},
                {"name": "Pack/02.mkv", "size": 1, "progress": 0.0, "priority": 1},
            ])),
            "files" => ResponseTemplate::new(404),
            _ => ok,
        }
    }
}

async fn session(slot_free: bool, seeded: bool) -> (MockServer, QbitClient) {
    let (server, client) = new_fixture().await;
    Mock::given(any())
        .respond_with(Session {
            slot_free,
            seeded,
            added: AtomicBool::new(false),
            forced: Arc::default(),
        })
        .mount(&server)
        .await;
    (server, client)
}

#[tokio::test]
async fn the_picker_lists_a_magnet_behind_a_full_queue() {
    let (server, client) = session(false, true).await;

    let outcome = client
        .add_torrent_paused(&format!("magnet:?xt=urn:btih:{HASH}"), HASH)
        .await
        .unwrap();

    assert_eq!(outcome, AddOutcome::Added);
    assert_eq!(client.get_files(HASH).await.unwrap().len(), 2);
    let posts = posts(&server).await;
    // Every file is skipped before the torrent is back under the queue.
    assert_eq!(
        names(&posts),
        ["add", "start", "setForceStart", "filePrio", "setForceStart"]
    );
    assert!(posts[2].1.contains("value=true"), "{}", posts[2].1);
    assert!(posts[3].1.contains("id=0%7C1&priority=0"), "{}", posts[3].1);
    assert!(posts[4].1.contains("value=false"), "{}", posts[4].1);
}

#[tokio::test]
async fn a_magnet_with_a_free_slot_is_not_forced() {
    let (server, client) = session(true, true).await;

    client
        .add_torrent_paused(&format!("magnet:?xt=urn:btih:{HASH}"), HASH)
        .await
        .unwrap();

    assert_eq!(names(&posts(&server).await), ["add", "start", "filePrio"]);
}

/// A preview nobody comes back to leaves its torrent in the client. It must
/// not go on past the user's limits there.
#[tokio::test]
async fn a_magnet_whose_list_never_comes_goes_back_under_the_queue() {
    let (server, client) = session(false, false).await;
    client
        .add_torrent("magnet:?xt=urn:btih:x", HASH)
        .await
        .unwrap();

    client
        .skip_files_once_listed(HASH, Duration::from_millis(200))
        .await
        .unwrap();

    let posts = posts(&server).await;
    assert_eq!(names(&posts), ["add", "setForceStart", "setForceStart"]);
    assert!(posts[2].1.contains("value=false"), "{}", posts[2].1);
}
