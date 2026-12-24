//! `add_torrent`: qBit 5.x answers `200 "Fails."` both for a malformed
//! magnet and for one already in the session, so the impl looks the
//! hash up in `/torrents/info`. Also the form shape (`urls`, `category`).

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::new_fixture;
use crate::services::download_client::AddOutcome;
use crate::services::download_client::DownloadClient;

const MAGNET: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";

#[tokio::test]
async fn happy_path_returns_added_on_ok_body() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .mount(&server)
        .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn fails_body_with_hash_present_in_info_returns_already_present() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Fails."))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "hash": HASH,
                "name": "Existing release",
                "size": 1000,
                "progress": 0.5,
                "dlspeed": 0,
                "state": "downloading",
                "category": "ryokan-test",
                "eta": 0,
                "save_path": "/downloads",
                "content_path": "/downloads/Existing"
            }
        ])))
        .mount(&server)
        .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(
        outcome,
        AddOutcome::AlreadyPresent,
        "Fails. body + hash in info should report AlreadyPresent (5.x silent-duplicate)"
    );
}

#[tokio::test]
async fn fails_body_with_hash_absent_from_info_surfaces_as_error() {
    // `Fails.` and the hash isn't in the session: a real rejection.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Fails."))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();
    assert!(
        err.contains("Fails.") || err.contains("rejected"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn non_2xx_response_returns_error() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .respond_with(ResponseTemplate::new(500).set_body_string("server unhappy"))
        .mount(&server)
        .await;
    let err = client.add_torrent(MAGNET, HASH).await.unwrap_err();
    assert!(
        err.contains("500") || err.contains("add failed"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn form_body_contains_urls_and_category_keys() {
    // Without `category` every grab lands outside `list_scoped`'s
    // filter and looks lost.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .and(body_string_contains("urls="))
        .and(body_string_contains("category=ryokan-test"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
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

#[tokio::test]
async fn a_hash_already_in_the_client_is_never_reported_as_added() {
    // qBittorrent 4.x answers `Ok.` to a duplicate add, and an `Added`
    // would let the file picker's cancel delete the existing torrent
    // with its data. The client asks first and never adds.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "hash": HASH,
                "name": "Another grab's download",
                "size": 1000,
                "progress": 0.5,
                "dlspeed": 0,
                "state": "downloading",
                "category": "ryokan-test",
                "eta": 0,
                "save_path": "/downloads",
                "content_path": "/downloads/Existing"
            }
        ])))
        .mount(&server)
        .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

/// What `torrents/info?hashes=` answers for a torrent the session
/// holds under `category`.
fn held_under(category: &str) -> serde_json::Value {
    serde_json::json!([{
        "hash": HASH,
        "name": "Existing release",
        "size": 1000,
        "progress": 0.5,
        "dlspeed": 0,
        "state": "downloading",
        "category": category,
        "eta": 0,
        "save_path": "/downloads",
        "content_path": "/downloads/Existing"
    }])
}

/// A release already held under another category is refused with the
/// category named, and the torrent is left alone (it may be another
/// app's). Taken as "already there", the grab would be marked removed a
/// minute later, since the list shows Ryokan's category only.
#[tokio::test]
async fn a_release_held_under_another_category_is_refused_and_left_alone() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(held_under("sonarr")))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .expect(0)
        .mount(&server)
        .await;
    let err = client
        .add_torrent(MAGNET, HASH)
        .await
        .expect_err("not a grab Ryokan can follow");
    assert!(err.contains("sonarr"), "names the category: {err}");
    assert!(err.contains("ryokan-test"), "and Ryokan's own: {err}");
}

/// A client with no category set lists every torrent, so one held
/// under any category is one it can follow.
#[tokio::test]
async fn a_client_with_no_category_takes_a_release_held_under_any() {
    let (server, client) = super::fixture::new_with_category("").await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(held_under("sonarr")))
        .mount(&server)
        .await;
    let outcome = client.add_torrent(MAGNET, HASH).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

/// qBittorrent can be set to add torrents stopped, and nothing starts a
/// grab later. `stopped` is qBittorrent 5's name for it, `paused` the
/// older one.
#[tokio::test]
async fn every_add_asks_for_a_running_torrent() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/add"))
        .and(body_string_contains("stopped=false"))
        .and(body_string_contains("paused=false"))
        .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
        .expect(1)
        .mount(&server)
        .await;
    client.add_torrent(MAGNET, HASH).await.expect("add");
}

/// qBittorrent answers such an add with a success and drops the category,
/// so it is refused before anything is sent, on every way to add.
#[tokio::test]
async fn a_category_qbittorrent_drops_refuses_every_add() {
    use crate::services::download_client::qbittorrent::category_error;
    for category in ["Anime/", "/anime", "a//b", "an\\ime"] {
        // One server for the four: with nothing sent the test never waits,
        // and a dozen servers in a row hang in wiremock's drop.
        let (server, client) = super::fixture::new_with_category(category).await;
        let mut pick = |_: &[String]| Some(vec![0usize]);
        let answers = [
            client.add_torrent(MAGNET, HASH).await.err(),
            client.add_torrent_returning_id(MAGNET, HASH).await.err(),
            client.add_torrent_paused(MAGNET, HASH).await.err(),
            client
                .add_torrent_with_file_filter(MAGNET, HASH, &mut pick)
                .await
                .err(),
        ];
        for err in answers {
            let err = err.unwrap_or_else(|| panic!("{category} was sent"));
            assert_eq!(err, category_error(category).unwrap());
            assert!(!crate::services::upgrade::client_unreachable(&err));
            assert!(!crate::services::download_client::is_link_error(&err));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }
    for category in ["tv/anime", ""] {
        let (server, client) = super::fixture::new_with_category(category).await;
        Mock::given(method("POST"))
            .and(path("/api/v2/torrents/add"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
            .expect(1)
            .mount(&server)
            .await;
        let added = client.add_torrent(MAGNET, HASH).await;
        assert_eq!(added, Ok(AddOutcome::Added), "{category}");
    }
}
