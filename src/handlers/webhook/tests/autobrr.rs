//! Payload validation, dedup, indexer and series matching, and dispatch
//! for `POST /api/webhook/autobrr`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sqlx::SqlitePool;
use tower::ServiceExt;

use crate::test_support::{
    autobrr_webhook_router, build_test_app_state, in_memory_pool, seed_autobrr_enabled,
};

const KEY: &str = "test-autobrr-key-abcdef";

async fn post_payload(app: axum::Router, body: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri("/api/webhook/autobrr")
        .header("content-type", "application/json")
        .header("x-api-key", KEY)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

async fn seed_indexer(db: &SqlitePool, name: &str) -> i64 {
    use crate::models::indexers::{IndexerForm, KIND_TORZNAB, insert};
    insert(
        db,
        IndexerForm {
            name,
            kind: KIND_TORZNAB,
            url: "https://prowlarr.local/1/api",
            api_key: "k",
            priority: 25,
            enabled: true,
            is_private_tracker: true,
            whole_torrents: false,
            seed_ratio: Some(2.0),
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: None,
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        },
    )
    .await
    .unwrap()
}

/// Reload `state.indexers` through the helper the Settings handlers use.
async fn rebuild_indexer_cache(state: &crate::AppState) {
    crate::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
}

async fn seed_series(db: &SqlitePool) -> i64 {
    use crate::models::series::{SeriesCore, upsert};
    let (id, _) = upsert(
        db,
        SeriesCore {
            anilist_id: 1,
            mal_id: None,
            title: "Test Show",
            title_romaji: "Test Show",
            title_english: "Test Show",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2024),
            end_year: Some(2024),
        },
    )
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn empty_torrent_name_returns_400() {
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "", "info_hash": "aabbccddeeff00112233445566778899aabbccdd", "magnet_uri": "m", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("torrent_name"), "body: {body}");
}

#[tokio::test]
async fn no_download_url_returns_400() {
    // Neither magnet_uri nor torrent_url: 400 with a hint.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Show", "info_hash": "aabbccddeeff00112233445566778899aabbccdd", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("magnet_uri") || body.contains("torrent_url"));
}

#[tokio::test]
async fn malformed_json_returns_400() {
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name":"#; // unclosed
    let (status, _) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn no_tracked_series_skips_with_200() {
    // The indexer matches, no series does: skipped with 200.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Nyaa").await;
    let state = build_test_app_state(db, None);
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Some Random Title", "info_hash": "aabbccddeeff00112233445566778899aabbccdd", "magnet_uri": "magnet:m", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"status\":\"skipped\""), "body: {body}");
    assert!(body.contains("no tracked series"), "body: {body}");
}

#[tokio::test]
async fn duplicate_hash_skips_with_200() {
    // A `pending` row with the hash: skipped, nothing sent.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Nyaa").await;
    let series_id = seed_series(&db).await;
    crate::models::grabbed_torrents::record_grab(
        &db,
        "aabbccddeeff00112233445566778899aabbccdd",
        "Test Show - 01",
        series_id,
        &[1],
        false,
    )
    .await
    .unwrap();
    let state = build_test_app_state(db, None);
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Test Show - 01", "info_hash": "aabbccddeeff00112233445566778899aabbccdd", "magnet_uri": "magnet:m", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("duplicate hash"), "body: {body}");
}

#[tokio::test]
async fn blocklisted_hash_skips_with_200() {
    // A `failed` (blocklisted) row with the hash. `is_known_hash` reads
    // only pending / imported, so the separate `is_blocklisted` check
    // must catch a re-announce.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Nyaa").await;
    let series_id = seed_series(&db).await;
    let grab_id = crate::models::grabbed_torrents::record_grab(
        &db,
        "deadbeef99deadbeef99deadbeef99deadbeef99",
        "Test Show - 01",
        series_id,
        &[1],
        false,
    )
    .await
    .unwrap()
    .expect("record_grab returns id");
    crate::test_support::mark_failed(&db, grab_id, "")
        .await
        .unwrap();
    let state = build_test_app_state(db, None);
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Test Show - 01", "info_hash": "deadbeef99deadbeef99deadbeef99deadbeef99", "magnet_uri": "magnet:m", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"status\":\"skipped\""), "body: {body}");
    assert!(body.contains("blocklisted"), "body: {body}");
}

#[tokio::test]
async fn no_download_client_returns_503() {
    // Everything matches but no download client is configured: 503, so
    // autobrr retries once one is.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Nyaa").await;
    seed_series(&db).await;
    let state = build_test_app_state(db, None);
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Test Show - 01 [BD 1080p]", "info_hash": "feedfacefeedfacefeedfacefeedfacefeedface", "magnet_uri": "magnet:m", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body.contains("Download client not configured"),
        "body: {body}"
    );
}

#[tokio::test]
async fn an_info_hash_that_is_not_a_hash_returns_400() {
    // qBittorrent reads `all` as every torrent; it must never be stored.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Test Show - 01", "info_hash": "all", "torrent_url": "https://tracker.example/t/1.torrent", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("info_hash"), "body: {body}");
}

/// Accepts every add and counts them; nothing else is called on the
/// push path. `usenet` makes it report the Usenet protocol. `files` is what
/// a release holds, and `narrowed` gets the link a narrowed add came with and
/// the files it asked to keep.
#[derive(Default)]
struct AcceptingClient {
    adds: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    usenet: bool,
    files: Vec<String>,
    narrowed: NarrowedAdd,
}

type NarrowedAdd = std::sync::Arc<std::sync::Mutex<Option<(String, Option<Vec<usize>>)>>>;

#[async_trait::async_trait]
impl crate::test_support::FakeClient for AcceptingClient {
    async fn add_torrent(
        &self,
        _u: &str,
        _h: &str,
    ) -> Result<crate::services::download_client::AddOutcome, String> {
        self.adds.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(crate::services::download_client::AddOutcome::Added)
    }
    fn protocol(&self) -> &'static str {
        if self.usenet { "usenet" } else { "torrent" }
    }
    async fn add_torrent_with_file_filter(
        &self,
        u: &str,
        h: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
        use crate::services::download_client::SelectiveOutcome;
        self.add_torrent(u, h).await?;
        *self.narrowed.lock().unwrap() = Some((u.to_string(), pick(&self.files)));
        Ok(SelectiveOutcome::FullDownload)
    }
    async fn get_files(
        &self,
        _h: &str,
    ) -> Result<Vec<crate::services::download_client::DownloadFile>, String> {
        let file = |name: &String| crate::services::download_client::DownloadFile {
            name: name.clone(),
            size: 1,
            progress: 0.0,
            wanted: true,
        };
        Ok(self.files.iter().map(file).collect())
    }
}

// ── the grab row is written before the client is asked ──

/// What the client does with a release, having first noted what the
/// grab table held when it was asked.
enum Answer {
    Accept,
    Refuse,
    /// Never answers: the caller is cut off mid-call, which is as close
    /// as a test gets to the process dying there.
    Never,
}

/// `(hash, state, download_client_id)` of every grab row at the moment
/// a release arrived at the client.
type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, String, Option<i64>)>>>;

struct WatchingClient {
    db: SqlitePool,
    answer: Answer,
    seen: Seen,
}

#[async_trait::async_trait]
impl crate::test_support::FakeClient for WatchingClient {
    async fn add_torrent(
        &self,
        _u: &str,
        _h: &str,
    ) -> Result<crate::services::download_client::AddOutcome, String> {
        let rows: Vec<(String, String, Option<i64>)> =
            sqlx::query_as("SELECT hash, state, download_client_id FROM grabbed_torrents")
                .fetch_all(&self.db)
                .await
                .unwrap();
        *self.seen.lock().unwrap() = rows;
        match self.answer {
            Answer::Accept => Ok(crate::services::download_client::AddOutcome::Added),
            Answer::Refuse => Err("the client said no".into()),
            Answer::Never => std::future::pending().await,
        }
    }
    async fn add_torrent_with_file_filter(
        &self,
        u: &str,
        h: &str,
        _p: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
        self.add_torrent(u, h).await?;
        Ok(crate::services::download_client::SelectiveOutcome::FullDownload)
    }
}

