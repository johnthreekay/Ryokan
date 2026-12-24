//! `list_scoped`: `core.get_torrents_status` with a label filter, the
//! answer keyed by infohash.

use std::sync::{Arc, Mutex};

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::connect::{FakeWeb, serve};
use super::fixture::{install_handshake, install_rpc, install_rpc_error, new_fixture};
use crate::models::grabbed_torrents;
use crate::services::download_client::deluge::DelugeClient;
use crate::services::download_client::{DownloadClient, DownloadItemState, Unlisted};

fn torrent_dict(include_inner_hash: bool) -> serde_json::Value {
    let inner_hash = if include_inner_hash {
        json!("aabbcc0011223344")
    } else {
        json!("")
    };
    json!({
        "aabbcc0011223344": {
            "hash": inner_hash,
            "name": "Test Release",
            "total_size": 1_000_000_000_i64,
            "progress": 50.0,
            "download_payload_rate": 1_000_000,
            "state": "Downloading",
            "eta": 42,
            "save_path": "/downloads",
            "is_finished": false,
            "label": "ryokan-test"
        }
    })
}

#[tokio::test]
async fn list_scoped_sends_label_filter_to_get_torrents_status() {
    // Without the label filter every torrent on the daemon is listed.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.get_torrents_status",
            "params": [{"label": "ryokan-test"}, []],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": torrent_dict(true),
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items.len(), 1);
}

/// `list_all` filters by nothing, so a torrent with no label is in it.
#[tokio::test]
async fn list_all_sends_an_empty_filter() {
    let (server, client) = new_fixture().await;
    let mut torrents = torrent_dict(false);
    torrents["ddee"] = json!({
        "name": "By hand", "save_path": "/downloads", "label": "",
        "files": [{"path": "By hand/01.mkv", "size": 1, "index": 0}],
    });
    install_rpc(&server, "core.get_torrents_status", torrents).await;
    let mut items = client.list_all().await.expect("list_all");
    items.sort_by(|a, b| a.hash.cmp(&b.hash));
    let hashes: Vec<&str> = items.iter().map(|item| item.hash.as_str()).collect();
    assert_eq!(hashes, ["aabbcc0011223344", "ddee"]);
    assert_eq!(items[1].content_path, "/downloads/By hand");
    let asked: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|request| request.body_json::<serde_json::Value>().ok())
        .filter(|body| body["method"] == "core.get_torrents_status")
        .map(|body| body["params"].clone())
        .collect();
    assert_eq!(asked, [json!([{}, []])]);
}

#[tokio::test]
async fn list_scoped_parses_torrent_fields() {
    let (server, client) = new_fixture().await;
    install_rpc(&server, "core.get_torrents_status", torrent_dict(true)).await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items[0].hash, "aabbcc0011223344");
    assert_eq!(items[0].name, "Test Release");
    assert_eq!(items[0].size, 1_000_000_000);
    // Deluge's 0 to 100 becomes a fraction.
    assert!(
        items[0].progress > 0.49 && items[0].progress < 0.51,
        "progress should be normalized 0..1, got {}",
        items[0].progress
    );
    assert_eq!(items[0].dlspeed, 1_000_000);
}

#[tokio::test]
async fn list_scoped_injects_key_when_inner_hash_is_empty() {
    // A status without `hash` takes the dict key, or post-processing
    // can't match the grab.
    let (server, client) = new_fixture().await;
    install_rpc(&server, "core.get_torrents_status", torrent_dict(false)).await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(
        items[0].hash, "aabbcc0011223344",
        "empty inner hash should be replaced with outer dict key"
    );
}

