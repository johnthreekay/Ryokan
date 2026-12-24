//! `add_torrent` and `add_torrent_paused`: magnet, file or link,
//! duplicate detection, labeling.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::fixture::{
    install_rpc, install_rpc_error, methods_called, new_fixture, serve_torrent, torrent_file,
};
use crate::services::download_client::DownloadClient;
use crate::services::download_client::deluge::DelugeClient;
use crate::services::download_client::{AddOutcome, SelectiveOutcome, is_link_error};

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

/// A grab through such a link starts with no hash. It is stored under the
/// one the add names, or the import has to read the link again.
#[tokio::test]
async fn an_add_through_a_link_to_a_magnet_names_its_torrent() {
    for answer in [
        json!({"result": HASH, "error": null, "id": 1}),
        // An answer with no hash: the magnet has it.
        json!({"result": null, "error": null, "id": 1}),
        json!({
            "result": null,
            "error": {"code": 4, "message": "Failure: Torrent already in session"},
            "id": 1,
        }),
    ] {
        let (server, client) = new_fixture().await;
        Mock::given(method("GET"))
            .and(path("/1/download"))
            .respond_with(ResponseTemplate::new(301).insert_header("Location", MAGNET))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/json"))
            .and(body_partial_json(
                json!({"method": "core.add_torrent_magnet"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer.clone()))
            .mount(&server)
            .await;
        install_rpc(
            &server,
            "core.get_torrent_status",
            json!({"hash": HASH, "label": "ryokan-test"}),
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
    install_rpc(&server, "core.add_torrent_file", json!(hash)).await;

    let (_, id) = client
        .add_torrent_returning_id(&link, HASH)
        .await
        .expect("add");

    assert_eq!(id, hash);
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
    assert!(is_link_error(&err), "{err}");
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
    assert!(is_link_error(&err), "{err}");
    assert!(!crate::services::upgrade::client_unreachable(&err));
}

/// The link's server answered that it has nothing to give, or not now. It
/// would tell Deluge the same.
#[tokio::test]
async fn a_link_that_answers_with_an_error_sends_deluge_nothing() {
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
        assert!(!crate::services::upgrade::client_unreachable(&err));
        let calls = methods_called(&server).await;
        assert!(
            !calls.iter().any(|m| m.starts_with("core.add_torrent")),
            "{calls:?}"
        );
    }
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
    assert!(is_link_error(&err), "{err}");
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
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"hash": HASH, "label": "ryokan-test"}),
    )
    .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

#[tokio::test]
async fn duplicate_add_torrent_already_being_added_returns_already_present() {
    // A second add that lands while the first is still being parsed: no
    // torrent to read yet.
    let (server, client) = new_fixture().await;
    install_rpc(&server, "core.get_torrent_status", json!({})).await;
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

/// A release that is in Deluge already, under `label`.
async fn held_under(label: &str) -> (wiremock::MockServer, DelugeClient) {
    let (server, client) = new_fixture().await;
    install_rpc_error(
        &server,
        "core.add_torrent_magnet",
        &format!("Torrent already in session ({HASH})."),
    )
    .await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"hash": HASH, "label": label}),
    )
    .await;
    install_rpc(&server, "label.set_torrent", json!(null)).await;
    (server, client)
}

/// Sonarr's download of the same release. Ryokan's label on it would hide
/// it from Sonarr, and Ryokan removes what carries its label, files and
/// all, once it has seeded.
#[tokio::test]
async fn a_torrent_under_another_apps_label_is_refused_and_left_alone() {
    let (server, client) = held_under("tv-sonarr").await;
    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();
    assert!(
        err.contains("\"tv-sonarr\"") && err.contains("\"ryokan-test\""),
        "{err}"
    );
    assert!(!crate::services::upgrade::client_unreachable(&err));
    let calls = methods_called(&server).await;
    assert!(
        !calls.contains(&"label.set_torrent".to_string()),
        "{calls:?}"
    );
}

/// One added by hand, with no label, is Ryokan's to follow. One that has
/// Ryokan's label is not labeled again: Deluge resets a torrent's options
/// and forgets the labels of torrents it hasn't loaded yet when it does.
#[tokio::test]
async fn a_torrent_with_no_label_is_adopted_and_our_own_is_not_labeled_again() {
    for (label, labeled) in [("", 1), ("ryokan-test", 0)] {
        let (server, client) = held_under(label).await;
        let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
        assert_eq!(outcome, AddOutcome::AlreadyPresent);
        let calls = methods_called(&server).await;
        let count = calls.iter().filter(|m| *m == "label.set_torrent").count();
        assert_eq!(count, labeled, "under {label:?}");
    }
}

/// With the Label plugin off Deluge names no label. The torrent may be
/// another app's: the plugin is turned on and the label read again.
#[tokio::test]
async fn a_label_that_cannot_be_read_is_not_taken_for_none() {
    let (server, client) = new_fixture().await;
    install_rpc_error(
        &server,
        "core.add_torrent_magnet",
        &format!("Torrent already in session ({HASH})."),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.get_torrent_status"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": {"hash": HASH}, "error": null, "id": 1,
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"hash": HASH, "label": "tv-sonarr"}),
    )
    .await;
    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();
    assert!(err.contains("\"tv-sonarr\""), "{err}");
    let calls = methods_called(&server).await;
    assert_eq!(calls.iter().filter(|m| *m == "auth.login").count(), 2);
    assert!(
        !calls.contains(&"label.set_torrent".to_string()),
        "{calls:?}"
    );
}

