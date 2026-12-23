//! `/parse` (cross-seed, qui).

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::handlers::arr_queue::test_client::QueueClient;
use crate::services::anibridge;
use crate::test_support::{
    ask_shim, build_test_app_state, in_memory_pool, seed_series, seed_sonarr_enabled, sonarr_router,
};

const KEY: &str = "test-sonarr-key-01234567";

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
