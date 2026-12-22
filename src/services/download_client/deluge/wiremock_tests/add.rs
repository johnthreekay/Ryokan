//! `add_torrent` and `add_torrent_paused`: magnet, file or link,
//! duplicate detection, labeling.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{
    install_rpc, install_rpc_error, methods_called, new_fixture, serve_torrent, torrent_file,
};
use crate::services::download_client::AddOutcome;
use crate::services::download_client::DownloadClient;

const MAGNET: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";

#[tokio::test]
async fn magnet_url_dispatches_to_add_torrent_magnet() {
    // Each add method rejects the other's URL shape.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.add_torrent_magnet"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": HASH,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "core.add_torrent_url"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(0)
        .mount(&server)
        .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add magnet");
    assert_eq!(outcome, AddOutcome::Added);
}

/// An indexer behind FlareSolverr takes longer to hand the `.torrent` over
/// than a call to Deluge may take. Left to read the link, Deluge keeps the
/// call waiting until it gives up, then adds the torrent with no label.
/// Ryokan reads the link and sends the file, which is answered at once.
#[tokio::test]
async fn a_slow_link_is_read_here_and_sent_as_a_file() {
    let (server, client) = new_fixture().await;
    let (link, hash) = serve_torrent(&server, Duration::from_secs(1)).await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.add_torrent_file",
            "params": ["", BASE64.encode(torrent_file().0), {"add_paused": false}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": hash, "error": null, "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "core.add_torrent_url"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"result": hash, "error": null, "id": 1}))
                .set_delay(Duration::from_secs(16)),
        )
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "label.set_torrent",
            "params": [hash, "ryokan-test"],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null, "error": null, "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = client.add_torrent(&link, &hash).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

/// Prowlarr answers its link for a magnet-only release with a redirect to
/// the magnet, which Deluge can't follow. Ryokan sends the magnet.
#[tokio::test]
async fn a_link_that_redirects_to_a_magnet_is_sent_as_the_magnet() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/1/download"))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", MAGNET))
        .mount(&server)
        .await;
    install_rpc_error(
        &server,
        "core.add_torrent_url",
        "Failure: [Failure instance: Traceback (failure with no frames): <class \
         'deluge.error.WrappedException'>: Invalid URI b''\nTraceback (most recent call last):\n]",
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.add_torrent_magnet",
            "params": [MAGNET, {"add_paused": false}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": HASH, "error": null, "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let link = format!("{}/1/download", server.uri());
    let outcome = client.add_torrent(&link, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

/// A link that never comes: Deluge is sent nothing, or it would add the
/// torrent whenever the link did answer. The link is what is slow, so a
/// search goes on to its next release.
#[tokio::test]
async fn a_link_that_never_answers_sends_deluge_nothing() {
    let (server, mut client) = new_fixture().await;
    client.link_timeout = Duration::from_millis(200);
    let (link, hash) = serve_torrent(&server, Duration::from_secs(30)).await;
    let err = client.add_torrent(&link, &hash).await.unwrap_err();
    assert!(err.contains("did not answer"), "{err}");
    assert!(!crate::services::upgrade::client_unreachable(&err));
    let calls = methods_called(&server).await;
    assert!(
        !calls.iter().any(|m| m.starts_with("core.add_torrent")),
        "{calls:?}"
    );
}

/// A link only Deluge can open (its network, not Ryokan's) is left to it.
/// When it can't either, the error says what each of them got.
#[tokio::test]
async fn a_link_ryokan_cannot_open_is_left_to_deluge() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/release.torrent"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let link = format!("{}/release.torrent", server.uri());
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.add_torrent_url",
            "params": [link, {"add_paused": false}, null],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": HASH, "error": null, "id": 1,
        })))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    install_rpc_error(&server, "core.add_torrent_url", "404 Not Found").await;

    let outcome = client.add_torrent(&link, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);

    let err = client.add_torrent(&link, HASH).await.unwrap_err();
    assert!(
        err.contains("403 Forbidden") && err.contains("404 Not Found"),
        "{err}"
    );
    assert!(!crate::services::upgrade::client_unreachable(&err));
}

/// A login page in the torrent's place is no torrent to Deluge either.
#[tokio::test]
async fn a_link_that_is_a_web_page_is_refused() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/release.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<!doctype html><html></html>"))
        .mount(&server)
        .await;
    let link = format!("{}/release.torrent", server.uri());
    let err = client.add_torrent(&link, HASH).await.unwrap_err();
    assert!(err.contains("web page"), "{err}");
    let calls = methods_called(&server).await;
    assert!(
        !calls.iter().any(|m| m.starts_with("core.add_torrent")),
        "{calls:?}"
    );
}