const WATCHED_HASH: &str = "e12fe1c06bba254a9dc9f519b335aa7c1367a88a";
const WATCHED_PUSH: &str = r#"{"torrent_name": "Test Show - 04 [1080p]", "magnet_uri": "magnet:?xt=urn:btih:E12FE1C06BBA254A9DC9F519B335AA7C1367A88A", "indexer": "Nyaa"}"#;

async fn watched_app(answer: Answer) -> (axum::Router, SqlitePool, Seen) {
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Nyaa").await;
    seed_series(&db).await;
    let seen = Seen::default();
    let state = build_test_app_state(
        db.clone(),
        Some(std::sync::Arc::new(WatchingClient {
            db: db.clone(),
            answer,
            seen: seen.clone(),
        })),
    );
    rebuild_indexer_cache(&state).await;
    (autobrr_webhook_router(state), db, seen)
}

async fn grab_rows(db: &SqlitePool) -> Vec<(String, String, String, Option<i64>, String)> {
    sqlx::query_as(
        "SELECT hash, state, episode_numbers, download_client_id, source_url \
         FROM grabbed_torrents ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn the_grab_row_is_there_when_the_client_is_asked() {
    let (app, db, seen) = watched_app(Answer::Accept).await;
    let (status, body) = post_payload(app, WATCHED_PUSH).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    assert_eq!(
        *seen.lock().unwrap(),
        vec![(WATCHED_HASH.to_string(), "pending".to_string(), Some(1))],
        "a pending row, naming its client, before the client heard of the release"
    );
    let rows = grab_rows(&db).await;
    assert_eq!(
        rows.len(),
        1,
        "the same row is finished, not a second one written"
    );
    assert_eq!(
        rows[0].2, "[4]",
        "the episode list is filled in once the client took it"
    );
    assert!(rows[0].4.starts_with("magnet:"));
}

#[tokio::test]
async fn a_release_the_client_refuses_leaves_no_row() {
    let (app, db, seen) = watched_app(Answer::Refuse).await;
    let (status, _) = post_payload(app, WATCHED_PUSH).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        seen.lock().unwrap().len(),
        1,
        "the row was there for the call"
    );
    assert!(
        grab_rows(&db).await.is_empty(),
        "and is taken back: a failed grab leaves nothing, as before"
    );
}

#[tokio::test]
async fn a_grab_cut_off_while_the_client_answers_can_still_be_found() {
    // The client has the release, or it does not; the caller never
    // hears. The row stays, with what the reconcile needs to look for
    // the download: its hash and the client it was sent to.
    let (app, db, _) = watched_app(Answer::Never).await;
    let cut_off = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        post_payload(app, WATCHED_PUSH),
    )
    .await;
    assert!(cut_off.is_err(), "the request never finished");

    let rows = grab_rows(&db).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].0.as_str(), rows[0].1.as_str(), rows[0].3),
        (WATCHED_HASH, "pending", Some(1))
    );
    let pending = crate::models::grabbed_torrents::get_all_pending(&db)
        .await
        .unwrap();
    assert_eq!(pending.len(), 1, "post-processing will look for it");
}

#[tokio::test]
async fn a_push_without_a_hash_records_the_torrents_own() {
    // With no hash the grab can only be found in the client by name,
    // which never matches a single-file torrent named after its file.
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let info = b"d6:lengthi1e4:name5:a.mkv12:piece lengthi16384e6:pieces0:e";
    let mut torrent = b"d4:info".to_vec();
    torrent.extend_from_slice(info);
    torrent.push(b'e');
    let mut hasher = sha1_smol::Sha1::new();
    hasher.update(info);
    let expected = hasher.digest().to_string();

    let tracker = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/t/1.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent))
        .mount(&tracker)
        .await;

    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Nyaa").await;
    seed_series(&db).await;
    let state = build_test_app_state(
        db.clone(),
        Some(std::sync::Arc::new(AcceptingClient::default())),
    );
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);

    let body = serde_json::json!({
        "torrent_name": "Test Show - 01 [1080p]",
        "torrent_url": format!("{}/t/1.torrent", tracker.uri()),
        "indexer": "Nyaa",
    })
    .to_string();
    let (status, body) = post_payload(app, &body).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let hash: String = sqlx::query_scalar("SELECT hash FROM grabbed_torrents")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(hash, expected);
}

#[tokio::test]
async fn a_magnet_push_without_a_hash_takes_the_magnets() {
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Nyaa").await;
    seed_series(&db).await;
    let state = build_test_app_state(
        db.clone(),
        Some(std::sync::Arc::new(AcceptingClient::default())),
    );
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);
    let body = r#"{"torrent_name": "Test Show - 02", "magnet_uri": "magnet:?xt=urn:btih:C12FE1C06BBA254A9DC9F519B335AA7C1367A88A", "indexer": "Nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let hash: String = sqlx::query_scalar("SELECT hash FROM grabbed_torrents")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(hash, "c12fe1c06bba254a9dc9f519b335aa7c1367a88a");
}

#[tokio::test]
async fn a_torrent_name_over_the_title_cap_is_refused() {
    // A huge title, to stress the title parsers behind the receiver.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    let app = autobrr_webhook_router(build_test_app_state(db, None));
    let name = "1".repeat(crate::services::media::MAX_RELEASE_TITLE_BYTES + 1);
    let body = serde_json::json!({
        "torrent_name": name,
        "magnet_uri": "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a",
        "indexer": "Nyaa",
    })
    .to_string();
    let (status, body) = post_payload(app, &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("too long"), "{body}");
}

#[tokio::test]
async fn an_unknown_indexer_grabs_through_the_default_client() {
    // autobrr sends its own identifier ("animebytes") and the user named
    // the Ryokan row something else. The push is grabbed with the default
    // client and no seed rules, as Sonarr's push API takes any release.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_indexer(&db, "Prowlarr AnimeBytes").await;
    seed_series(&db).await;
    let state = build_test_app_state(
        db.clone(),
        Some(std::sync::Arc::new(AcceptingClient::default())),
    );
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Test Show - 03 [1080p]", "magnet_uri": "magnet:?xt=urn:btih:D12FE1C06BBA254A9DC9F519B335AA7C1367A88A", "indexer": "animebytes"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    let (indexer_id, client_id, seed_rules): (Option<i64>, Option<i64>, bool) = sqlx::query_as(
        "SELECT indexer_id, download_client_id, respect_seed_rules FROM grabbed_torrents",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(indexer_id, None);
    assert_eq!(client_id, Some(1), "the default torrent client");
    assert!(!seed_rules, "no indexer, no seed rules");
}

