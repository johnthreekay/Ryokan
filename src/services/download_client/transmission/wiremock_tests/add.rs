//! `torrent-add`, including the `torrent-duplicate` reply, which comes on a
//! `result: "success"` response rather than as an error.

use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{TEST_SESSION_ID, install_rpc, new_fixture};
use crate::services::download_client::AddOutcome;
use crate::services::download_client::DownloadClient;

const MAGNET: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";

#[tokio::test]
async fn happy_path_returns_added_on_torrent_added_envelope() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "torrent-add",
        json!({
            "torrent-added": {
                "id": 42,
                "name": "Test Release",
                "hashString": HASH,
            }
        }),
    )
    .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn torrent_duplicate_envelope_returns_already_present() {
    // A duplicate is `result: "success"` with `torrent-duplicate` in place of
    // `torrent-added`, so checking the error path (as Deluge does) misses it.
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "torrent-add",
        json!({
            "torrent-duplicate": {
                "id": 42,
                "name": "Test Release",
                "hashString": HASH,
            }
        }),
    )
    .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

#[tokio::test]
async fn add_torrent_sends_filename_labels_and_paused_flag() {
    // `filename` carries the URL or magnet; `labels` is the scoping tag.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-add",
            "arguments": {
                "filename": MAGNET,
                "labels": ["ryokan-test"],
                "paused": false,
            }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {"torrent-added": {"id": 1, "name": "t", "hashString": HASH}},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.add_torrent(MAGNET, HASH).await.expect("add");
}

#[tokio::test]
async fn add_torrent_paused_adds_running_then_marks_all_unwanted_and_stops() {
    // `paused: true` on `torrent-add` stops peer connections, so a magnet
    // never fetches its metadata and the picker's `get_files` poll waits on an
    // empty list forever. The impl adds running, waits for `files`, marks every
    // index unwanted, then stops. This pins that sequence.
    let (server, client) = new_fixture().await;

    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-add",
            "arguments": {"paused": false},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {"torrent-added": {"id": 1, "name": "t", "hashString": HASH}},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;

    // Two files on the first poll, so the wait loop exits at once.
    install_rpc(
        &server,
        "torrent-get",
        json!({
            "torrents": [{
                "hashString": HASH,
                "files": [
                    {"name": "release/file1.mkv", "length": 1_000_000, "bytesCompleted": 0},
                    {"name": "release/file2.mkv", "length": 2_000_000, "bytesCompleted": 0},
                ],
                "fileStats": [
                    {"wanted": true},
                    {"wanted": true},
                ],
            }],
        }),
    )
    .await;

    // Transmission takes a list of indices, not a parallel boolean array.
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-set",
            "arguments": {
                "ids": [HASH],
                "files-unwanted": [0, 1],
            },
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-stop",
            "arguments": {"ids": [HASH]},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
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
async fn add_error_result_string_propagates_to_caller() {
    let (server, client) = new_fixture().await;
    super::fixture::install_rpc_error(&server, "torrent-add", "invalid or corrupt torrent file")
        .await;
    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();
    assert!(
        err.contains("invalid") || err.contains("corrupt"),
        "daemon error message should propagate: {err}"
    );
}

#[tokio::test]
async fn duplicate_add_also_sends_torrent_set_labels_to_adopt_existing_torrent() {
    // A duplicate add doesn't apply labels, so the impl sets the scoping label
    // itself: a torrent the user added by hand then becomes visible to
    // `list_scoped`.
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "torrent-add",
        json!({
            "torrent-duplicate": {
                "id": 42,
                "name": "Test Release",
                "hashString": HASH,
            }
        }),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-set",
            "arguments": {"ids": [HASH], "labels": ["ryokan-test"]}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.add_torrent(MAGNET, HASH).await.expect("add");
}

#[tokio::test]
async fn refuses_a_non_url_release_before_any_request() {
    let (server, client) = super::fixture::new_fixture().await;
    crate::services::download_client::test_helpers::assert_refuses_non_url_releases(
        &client, &server,
    )
    .await;
}
