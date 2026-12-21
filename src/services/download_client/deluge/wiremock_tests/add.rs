//! `add_torrent` and `add_torrent_paused`: magnet vs URL method,
//! duplicate detection, labeling.

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{install_rpc, install_rpc_error, new_fixture};
use crate::services::download_client::AddOutcome;
use crate::services::download_client::DownloadClient;

const MAGNET: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HTTP_URL: &str = "http://example.com/release.torrent";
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

#[tokio::test]
async fn http_url_dispatches_to_add_torrent_url() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "core.add_torrent_url"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            // `add_torrent_url` answers null on success, not the hash.
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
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
        .expect(0)
        .mount(&server)
        .await;
    let outcome = client
        .add_torrent(HTTP_URL, HASH)
        .await
        .expect("add http url");
    assert_eq!(outcome, AddOutcome::Added);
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
async fn add_torrent_paused_adds_running_then_skips_all_files_and_pauses() {
    // A magnet added paused never fetches metadata, so the paused add
    // adds running, waits for metadata, skips every file, then pauses.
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
        .and(body_partial_json(json!({
            "method": "core.set_torrent_options",
            "params": [[HASH], {"file_priorities": [0, 0]}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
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