#[tokio::test]
async fn an_unknown_indexer_push_goes_to_the_torrent_client_only_as_a_torrent() {
    // With no indexer row there is no protocol to go on. A Usenet push's
    // `torrent_url` is an NZB the torrent client must not be handed, so
    // it is skipped. A .torrent behind the same kind of push is grabbed.
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let info = b"d6:lengthi1e4:name5:a.mkv12:piece lengthi16384e6:pieces0:e";
    let mut torrent = b"d4:info".to_vec();
    torrent.extend_from_slice(info);
    torrent.push(b'e');
    let indexer = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/getnzb/1"))
        .respond_with(ResponseTemplate::new(200).set_body_string("<?xml version=\"1.0\"?><nzb/>"))
        .mount(&indexer)
        .await;
    Mock::given(method("GET"))
        .and(path("/t/2.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent))
        .mount(&indexer)
        .await;

    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_series(&db).await;
    let client = AcceptingClient::default();
    let adds = client.adds.clone();
    let state = build_test_app_state(db.clone(), Some(std::sync::Arc::new(client)));
    let app = autobrr_webhook_router(state);

    let nzb = serde_json::json!({
        "torrent_name": "Test Show - 05 [1080p]",
        "torrent_url": format!("{}/getnzb/1", indexer.uri()),
        "indexer": "drunkenslug",
    })
    .to_string();
    let (status, body) = post_payload(app.clone(), &nzb).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("\"status\":\"skipped\""), "body: {body}");
    assert_eq!(adds.load(std::sync::atomic::Ordering::SeqCst), 0);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(rows, 0);

    let torrent = serde_json::json!({
        "torrent_name": "Test Show - 06 [1080p]",
        "torrent_url": format!("{}/t/2.torrent", indexer.uri()),
        "indexer": "animebytes",
    })
    .to_string();
    let (status, body) = post_payload(app, &torrent).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_link_that_holds_no_torrent_is_not_sent_from_a_known_indexer() {
    // The client takes such a link, answers Ok and adds nothing. A link
    // that could not be read at all still goes to it: the client may
    // reach what Ryokan can't.
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let site = MockServer::start().await;
    for (at, answer) in [
        (
            "/login",
            ResponseTemplate::new(200).set_body_string("<!DOCTYPE html><title>Log in</title>"),
        ),
        (
            "/nzb",
            ResponseTemplate::new(200).set_body_string("<?xml version=\"1.0\"?><nzb/>"),
        ),
        ("/down", ResponseTemplate::new(503)),
    ] {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(answer)
            .mount(&site)
            .await;
    }

    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_series(&db).await;
    seed_indexer(&db, "animebytes").await;
    let client = AcceptingClient::default();
    let adds = client.adds.clone();
    let state = build_test_app_state(db.clone(), Some(std::sync::Arc::new(client)));
    rebuild_indexer_cache(&state).await;
    let app = autobrr_webhook_router(state);

    // "nyaa" is the built-in indexer, "animebytes" a row.
    for (indexer, at, says, sent) in [
        ("animebytes", "/login", "a web page", 0),
        ("nyaa", "/login", "a web page", 0),
        ("animebytes", "/nzb", "an NZB", 0),
        ("animebytes", "/down", "grabbed", 1),
    ] {
        let body = serde_json::json!({
            "torrent_name": "Test Show - 05 [1080p]",
            "torrent_url": format!("{}{at}", site.uri()),
            "indexer": indexer,
        })
        .to_string();
        let (status, body) = post_payload(app.clone(), &body).await;
        assert_eq!(status, StatusCode::OK, "{indexer} {at}: {body}");
        assert!(body.contains(says), "{indexer} {at}: {body}");
        assert_eq!(
            adds.load(std::sync::atomic::Ordering::SeqCst),
            sent,
            "{indexer} {at}"
        );
        assert_eq!(grab_rows(&db).await.len(), sent, "{indexer} {at}");
    }
}

#[tokio::test]
async fn an_unknown_indexer_push_on_a_usenet_only_install_is_skipped() {
    // No torrent client to take it: skipped (200) rather than a 503
    // autobrr retries forever, and the NZB is never fetched.
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let indexer = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&indexer)
        .await;

    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    seed_series(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let sab = AcceptingClient {
        usenet: true,
        ..Default::default()
    };
    let adds = sab.adds.clone();
    {
        let mut clients: std::collections::HashMap<
            i64,
            std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
        > = std::collections::HashMap::new();
        clients.insert(1, std::sync::Arc::new(sab));
        *state.download_clients.write().await = std::sync::Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: None,
            default_usenet_id: Some(1),
        });
    }
    let app = autobrr_webhook_router(state);

    let body = serde_json::json!({
        "torrent_name": "Test Show - 07 [1080p]",
        "torrent_url": format!("{}/getnzb/2", indexer.uri()),
        "indexer": "drunkenslug",
    })
    .to_string();
    let (status, body) = post_payload(app, &body).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("\"status\":\"skipped\""), "body: {body}");
    assert_eq!(adds.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_nyaa_push_follows_the_built_in_nyaa_client() {
    // Nyaa is built in, not an indexer row, so autobrr's "nyaa" routes
    // like a Nyaa grab: the Nyaa client setting first.
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    // Only the Nyaa card's own save writes this column.
    sqlx::query("UPDATE config SET nyaa_download_client_id = 2 WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    seed_series(&db).await;
    let state = build_test_app_state(db.clone(), None);
    {
        let mut clients: std::collections::HashMap<
            i64,
            std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
        > = std::collections::HashMap::new();
        clients.insert(1, std::sync::Arc::new(AcceptingClient::default()));
        clients.insert(2, std::sync::Arc::new(AcceptingClient::default()));
        *state.download_clients.write().await = std::sync::Arc::new(crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        });
    }
    let app = autobrr_webhook_router(state);

    let body = r#"{"torrent_name": "Test Show - 04 [1080p]", "magnet_uri": "magnet:?xt=urn:btih:E12FE1C06BBA254A9DC9F519B335AA7C1367A88A", "indexer": "nyaa"}"#;
    let (status, body) = post_payload(app, body).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let client_id: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(client_id, Some(2), "the client pinned for Nyaa");
}

// ── the release group filter ──

/// `watched_app` with the group lists and the series' own list set.
async fn filtered_app(
    preferred: &str,
    strict: bool,
    blocked: &str,
    only_groups: &str,
) -> (axum::Router, SqlitePool, Seen) {
    let (app, db, seen) = watched_app(Answer::Accept).await;
    sqlx::query(
        "UPDATE config SET preferred_groups = ?, strict_preferred_groups = ?, blocked_groups = ? WHERE id = 1",
    )
    .bind(preferred)
    .bind(strict as i64)
    .bind(blocked)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE series SET only_groups = ?")
        .bind(only_groups)
        .execute(&db)
        .await
        .unwrap();
    (app, db, seen)
}

fn push_from(group: &str) -> String {
    format!(
        r#"{{"torrent_name": "[{group}] Test Show - 04 [1080p]", "magnet_uri": "magnet:?xt=urn:btih:E12FE1C06BBA254A9DC9F519B335AA7C1367A88A", "indexer": "Nyaa"}}"#
    )
}

#[tokio::test]
async fn a_push_from_a_group_off_the_strict_list_is_skipped_before_the_client() {
    let (app, db, seen) = filtered_app("GroupA", true, "", "").await;
    let (status, body) = post_payload(app, &push_from("GroupB")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert!(
        body.contains("Group not in the group filter: GroupB"),
        "body: {body}"
    );
    assert!(
        seen.lock().unwrap().is_empty(),
        "the client was never asked"
    );
    assert!(grab_rows(&db).await.is_empty());
}

#[tokio::test]
async fn a_push_from_a_blocked_group_is_skipped() {
    let (app, db, seen) = filtered_app("", false, "GroupB", "").await;
    let (status, body) = post_payload(app, &push_from("groupb")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("Blocked group: groupb"), "body: {body}");
    assert!(seen.lock().unwrap().is_empty());
    assert!(grab_rows(&db).await.is_empty());
}

#[tokio::test]
async fn a_push_from_a_listed_group_is_grabbed() {
    let (app, db, _) = filtered_app("GroupA", true, "", "").await;
    let (status, body) = post_payload(app, &push_from("GroupA")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(grab_rows(&db).await.len(), 1, "body: {body}");
}

#[tokio::test]
async fn the_series_list_lifts_the_global_block_for_its_groups() {
    let (app, db, _) = filtered_app("GroupA", true, "GroupB", "GroupB").await;
    let (status, body) = post_payload(app, &push_from("GroupB")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(grab_rows(&db).await.len(), 1, "body: {body}");
}

#[tokio::test]
async fn a_push_under_the_custom_format_minimum_is_skipped() {
    // No Custom Format here, so the total is 0.
    let (app, db, seen) = watched_app(Answer::Accept).await;
    for (minimum, grabs) in [(600, 0), (0, 1)] {
        sqlx::query("UPDATE config SET custom_format_minimum_score = ? WHERE id = 1")
            .bind(minimum)
            .execute(&db)
            .await
            .unwrap();
        let (status, body) = post_payload(app.clone(), &push_from("GroupA")).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(
            body.contains("Custom Format score 0 is under the minimum of 600"),
            grabs == 0,
            "body: {body}"
        );
        assert_eq!(seen.lock().unwrap().is_empty(), grabs == 0);
        assert_eq!(grab_rows(&db).await.len(), grabs, "body: {body}");
    }
}

#[tokio::test]
async fn a_pushed_dub_is_skipped_only_when_subs_are_preferred() {
    let dub = push("[GroupA] Test Show - 04 [English Dub] [1080p]", 'a');
    let (app, db, seen) = watched_app(Answer::Accept).await;
    let (status, body) = post_payload(app.clone(), &dub).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert!(
        body.contains("Dub without the original audio"),
        "body: {body}"
    );
    assert!(seen.lock().unwrap().is_empty());
    assert!(grab_rows(&db).await.is_empty());

    // Dual audio has the original too.
    let dual = push("[GroupA] Test Show - 04 [Dual Audio] [1080p]", 'b');
    let (_, body) = post_payload(app, &dual).await;
    assert_eq!(grab_rows(&db).await.len(), 1, "body: {body}");

    let (app, db, _) = watched_app(Answer::Accept).await;
    sqlx::query("UPDATE config SET prefer_subs = 0 WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    let (_, body) = post_payload(app, &dub).await;
    assert_eq!(grab_rows(&db).await.len(), 1, "body: {body}");
}

// ── A push is judged as RSS judges a feed item ──
//
// Monitoring, the file on disk and what is downloading all count, and a
// grab writes its tag and history rows.

/// A library series with every episode monitored, plus the app and the
/// count of adds its client took.
async fn pushed_app(
    title: &str,
    english: &str,
    episodes: i32,
    status: &str,
) -> (
    crate::AppState,
    i64,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use crate::models::series::{SeriesCore, upsert};
    let db = in_memory_pool().await;
    seed_autobrr_enabled(&db, KEY).await;
    let (id, _) = upsert(
        &db,
        SeriesCore {
            anilist_id: 4242,
            mal_id: None,
            title,
            title_romaji: title,
            title_english: english,
            title_native: "",
            cover_url: "",
            format: "TV",
            status,
            episodes: Some(episodes),
            season_year: Some(2024),
            end_year: Some(2024),
        },
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE series SET monitor_mode = 'all', monitor_mode_manual_override = 1 WHERE id = ?",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    let adds = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let state = build_test_app_state(
        db,
        Some(std::sync::Arc::new(AcceptingClient {
            adds: adds.clone(),
            ..Default::default()
        })),
    );
    (state, id, adds)
}

fn push(title: &str, hash_digit: char) -> String {
    let hash: String = std::iter::repeat_n(hash_digit, 40).collect();
    format!(
        r#"{{"torrent_name": "{title}", "magnet_uri": "magnet:?xt=urn:btih:{hash}", "indexer": "nyaa"}}"#
    )
}

fn adds(count: &std::sync::Arc<std::sync::atomic::AtomicUsize>) -> usize {
    count.load(std::sync::atomic::Ordering::SeqCst)
}

/// Added under Future Episodes while AniList gave no answer: every row is a
/// guess, and the pushed episode has aired, so it is the backlog the mode
/// leaves out. Missing Episodes asks for just that, and a row turned on by
/// hand is no guess.
#[tokio::test]
async fn a_push_is_not_grabbed_on_a_row_future_episodes_only_guessed() {
    use crate::models::monitoring::{MonitorMode, set_episode_monitored};
    let (state, id, count) =
        pushed_app("Kyoufu Collector", "HORROR COLLECTOR", 12, "RELEASING").await;
    let third = "[SubsPlease] Kyoufu Collector - 03 (1080p) [DCDE5ACD].mkv";
    let eighth = "[SubsPlease] Kyoufu Collector - 08 (1080p) [AA64AFE9].mkv";
    let set_mode = async |mode| {
        crate::services::monitoring::set_mode(&state.db, id, mode, Some(true))
            .await
            .unwrap();
    };

    set_mode(MonitorMode::Future).await;
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(third, 'a')).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert!(body.contains("not monitored"), "body: {body}");
    assert_eq!(adds(&count), 0);
    assert!(grab_rows(&state.db).await.is_empty());

    set_episode_monitored(&state.db, id, 3, true).await.unwrap();
    let (_, body) = post_payload(autobrr_webhook_router(state.clone()), &push(third, 'a')).await;
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);

    set_mode(MonitorMode::Missing).await;
    let (_, body) = post_payload(autobrr_webhook_router(state.clone()), &push(eighth, 'b')).await;
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 2);
}

#[tokio::test]
async fn a_push_for_an_unmonitored_series_is_skipped() {
    // Monitor None: not grabbed.
    let (state, id, count) = pushed_app("ONE PIECE", "ONE PIECE", 1200, "RELEASING").await;
    let title = "[GroupA] One Piece - 1100 (1080p) [ABCDEF12].mkv";
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(title, 'a')).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert!(body.contains("not monitored"), "body: {body}");
    assert_eq!(adds(&count), 0);
    assert!(grab_rows(&state.db).await.is_empty());

    // Monitored, the same push is grabbed.
    sqlx::query("UPDATE series SET monitor_mode = 'all' WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
    crate::services::monitoring::recompute_series_monitoring(&state.db, id)
        .await
        .unwrap();
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(title, 'a')).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
}

#[tokio::test]
async fn a_push_for_an_episode_on_disk_is_taken_only_as_an_upgrade() {
    // Episode 5 is on disk as BD 1080p: a 480p push is no upgrade.
    let (state, id, count) = pushed_app(
        "FX Senshi Kurumi-chan",
        "FX Senshi Kurumi-chan",
        12,
        "FINISHED",
    )
    .await;
    let media_root = tempfile::tempdir().unwrap();
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
        .bind(id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    std::fs::create_dir_all(media_root.path().join(&folder)).unwrap();
    std::fs::write(
        media_root
            .path()
            .join(&folder)
            .join("[GroupC] FX Senshi Kurumi-chan - 05 [BD 1080p].mkv"),
        b"x",
    )
    .unwrap();
    sqlx::query("UPDATE config SET media_root = ? WHERE id = 1")
        .bind(media_root.path().to_string_lossy().into_owned())
        .execute(&state.db)
        .await
        .unwrap();

    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "[GroupB] FX Senshi Kurumi-chan - 05 [480p][BH21W005].mkv",
            'b',
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert!(body.contains("already on disk"), "body: {body}");
    assert_eq!(adds(&count), 0);

    // A missing episode is taken, and leaves the rows every other grab
    // path writes: the episode shows as downloading at once.
    let title = "[GroupB] FX Senshi Kurumi-chan - 06 [1080p][BH21W006].mkv";
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(title, 'c')).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
    let tags: Vec<(i32, String, String)> = sqlx::query_as(
        "SELECT episode_number, state, release_title FROM episode_quality_tags WHERE series_id = ?",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(tags, vec![(6, "grabbed".to_string(), title.to_string())]);
    let history: Vec<(i32, String)> = sqlx::query_as(
        "SELECT episode_number, release_title FROM episode_grab_history WHERE series_id = ?",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(history, vec![(6, title.to_string())]);

    // And another group's release of the episode now downloading is not.
    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "[GroupA] FX Senshi Kurumi-chan - 06 (1080p) [0A1B2C3D].mkv",
            'd',
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert!(body.contains("already queued"), "body: {body}");
    assert_eq!(adds(&count), 1);
}

#[tokio::test]
async fn a_pushed_season_pack_is_recorded_as_a_batch() {
    // A pack by title alone, with no episode numbers, is still a batch, and
    // holds the whole season: recorded with none, nothing showed it
    // downloading and a search fetched every episode again.
    let (state, id, count) = pushed_app(
        "Sousou no Frieren",
        "Frieren: Beyond Journey's End",
        28,
        "FINISHED",
    )
    .await;
    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "[GroupC] Sousou no Frieren (Season 1) [1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
            'e',
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
    let (is_batch, episodes): (i64, String) =
        sqlx::query_as("SELECT is_batch, episode_numbers FROM grabbed_torrents")
            .fetch_one(&state.db)
            .await
            .unwrap();
    let whole: Vec<i32> = (1..=28).collect();
    assert_eq!(is_batch, 1);
    assert_eq!(
        serde_json::from_str::<Vec<i32>>(&episodes).unwrap(),
        whole,
        "{episodes}"
    );
    let tagged: Vec<i32> = sqlx::query_scalar(
        "SELECT episode_number FROM episode_quality_tags \
         WHERE series_id = ? AND state = 'grabbed' ORDER BY episode_number",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await
    .unwrap();
    assert_eq!(tagged, whole);
}

#[tokio::test]
async fn a_push_naming_more_than_the_series_is_skipped() {
    let (state, _, count) = pushed_app("DEATH NOTE", "Death Note", 37, "FINISHED").await;
    for title in [
        "[Group] Death Note The Musical - 30 (1080p).mkv",
        "[Group] Death Notes - 30 (1080p).mkv",
    ] {
        let (status, body) =
            post_payload(autobrr_webhook_router(state.clone()), &push(title, 'f')).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(body.contains("skipped"), "{title}: {body}");
    }
    assert_eq!(adds(&count), 0);
    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push("[Group] DEATH NOTE - 30 (1080p).mkv", 'f'),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
}

#[tokio::test]
async fn a_push_under_the_franchise_name_goes_to_the_sequel_its_number_maps_into() {
    // SubsPlease carries the numbering on into the third season (`- 55`).
    let (state, id, count) = pushed_app(
        "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
        "JUJUTSU KAISEN Season 3: The Culling Game Part 1",
        12,
        "RELEASING",
    )
    .await;
    sqlx::query(
        "UPDATE series SET cumulative_prior_episodes = 47, cumulative_offset_source = 'rule' WHERE id = ?",
    )
    .bind(id)
    .execute(&state.db)
    .await
    .unwrap();
    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "[SubsPlease] Jujutsu Kaisen - 55 (1080p) [95E735A7].mkv",
            'a',
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
    assert_eq!(grab_rows(&state.db).await[0].2, "[8]");
    // The second season's number is not this series'.
    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "[Kaizoku] Jujutsu Kaisen - 30 (BD 1080p) [E63436C7].mkv",
            'b',
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert_eq!(adds(&count), 1);
}

// ── What Settings tells the user to paste into autobrr ──

/// The fields of autobrr's `domain.Macro` (v1.93.0), which its action
/// templates are filled in from. Go stops at a name that is not here.
const AUTOBRR_MACROS: &[&str] = &[
    "Artists",
    "Audio",
    "AudioChannels",
    "AudioFormat",
    "Bitrate",
    "Bonus",
    "Categories",
    "Category",
    "Codec",
    "Container",
    "Cookie",
    "CurrentDay",
    "CurrentHour",
    "CurrentMinute",
    "CurrentMonth",
    "CurrentSecond",
    "CurrentYear",
    "CurrentTimeUnixMS",
    "CurrentUnixTimeMS",
    "Description",
    "DownloadUrl",
    "Episode",
    "FilterID",
    "FilterName",
    "Freeleech",
    "FreeleechPercent",
    "Group",
    "GroupID",
    "HDR",
    "HasCue",
    "HasLog",
    "Implementation",
    "Indexer",
    "IndexerIdentifier",
    "IndexerIdentifierExternal",
    "IndexerName",
    "InfoUrl",
    "IsDuplicate",
    "Language",
    "Leechers",
    "LogScore",
    "MagnetURI",
    "MetaIMDB",
    "MetaTMDB",
    "MetaTVDB",
    "MetaIGDB",
    "Origin",
    "Other",
    "PreTime",
    "Protocol",
    "Proper",
    "Region",
    "ReleaseTags",
    "Repack",
    "Resolution",
    "Season",
    "Seeders",
    "Size",
    "SizeString",
    "SkipDuplicateProfileID",
    "SkipDuplicateProfileName",
    "Source",
    "Tags",
    "Title",
    "TorrentDataRawBytes",
    "TorrentHash",
    "TorrentID",
    "TorrentName",
    "TorrentPathName",
    "TorrentUrl",
    "TorrentTmpFile",
    "Type",
    "Uploader",
    "RecordLabel",
    "RawVars",
    "Website",
    "Year",
    "Month",
    "Day",
];

/// The Indexers page's webhook address and body template, as a browser
/// shows them.
async fn shown_setup(state: &crate::AppState) -> (String, String) {
    use axum::extract::{Query, State};
    let page = crate::handlers::settings::settings_page(
        State(state.clone()),
        axum_htmx::HxRequest(false),
        axum::http::HeaderMap::new(),
        Query::try_from_uri(&"/settings?tab=indexers".parse().unwrap()).unwrap(),
    )
    .await;
    let bytes = axum::body::to_bytes(page.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8(bytes.to_vec()).unwrap();
    let between = |from: &str, start: &str, end: &str| {
        let rest = html.split_once(from).expect(from).1;
        let rest = rest.split_once(start).expect(start).1;
        rest.split_once(end).expect(end).0.to_string()
    };
    (
        between("id=\"autobrr_webhook_url\"", "value=\"", "\""),
        between("autobrr webhook body template", "code-block\">", "</pre>"),
    )
}

/// `template` filled in as autobrr does it: `{{ .Name }}` as it is,
/// `{{ toJson .Name }}` as a JSON value.
fn fill_in(template: &str, value: impl Fn(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("{{") {
        let (action, after) = after.split_once("}}").expect("an open macro");
        let action = action.trim();
        let (json, name) = match action.strip_prefix("toJson ") {
            Some(name) => (true, name),
            None => (false, action),
        };
        let name = name.strip_prefix('.').expect("a field");
        assert!(AUTOBRR_MACROS.contains(&name), "autobrr has no .{name}");
        out.push_str(before);
        out.push_str(&if json {
            serde_json::to_string(&value(name)).unwrap()
        } else {
            value(name)
        });
        rest = after;
    }
    out + rest
}

#[tokio::test]
async fn the_setup_settings_shows_works_in_autobrr() {
    let (state, _, count) = pushed_app("Test Show", "Test Show", 12, "RELEASING").await;
    let (address, template) = shown_setup(&state).await;
    // The hash is known only when autobrr read the torrent, and a tracker
    // gives a magnet or a file. A name can hold a quote.
    let body = fill_in(&template, |name| {
        match name {
            "TorrentName" => r#"[Group] Test Show - 05 "Part \ One" (1080p).mkv"#,
            "TorrentHash" => "aabbccddeeff00112233445566778899aabbccdd",
            "TorrentUrl" => "https://tracker.example/download/5.torrent?key=a&b=c",
            "MagnetURI" => "",
            "IndexerIdentifier" => "nyaa",
            "FilterName" => r#"My "anime" filter"#,
            "Size" => "1342496268",
            other => panic!("no value for .{other}"),
        }
        .to_string()
    });
    let payload: crate::handlers::webhook::autobrr::AutobrrPayload =
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("{e}: {body}"));
    assert_eq!(
        payload.torrent_name,
        r#"[Group] Test Show - 05 "Part \ One" (1080p).mkv"#
    );
    assert_eq!(payload.filter, r#"My "anime" filter"#);
    assert_eq!(payload.size_bytes, 1_342_496_268);

    // autobrr's Webhook action sends these two headers and no other.
    let push = Request::builder()
        .method("POST")
        .uri(&address)
        .header("content-type", "application/json")
        .header("user-agent", "autobrr/v1.93.0 (linux/amd64)")
        .body(Body::from(body))
        .unwrap();
    let answer = autobrr_webhook_router(state.clone())
        .oneshot(push)
        .await
        .unwrap();
    assert_eq!(answer.status(), StatusCode::OK, "{address}");
    assert_eq!(adds(&count), 1);
}

#[tokio::test]
async fn the_address_settings_shows_holds_no_key_before_there_is_one() {
    let state = build_test_app_state(in_memory_pool().await, None);
    assert_eq!(shown_setup(&state).await.0, "/api/webhook/autobrr");
}

#[tokio::test]
async fn a_push_of_a_pack_with_the_seasons_before_is_skipped() {
    // The import would find `S01E01` and `S02E01` for the second season's
    // episode 1 and refuse the pack.
    const PACK: &str = "[Judas] Mob Psycho 100 (Seasons 1-2 + OVA + Specials) [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs] (Batch)";
    let (state, id, count) =
        pushed_app("Mob Psycho 100 II", "Mob Psycho 100 II", 13, "FINISHED").await;
    sqlx::query(
        "UPDATE series SET cumulative_prior_episodes = 12, cumulative_offset_source = 'rule' WHERE id = ?",
    )
    .bind(id)
    .execute(&state.db)
    .await
    .unwrap();
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(PACK, 'a')).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("skipped"), "body: {body}");
    assert!(body.contains("Holds earlier seasons too"), "body: {body}");
    assert_eq!(adds(&count), 0);

    // The first season's import leaves the later seasons' files.
    let (state, _, count) = pushed_app("Mob Psycho 100", "Mob Psycho 100", 12, "FINISHED").await;
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(PACK, 'b')).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
}

/// AniList has the season as two entries, and the pack names both alike. The
/// first can take it, so it does not matter that the second is the older row.
#[tokio::test]
async fn a_push_of_both_parts_is_grabbed_for_the_first_part() {
    use crate::services::anilist::RelatedEntry;
    const PACK: &str = "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]";
    const FIRST: (i64, &str, &str) = (
        146065,
        "Mushoku Tensei II: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation Season 2",
    );
    const SECOND: (i64, &str, &str) = (
        166873,
        "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
        "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
    );
    let (state, second, count) = pushed_app(SECOND.1, SECOND.2, 12, "FINISHED").await;
    let first = crate::test_support::seed_series(&state.db, FIRST.0, FIRST.1).await;
    for (id, own, other, relation, before) in [
        (second, SECOND, FIRST, "PREQUEL", 12),
        (first, FIRST, SECOND, "SEQUEL", 23),
    ] {
        sqlx::query(
            "UPDATE series SET anilist_id = ?, title_english = ?, format = 'TV', \
             status = 'FINISHED', episodes = 12, monitor_mode = 'all', \
             monitor_mode_manual_override = 1, cumulative_prior_episodes = ?, \
             cumulative_offset_source = 'rule' WHERE id = ?",
        )
        .bind(own.0)
        .bind(own.2)
        .bind(before)
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
        let detail = crate::services::anilist::AnimeDetail {
            relations: vec![RelatedEntry {
                id: other.0,
                id_mal: None,
                title_romaji: other.1.to_string(),
                title_english: other.2.to_string(),
                title_native: String::new(),
                cover_url: String::new(),
                format: "TV".to_string(),
                status: "FINISHED".to_string(),
                status_display: "Finished".to_string(),
                episodes: Some(12),
                relation_type: relation.to_string(),
                season_year: Some(2023),
                media_type: "ANIME".to_string(),
            }],
            ..crate::test_support::finished_detail(own.0, own.1, own.2, 12)
        };
        crate::models::metadata_cache::upsert(&state.db, id, own.0, None, &detail)
            .await
            .unwrap();
    }
    let client = AcceptingClient {
        adds: count.clone(),
        files: (1..=24)
            .map(|n| format!("Pack/[SubsPlease] Mushoku Tensei S2 - {n:02} (1080p).mkv"))
            .collect(),
        ..Default::default()
    };
    let state = build_test_app_state(state.db.clone(), Some(std::sync::Arc::new(client)));

    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(PACK, 'a')).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
    let taken_for: Vec<i64> = sqlx::query_scalar("SELECT series_id FROM grabbed_torrents")
        .fetch_all(&state.db)
        .await
        .unwrap();
    assert_eq!(taken_for, [first]);

    // The title says 1 to 24. Once the files are listed the first part's
    // own are left, and the import gives the rest to the second.
    let own: Vec<i32> = (1..=12).collect();
    let mut recorded = Vec::new();
    for _ in 0..200 {
        let row: String = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
            .fetch_one(&state.db)
            .await
            .unwrap();
        recorded = serde_json::from_str::<Vec<i32>>(&row).unwrap();
        if recorded == own {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(recorded, own);
}

/// Both shows match `Ranma1-2` alike. Told apart by the year or not at all,
/// whichever was added first.
#[tokio::test]
async fn a_push_two_shows_match_alike_is_not_grabbed_for_the_older_row() {
    use crate::services::anilist::RelatedEntry;
    const OF_1989: (i64, &str, &str, i32, i32) = (210, "Ranma 1/2", "Ranma ½", 18, 1989);
    const OF_2024: (i64, &str, &str, i32, i32) =
        (178533, "Ranma 1/2 (2024)", "Ranma1/2 (2024)", 12, 2024);
    const DATED: &str = "Ranma1-2.2024.S01.1080p.NF.WEB-DL.AAC2.0.H.264-VARYG";
    const UNDATED: &str = "Ranma1-2.S01.1080p.NF.WEB-DL.AAC2.0.H.264.MULTi-VARYG";
    for (older, newer) in [(OF_1989, OF_2024), (OF_2024, OF_1989)] {
        let (state, first_row, count) = pushed_app(older.1, older.2, older.3, "FINISHED").await;
        let second_row = crate::test_support::seed_series(&state.db, newer.0, newer.1).await;
        for (id, own, other) in [(first_row, older, newer), (second_row, newer, older)] {
            sqlx::query(
                "UPDATE series SET anilist_id = ?, title_english = ?, format = 'TV', \
                 status = 'FINISHED', episodes = ?, season_year = ?, end_year = ?, \
                 monitor_mode = 'all', monitor_mode_manual_override = 1 WHERE id = ?",
            )
            .bind(own.0)
            .bind(own.2)
            .bind(own.3)
            .bind(own.4)
            .bind(own.4)
            .bind(id)
            .execute(&state.db)
            .await
            .unwrap();
            let detail = crate::services::anilist::AnimeDetail {
                season_year: Some(own.4),
                end_year: Some(own.4),
                relations: vec![RelatedEntry {
                    id: other.0,
                    id_mal: None,
                    title_romaji: other.1.to_string(),
                    title_english: other.2.to_string(),
                    title_native: String::new(),
                    cover_url: String::new(),
                    format: "TV".to_string(),
                    status: "FINISHED".to_string(),
                    status_display: "Finished".to_string(),
                    episodes: Some(other.3),
                    relation_type: "ALTERNATIVE".to_string(),
                    season_year: Some(other.4),
                    media_type: "ANIME".to_string(),
                }],
                ..crate::test_support::finished_detail(own.0, own.1, own.2, own.3)
            };
            crate::models::metadata_cache::upsert(&state.db, id, own.0, None, &detail)
                .await
                .unwrap();
        }

        for (title, digit) in [(UNDATED, 'a'), (DATED, 'b')] {
            let (status, body) =
                post_payload(autobrr_webhook_router(state.clone()), &push(title, digit)).await;
            assert_eq!(status, StatusCode::OK, "body: {body}");
            assert_eq!(
                body.contains("grabbed"),
                title == DATED,
                "{title}, {} added first: {body}",
                older.1
            );
        }
        assert_eq!(adds(&count), 1);
        let taken_for: Vec<i64> = sqlx::query_scalar(
            "SELECT s.anilist_id FROM grabbed_torrents g JOIN series s ON s.id = g.series_id",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(taken_for, [OF_2024.0]);
    }
}

// ── The blocklist by title, and two pushes at once ──

/// A push with no hash and a link nothing answers at, so it goes on
/// without a hash.
fn hashless_push(title: &str) -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    format!(
        r#"{{"torrent_name": "{title}", "torrent_url": "http://127.0.0.1:{port}/a.torrent", "indexer": "nyaa"}}"#
    )
}

#[tokio::test]
async fn a_push_of_a_release_marked_failed_is_skipped_under_another_hash() {
    // Mark failed blocks a release for its series by title as well as by
    // hash, so the same release under another hash, or none, is refused.
    use crate::models::grabbed_torrents as gt;
    let (state, id, count) = pushed_app("ONE PIECE", "ONE PIECE", 1200, "RELEASING").await;
    let title = "[GroupA] One Piece - 1100 (1080p) [ABCDEF12].mkv";
    let failed = gt::record_grab(&state.db, &"a".repeat(40), title, id, &[1100], false)
        .await
        .unwrap()
        .unwrap();
    crate::test_support::mark_failed(&state.db, failed, "")
        .await
        .unwrap();

    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(title, 'b')).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("blocklisted"), "{body}");
    // No hash at all, and a link that can't be read.
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &hashless_push(title)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("blocklisted"), "{body}");
    assert_eq!(adds(&count), 0);

    // Another group's release of the episode is not the blocked one.
    let other = "[GroupB] One Piece - 1100 [1080p][ABCDEF34].mkv";
    let (status, body) =
        post_payload(autobrr_webhook_router(state.clone()), &push(other, 'c')).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("grabbed"), "{body}");
    assert_eq!(adds(&count), 1);
}

