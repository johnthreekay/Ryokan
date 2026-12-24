//! The routes Homepage, Homarr and Home Assistant read.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::handlers::arr_queue::test_client::{QueueClient, item};
use crate::models::episode_airings::{self, EpisodeAiring};
use crate::services::download_client::DownloadItemState;
use crate::services::{anibridge, datetime};
use crate::test_support::{
    ask_shim, build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series,
    seed_sonarr_enabled, sonarr_router,
};

const KEY: &str = "test-sonarr-key-01234567";
const HOUR: i64 = 3600;

async fn get(app: &axum::Router, uri: &str) -> Value {
    let (status, _, body) = ask_shim(app, KEY, "GET", uri, None).await;
    assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
    body
}

/// A monitored show with an episode an hour ago and one in an hour.
async fn seed_airing(db: &sqlx::SqlitePool, anilist_id: i64, title: &str, mode: &str) -> i64 {
    let id = seed_series(db, anilist_id, title).await;
    sqlx::query(
        "UPDATE series SET episodes = 2, format = 'TV', status = 'RELEASING', tvdb_id = 4242, tvdb_season = 1, \
         monitor_mode = ?, cover_url = 'https://img.example/cover.jpg' WHERE id = ?",
    )
    .bind(mode)
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    let now = datetime::now_unix();
    let slot = |episode, airing_at| EpisodeAiring {
        series_id: id,
        episode,
        airing_at,
        duration_minutes: 24,
    };
    let slots = [slot(1, now - HOUR), slot(2, now + HOUR)];
    episode_airings::upsert_for_series(db, id, &slots)
        .await
        .unwrap();
    if mode != "none" {
        for episode in [1, 2] {
            crate::models::monitoring::set_episode_monitored(db, id, episode, true)
                .await
                .unwrap();
        }
    }
    id
}

fn instant(unix: i64) -> String {
    datetime::rfc3339(datetime::from_unix(unix).unwrap())
}

#[tokio::test]
async fn the_calendar_lists_what_airs_between_two_days() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(100, 4242, 1, Some(12))]).await;
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let show = seed_airing(&db, 100, "Show", "all").await;
    seed_airing(&db, 200, "Left alone", "none").await;
    let app = sonarr_router(build_test_app_state(db, None));
    let now = datetime::now_unix();
    let days = format!(
        "start={}&end={}",
        instant(now - 2 * HOUR),
        instant(now + 2 * HOUR)
    );

    let listed = get(&app, &format!("/api/v3/calendar?{days}")).await;
    let numbers: Vec<_> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["seriesId"].clone(), e["episodeNumber"].clone()))
        .collect();
    assert_eq!(
        numbers,
        [(json!(show), json!(13)), (json!(show), json!(14))]
    );
    assert_eq!(listed[1]["airDateUtc"], instant(now + HOUR));
    assert!(listed[0].get("series").is_none());

    let uri = format!("/api/v3/calendar?{days}&unmonitored=true&includeSeries=true");
    let all = get(&app, &uri).await;
    assert_eq!(all.as_array().unwrap().len(), 4, "{all}");
    let series = all
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["seriesId"] == show)
        .map(|e| &e["series"])
        .unwrap();
    assert_eq!(series["title"], "Show");
    // Homepage links `{url}/series/{titleSlug}`, which is Ryokan's own page.
    assert_eq!(series["titleSlug"], show.to_string());
    assert_eq!(
        series["images"][0]["remoteUrl"],
        "https://img.example/cover.jpg"
    );

    let later = format!(
        "start={}&end={}",
        instant(now + 10 * HOUR),
        instant(now + 20 * HOUR)
    );
    let none = get(&app, &format!("/api/v3/calendar?{later}")).await;
    assert_eq!(none, json!([]));
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn missing_is_what_aired_and_is_wanted() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let show = seed_airing(&db, 100, "Show", "all").await;
    seed_airing(&db, 200, "Left alone", "none").await;
    let app = sonarr_router(build_test_app_state(db, None));

    let missing = get(
        &app,
        "/api/v3/wanted/missing?page=1&pageSize=1&includeSeries=true",
    )
    .await;
    assert_eq!(missing["totalRecords"], 1, "{missing}");
    assert_eq!(missing["records"][0]["seriesId"], show);
    assert_eq!(missing["records"][0]["episodeNumber"], 1);
    assert_eq!(missing["records"][0]["series"]["title"], "Show");
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn the_dashboards_queue_counts_a_download_once() {
    // Two rows of one TVDB show. Seerr gets the download under both, which
    // a count of what is downloading would add up.
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(200, 4242, 1, Some(12))]).await;
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let first = seed_series(&db, 100, "Show").await;
    let second = seed_series(&db, 200, "Show Part 2").await;
    sqlx::query("UPDATE series SET tvdb_id = 4242, tvdb_season = 1")
        .execute(&db)
        .await
        .unwrap();
    let hash = "0123456789abcdef0123456789abcdef01234567";
    seed_grabbed_torrent(&db, second, hash, "[Group] Show Part 2 - 03", &[3]).await;
    let mut downloading = item(hash, "Show", 0.5, DownloadItemState::Downloading);
    downloading.content_path = "/downloads/Show".to_string();
    let client = QueueClient {
        items: Some(vec![downloading]),
        protocol: "torrent",
        hangs: false,
    };
    let app = sonarr_router(build_test_app_state(db, Some(Arc::new(client))));

    let seerr = get(&app, "/api/v3/queue?includeEpisode=true").await;
    assert_eq!(seerr["records"].as_array().unwrap().len(), 2);

    let paged = get(
        &app,
        "/api/v3/queue?page=1&pageSize=50&includeSeries=true&includeEpisode=true",
    )
    .await;
    assert_eq!(paged["totalRecords"], 1);
    assert_eq!(paged["records"].as_array().unwrap().len(), 1);
    let record = &paged["records"][0];
    assert_eq!(record["series"]["title"], "Show Part 2");
    assert_eq!(record["episode"]["title"], "Episode 3");
    assert_eq!(record["episodeId"], second * 10_000 + 3);
    // Unpackerr looks for archives there.
    assert_eq!(record["outputPath"], "/downloads/Show");

    let details = get(&app, "/api/v3/queue/details?includeEpisode=true").await;
    assert_eq!(details.as_array().unwrap().len(), 1, "{details}");
    assert_eq!(details[0]["seriesId"], second);
    let of_first = get(&app, &format!("/api/v3/queue/details?seriesId={first}")).await;
    assert_eq!(of_first, json!([]));
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn the_librarys_disk_is_measured() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_string_lossy().into_owned();
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    assert_eq!(get(&app, "/api/v3/diskspace").await, json!([]));
    sqlx::query("UPDATE config SET media_root = ?")
        .bind(&path)
        .execute(&db)
        .await
        .unwrap();
    let disks = get(&app, "/api/v3/diskspace").await;
    assert_eq!(disks[0]["path"], path);
    let bytes = |name: &str| disks[0][name].as_u64().unwrap();
    assert!(bytes("totalSpace") >= bytes("freeSpace") && bytes("totalSpace") > 0);
    assert!(get(&app, "/api/v3/command").await.is_array());
}
