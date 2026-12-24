//! `torrent-add`, including the `torrent-duplicate` reply, which comes on a
//! `result: "success"` response rather than as an error.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{
    TEST_SESSION_ID, calls_to, install_rpc, install_rpc_error, new_fixture, serve_torrent,
    torrent_file,
};
use crate::services::download_client::AddOutcome;
use crate::services::download_client::{DownloadClient, is_link_error};
use crate::services::upgrade::client_unreachable;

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
    install_rpc(
        &server,
        "torrent-get",
        json!({"torrents": [{"hashString": HASH, "labels": ["ryokan-test"]}]}),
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

/// A pack an earlier grab narrowed to its first file gains the pick, and
/// the first file stays wanted.
#[tokio::test]
async fn narrowing_again_only_adds_to_the_wanted_files() {
    let (server, client) = new_fixture().await;
    let added = json!({"torrent-duplicate": {"id": 1, "name": "t", "hashString": HASH}});
    install_rpc(&server, "torrent-add", added).await;
    install_rpc(&server, "torrent-start", json!({})).await;
    install_rpc(&server, "torrent-set", json!({})).await;
    install_rpc(
        &server,
        "torrent-get",
        json!({
            "torrents": [{
                "hashString": HASH,
                "files": [
                    {"name": "pack/Show - 01.mkv", "length": 1, "bytesCompleted": 1},
                    {"name": "pack/Show - 02.mkv", "length": 1, "bytesCompleted": 0},
                    {"name": "pack/Show - 03.mkv", "length": 1, "bytesCompleted": 0},
                ],
                "fileStats": [{"wanted": true}, {"wanted": false}, {"wanted": false}],
            }],
        }),
    )
    .await;

    client
        .add_torrent_with_file_filter(MAGNET, HASH, &mut |_| Some(vec![1]))
        .await
        .expect("narrowing again");

    let picks: Vec<serde_json::Value> = calls_to(&server, "torrent-set")
        .await
        .into_iter()
        .filter(|arguments| arguments.to_string().contains("files-"))
        .collect();
    assert_eq!(picks, [json!({"ids": [HASH], "files-wanted": [1]})]);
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
    install_rpc(
        &server,
        "torrent-get",
        json!({"torrents": [{"hashString": HASH, "labels": []}]}),
    )
    .await;
    client.add_torrent(MAGNET, HASH).await.expect("add");
}

/// Whose it is can't be told, so it is not taken.
#[tokio::test]
async fn a_duplicate_whose_labels_cannot_be_read_is_left_alone() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "torrent-add",
        json!({"torrent-duplicate": {"id": 42, "name": "Test Release", "hashString": HASH}}),
    )
    .await;
    install_rpc_error(&server, "torrent-get", "no method name").await;
    install_rpc(&server, "torrent-set", json!({})).await;

    client.add_torrent(MAGNET, HASH).await.unwrap_err();

    assert!(calls_to(&server, "torrent-set").await.is_empty());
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
    // The label write, which an add sends for a duplicate with none.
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

/// An indexer behind FlareSolverr takes longer to hand the `.torrent` over
/// than Ryokan waits for a call. Left to read the link, Transmission keeps
/// the call waiting until Ryokan gives up, then adds the torrent under
/// Ryokan's label with no grab behind it. Ryokan reads the link and sends
/// the file, which is answered at once.
#[tokio::test]
async fn a_slow_link_is_read_here_and_sent_as_a_file() {
    let (server, mut client) = new_fixture().await;
    client.request_timeout = Duration::from_millis(500);
    let (link, hash) = serve_torrent(&server, Duration::from_millis(1500)).await;
    install_rpc(
        &server,
        "torrent-add",
        json!({"torrent-added": {"id": 1, "name": "a.mkv", "hashString": hash}}),
    )
    .await;

    let outcome = client.add_torrent(&link, &hash).await.expect("add");

    assert_eq!(outcome, AddOutcome::Added);
    assert_eq!(
        calls_to(&server, "torrent-add").await,
        [json!({
            "metainfo": BASE64.encode(torrent_file().0),
            "labels": ["ryokan-test"],
            "paused": false,
        })]
    );
}