#[tokio::test]
async fn two_pushes_for_one_episode_at_once_are_one_grab() {
    // Two groups' releases of one episode pushed together: only one is
    // sent.
    let (state, _, count) = pushed_app("ONE PIECE", "ONE PIECE", 1200, "RELEASING").await;
    let first = push("[GroupA] One Piece - 1100 (1080p) [ABCDEF12].mkv", 'a');
    let second = push("[GroupB] One Piece - 1100 [1080p][ABCDEF34].mkv", 'b');
    let (one, two) = tokio::join!(
        post_payload(autobrr_webhook_router(state.clone()), &first),
        post_payload(autobrr_webhook_router(state.clone()), &second),
    );
    assert_eq!(adds(&count), 1, "{one:?}\n{two:?}");
    let bodies = [one.1, two.1];
    assert!(
        bodies.iter().any(|b| b.contains("grabbed for series"))
            && bodies.iter().any(|b| b.contains("skipped")),
        "{bodies:?}"
    );

    // Another episode pushed beside it is its own grab.
    let (state, _, count) = pushed_app("ONE PIECE", "ONE PIECE", 1200, "RELEASING").await;
    let other = push("[GroupB] One Piece - 1101 [1080p][ABCDEF34].mkv", 'b');
    tokio::join!(
        post_payload(autobrr_webhook_router(state.clone()), &first),
        post_payload(autobrr_webhook_router(state.clone()), &other),
    );
    assert_eq!(adds(&count), 2);
}

