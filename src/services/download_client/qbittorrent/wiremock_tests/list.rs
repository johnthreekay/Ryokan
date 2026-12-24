//! `list_scoped`: the category query, decoding, state mapping.

use std::sync::Arc;

use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{new_fixture, new_with_category};
use crate::services::download_client::{DownloadClient, DownloadItemState, Unlisted};
use crate::services::post_processing::client_cleanup::DownloadDeleter;

fn seeded_torrents() -> serde_json::Value {
    serde_json::json!([
        {
            "hash": "a1",
            "name": "Show S01E01",
            "size": 2_000_000_000_i64,
            "progress": 1.0,
            "dlspeed": 0,
            "state": "stalledUP",
            "category": "ryokan-test",
            "eta": 8_640_000,
            "save_path": "/downloads",
            "content_path": "/downloads/Show S01E01"
        },
        {
            "hash": "b2",
            "name": "Show S01E02",
            "size": 1_500_000_000_i64,
            "progress": 0.42,
            "dlspeed": 1_500_000,
            "state": "downloading",
            "category": "ryokan-test",
            "eta": 42,
            "save_path": "/downloads",
            "content_path": "/downloads/Show S01E02"
        }
    ])
}

#[tokio::test]
async fn sends_category_as_query_param() {
    // Without the category filter every torrent in the client is listed.
    let (server, client) = new_with_category("my-custom-cat").await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("category", "my-custom-cat"))
        .respond_with(ResponseTemplate::new(200).set_body_json(seeded_torrents()))
        .expect(1)
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items.len(), 2);
}

/// `list_all` asks with no category, and leaves nothing of it in the cache
/// that `list_scoped` answers from, nor takes its answer from there.
#[tokio::test]
async fn list_all_lists_every_category_past_the_cache() {
    let (server, client) = new_with_category("ryokan-test").await;
    let ours = seeded_torrents();
    let mut all = ours.clone();
    all.as_array_mut().unwrap().push(serde_json::json!({
        "hash": "c3", "name": "By hand", "size": 1, "progress": 1.0, "dlspeed": 0,
        "state": "stalledUP", "category": "", "eta": 8_640_000,
        "save_path": "/downloads", "content_path": "/downloads/By hand"
    }));
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("category", "ryokan-test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(ours))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(wiremock::matchers::query_param_is_missing("category"))
        .respond_with(ResponseTemplate::new(200).set_body_json(all))
        .expect(2)
        .mount(&server)
        .await;
    let listed = client.list_all().await.expect("list_all");
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[2].content_path, "/downloads/By hand");
    assert_eq!(client.list_scoped().await.expect("list_scoped").len(), 2);
    assert_eq!(client.list_all().await.expect("list_all").len(), 3);
}

/// One torrent asked for by its hash, in any category. Only an answer
/// without it says that it is gone.
#[tokio::test]
async fn a_torrent_in_another_category_is_held() {
    const HELD: &str = "640d6cd00829d60772a57b708e82bde28c955a34";
    const GONE: &str = "4cb540c1e333616f203a899488b8ab6b3cc0d512";
    const UNANSWERED: &str = "aabbccddeeff00112233445566778899aabbccdd";
    let (server, client) = new_with_category("anime").await;
    let mut torrent = seeded_torrents()[1].clone();
    torrent["hash"] = HELD.into();
    for (hash, answer) in [
        (HELD, serde_json::json!([torrent])),
        (GONE, serde_json::json!([])),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .and(query_param("hashes", hash))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
    }

    let held = client.held(&HELD.to_uppercase()).await.expect("answers");
    assert_eq!(held.expect("held").category, "ryokan-test");
    let answer = client.why_unlisted(HELD, 3600).await;
    assert!(matches!(answer, Ok(Unlisted::Elsewhere(_))), "{answer:?}");
    let answer = client.why_unlisted(GONE, 3600).await;
    assert!(matches!(answer, Ok(Unlisted::Gone)), "{answer:?}");
    let answer = client.why_unlisted(UNANSWERED, 3600).await;
    assert!(answer.is_err(), "{answer:?}");
}

/// qBittorrent answers an add before the torrent is in its session, and the
/// list is kept for two seconds. One that appeared in between is Ryokan's.
#[tokio::test]
async fn a_torrent_newer_than_the_kept_list_is_not_elsewhere() {
    const HASH: &str = "640d6cd00829d60772a57b708e82bde28c955a34";
    let (server, client) = new_with_category("ryokan-test").await;
    let mut torrent = seeded_torrents()[1].clone();
    torrent["hash"] = HASH.into();
    for (asked, answer) in [
        (("category", "ryokan-test"), serde_json::json!([])),
        (("hashes", HASH), serde_json::json!([torrent])),
    ] {
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .and(query_param(asked.0, asked.1))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(&server)
            .await;
    }
    assert!(client.list_scoped().await.expect("the list").is_empty());

    let answer = client.why_unlisted(HASH, 0).await;
    assert!(matches!(answer, Ok(Unlisted::Listed)), "{answer:?}");
}

#[tokio::test]
async fn sends_a_category_with_reserved_characters_whole() {
    // Unencoded, `&`, `+` and `#` in the label cut the query short and
    // list category `Anime`.
    let (server, client) = new_with_category("Anime & Co+1#x").await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("category", "Anime & Co+1#x"))
        .respond_with(ResponseTemplate::new(200).set_body_json(seeded_torrents()))
        .expect(1)
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items.len(), 2);
}