/// A link that never comes: Transmission is sent nothing, or it would add
/// the torrent whenever the link did answer. The link is what is slow, so
/// a search goes on to its next release.
#[tokio::test]
async fn a_link_that_never_answers_sends_transmission_nothing() {
    let (server, mut client) = new_fixture().await;
    client.link_timeout = Duration::from_millis(200);
    let (link, hash) = serve_torrent(&server, Duration::from_secs(30)).await;

    let err = client.add_torrent(&link, &hash).await.unwrap_err();

    assert!(err.contains("did not answer"), "{err}");
    assert!(is_link_error(&err), "{err}");
    assert!(!client_unreachable(&err), "{err}");
    assert!(calls_to(&server, "torrent-add").await.is_empty());
}

/// Prowlarr answers its link for a magnet-only release with a redirect to
/// the magnet, which Transmission can't follow.
#[tokio::test]
async fn a_link_that_redirects_to_a_magnet_is_sent_as_the_magnet() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/1/download"))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", MAGNET))
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "torrent-add",
        json!({"torrent-added": {"id": 1, "name": "t", "hashString": HASH}}),
    )
    .await;

    let link = format!("{}/1/download", server.uri());
    let outcome = client.add_torrent(&link, HASH).await.expect("add");

    assert_eq!(outcome, AddOutcome::Added);
    assert_eq!(
        calls_to(&server, "torrent-add").await[0]["filename"],
        MAGNET
    );
}

/// A grab through such a link starts with no hash. It is stored under the
/// one the add names, or the import has to read the link again.
#[tokio::test]
async fn an_add_through_a_link_to_a_magnet_names_its_torrent() {
    for answer in [
        json!({"torrent-added": {"id": 1, "name": "t", "hashString": HASH}}),
        json!({"torrent-duplicate": {"id": 1, "name": "t", "hashString": HASH}}),
        // An answer with no hash: the magnet has it.
        json!({"torrent-added": {"id": 1, "name": "t"}}),
    ] {
        let (server, client) = new_fixture().await;
        Mock::given(method("GET"))
            .and(path("/1/download"))
            .respond_with(ResponseTemplate::new(301).insert_header("Location", MAGNET))
            .expect(1)
            .mount(&server)
            .await;
        install_rpc(&server, "torrent-add", answer.clone()).await;
        install_rpc(
            &server,
            "torrent-get",
            json!({"torrents": [{"hashString": HASH, "labels": ["ryokan-test"]}]}),
        )
        .await;

        let link = format!("{}/1/download", server.uri());
        let (_, id) = client
            .add_torrent_returning_id(&link, "")
            .await
            .expect("add");

        assert_eq!(id, HASH, "{answer}");
    }
}

/// The indexer named another torrent than the link leads to.
#[tokio::test]
async fn an_add_names_the_torrent_the_link_led_to() {
    let (server, client) = new_fixture().await;
    let (link, hash) = serve_torrent(&server, Duration::ZERO).await;
    install_rpc(
        &server,
        "torrent-add",
        json!({"torrent-added": {"id": 1, "name": "t", "hashString": hash}}),
    )
    .await;

    let (_, id) = client
        .add_torrent_returning_id(&link, HASH)
        .await
        .expect("add");

    assert_eq!(id, hash);
}

/// A link only Transmission can open (its network, not Ryokan's) is left
/// to it. When it can't either, the error says what each of them got.
#[tokio::test]
async fn a_link_ryokan_cannot_open_is_left_to_transmission() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/release.torrent"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let link = format!("{}/release.torrent", server.uri());
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-add",
            "arguments": {"filename": link},
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {"torrent-added": {"id": 1, "name": "t", "hashString": HASH}},
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    install_rpc_error(
        &server,
        "torrent-add",
        "gotMetadataFromURL: http error 404: Not Found",
    )
    .await;

    let outcome = client.add_torrent(&link, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);

    let err = client.add_torrent(&link, HASH).await.unwrap_err();
    assert!(
        err.contains("403 Forbidden") && err.contains("404: Not Found"),
        "{err}"
    );
    assert!(is_link_error(&err), "{err}");
    assert!(!client_unreachable(&err), "{err}");
}