/// A daemon too slow to answer in time has taken the torrent all the same.
/// It is found and labeled, not left behind as a failed grab.
#[tokio::test]
async fn an_add_whose_answer_is_lost_is_looked_up() {
    let (server, mut client) = new_fixture().await;
    client.request_timeout = Duration::from_millis(400);
    let (link, hash) = serve_torrent(&server, Duration::ZERO).await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.add_torrent_file"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"hash": hash, "label": ""}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "label.set_torrent",
            "params": [hash, "ryokan-test"],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null, "error": null, "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = client.add_torrent(&link, &hash).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

#[tokio::test]
async fn duplicate_add_torrent_already_in_session_returns_already_present() {
    // The error code varies across builds (deluge-dev ticket 3507);
    // the message text doesn't.
    let (server, client) = new_fixture().await;
    install_rpc_error(
        &server,
        "core.add_torrent_magnet",
        "Failure: Torrent already in session (aabbccddeeff00112233445566778899aabbccdd).",
    )
    .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

#[tokio::test]
async fn duplicate_add_torrent_already_being_added_returns_already_present() {
    // A second add that lands while the first is still being parsed.
    let (server, client) = new_fixture().await;
    install_rpc_error(
        &server,
        "core.add_torrent_magnet",
        "Failure: Torrent already being added to the session.",
    )
    .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

#[tokio::test]
async fn non_duplicate_error_propagates() {
    let (server, client) = new_fixture().await;
    install_rpc_error(&server, "core.add_torrent_magnet", "Tracker unreachable").await;
    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();
    assert!(
        err.contains("Tracker"),
        "non-duplicate error should propagate: {err}"
    );
}

#[tokio::test]
async fn add_torrent_fires_label_set_torrent_with_caller_hash() {
    // An unlabeled torrent never shows in `list_scoped`, so
    // post-processing would think it gone.
    let (server, client) = new_fixture().await;
    install_rpc(&server, "core.add_torrent_magnet", json!(HASH)).await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "label.set_torrent",
            "params": [HASH, "ryokan-test"],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.add_torrent(MAGNET, HASH).await.expect("add");
}

#[tokio::test]
async fn add_torrent_paused_adds_running_then_pauses_with_every_file_wanted() {
    // A magnet added paused never fetches metadata, so the paused add
    // adds running, waits for metadata, then pauses. It skips no file:
    // Deluge would count the torrent as finished.
    let (server, client) = new_fixture().await;

    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.add_torrent_magnet",
            "params": [MAGNET, {"add_paused": false}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": HASH,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Metadata is there on the first poll.
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({
            "files": [
                {"path": "release/file1.mkv", "size": 1_000_000},
                {"path": "release/file2.mkv", "size": 2_000_000},
            ],
        }),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.set_torrent_options"}),
        ))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.pause_torrent",
            "params": [[HASH]],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;

    client
        .add_torrent_paused(MAGNET, HASH)
        .await
        .expect("add paused");
}

#[tokio::test]
async fn refuses_a_non_url_release_before_any_request() {
    let (server, client) = super::fixture::new_fixture().await;
    crate::services::download_client::test_helpers::assert_refuses_non_url_releases(
        &client, &server,
    )
    .await;
}

/// The file picker's preview calls `add_torrent_paused` for a release
/// that may already be in Deluge: the series' own download in flight, a
/// seeding copy of an imported grab, or a torrent the user added by hand.
/// Its files and state are left alone, as qBittorrent's impl does.
#[tokio::test]
async fn a_paused_add_of_a_torrent_already_in_deluge_leaves_its_files_and_state_alone() {
    let (server, client) = new_fixture().await;
    let (link, hash) = serve_torrent(&server, Duration::ZERO).await;
    install_rpc_error(
        &server,
        "core.add_torrent_file",
        &format!("Torrent already in session ({hash})."),
    )
    .await;
    install_rpc(&server, "label.set_torrent", json!(null)).await;
    // The existing download: four files, all wanted, half done.
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({
            "files": [
                {"path": "Pack/Show - 01.mkv", "size": 100},
                {"path": "Pack/Show - 02.mkv", "size": 100},
                {"path": "Pack/Show - 03.mkv", "size": 100},
                {"path": "Pack/Show - 04.mkv", "size": 100},
            ],
            "file_priorities": [4, 4, 4, 4],
            "file_progress": [1.0, 1.0, 0.0, 0.0],
        }),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.set_torrent_options"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null, "error": null, "id": 1,
        })))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "core.pause_torrent"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null, "error": null, "id": 1,
        })))
        .expect(0)
        .mount(&server)
        .await;

    let outcome = client
        .add_torrent_paused(&link, &hash)
        .await
        .expect("paused add of an existing torrent");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
    // The two `.expect(0)` mocks are verified when `server` drops.
}