#[tokio::test]
async fn two_pushes_without_a_hash_at_once_are_one_grab() {
    // With no hash no row is written ahead of the client, so the second
    // push waits until the first is recorded.
    let (state, _, count) = pushed_app("ONE PIECE", "ONE PIECE", 1200, "RELEASING").await;
    let first = hashless_push("[GroupA] One Piece - 1100 (1080p) [ABCDEF12].mkv");
    let second = hashless_push("[GroupB] One Piece - 1100 [1080p][ABCDEF34].mkv");
    let (one, two) = tokio::join!(
        post_payload(autobrr_webhook_router(state.clone()), &first),
        post_payload(autobrr_webhook_router(state.clone()), &second),
    );
    assert_eq!(adds(&count), 1, "{one:?}\n{two:?}");
}

/// A season and its Part 2, both in the library: an episode downloading
/// for the one keeps neither the same number of the other out nor a
/// second release of itself in.
#[tokio::test]
async fn a_push_for_one_part_of_a_season_is_not_queued_by_the_other_part() {
    use crate::models::series::{SeriesCore, upsert};
    let (state, season, count) = pushed_app(
        "Mushoku Tensei II: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation Season 2",
        12,
        "FINISHED",
    )
    .await;
    let (part, _) = upsert(
        &state.db,
        SeriesCore {
            anilist_id: 166873,
            mal_id: None,
            title: "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
            title_romaji: "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
            title_english: "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2024),
            end_year: Some(2024),
        },
    )
    .await
    .unwrap();
    // TVDB counts Part 2 on in season 2.
    sqlx::query(
        "UPDATE series SET monitor_mode = 'all', monitor_mode_manual_override = 1, \
         cumulative_prior_episodes = 12, cumulative_offset_source = 'rule', \
         cumulative_offset_season = 2, cumulative_offset_season_prior = 12 WHERE id = ?",
    )
    .bind(part)
    .execute(&state.db)
    .await
    .unwrap();

    // Part 2's episode 7 first, then the season's. Episode 8 the other
    // way round, by the TVDB tags.
    let pushes = [
        (
            "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu Part 2 - 07 [1080p][HEVC][Multiple Subtitle]",
            Some((part, "[7]")),
        ),
        (
            "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu - 07 [1080p][HEVC][Multiple Subtitle]",
            Some((season, "[7]")),
        ),
        (
            "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu Part 2 - 07 [1080p][Multiple Subtitle]",
            None,
        ),
        (
            "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu - 07 [1080p][Multiple Subtitle]",
            None,
        ),
        (
            "Mushoku Tensei Jobless Reincarnation S02E08 The Fiance of Despair 1080p NF WEB-DL AAC2.0 H 264-VARYG",
            Some((season, "[8]")),
        ),
        (
            "Mushoku Tensei Jobless Reincarnation S02E20 Into the Labyrinth 1080p CR WEB-DL AAC2.0 H 264-VARYG",
            Some((part, "[8]")),
        ),
        (
            "Mushoku Tensei Jobless Reincarnation S02E20 Entering the Labyrinth 1080p AMZN WEB-DL DDP2.0 H 264-VARYG",
            None,
        ),
    ];
    let mut taken = 0;
    for ((title, wanted), digit) in pushes.into_iter().zip("1234567".chars()) {
        let (status, body) =
            post_payload(autobrr_webhook_router(state.clone()), &push(title, digit)).await;
        assert_eq!(status, StatusCode::OK, "{title}: {body}");
        let Some((series_id, episodes)) = wanted else {
            assert!(
                body.contains("Logical episode is already queued"),
                "{title}: {body}"
            );
            continue;
        };
        assert!(body.contains("grabbed for series"), "{title}: {body}");
        taken += 1;
        let row: (i64, String) = sqlx::query_as(
            "SELECT series_id, episode_numbers FROM grabbed_torrents ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!((row.0, row.1.as_str()), (series_id, episodes), "{title}");
    }
    assert_eq!(adds(&count), taken);
}

/// An announced sequel under its show's name, as Future Seasons adds it
/// (Future Episodes, every episode monitored), with the season before it
/// not in the library. The titles are that season's real weeklies, which
/// each fit the sequel's name and one of its episode numbers.
#[tokio::test]
async fn a_push_for_a_series_that_has_not_aired_is_skipped() {
    let (state, id, count) = pushed_app(
        "Kusuriya no Hitorigoto 3rd Season Part 2",
        "The Apothecary Diaries Season 3 Cour 2",
        12,
        "NOT_YET_RELEASED",
    )
    .await;
    sqlx::query("UPDATE series SET monitor_mode = 'future' WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
    let summary = crate::services::monitoring::recompute_series_monitoring(&state.db, id)
        .await
        .unwrap();
    assert_eq!(summary.monitored_count, 12);
    let answer = async |title: &str, digit: char| {
        let (status, body) =
            post_payload(autobrr_webhook_router(state.clone()), &push(title, digit)).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        body
    };
    for (title, digit) in [
        (
            "[ToonsHub] The Apothecary Diaries S03E09 1080p CR WEB-DL MULTi AAC2.0 H.264 (Kusuriya no Hitorigoto, Multi-Audio, Multi-Subs)",
            'a',
        ),
        (
            "[DKB] Kusuriya no Hitorigoto - S03E12 [1080p][END][HEVC x265 10bit][Multi-Subs][weekly]",
            'b',
        ),
        (
            "[Yameii] The Apothecary Diaries - S03E10 [English Dub] [CR WEB-DL 1080p H264 AAC] [FEFAD6E8] (Kusuriya no Hitorigoto Season 3 | S3)",
            'c',
        ),
    ] {
        let body = answer(title, digit).await;
        assert!(body.contains("Not aired yet"), "{title}: {body}");
    }
    assert_eq!(adds(&count), 0);
    assert!(grab_rows(&state.db).await.is_empty());

    // The premiere, with the status not refreshed yet.
    sqlx::query(
        "INSERT INTO episode_airings (series_id, episode, airing_at) \
         VALUES (?1, 1, unixepoch() - 60), (?1, 2, unixepoch() + 604740)",
    )
    .bind(id)
    .execute(&state.db)
    .await
    .unwrap();
    let body = answer(
        "[Group] Kusuriya no Hitorigoto 3rd Season Part 2 - 02 (1080p) [ABCD1234].mkv",
        'd',
    )
    .await;
    assert!(body.contains("Not aired yet"), "{body}");
    let body = answer(
        "[Group] Kusuriya no Hitorigoto 3rd Season Part 2 - 01 (1080p) [ABCD1234].mkv",
        'e',
    )
    .await;
    assert!(!body.contains("skipped"), "{body}");
    assert_eq!(adds(&count), 1);
}

#[tokio::test]
async fn a_push_tagged_season_zero_is_a_films_and_no_episode_of_an_ona_series() {
    let (state, id, count) = pushed_app(
        "Guimi Zhi Zhu: Xiaochou Pian",
        "Lord of Mysteries",
        13,
        "FINISHED",
    )
    .await;
    let shape = async |format: &str, episodes: i32| {
        sqlx::query("UPDATE series SET format = ?, episodes = ? WHERE id = ?")
            .bind(format)
            .bind(episodes)
            .bind(id)
            .execute(&state.db)
            .await
            .unwrap();
    };
    let special = "Lord of Mysteries S00E01 Lord of Mysteries Special City of Silver 1427p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Guimi Zhi Zhu Specials, Dual-Audio, Multi-Subs)";
    let pack = "Lord of Mysteries S00E18-E20 1440p CR WEB-DL H.264 E-AC-3 [MoodiSubs]";
    for format in ["ONA", "OVA"] {
        shape(format, 13).await;
        for title in [special, pack] {
            let (status, body) =
                post_payload(autobrr_webhook_router(state.clone()), &push(title, 'a')).await;
            assert_eq!(status, StatusCode::OK, "body: {body}");
            assert!(body.contains("skipped"), "{format} {title}: {body}");
        }
    }
    assert_eq!(adds(&count), 0);
    assert!(grab_rows(&state.db).await.is_empty());

    // The series' own episode is taken, and so is a film's `S00E01`.
    shape("ONA", 13).await;
    let (_, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "Lord of Mysteries S01E02 1080p CR WEB-DL AAC2.0 H.264-VARYG",
            'b',
        ),
    )
    .await;
    assert!(body.contains("grabbed"), "body: {body}");
    sqlx::query(
        "UPDATE series SET title = 'Mirai no Mirai', title_romaji = 'Mirai no Mirai', title_english = 'Mirai' WHERE id = ?",
    )
    .bind(id)
    .execute(&state.db)
    .await
    .unwrap();
    shape("MOVIE", 1).await;
    let (_, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "Mirai S00E01 Mirai 1080p CR WEB-DL AAC2.0 H.264-VARYG (Mirai no Mirai)",
            'c',
        ),
    )
    .await;
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 2);
}