/// The link's server answered that it has nothing to give, or not now. It
/// would tell Transmission the same.
#[tokio::test]
async fn a_link_that_answers_with_an_error_sends_transmission_nothing() {
    for status in [404, 429, 503] {
        let (server, client) = new_fixture().await;
        Mock::given(method("GET"))
            .and(path("/release.torrent"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
        let link = format!("{}/release.torrent", server.uri());

        let err = client.add_torrent(&link, HASH).await.unwrap_err();

        assert!(err.contains(&status.to_string()), "{err}");
        assert!(is_link_error(&err), "{err}");
        assert!(!client_unreachable(&err), "{err}");
        assert!(calls_to(&server, "torrent-add").await.is_empty());
    }
}

/// Transmission still waits on the link when its own time is up. A second
/// add would wait on it as long again.
#[tokio::test]
async fn a_link_neither_can_open_in_time_is_the_links_doing() {
    let (server, mut client) = new_fixture().await;
    client.add_timeout = Duration::from_millis(300);
    Mock::given(method("GET"))
        .and(path("/release.torrent"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({"method": "torrent-add"})))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    install_rpc(&server, "torrent-get", json!({"torrents": []})).await;
    let link = format!("{}/release.torrent", server.uri());

    let err = client
        .add_torrent_with_file_filter(&link, HASH, &mut |_| None)
        .await
        .unwrap_err();

    assert!(is_link_error(&err), "{err}");
    assert_eq!(calls_to(&server, "torrent-add").await.len(), 1);
}

/// A login page in the torrent's place is no torrent to Transmission
/// either.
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
    assert!(is_link_error(&err), "{err}");
    assert!(calls_to(&server, "torrent-add").await.is_empty());
}

/// Transmission answers nothing while it moves a finished download to
/// another disk, and takes an add sent meanwhile once it is through. The
/// torrent is looked up then, not left behind as a failed grab. One that
/// was there under no label of ours gets it, as a duplicate does.
#[tokio::test]
async fn an_add_whose_answer_is_lost_is_looked_up() {
    for (labels, set) in [(json!(["ryokan-test"]), 0), (json!([]), 1)] {
        let (server, mut client) = new_fixture().await;
        client.add_timeout = Duration::from_millis(400);
        Mock::given(method("POST"))
            .and(path("/transmission/rpc"))
            .and(header("x-transmission-session-id", TEST_SESSION_ID))
            .and(body_partial_json(json!({"method": "torrent-add"})))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
            .mount(&server)
            .await;
        install_rpc(
            &server,
            "torrent-get",
            json!({"torrents": [{"hashString": HASH, "labels": labels}]}),
        )
        .await;
        install_rpc(&server, "torrent-set", json!({})).await;

        let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");

        assert_eq!(outcome, AddOutcome::AlreadyPresent);
        assert_eq!(calls_to(&server, "torrent-set").await.len(), set);
    }
}

/// What the lookup finds can be another app's, there before the add.
#[tokio::test]
async fn a_lost_answer_does_not_take_another_apps_torrent() {
    let (server, mut client) = new_fixture().await;
    client.add_timeout = Duration::from_millis(400);
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({"method": "torrent-add"})))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "torrent-get",
        json!({"torrents": [{"hashString": HASH, "labels": ["tv-sonarr"]}]}),
    )
    .await;

    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();

    assert!(err.contains("\"tv-sonarr\""), "{err}");
    assert!(!client_unreachable(&err), "{err}");
    assert!(calls_to(&server, "torrent-set").await.is_empty());
}

/// Not there either: the add failed, and the search is told the client is
/// what can't be reached.
#[tokio::test]
async fn an_add_whose_answer_is_lost_and_that_added_nothing_is_an_error() {
    let (server, mut client) = new_fixture().await;
    client.add_timeout = Duration::from_millis(400);
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({"method": "torrent-add"})))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    install_rpc(&server, "torrent-get", json!({"torrents": []})).await;

    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();

    assert!(client_unreachable(&err), "{err}");
}