#[tokio::test]
async fn list_scoped_maps_deluge_states_to_normalized_enum() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrents_status",
        json!({
            "hash1": {
                "hash": "hash1",
                "name": "downloading one",
                "total_size": 1,
                "progress": 10.0,
                "download_payload_rate": 0,
                "state": "Downloading",
                "eta": 0,
                "save_path": "/downloads",
                "is_finished": false,
                "label": "ryokan-test"
            },
            "hash2": {
                "hash": "hash2",
                "name": "seeding one",
                "total_size": 2,
                "progress": 100.0,
                "download_payload_rate": 0,
                "state": "Seeding",
                "eta": 0,
                "save_path": "/downloads",
                "is_finished": true,
                "label": "ryokan-test"
            },
            "hash3": {
                "hash": "hash3",
                "name": "errored one",
                "total_size": 3,
                "progress": 0.0,
                "download_payload_rate": 0,
                "state": "Error",
                "eta": 0,
                "save_path": "/downloads",
                "is_finished": false,
                "label": "ryokan-test"
            }
        }),
    )
    .await;
    let items = client.list_scoped().await.expect("list_scoped");
    let by_hash: std::collections::HashMap<String, DownloadItemState> = items
        .iter()
        .map(|i| (i.hash.clone(), i.state_kind))
        .collect();
    assert!(
        !by_hash[&"hash1".to_string()].is_complete(),
        "Downloading should not be complete"
    );
    assert!(
        by_hash[&"hash2".to_string()].is_complete(),
        "Seeding should be complete"
    );
    // Deluge's Error is a warning, as in Sonarr: post-processing waits
    // rather than blocklisting and deleting.
    assert_eq!(
        by_hash[&"hash3".to_string()],
        DownloadItemState::Warning,
        "Error state should be a warning"
    );
    assert!(!by_hash[&"hash3".to_string()].is_errored());
}

#[tokio::test]
async fn list_scoped_empty_dict_returns_empty_vec() {
    let (server, client) = new_fixture().await;
    install_rpc(&server, "core.get_torrents_status", json!({})).await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert!(items.is_empty());
}

#[tokio::test]
async fn list_scoped_reports_seeding_done_from_the_ratio_stop_keys() {
    // The empty key list brings `stop_at_ratio`, `stop_ratio` and
    // `ratio`, which decide `seeding_done`.
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrents_status",
        json!({
            "done000000000000": {
                "hash": "done000000000000", "name": "Done", "total_size": 10, "progress": 100.0,
                "download_payload_rate": 0, "state": "Paused", "eta": 0, "save_path": "/dl",
                "is_finished": true, "label": "ryokan-test",
                "stop_at_ratio": true, "stop_ratio": 2.0, "ratio": 2.1
            },
            "seed000000000000": {
                "hash": "seed000000000000", "name": "Seeding", "total_size": 10, "progress": 100.0,
                "download_payload_rate": 0, "state": "Seeding", "eta": 0, "save_path": "/dl",
                "is_finished": true, "label": "ryokan-test",
                "stop_at_ratio": true, "stop_ratio": 2.0, "ratio": 1.0
            }
        }),
    )
    .await;
    let items = client.list_scoped().await.expect("list_scoped");
    let done = |h: &str| items.iter().find(|i| i.hash == h).unwrap().seeding_done;
    assert!(done("done000000000000"));
    assert!(!done("seed000000000000"));
}

/// A label typed with a capital letter (`Anime`) is the label Deluge
/// made of it (`anime`): the list asks for that one, so the client's own
/// downloads are found.
#[tokio::test]
async fn a_label_with_capitals_lists_by_the_label_deluge_stores() {
    let server = wiremock::MockServer::start().await;
    super::fixture::install_handshake(&server).await;
    let client = crate::services::download_client::deluge::DelugeClient::new(
        &server.uri(),
        "hunter2",
        "Anime",
    );
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.get_torrents_status",
            "params": [{"label": "anime"}, []],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": torrent_dict(true),
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items.len(), 1);
}

const FIRST: &str = "aabbccddeeff00112233445566778899aabbccdd";
const SECOND: &str = "bbccddeeff00112233445566778899aabbccddee";
const SONARRS: &str = "ccddeeff00112233445566778899aabbccddeeff";

/// A Deluge with two of Ryokan's downloads and one of Sonarr's, listed
/// once.
async fn two_downloads() -> (wiremock::MockServer, Arc<Mutex<FakeWeb>>, DelugeClient) {
    let mut fake = FakeWeb::new(Some("host-a"));
    fake.labels.push("tv-sonarr".to_string());
    for (hash, label) in [
        (FIRST, "ryokan-test"),
        (SECOND, "ryokan-test"),
        (SONARRS, "tv-sonarr"),
    ] {
        fake.torrents.insert(hash.to_string(), label.to_string());
    }
    let (server, web) = serve(fake).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    assert_eq!(listed(&client).await, [FIRST, SECOND]);
    (server, web, client)
}