/// A pack an earlier grab narrowed to one film, finished and paused in
/// Deluge (by hand, or stopped at its seed ratio), is narrowed again for
/// another. The new pick is wanted, and nothing downloads until the torrent
/// is started. Deluge ignores a resume that comes before the pick, and one
/// right after it too, until the torrent's state has been read again.
#[tokio::test]
async fn narrowing_a_paused_duplicate_starts_it() {
    let (server, client) = new_fixture().await;
    install_rpc_error(
        &server,
        "core.add_torrent_magnet",
        &format!("Torrent already in session ({HASH})."),
    )
    .await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({
            "hash": HASH,
            "label": "ryokan-test",
            "state": "Paused",
            "files": [
                {"index": 0, "path": "Kizumonogatari [HD]/kizumonogatari_-_02_-_hot-blooded.mkv", "size": 10},
                {"index": 1, "path": "Kizumonogatari [HD]/kizumonogatari_-_01_-_iron-blooded.mkv", "size": 10},
                {"index": 2, "path": "Kizumonogatari [HD]/kizumonogatari_-_03_-_cold-blooded.mkv", "size": 10},
            ],
            "file_priorities": [4, 0, 0],
            "file_progress": [1.0, 0.0, 0.0],
        }),
    )
    .await;
    install_rpc(&server, "core.set_torrent_options", json!(null)).await;
    install_rpc(&server, "core.resume_torrent", json!(null)).await;

    let mut pick = |_files: &[String]| Some(vec![2usize]);
    let outcome = client
        .add_torrent_with_file_filter(MAGNET, HASH, &mut pick)
        .await
        .expect("narrowing a duplicate");
    assert!(matches!(outcome, SelectiveOutcome::Filtered(ref kept) if kept == &vec![2]));

    let calls = methods_called(&server).await;
    let picked = calls
        .iter()
        .position(|m| m == "core.set_torrent_options")
        .expect("the pick");
    assert_eq!(
        calls[picked + 1..picked + 3],
        ["core.get_torrent_status", "core.resume_torrent"],
        "{calls:?}"
    );
    // The first film stays wanted beside the new one.
    assert_eq!(priorities_set(&server).await, [json!([4, 0, 4])]);
}

/// The `file_priorities` the client was given, in order.
async fn priorities_set(server: &MockServer) -> Vec<Value> {
    let requests = server.received_requests().await.unwrap_or_default();
    requests
        .iter()
        .filter_map(|req| req.body_json::<Value>().ok())
        .filter_map(|body| body["params"][1].get("file_priorities").cloned())
        .collect()
}

/// A torrent Ryokan has just added runs by itself.
#[tokio::test]
async fn narrowing_a_new_torrent_resumes_nothing() {
    let (server, client) = new_fixture().await;
    install_rpc(&server, "core.add_torrent_magnet", json!(HASH)).await;
    install_rpc(&server, "label.set_torrent", json!(null)).await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({
            "files": [{"path": "a/1.mkv", "size": 1}, {"path": "a/2.mkv", "size": 1}],
            "file_priorities": [4, 4],
        }),
    )
    .await;
    install_rpc(&server, "core.set_torrent_options", json!(null)).await;
    let mut pick = |_files: &[String]| Some(vec![0usize]);
    client
        .add_torrent_with_file_filter(MAGNET, HASH, &mut pick)
        .await
        .expect("narrowing");
    let calls = methods_called(&server).await;
    assert!(
        !calls.contains(&"core.resume_torrent".to_string()),
        "{calls:?}"
    );
    assert_eq!(priorities_set(&server).await, [json!([4, 0])]);
}

/// The file picker's Confirm, and the sweep for a picker that was left: the
/// picks are written, then the torrent is resumed. The pack was stopped by
/// Deluge at its stop ratio, and Deluge skips a resume while the state last
/// read says it has finished.
#[tokio::test]
async fn a_picker_confirm_starts_a_pack_at_its_stop_ratio() {
    struct Pack {
        priorities: Vec<i64>,
        last_read_finished: bool,
        started: bool,
    }
    // The first file is there, the others were never wanted.
    let pack = std::sync::Arc::new(std::sync::Mutex::new(Pack {
        priorities: vec![4, 0, 0],
        last_read_finished: true,
        started: false,
    }));
    let (server, client) = new_fixture().await;
    let state = pack.clone();
    Mock::given(method("POST"))
        .and(path("/json"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = req.body_json().unwrap();
            let mut pack = state.lock().unwrap();
            let finished = pack.priorities[1..] == [0, 0];
            let result = match body["method"].as_str().unwrap() {
                "core.get_torrent_status" => {
                    pack.last_read_finished = finished;
                    json!({
                        "hash": HASH,
                        "label": "ryokan-test",
                        "state": if pack.started { "Downloading" } else { "Paused" },
                        "is_finished": finished,
                        "files": [
                            {"path": "p/2.mkv", "size": 1},
                            {"path": "p/1.mkv", "size": 1},
                            {"path": "p/3.mkv", "size": 1},
                        ],
                        "file_priorities": pack.priorities,
                    })
                }
                "core.set_torrent_options" => {
                    pack.priorities =
                        serde_json::from_value(body["params"][1]["file_priorities"].clone())
                            .unwrap();
                    json!(null)
                }
                "core.resume_torrent" => {
                    pack.started |= !pack.last_read_finished;
                    json!(null)
                }
                _ => json!(null),
            };
            ResponseTemplate::new(200)
                .set_body_json(json!({"result": result, "error": null, "id": 1}))
        })
        .mount(&server)
        .await;

    client.set_file_wanted(HASH, &[0, 1], false).await.unwrap();
    client.set_file_wanted(HASH, &[2], true).await.unwrap();
    client.resume(HASH).await.unwrap();
    let pack = pack.lock().unwrap();
    assert_eq!(pack.priorities, [0, 0, 4]);
    assert!(pack.started, "ticked, and never started");
}