/// The second film of a trilogy in the library, and a pack of all three
/// pushed for it. The push carries a magnet and the `.torrent` link.
#[tokio::test]
async fn a_pushed_trilogy_pack_brings_only_the_film_it_is_for() {
    let (state, id, count) = pushed_app(
        "Kizumonogatari II: Nekketsu-hen",
        "Kizumonogatari Part 2: Nekketsu",
        1,
        "FINISHED",
    )
    .await;
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', alternate_titles = 'Kizumonogatari' WHERE id = ?",
    )
    .bind(id)
    .execute(&state.db)
    .await
    .unwrap();
    let detail = crate::services::anilist::AnimeDetail {
        format: "MOVIE".to_string(),
        relations: vec![crate::services::anilist::RelatedEntry {
            id: 4241,
            id_mal: None,
            title_romaji: "Kizumonogatari I: Tekketsu-hen".to_string(),
            title_english: "Kizumonogatari Part 1: Tekketsu".to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "MOVIE".to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: Some(1),
            relation_type: "PREQUEL".to_string(),
            season_year: Some(2016),
            media_type: "ANIME".to_string(),
        }],
        ..crate::test_support::finished_detail(
            4242,
            "Kizumonogatari II: Nekketsu-hen",
            "Kizumonogatari Part 2: Nekketsu",
            1,
        )
    };
    crate::models::metadata_cache::upsert(&state.db, id, 4242, None, &detail)
        .await
        .unwrap();
    let narrowed = NarrowedAdd::default();
    let client = AcceptingClient {
        adds: count.clone(),
        files: (1..=3)
            .map(|n| format!("Kizumonogatari/Kizumonogatari - 0{n} [BD 1080p].mkv"))
            .collect(),
        narrowed: narrowed.clone(),
        ..Default::default()
    };
    let state = build_test_app_state(state.db.clone(), Some(std::sync::Arc::new(client)));

    let hash = "a".repeat(40);
    let link = "https://nyaa.example/download/1.torrent";
    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &format!(
            r#"{{"torrent_name": "[DB] Kizumonogatari (Complete Movie Pack) [10bit BD1080p][HEVC-x265]", "info_hash": "{hash}", "magnet_uri": "magnet:?xt=urn:btih:{hash}", "torrent_url": "{link}", "indexer": "nyaa"}}"#
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
    assert_eq!(
        *narrowed.lock().unwrap(),
        Some((link.to_string(), Some(vec![1])))
    );
}