async fn listed(client: &DelugeClient) -> Vec<String> {
    let mut hashes: Vec<String> = client
        .list_scoped()
        .await
        .expect("list_scoped")
        .into_iter()
        .map(|item| item.hash)
        .collect();
    hashes.sort();
    hashes
}

/// The Label plugin turned off while downloads run. Deluge then answers a
/// list by label with an empty one and no error, which would mark every
/// one of them removed. Turned on again, it has their labels.
#[tokio::test]
async fn a_list_with_the_label_plugin_off_is_not_an_empty_one() {
    let (_server, web, client) = two_downloads().await;
    web.lock().unwrap().turn_label_off();
    assert_eq!(listed(&client).await, [FIRST, SECOND]);
    assert_eq!(web.lock().unwrap().count("web.connect"), 0);
}

/// The label removed in Deluge's sidebar, which takes it off the torrents.
/// Those that had it get it back, and nothing else does.
#[tokio::test]
async fn a_label_removed_in_deluge_is_put_back_on_its_torrents() {
    let (_server, web, client) = two_downloads().await;
    web.lock().unwrap().remove_label("ryokan-test");
    // One the user gave another label since, and one that never had any.
    let by_hand = "ddeeff00112233445566778899aabbccddeeff00";
    {
        let mut web = web.lock().unwrap();
        web.torrents
            .insert(SECOND.to_string(), "tv-sonarr".to_string());
        web.torrents.insert(by_hand.to_string(), String::new());
    }
    assert_eq!(listed(&client).await, [FIRST]);
    let web = web.lock().unwrap();
    assert_eq!(web.torrents[SECOND], "tv-sonarr");
    assert_eq!(web.torrents[SONARRS], "tv-sonarr");
    assert_eq!(web.torrents[by_hand], "");
}

/// The label removed there and added again by hand before Ryokan looked: it
/// is there and no torrent has it, so nothing is put back and the list is
/// empty. Each of them is still in Deluge.
#[tokio::test]
async fn a_torrent_whose_label_was_made_again_by_hand_is_held() {
    let (_server, web, client) = two_downloads().await;
    {
        let mut web = web.lock().unwrap();
        web.remove_label("ryokan-test");
        web.labels.push("ryokan-test".to_string());
    }
    assert!(listed(&client).await.is_empty());

    for (hash, label) in [(FIRST, ""), (SONARRS, "tv-sonarr")] {
        match client.why_unlisted(&hash.to_uppercase(), 3600).await {
            Ok(Unlisted::Elsewhere(item)) => {
                assert_eq!((item.hash.as_str(), item.category.as_str()), (hash, label));
            }
            answer => panic!("{hash}: {answer:?}"),
        }
    }
    web.lock().unwrap().torrents.remove(SECOND);
    let answer = client.why_unlisted(SECOND, 3600).await;
    assert!(matches!(answer, Ok(Unlisted::Gone)), "{answer:?}");
}

/// A client with no downloads has an empty list, and no error.
#[tokio::test]
async fn a_label_with_no_torrents_lists_none() {
    let (server, web) = serve(FakeWeb::new(Some("host-a"))).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    assert!(listed(&client).await.is_empty());
    assert_eq!(web.lock().unwrap().count("auth.login"), 1);
}

/// Deluge can't say whether the label is there: the empty list is not
/// taken for the answer, and the downloads wait.
#[tokio::test]
async fn an_empty_list_that_cannot_be_checked_is_an_error() {
    let server = wiremock::MockServer::start().await;
    install_rpc_error(&server, "core.get_filter_tree", "boom").await;
    install_handshake(&server).await;
    install_rpc(&server, "core.get_torrents_status", json!({})).await;
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test");
    assert_eq!(client.list_scoped().await.unwrap_err(), "boom");
}

