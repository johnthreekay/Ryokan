//! `/parse` (cross-seed, qui) and `/release/push` (autobrr).

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::handlers::arr_queue::test_client::QueueClient;
use crate::services::anibridge;
use crate::test_support::{
    ask_shim, build_test_app_state, count_grabs_for_series, in_memory_pool, seed_series,
    seed_sonarr_enabled, sonarr_router,
};

const KEY: &str = "test-sonarr-key-01234567";
const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";

/// A monitored show of 12 episodes and a client that takes everything.
async fn app_with(title: &str) -> (axum::Router, SqlitePool, i64) {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let show = seed_series(&db, 100, title).await;
    sqlx::query(
        "UPDATE series SET episodes = 12, format = 'TV', status = 'FINISHED', \
         monitor_mode = 'all', monitor_mode_manual_override = 1, \
         tvdb_id = 4242, tvdb_season = 2 WHERE id = ?",
    )
    .bind(show)
    .execute(&db)
    .await
    .unwrap();
    let client = QueueClient {
        items: Some(Vec::new()),
        protocol: "torrent",
        hangs: false,
    };
    let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
    (sonarr_router(state), db, show)
}

async fn parse(app: &axum::Router, title: &str) -> Value {
    let uri = format!("/api/v3/parse?title={}", urlencoding::encode(title));
    let (status, _, body) = ask_shim(app, KEY, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "{title}: {body}");
    body
}

#[tokio::test]
async fn a_title_is_answered_with_the_shows_ids_and_its_episodes() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(100, 4242, 2, Some(0))]).await;
    let (app, _, show) = app_with("Test Show").await;

    let one = parse(&app, "[Group] Test Show - 03 [1080p]").await;
    assert_eq!(one["series"]["id"], show);
    assert_eq!(one["series"]["tvdbId"], 4242);
    assert_eq!(one["episodes"][0]["seasonNumber"], 2);
    assert_eq!(one["episodes"][0]["episodeNumber"], 3);
    assert_eq!(one["parsedEpisodeInfo"]["episodeNumbers"], json!([3]));
    assert_eq!(one["parsedEpisodeInfo"]["releaseGroup"], "Group");

    // cross-seed asks with the name alone, and with this tag behind it.
    for title in [
        "Test Show",
        "Test Show S00E00",
        "[Group] Test Show [BD 1080p]",
    ] {
        let whole = parse(&app, title).await;
        assert_eq!(whole["series"]["id"], show, "{title}: {whole}");
    }

    let other = parse(&app, "[Group] Another Name - 03 [1080p]").await;
    assert!(other.get("series").is_none(), "{other}");
    assert_eq!(other["episodes"], json!([]));

    let (status, _, _) = ask_shim(&app, KEY, "GET", "/api/v3/parse?title=", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    anibridge::clear_cache_for_tests().await;
}

async fn push(app: &axum::Router, body: Value) -> (StatusCode, Value) {
    let (status, _, answer) = ask_shim(app, KEY, "POST", "/api/v3/release/push", Some(body)).await;
    (status, answer)
}

#[tokio::test]
async fn autobrrs_sonarr_action_grabs_a_release() {
    let (app, db, show) = app_with("Test Show").await;
    // Its request as `runSonarr` writes it.
    let release = |title: &str, magnet: &str| {
        json!({
            "title": title,
            "infoUrl": "https://nyaa.si/view/1",
            "downloadUrl": "",
            "magnetUrl": magnet,
            "size": 1_400_000_000_u64,
            "indexer": "nyaa",
            "downloadProtocol": "torrent",
            "protocol": "torrent",
            "publishDate": "2026-12-23T10:00:00Z",
            "indexerFlags": 1,
        })
    };
    let title = "[Group] Test Show - 03 [1080p]";
    let (status, answer) = push(&app, release(title, MAGNET)).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer[0]["approved"], true, "{answer}");
    assert_eq!(answer[0]["rejected"], false);
    assert_eq!(answer[0]["rejections"], json!([]));
    assert_eq!(count_grabs_for_series(&db, show).await, 1);

    // The same one again, and one of a show nobody follows.
    for title in [title, "[Group] Another Name - 03 [1080p]"] {
        let (status, answer) = push(&app, release(title, MAGNET)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer[0]["approved"], false, "{answer}");
        assert_eq!(answer[0]["rejected"], true);
        assert!(answer[0]["rejections"][0].is_string(), "{answer}");
    }
    assert_eq!(count_grabs_for_series(&db, show).await, 1);

    // autobrr reads a 400 as a list of what is wrong.
    let (status, answer) = push(&app, release(title, "")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(answer[0]["errorMessage"].is_string(), "{answer}");
}

#[tokio::test]
async fn a_push_needs_the_shims_key() {
    let (app, db, show) = app_with("Test Show").await;
    let body = json!({"title": "[Group] Test Show - 03", "magnetUrl": MAGNET, "indexer": "nyaa"});
    let answer = ask_shim(&app, "wrong", "POST", "/api/v3/release/push", Some(body)).await;
    assert_eq!(answer.0, StatusCode::UNAUTHORIZED);
    assert_eq!(count_grabs_for_series(&db, show).await, 0);
}