/// A pushed pack is split over the library's seasons in it as soon as the
/// client lists its files, like one a search or the RSS sync grabbed.
#[tokio::test]
async fn a_pushed_pack_is_split_over_the_seasons_in_it() {
    let (state, id, count) = pushed_app(
        "JoJo no Kimyou na Bouken",
        "JoJo's Bizarre Adventure",
        26,
        "FINISHED",
    )
    .await;
    let detail = crate::services::anilist::AnimeDetail {
        relations: vec![crate::services::anilist::RelatedEntry {
            id: 802,
            id_mal: None,
            title_romaji: "JoJo no Kimyou na Bouken: Stardust Crusaders".to_string(),
            title_english: "JoJo's Bizarre Adventure: Stardust Crusaders".to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: Some(24),
            relation_type: "SEQUEL".to_string(),
            season_year: Some(2014),
            media_type: "ANIME".to_string(),
        }],
        ..crate::test_support::finished_detail(
            4242,
            "JoJo no Kimyou na Bouken",
            "JoJo's Bizarre Adventure",
            26,
        )
    };
    crate::models::metadata_cache::upsert(&state.db, id, 4242, None, &detail)
        .await
        .unwrap();
    crate::test_support::seed_series(&state.db, 802, "Stardust Crusaders").await;
    let file =
        |name: &str| format!("Pack/[Group] JoJo no Kimyou na Bouken - {name} [BD 1080p].mkv");
    let client = AcceptingClient {
        adds: count.clone(),
        files: vec![
            file("01"),
            file("02"),
            file("Stardust Crusaders - 01"),
            file("Stardust Crusaders - 02"),
        ],
        ..Default::default()
    };
    let state = build_test_app_state(state.db.clone(), Some(std::sync::Arc::new(client)));

    let pack = push(
        "[Group] JoJo no Kimyou na Bouken (01-26) (BD 1080p) [Batch]",
        'a',
    );
    let (_, body) = post_payload(autobrr_webhook_router(state.clone()), &pack).await;
    assert!(body.contains("grabbed"), "body: {body}");
    let grab: i64 = sqlx::query_scalar("SELECT id FROM grabbed_torrents")
        .fetch_one(&state.db)
        .await
        .unwrap();

    let mut routes = Vec::new();
    for _ in 0..200 {
        routes = crate::models::grabbed_torrents::get_series_routes(&state.db, grab)
            .await
            .unwrap();
        if !routes.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let other = routes.iter().find(|r| r.series_id != id);
    assert_eq!(
        other.map(|r| r.file_indices.as_slice()),
        Some(&[2, 3][..]),
        "{routes:?}"
    );
}

#[tokio::test]
async fn a_push_too_small_for_an_episode_is_skipped() {
    let (state, id, count) = pushed_app("One Piece", "One Piece", 1000, "RELEASING").await;
    let detail = crate::test_support::finished_detail(4242, "One Piece", "One Piece", 1000);
    crate::models::metadata_cache::upsert(&state.db, id, 4242, None, &detail)
        .await
        .unwrap();
    let sized = |bytes: u64, digit| {
        push("[CCS-PV] One Piece 492(720p)[25B4E223]", digit).replacen(
            '{',
            &format!(r#"{{"size_bytes": {bytes}, "#),
            1,
        )
    };
    for (bytes, digit, answer, sent) in [
        (5 << 20, 'a', "Too small to hold an episode", 0),
        (300 << 20, 'b', "grabbed", 1),
    ] {
        let (status, body) =
            post_payload(autobrr_webhook_router(state.clone()), &sized(bytes, digit)).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert!(body.contains(answer), "body: {body}");
        assert_eq!(adds(&count), sent);
    }
}

/// Real posts of Nyaa's English-translated category. A download with no
/// video in it would hold the film's place until its import gives up.
#[tokio::test]
async fn a_pushed_subtitle_file_or_archive_is_skipped() {
    let (state, id, count) = pushed_app(
        "Kizumonogatari II: Nekketsu-hen",
        "Kizumonogatari Part 2: Nekketsu",
        1,
        "FINISHED",
    )
    .await;
    sqlx::query("UPDATE series SET format = 'MOVIE' WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await
        .unwrap();
    let (status, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push(
            "[KizuSubs] Kizumonogatari II: Nekketsu-hen Subtitles.ass",
            'a',
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert!(body.contains("not a video"), "body: {body}");
    assert_eq!(adds(&count), 0);

    let (_, body) = post_payload(
        autobrr_webhook_router(state.clone()),
        &push("[RH] Kizumonogatari II Nekketsu-hen [B65692B0].mkv", 'b'),
    )
    .await;
    assert!(body.contains("grabbed"), "body: {body}");
    assert_eq!(adds(&count), 1);
}