/// The label is gone and the web UI has restarted, so the next login makes
/// the label again before any list can miss it. The torrents that had it
/// are still owed it.
#[tokio::test]
async fn a_label_made_again_by_the_login_is_put_back_too() {
    let (_server, web, client) = two_downloads().await;
    {
        let mut web = web.lock().unwrap();
        web.remove_label("ryokan-test");
        web.on = None;
    }
    assert_eq!(listed(&client).await, [FIRST, SECOND]);
    assert_eq!(web.lock().unwrap().torrents[SONARRS], "tv-sonarr");
}

/// The Downloads page lists every few seconds, also while the
/// post-processing pass is putting a removed label back. Each list has
/// every download or is an error.
#[tokio::test]
async fn no_list_is_taken_while_the_label_is_put_back() {
    let mut short = 0;
    for _ in 0..40 {
        let (_server, web, client) = two_downloads().await;
        web.lock().unwrap().remove_label("ryokan-test");
        let client = Arc::new(client);
        let mut lists = Vec::new();
        for i in 0..4u64 {
            let client = client.clone();
            lists.push(tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_micros(700 * i)).await;
                client.list_scoped().await
            }));
        }
        for list in lists {
            short += usize::from(list.await.unwrap().is_ok_and(|items| items.len() < 2));
        }
    }
    assert_eq!(short, 0, "lists without every download, and no error");
}

/// The caller of a list can stop waiting for it (the *arr queue does after
/// five seconds). When that cuts off a label being put back, the next list
/// finishes it.
#[tokio::test]
async fn a_label_put_back_half_way_is_finished_by_the_next_list() {
    let (_server, web, client) = two_downloads().await;
    web.lock().unwrap().remove_label("ryokan-test");
    let mut list = Box::pin(client.list_scoped());
    // Cut off as soon as the label is there again: looked at before each step
    // of the list, which can't take the next one unseen.
    std::future::poll_fn(|cx| {
        let is_back = |label: &String| label == "ryokan-test";
        if web.lock().unwrap().labels.iter().any(is_back) {
            return std::task::Poll::Ready(());
        }
        let step = list.as_mut().poll(cx);
        assert!(step.is_pending(), "finished before the cut");
        std::task::Poll::Pending
    })
    .await;
    drop(list);
    assert_eq!(listed(&client).await, [FIRST, SECOND]);
}

/// The label removed while Ryokan was off, seen by a client that has listed
/// nothing yet. The grabs on record say which torrents had it.
#[tokio::test]
async fn a_label_removed_while_ryokan_was_off_is_put_back_too() {
    let (server, web, _) = two_downloads().await;
    let db = crate::test_support::in_memory_pool().await;
    let series = crate::test_support::seed_series(&db, 1, "Show").await;
    let taken_off = "ddeeff00112233445566778899aabbccddeeff00";
    let another_clients = "eeff00112233445566778899aabbccddeeff0011";
    for (hash, client, state, seen_at) in [
        (FIRST, 1, "pending", None),
        // Imported, and still seeding.
        (SECOND, 1, "imported", Some("2026-01-01 00:00:00")),
        (taken_off, 1, "pending", Some("")),
        (another_clients, 2, "pending", None),
    ] {
        let id = grabbed_torrents::record_grab(&db, hash, "[G] Show", series, &[1], false);
        let id = id.await.unwrap().unwrap();
        sqlx::query(
            "UPDATE grabbed_torrents
             SET download_client_id = ?, state = ?, label_seen_at = ? WHERE id = ?",
        )
        .bind(client)
        .bind(state)
        .bind(seen_at)
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    }
    {
        let mut web = web.lock().unwrap();
        web.remove_label("ryokan-test");
        for hash in [taken_off, another_clients] {
            web.torrents.insert(hash.to_string(), String::new());
        }
    }
    let client = DelugeClient::new(&server.uri(), "hunter2", "ryokan-test").saved_as(&db, 1);
    assert_eq!(listed(&client).await, [FIRST, SECOND]);
    let web = web.lock().unwrap();
    assert_eq!(web.torrents[SONARRS], "tv-sonarr");
    assert_eq!(web.torrents[taken_off], "");
    assert_eq!(web.torrents[another_clients], "");
}