#[tokio::test]
async fn parses_two_torrents_with_correct_fields() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(seeded_torrents()))
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert_eq!(items[0].hash, "a1");
    assert_eq!(items[0].name, "Show S01E01");
    assert_eq!(items[0].progress, 1.0);
    assert_eq!(items[1].hash, "b2");
    assert_eq!(items[1].progress, 0.42);
    assert_eq!(items[1].dlspeed, 1_500_000);
}

#[tokio::test]
async fn maps_state_strings_via_to_download_item() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(seeded_torrents()))
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert!(items[0].state_kind.is_complete());
    assert_eq!(items[1].state_kind, DownloadItemState::Downloading);
}

#[tokio::test]
async fn empty_response_returns_empty_vec() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    assert!(items.is_empty());
}

#[tokio::test]
async fn malformed_json_surfaces_parse_error() {
    let (server, client) = new_fixture().await;
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json at all"))
        .mount(&server)
        .await;
    let err = client.list_scoped().await.unwrap_err();
    assert!(
        err.to_lowercase().contains("parse") || err.to_lowercase().contains("torrents"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn seeding_done_reads_the_effective_share_limits() {
    // Stopped at its ratio limit is `seeding_done`; still uploading past
    // the limit, or stopped below it, is not.
    let (server, client) = new_fixture().await;
    let body = serde_json::json!([
        {
            "hash": "done", "name": "Done", "size": 1, "progress": 1.0, "dlspeed": 0,
            "state": "stoppedUP", "category": "ryokan-test", "eta": 0,
            "ratio": 2.5, "max_ratio": 2.0, "seeding_time": 100, "max_seeding_time": -1,
            "max_inactive_seeding_time": -1, "last_activity": 1_700_000_000_i64
        },
        {
            "hash": "seeding", "name": "Seeding", "size": 1, "progress": 1.0, "dlspeed": 0,
            "state": "uploading", "category": "ryokan-test", "eta": 0,
            "ratio": 2.5, "max_ratio": 2.0
        },
        {
            "hash": "paused", "name": "Paused by hand", "size": 1, "progress": 1.0, "dlspeed": 0,
            "state": "pausedUP", "category": "ryokan-test", "eta": 0,
            "ratio": 0.4, "max_ratio": 2.0, "seeding_time": 60, "max_seeding_time": 600
        }
    ]);
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    let done = |h: &str| items.iter().find(|i| i.hash == h).unwrap().seeding_done;
    assert!(done("done"));
    assert!(!done("seeding"));
    assert!(!done("paused"));
}

#[tokio::test]
async fn a_torrent_moved_to_a_subcategory_is_not_listed_as_ours() {
    // qBittorrent 5.3 answers `?category=ryokan-test` with the category's
    // subcategories too (`ryokan-test/keep`), measured on 5.3.0. A
    // download the user filed there to keep seeding is no longer
    // Ryokan's, as one moved to any other category is.
    let (server, client) = new_with_category("ryokan-test").await;
    let mut torrents = seeded_torrents();
    torrents[1]["category"] = serde_json::json!("ryokan-test/keep");
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .and(query_param("category", "ryokan-test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(torrents))
        .mount(&server)
        .await;
    let items = client.list_scoped().await.expect("list_scoped");
    let hashes: Vec<&str> = items.iter().map(|i| i.hash.as_str()).collect();
    assert_eq!(
        hashes,
        ["a1"],
        "the subcategory's torrent b2 was listed as Ryokan's"
    );
}

/// What deletes a grab's download (an episode delete, an upgrade, a
/// series removal) leaves that one in qBittorrent.
#[tokio::test]
async fn a_torrent_moved_to_a_subcategory_is_not_deleted() {
    const KEPT: &str = "c519d1a400000000000000000000000000000000";
    const OURS: &str = "70d3db2300000000000000000000000000000000";
    let (server, client) = new_with_category("ryokan-test").await;
    let mut torrents = seeded_torrents();
    torrents[0]["hash"] = serde_json::json!(OURS);
    torrents[1]["hash"] = serde_json::json!(KEPT);
    torrents[1]["category"] = serde_json::json!("ryokan-test/keep");
    Mock::given(method("GET"))
        .and(path("/api/v2/torrents/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(torrents))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/v2/torrents/delete"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let client: Arc<dyn DownloadClient> = Arc::new(client);
    let db = crate::test_support::in_memory_pool().await;
    let mut deleter = DownloadDeleter::default();
    for (hash, deleted) in [(KEPT, false), (OURS, true)] {
        let answer = deleter.delete(&db, 1, hash, (1, &client)).await;
        assert_eq!(answer, Ok(deleted), "{hash}");
    }
    let sent = server.received_requests().await.unwrap();
    let deletes: Vec<_> = sent
        .iter()
        .filter(|r| r.url.path() == "/api/v2/torrents/delete")
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert_eq!(deletes.len(), 1);
    assert!(deletes[0].contains(OURS), "{deletes:?}");
}

/// Ryokan's own category may be a subcategory itself, and with none set
/// every torrent is listed.
#[tokio::test]
async fn a_subcategory_of_another_category_is_listed() {
    for category in ["media/anime", ""] {
        let (server, client) = new_with_category(category).await;
        let mut torrents = seeded_torrents();
        torrents[0]["category"] = serde_json::json!("media/anime");
        torrents[1]["category"] = serde_json::json!("media/anime");
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(torrents))
            .mount(&server)
            .await;
        assert_eq!(client.list_scoped().await.unwrap().len(), 2, "{category:?}");
    }
}
