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

/// Mounts a mock for one RPC call whose body holds `body` and expects it
/// `times` times.
async fn expect_rpc(server: &wiremock::MockServer, body: serde_json::Value, times: u64) {
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(body))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {"torrent-added": {"id": 1, "name": "t", "hashString": HASH}},
            "tag": 0,
        })))
        .expect(times)
        .mount(server)
        .await;
}

#[tokio::test]
async fn add_with_file_filter_adds_running_and_narrows_to_the_pick() {
    // Never paused: a paused magnet opens no peer connections, so its
    // file list never arrives and the narrowing gave up after 10 s with
    // the whole pack wanted (Transmission 4.1.5). Started too, for a
    // duplicate that sat stopped.
    let (server, client) = new_fixture().await;
    expect_rpc(
        &server,
        json!({"method": "torrent-add", "arguments": {"paused": true}}),
        0,
    )
    .await;
    expect_rpc(
        &server,
        json!({"method": "torrent-add", "arguments": {"paused": false}}),
        1,
    )
    .await;
    expect_rpc(
        &server,
        json!({"method": "torrent-start", "arguments": {"ids": [HASH]}}),
        1,
    )
    .await;
    install_rpc(
        &server,
        "torrent-get",
        json!({
            "torrents": [{
                "hashString": HASH,
                "files": [
                    {"name": "pack/Show - 01.mkv", "length": 1_000_000, "bytesCompleted": 0},
                    {"name": "pack/Show - 02.mkv", "length": 1_000_000, "bytesCompleted": 0},
                    {"name": "pack/Show - 03.mkv", "length": 1_000_000, "bytesCompleted": 0},
                ],
                "fileStats": [{"wanted": true}, {"wanted": true}, {"wanted": true}],
            }],
        }),
    )
    .await;
    expect_rpc(
        &server,
        json!({"method": "torrent-set", "arguments": {"ids": [HASH], "files-unwanted": [0, 2]}}),
        1,
    )
    .await;

    let mut pick = |_: &[String]| -> Option<Vec<usize>> { Some(vec![1]) };
    let outcome = client
        .add_torrent_with_file_filter(MAGNET, HASH, &mut pick)
        .await
        .expect("narrowed add");
    assert!(
        matches!(
            &outcome,
            crate::services::download_client::SelectiveOutcome::Filtered(ids) if ids == &[1]
        ),
        "{outcome:?}"
    );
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

/// The file picker's preview on a release already in Transmission (the
/// series' own download in flight, a seeding copy): its wanted files and
/// state are left alone, so Cancel restores nothing because nothing
/// changed, and Confirm adds to the earlier selection.
#[tokio::test]
async fn a_paused_add_of_a_torrent_already_in_transmission_leaves_its_files_and_state_alone() {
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
    // The adopting label write, which a duplicate add always sends.
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(body_partial_json(json!({
            "method": "torrent-set",
            "arguments": {"labels": ["ryokan-test"]}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success", "arguments": {}, "tag": 0,
        })))
        .mount(&server)
        .await;
    for (method_name, arguments) in [
        ("torrent-set", json!({"files-unwanted": [0, 1, 2, 3]})),
        ("torrent-stop", json!({})),
    ] {
        Mock::given(method("POST"))
            .and(path("/transmission/rpc"))
            .and(body_partial_json(
                json!({"method": method_name, "arguments": arguments}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "result": "success", "arguments": {}, "tag": 0,
            })))
            .expect(0)
            .mount(&server)
            .await;
    }
    install_rpc(
        &server,
        "torrent-get",
        json!({"torrents": [{
            "hashString": HASH,
            "files": [
                {"name": "Pack/Show - 01.mkv", "length": 100, "bytesCompleted": 100},
                {"name": "Pack/Show - 02.mkv", "length": 100, "bytesCompleted": 100},
                {"name": "Pack/Show - 03.mkv", "length": 100, "bytesCompleted": 0},
                {"name": "Pack/Show - 04.mkv", "length": 100, "bytesCompleted": 0},
            ],
        }]}),
    )
    .await;

    let outcome = client
        .add_torrent_paused(MAGNET, HASH)
        .await
        .expect("paused add of an existing torrent");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
    // The `.expect(0)` mocks are verified when `server` drops.
}
