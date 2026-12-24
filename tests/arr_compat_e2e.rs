//! The Sonarr/Radarr shims' `POST /series` and `POST /movie`, the path
//! Seerr hits most, with TVDB/TMDB ids mapped through anibridge. The rest
//! of the shim surface is tested inline under
//! `handlers/{sonarr,radarr}_compat/tests/`.
//!
//! anibridge is seeded with `anibridge::seed_external_mappings_for_tests`
//! (no network), and AniList points at a wiremock via
//! `RYOKAN_ANILIST_API_BASE`. Tests here serialize on `ENV_LOCK`.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ryokan::models::series;
use ryokan::services::anibridge;
use ryokan::services::anilist;
use ryokan::test_support::{
    build_test_app_state, in_memory_pool, radarr_router, seed_radarr_enabled, seed_series,
    seed_sonarr_enabled, sonarr_router,
};
use serde_json::json;
use sqlx::SqlitePool;
use std::sync::LazyLock;
use tokio::sync::Mutex;
use tower::ServiceExt;
use wiremock::matchers::{body_string_contains, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SONARR_KEY: &str = "test-sonarr-key-arr-e2e-1";
const RADARR_KEY: &str = "test-radarr-key-arr-e2e-1";

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Sends every provider request of this process to `mock`. The variables
/// are never removed: an add starts a background metadata fetch, and one
/// outliving its test must hit a dead mock, not the real providers.
fn point_providers_at(mock: &MockServer) {
    // SAFETY: ENV_LOCK serializes env access within this binary, and each
    // `tests/*.rs` file is its own process.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }
}

/// AL Media-detail response: MOVIE, `episodes: 1`, no relations, so the
/// background metadata fetch doesn't fan out to more queries.
fn media_detail_response(id: i64, title: &str) -> serde_json::Value {
    json!({
        "data": {
            "Media": {
                "id": id,
                "idMal": null,
                "title": {
                    "romaji": title,
                    "english": title,
                    "native": title,
                },
                "synonyms": [],
                "coverImage": {
                    "large": "https://example/cover.jpg",
                    "extraLarge": "https://example/cover-xl.jpg",
                },
                "bannerImage": "https://example/banner.jpg",
                "format": "MOVIE",
                "status": "FINISHED",
                "episodes": 1,
                "duration": 120,
                "season": null,
                "seasonYear": 2022,
                "endDate": { "year": 2022 },
                "description": "Wiremock fixture.",
                "genres": [],
                "averageScore": null,
                "nextAiringEpisode": null,
                "streamingEpisodes": [],
                "relations": { "edges": [] }
            }
        }
    })
}

async fn seed_sonarr_state(db: &SqlitePool) {
    seed_sonarr_enabled(db, SONARR_KEY).await;
}

async fn seed_radarr_state(db: &SqlitePool) {
    seed_radarr_enabled(db, RADARR_KEY).await;
}

async fn post_json(
    app: axum::Router,
    uri: &str,
    api_key: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("x-api-key", api_key)
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let parsed = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, parsed)
}

// ─── Sonarr add_series ──────────────────────────────────────────────

#[tokio::test]
async fn sonarr_add_series_creates_db_row_and_returns_payload() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;

    // Seed anibridge: TVDB 4242 season 1 → AL 88888, the season the
    // request below monitors.
    anibridge::seed_external_mappings_for_tests(
        &[(4242, 1, Some(88888), None)],
        &[(4242, 1, Some(88888), None)],
    )
    .await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(media_detail_response(88888, "Seerr Add")),
        )
        .mount(&mock)
        .await;

    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let app = sonarr_router(state);

    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 4242,
            "title": "Seerr Add",
            "seasons": [{"seasonNumber": 1, "monitored": true}],
            "monitored": true,
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["title"], "Seerr Add");
    assert_eq!(body["seriesType"], "anime");

    let row = series::get_by_anilist_id(&db, 88888)
        .await
        .unwrap()
        .expect("series row should exist after add_series");
    assert_eq!(row.title_english, "Seerr Add");
    assert_eq!(row.format, "MOVIE");
    // seasons[0].monitored=true gives "all".
    assert_eq!(row.monitor_mode, "all");

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn sonarr_add_series_returns_400_when_no_mapping_and_no_title() {
    let _gate = ENV_LOCK.lock().await;
    anibridge::clear_cache_for_tests().await;
    // No mappings sends the add to the title search, and an empty title
    // is a 400 before any AL call.
    anibridge::seed_external_mappings_for_tests(&[], &[]).await;

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);

    let (status, _body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 9999,
            "title": "",
            "seasons": [],
        }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);

    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn sonarr_add_series_pins_monitor_mode_to_none_when_seerr_unmonitors() {
    // `seasons: [{monitored: false}]` adds without monitoring
    // (MonitorMode::None).
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(
        &[(5555, 1, Some(77777), None)],
        &[(5555, 1, Some(77777), None)],
    )
    .await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(media_detail_response(77777, "Unmonitored Add")),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let app = sonarr_router(state);

    let (status, _body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 5555,
            "title": "Unmonitored Add",
            "seasons": [{"seasonNumber": 1, "monitored": false}],
            "monitored": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let row = series::get_by_anilist_id(&db, 77777)
        .await
        .unwrap()
        .expect("series row");
    assert_eq!(row.monitor_mode, "none");

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

async fn get_json(app: axum::Router, uri: &str, api_key: &str) -> serde_json::Value {
    let req = Request::builder()
        .uri(uri)
        .header("x-api-key", api_key)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn sonarr_series_report_the_tvdb_id_seerr_resolves_them_by() {
    // Seerr's Sonarr scan resolves every listed series by `tvdbId` and
    // asks `GET /series?tvdbId=` before declining a request whose show it
    // didn't see. A wrong id or an ignored filter declines every request.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(
        &[(4242, 2, Some(88888), None)],
        &[(9191, 1, Some(88888), None)],
    )
    .await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(media_detail_response(88888, "Seerr Add")),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, added) = post_json(
        app.clone(),
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 4242,
            "title": "Seerr Add",
            "seasons": [{"seasonNumber": 2, "monitored": true}],
            "monitored": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added["tvdbId"], 4242);

    let listed = get_json(app.clone(), "/api/v3/series", SONARR_KEY).await;
    assert_eq!(listed[0]["tvdbId"], 4242, "the TVDB id, never the TMDB one");
    assert_eq!(listed[0]["tmdbId"], 9191);
    assert_eq!(
        listed[0]["seasons"][0]["seasonNumber"], 2,
        "the TVDB season"
    );
    let hit = get_json(app.clone(), "/api/v3/series?tvdbId=4242", SONARR_KEY).await;
    assert_eq!(hit.as_array().unwrap().len(), 1);
    let miss = get_json(app, "/api/v3/series?tvdbId=9191", SONARR_KEY).await;
    assert_eq!(
        miss.as_array().unwrap().len(),
        0,
        "a TMDB id is not a TVDB id"
    );

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_series_added_in_ryokan_reports_its_mapped_tvdb_id() {
    let _gate = ENV_LOCK.lock().await;
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(
        &[(4242, 1, Some(88888), None)],
        &[(9191, 1, Some(88888), None)],
    )
    .await;
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 88888,
            mal_id: None,
            title: "Added Here",
            title_romaji: "Added Here",
            title_english: "Added Here",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2024),
            end_year: None,
        },
    )
    .await
    .unwrap();
    let app = sonarr_router(build_test_app_state(db, None));
    let listed = get_json(app, "/api/v3/series", SONARR_KEY).await;
    assert_eq!(listed[0]["tvdbId"], 4242);
    assert_eq!(listed[0]["tmdbId"], 9191);
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_tvdb_id_that_only_matches_some_animes_tmdb_id_is_not_that_anime() {
    // An unmapped TVDB id is never read as a TMDB id, which could add an
    // unrelated anime.
    let _gate = ENV_LOCK.lock().await;
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(&[], &[(7070, 1, Some(55555), None)]).await;
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));

    let found = get_json(
        app.clone(),
        "/api/v3/series/lookup?term=tvdb:7070",
        SONARR_KEY,
    )
    .await;
    assert_eq!(found[0]["title"], "TVDB:7070", "the unmapped stub");
    let (status, _) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({"tvdbId": 7070, "title": "", "seasons": []}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "no mapping and no title");
    assert!(
        series::get_by_anilist_id(&db, 55555)
            .await
            .unwrap()
            .is_none()
    );
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_show_the_mappings_lack_keeps_the_tvdb_id_seerr_added_it_under() {
    // No mapping: the add finds the series by title and stores the TVDB
    // id Seerr sent, the only one it can report. Reported as 0, Seerr
    // declines the request on its scan.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(&[], &[]).await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "Page": { "media": [{
                "id": 33333,
                "idMal": null,
                "title": { "romaji": "Unmapped Show", "english": "Unmapped Show", "native": "" },
                "coverImage": { "large": "https://example/cover.jpg" },
                "format": "TV",
                "status": "FINISHED",
                "episodes": 12,
                "seasonYear": 2024,
                "averageScore": 80,
            }] } }
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(media_detail_response(33333, "Unmapped Show")),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db, None));
    let (status, body) = post_json(
        app.clone(),
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 818181,
            "title": "Unmapped Show",
            "seasons": [{"seasonNumber": 3, "monitored": true}],
            "monitored": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let found = get_json(app, "/api/v3/series?tvdbId=818181", SONARR_KEY).await;
    assert_eq!(found.as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found[0]["seasons"][0]["seasonNumber"], 3);

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_specials_entry_is_season_zero_of_its_show() {
    // TVDB files OVAs and minis under season 0 (Specials), which Seerr
    // ignores. Reported as season 1, an OVA on disk would mark the parent
    // show's season 1 Available. Season 0 is no catch-all either: a
    // request for an unmapped season must not add the OVA.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(
        &[(4242, 1, Some(61001), None), (4242, 0, Some(61002), None)],
        &[],
    )
    .await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(media_detail_response(61001, "The Show")),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 61002,
            mal_id: None,
            title: "The Show OVA",
            title_romaji: "The Show OVA",
            title_english: "The Show OVA",
            title_native: "",
            cover_url: "",
            format: "OVA",
            status: "FINISHED",
            episodes: Some(2),
            season_year: Some(2024),
            end_year: None,
        },
    )
    .await
    .unwrap();
    let app = sonarr_router(build_test_app_state(db, None));

    let listed = get_json(app.clone(), "/api/v3/series", SONARR_KEY).await;
    assert_eq!(listed[0]["tvdbId"], 4242);
    assert_eq!(listed[0]["seasons"][0]["seasonNumber"], 0, "{listed}");
    assert_eq!(listed[0]["statistics"]["seasonCount"], 0);

    let found = get_json(
        app.clone(),
        "/api/v3/series/lookup?term=tvdb:4242",
        SONARR_KEY,
    )
    .await;
    let seasons: Vec<i64> = found[0]["seasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["seasonNumber"].as_i64().unwrap())
        .collect();
    assert_eq!(seasons, vec![0, 1], "{found}");
    assert_eq!(found[0]["statistics"]["seasonCount"], 1);

    // Season 3 isn't mapped: no Specials stand-in, so with no title to
    // search by the add is refused.
    let (status, _) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 4242,
            "title": "",
            "seasons": [{"seasonNumber": 3, "monitored": true}],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

/// Answers every `Media(id: N)` detail query with entry N itself, so a
/// fan-out that fetches the wrong entries leaves the wrong rows behind
/// (a fixed body would collapse them all onto one id).
async fn mock_anilist_detail_by_id() -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let id = body["variables"]["id"].as_i64().unwrap_or(0);
            ResponseTemplate::new(200)
                .set_body_json(media_detail_response(id, &format!("Fan Show {id}")))
        })
        .mount(&mock)
        .await;
    mock
}

/// Any MAL id is a special of one episode.
async fn mount_mal_shorts(mock: &MockServer) {
    Mock::given(method("GET"))
        .and(path_regex(r"^/anime/\d+/full$"))
        .respond_with(|req: &wiremock::Request| {
            let id = req.url.path().split('/').nth(2).unwrap_or_default();
            ResponseTemplate::new(200).set_body_json(json!({"data": {
                "mal_id": id.parse::<i64>().unwrap_or(0),
                "title": format!("Fan Short {id}"),
                "type": "Special",
                "status": "Finished Airing",
                "episodes": 1,
            }}))
        })
        .mount(mock)
        .await;
}

async fn tracked_anilist_ids(db: &SqlitePool) -> Vec<i64> {
    sqlx::query_scalar("SELECT anilist_id FROM series ORDER BY anilist_id")
        .fetch_all(db)
        .await
        .unwrap()
}

/// TVDB show 4300: two regular seasons and a Specials entry.
async fn seed_show_with_specials() {
    anibridge::seed_external_mappings_for_tests(
        &[
            (4300, 1, Some(63001), None),
            (4300, 2, Some(63002), None),
            (4300, 0, Some(63003), None),
        ],
        &[],
    )
    .await;
}

#[tokio::test]
async fn a_specials_only_request_adds_the_specials_and_nothing_else() {
    // Seerr's "Specials" request monitors season 0 alone. Read as "no
    // season", it would add and monitor every entry of the show.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    seed_show_with_specials().await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 4300,
            "title": "Fan Show",
            "seasons": [
                {"seasonNumber": 0, "monitored": true},
                {"seasonNumber": 1, "monitored": false},
                {"seasonNumber": 2, "monitored": false},
            ],
            "monitored": true,
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tracked_anilist_ids(&db).await, vec![63003]);
    let row = series::get_by_anilist_id(&db, 63003)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.monitor_mode, "all");
    assert_eq!(
        series::tvdb_ids(&db, row.id).await.unwrap(),
        Some((4300, 0)),
        "stored as the show's season 0"
    );

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_specials_only_request_adds_the_specials_only_mal_lists() {
    // Tensei Shitara Slime Datta Ken's real mappings: nine entries under
    // Specials, five of them shorts AniList has no entry for.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_mappings_for_tests(include_str!("fixtures/anibridge_records.json")).await;
    let mock = mock_anilist_detail_by_id().await;
    mount_mal_shorts(&mock).await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        seerr_request(352408, &[0]),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        tracked_anilist_ids(&db).await,
        vec![
            -59493, -58592, -49318, -45753, -39607, 106509, 108511, 139498, 161802
        ]
    );
    let short = series::get_by_mal_id(&db, 58592).await.unwrap().unwrap();
    assert_eq!(short.monitor_mode, "all");
    assert_eq!(
        series::tvdb_ids(&db, short.id).await.unwrap(),
        Some((352408, 0))
    );

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_request_naming_no_season_adds_the_seasons_without_the_specials() {
    // With no `seasons` at all the add takes the show's regular seasons,
    // not the Specials.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    seed_show_with_specials().await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({ "tvdbId": 4300, "title": "Fan Show" }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tracked_anilist_ids(&db).await, vec![63001, 63002]);

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

/// What Seerr 3.5 posts for a request: every season of the show, the
/// requested ones monitored.
fn seerr_request(tvdb_id: i64, monitored_seasons: &[i32]) -> serde_json::Value {
    let last = monitored_seasons.iter().copied().max().unwrap_or(0).max(2);
    let seasons: Vec<serde_json::Value> = (0..=last)
        .map(|n| json!({"seasonNumber": n, "monitored": monitored_seasons.contains(&n)}))
        .collect();
    json!({
        "tvdbId": tvdb_id,
        "title": "Fan Show",
        "monitored": true,
        "seasons": seasons,
        "addOptions": {"searchForMissingEpisodes": false},
    })
}

#[tokio::test]
async fn a_request_for_one_season_leaves_the_shows_other_seasons_alone() {
    // Jujutsu Kaisen's real mappings: one TMDB season names all three
    // entries beside TVDB's three seasons. Season 1 is in the library, set
    // to None. A request for season 2 adds that one and changes nothing
    // else.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_mappings_for_tests(include_str!("fixtures/anibridge_records.json")).await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let (first_season, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 113415,
            mal_id: Some(40748),
            title: "Jujutsu Kaisen",
            title_romaji: "Jujutsu Kaisen",
            title_english: "Jujutsu Kaisen",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(24),
            season_year: Some(2020),
            end_year: Some(2021),
        },
    )
    .await
    .unwrap();
    ryokan::services::monitoring::apply_monitor_mode(
        &db,
        first_season,
        ryokan::models::monitoring::MonitorMode::None,
    )
    .await
    .unwrap();

    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        seerr_request(377543, &[2]),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tracked_anilist_ids(&db).await, vec![113415, 145064]);
    assert_eq!(body["seasons"][0]["seasonNumber"], 2, "{body}");
    let first = series::get_by_id(&db, first_season).await.unwrap().unwrap();
    assert_eq!(first.monitor_mode, "none");
    assert_eq!(series::tvdb_ids(&db, first_season).await.unwrap(), None);
    let second = series::get_by_anilist_id(&db, 145064)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.monitor_mode, "all");
    assert_eq!(
        series::tvdb_ids(&db, second.id).await.unwrap(),
        Some((377543, 2))
    );

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_request_for_several_seasons_adds_and_monitors_each() {
    // Seerr sends one POST for a request of several seasons, each
    // monitored. Every one is added, not just the highest, or the rest
    // stay Processing in Seerr for good.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    seed_show_with_specials().await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        seerr_request(4300, &[1, 2]),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tracked_anilist_ids(&db).await, vec![63001, 63002]);
    for (anilist_id, season) in [(63001, 1), (63002, 2)] {
        let row = series::get_by_anilist_id(&db, anilist_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.monitor_mode, "all", "{anilist_id}");
        assert!(
            row.monitor_mode_manual_override,
            "a request is a choice the watch-list sync leaves alone"
        );
        assert_eq!(
            series::tvdb_ids(&db, row.id).await.unwrap(),
            Some((4300, season)),
            "each entry under its own season"
        );
    }
    // Seerr is answered with the earliest entry.
    assert_eq!(body["title"], "Fan Show 63001");

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

/// Seerr gives a request 10 seconds. What it asked for is added and
/// monitored all the same, each series with its row, and a Retry changes
/// nothing of it.
#[tokio::test]
async fn a_request_seerr_gave_up_on_is_finished() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    seed_show_with_specials().await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let id = body["variables"]["id"].as_i64().unwrap_or(0);
            let slow = if id == 63002 { 1500 } else { 0 };
            ResponseTemplate::new(200)
                .set_body_json(media_detail_response(id, &format!("Fan Show {id}")))
                .set_delay(std::time::Duration::from_millis(slow))
        })
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let mode = async |anilist_id: i64| {
        let row = series::get_by_anilist_id(&db, anilist_id).await.unwrap();
        row.map(|row| row.monitor_mode)
    };
    let monitored = async |anilist_id: i64| {
        for _ in 0..200 {
            if mode(anilist_id).await.as_deref() == Some("all") {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    };

    let request = || {
        let body = seerr_request(4300, &[1, 2]);
        post_json(app.clone(), "/api/v3/series", SONARR_KEY, body)
    };
    tokio::select! {
        (status, body) = request() => panic!("answered before it was cut off: {status} {body}"),
        first = monitored(63001) => assert!(first, "the first series' monitoring waits for the last"),
    }
    assert_eq!(mode(63002).await, None);

    assert!(monitored(63002).await, "the rest of the request is lost");
    let (status, body) = request().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for id in [63001, 63002] {
        assert_eq!(mode(id).await.as_deref(), Some("all"), "{id}");
    }

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_request_whose_season_is_not_listed_adds_nothing() {
    // Seerr's request for a season the lookup didn't list: every season is
    // there and none is monitored. Read as "the whole show", it added and
    // searched every season.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    seed_show_with_specials().await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let here = ryokan::test_support::seed_series(&db, 63001, "Fan Show 63001").await;
    sqlx::query("UPDATE series SET episodes = 3, monitor_mode = 'none' WHERE id = ?")
        .bind(here)
        .execute(&db)
        .await
        .unwrap();
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, _) = post_json(app, "/api/v3/series", SONARR_KEY, seerr_request(4300, &[])).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "Seerr shows it as failed");
    assert_eq!(tracked_anilist_ids(&db).await, vec![63001]);
    let row = series::get_by_id(&db, here).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode, "none", "the series here is left alone");
    let logged: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE message LIKE '%nothing added for Fan Show%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(logged, 1);

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

/// Requests `season` the way Seerr does: looks the show up, marks the
/// requested number in the seasons it got and posts them back.
async fn request_season_as_seerr(
    app: &axum::Router,
    tvdb_id: i64,
    season: i64,
) -> (Vec<i64>, StatusCode, serde_json::Value) {
    let found = get_json(
        app.clone(),
        &format!("/api/v3/series/lookup?term=tvdb:{tvdb_id}"),
        SONARR_KEY,
    )
    .await;
    let mut show = found[0].clone();
    let mut listed = Vec::new();
    for s in show["seasons"].as_array_mut().unwrap() {
        let number = s["seasonNumber"].as_i64().unwrap();
        listed.push(number);
        s["monitored"] = json!(number == season);
    }
    let (status, body) = post_json(
        app.clone(),
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": tvdb_id,
            "title": show["title"],
            "seasons": show["seasons"],
            "monitored": true,
            "seriesType": "anime",
            "addOptions": {"ignoreEpisodesWithFiles": true, "searchForMissingEpisodes": false},
        }),
    )
    .await;
    (listed, status, body)
}

#[tokio::test]
async fn a_season_only_tmdb_numbers_adds_its_own_entry() {
    // Seerr's Gintama Season 11 and Fate/Zero Season 2, with the real
    // records: TVDB keeps both cours inside an earlier season.
    let _gate = ENV_LOCK.lock().await;
    for (tvdb_id, season, anilist_id, all_seasons) in [
        (79895, 11, 101925, (0..=11).collect::<Vec<i64>>()),
        (275798, 2, 11741, vec![0, 1, 2]),
    ] {
        anilist::reset_state_for_tests();
        anibridge::seed_mappings_for_tests(include_str!(
            "fixtures/anibridge_tmdb_only_seasons.json"
        ))
        .await;
        let mock = mock_anilist_detail_by_id().await;
        point_providers_at(&mock);
        let db = in_memory_pool().await;
        seed_sonarr_state(&db).await;
        let app = sonarr_router(build_test_app_state(db.clone(), None));

        let (listed, status, body) = request_season_as_seerr(&app, tvdb_id, season).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            tracked_anilist_ids(&db).await,
            vec![anilist_id],
            "the requested season of {tvdb_id} and no other"
        );
        assert_eq!(listed, all_seasons, "{tvdb_id}");
        let row = series::get_by_anilist_id(&db, anilist_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.monitor_mode, "all");
        assert_eq!(
            series::tvdb_ids(&db, row.id).await.unwrap(),
            Some((tvdb_id, season as i32)),
            "listed to Seerr under the season it asked for"
        );
    }

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_request_for_a_series_already_here_keeps_its_monitor_choices() {
    // A series under Missing Episodes with an episode turned off by hand:
    // a Seerr request for its season keeps the mode and the rows.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    seed_show_with_specials().await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let kept = ryokan::test_support::seed_series(&db, 63001, "Fan Show 63001").await;
    let unmonitored = ryokan::test_support::seed_series(&db, 63002, "Fan Show 63002").await;
    sqlx::query(
        "UPDATE series SET episodes = 3, status = 'FINISHED', monitor_mode = ?, \
         monitor_mode_manual_override = 1 WHERE id = ?",
    )
    .bind("missing")
    .bind(kept)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("UPDATE series SET episodes = 3, monitor_mode = 'none' WHERE id = ?")
        .bind(unmonitored)
        .execute(&db)
        .await
        .unwrap();
    for id in [kept, unmonitored] {
        ryokan::services::monitoring::recompute_series_monitoring(&db, id)
            .await
            .unwrap();
    }
    ryokan::models::monitoring::set_episode_monitored(&db, kept, 2, false)
        .await
        .unwrap();

    let app = sonarr_router(build_test_app_state(db.clone(), None));
    for season in [1, 2] {
        let (status, body) = post_json(
            app.clone(),
            "/api/v3/series",
            SONARR_KEY,
            seerr_request(4300, &[season]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let row = series::get_by_id(&db, kept).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode, "missing");
    assert_eq!(
        ryokan::models::monitoring::get_monitored_episode_numbers(&db, kept)
            .await
            .unwrap(),
        [1, 3],
        "the episode turned off by hand stays off"
    );
    // A series nothing was monitored on is what the request is for.
    let row = series::get_by_id(&db, unmonitored).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode, "all");
    assert_eq!(
        ryokan::models::monitoring::get_monitored_episode_numbers(&db, unmonitored)
            .await
            .unwrap(),
        [1, 2, 3]
    );

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_series_added_by_request_gets_its_metadata_fetched() {
    // A shim add starts the metadata fetch, air dates and classify scan
    // as the Add New page does, not just the row.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    seed_show_with_specials().await;
    anibridge::seed_tmdb_movies_for_tests(&[(5300, Some(63009), None)]).await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let (status, body) = post_json(
        sonarr_router(state.clone()),
        "/api/v3/series",
        SONARR_KEY,
        seerr_request(4300, &[1]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Each seed writes the whole settings row, so one shim at a time.
    seed_radarr_state(&db).await;
    let (status, body) = post_json(
        radarr_router(state),
        "/radarr/api/v3/movie",
        RADARR_KEY,
        json!({ "tmdbId": 5300, "title": "Fan Film", "monitored": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let mut cached = 0_i64;
    for _ in 0..100 {
        cached = sqlx::query_scalar("SELECT COUNT(*) FROM series_metadata_cache")
            .fetch_one(&db)
            .await
            .unwrap();
        if cached == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(cached, 2, "both adds cached their series' metadata");

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_show_mapped_only_under_specials_still_resolves_without_a_season() {
    // The Specials are left out of an unscoped add only when the show
    // has regular seasons; a show the mappings file under season 0
    // alone is not sent to the title search instead.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(&[(4301, 0, Some(63010), None)], &[]).await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({ "tvdbId": 4301, "title": "" }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tracked_anilist_ids(&db).await, vec![63010]);

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_later_request_never_moves_a_series_to_another_season() {
    // Season 1 is added under (4242, 1). Seerr then asks for season 2,
    // which the mappings don't know: AniList's title search finds season 1,
    // which is not what was asked for.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(&[(4242, 1, Some(62001), None)], &[]).await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "Page": { "media": [{
                "id": 62001,
                "idMal": null,
                "title": { "romaji": "The Show", "english": "The Show", "native": "" },
                "coverImage": { "large": "https://example/cover.jpg" },
                "format": "TV",
                "status": "FINISHED",
                "episodes": 12,
                "seasonYear": 2024,
                "averageScore": 80,
            }] } }
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(media_detail_response(62001, "The Show")),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let app = sonarr_router(build_test_app_state(db, None));
    for (season, answer) in [(1, StatusCode::OK), (2, StatusCode::NOT_FOUND)] {
        let (status, body) = post_json(
            app.clone(),
            "/api/v3/series",
            SONARR_KEY,
            json!({
                "tvdbId": 4242,
                "title": "The Show",
                "seasons": [{"seasonNumber": season, "monitored": true}],
                "monitored": true,
            }),
        )
        .await;
        assert_eq!(status, answer, "season {season}: {body}");
    }
    let listed = get_json(app, "/api/v3/series", SONARR_KEY).await;
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed[0]["tvdbId"], 4242);
    assert_eq!(listed[0]["seasons"][0]["seasonNumber"], 1, "{listed}");

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn an_id_is_not_resolved_by_guesswork_while_the_mappings_are_down() {
    // No mappings in memory or on disk and the download failing: ids are
    // unknown, not unmapped, so the shim answers 503 rather than a stub or
    // AniList's first title-search hit.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    let upstream = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&upstream)
        .await;
    // AniList would answer the title search, if it were asked.
    let anilist_mock = mock_anilist_detail_by_id().await;
    let empty_cache = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var(
            "RYOKAN_ANIBRIDGE_MAPPINGS_URL",
            format!("{}/mappings.json", upstream.uri()),
        );
        std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", empty_cache.path());
    }
    point_providers_at(&anilist_mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    seed_radarr_state(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let sonarr = sonarr_router(state.clone());
    let radarr = radarr_router(state);

    let (status, _) = post_json(
        sonarr.clone(),
        "/api/v3/series",
        SONARR_KEY,
        json!({ "tvdbId": 4242, "title": "Some Show", "seasons": [{"seasonNumber": 1, "monitored": true}] }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let (status, _) = post_json(
        radarr.clone(),
        "/radarr/api/v3/movie",
        RADARR_KEY,
        json!({ "tmdbId": 128, "title": "Some Movie", "monitored": true }),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        tracked_anilist_ids(&db).await.is_empty(),
        "nothing was added on a guess"
    );

    for (app, uri, key) in [
        (sonarr, "/api/v3/series/lookup?term=tvdb:4242", SONARR_KEY),
        (
            radarr,
            "/radarr/api/v3/movie/lookup?term=tmdb:128",
            RADARR_KEY,
        ),
    ] {
        let req = Request::builder()
            .uri(uri)
            .header("x-api-key", key)
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
    }

    unsafe {
        std::env::remove_var("RYOKAN_ANIBRIDGE_MAPPINGS_URL");
        std::env::remove_var("RYOKAN_ANIBRIDGE_CACHE_DIR");
    }
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

// ─── Radarr add_movie ──────────────────────────────────────────────

#[tokio::test]
async fn radarr_add_movie_creates_db_row_and_returns_payload() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_tmdb_movies_for_tests(&[(6060, Some(11111), None)]).await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(media_detail_response(11111, "Seerr Movie")),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let app = radarr_router(state);

    let (status, body) = post_json(
        app,
        "/radarr/api/v3/movie",
        RADARR_KEY,
        json!({
            "tmdbId": 6060,
            "title": "Seerr Movie",
            "monitored": true,
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["title"], "Seerr Movie");
    // Both rating slots present (Seerr renders whichever it reads).
    assert!(body["ratings"]["imdb"]["value"].is_f64());
    assert!(body["ratings"]["tmdb"]["value"].is_f64());

    let row = series::get_by_anilist_id(&db, 11111)
        .await
        .unwrap()
        .expect("series row should exist after add_movie");
    assert_eq!(row.title_english, "Seerr Movie");
    assert_eq!(row.format, "MOVIE");
    assert_eq!(row.monitor_mode, "all");

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_film_request_seerr_gave_up_on_is_finished() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_tmdb_movies_for_tests(&[(6060, Some(11111), None)]).await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(media_detail_response(11111, "Seerr Movie"))
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    let app = radarr_router(build_test_app_state(db.clone(), None));

    let body = json!({ "tmdbId": 6060, "title": "Seerr Movie", "monitored": true });
    let request = post_json(app, "/radarr/api/v3/movie", RADARR_KEY, body);
    tokio::time::timeout(std::time::Duration::from_millis(200), request)
        .await
        .expect_err("answered before it was cut off");

    let mut mode = None;
    for _ in 0..100 {
        let row = series::get_by_anilist_id(&db, 11111).await.unwrap();
        mode = row.map(|row| row.monitor_mode);
        if mode.as_deref() == Some("all") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(mode.as_deref(), Some("all"));

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn radarr_resolves_a_movie_id_among_the_movies_never_the_shows() {
    // TMDB numbers movies and shows separately. Movie 8080 is AniList
    // 71002; an unrelated series has TMDB show id 8080, which must not be
    // read for a movie.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(
        &[],
        &[(8080, 1, Some(71001), None), (9090, 1, Some(71003), None)],
    )
    .await;
    anibridge::seed_tmdb_movies_for_tests(&[(8080, Some(71002), None)]).await;
    let mock = mock_anilist_detail_by_id().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    // A TV series already in the library, known to TMDB as show 9090.
    series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 71003,
            mal_id: None,
            title: "Some Series",
            title_romaji: "Some Series",
            title_english: "Some Series",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2020),
            end_year: None,
        },
    )
    .await
    .unwrap();
    let app = radarr_router(build_test_app_state(db.clone(), None));

    let found = get_json(
        app.clone(),
        "/radarr/api/v3/movie/lookup?term=tmdb:8080",
        RADARR_KEY,
    )
    .await;
    assert_eq!(found[0]["title"], "Fan Show 71002", "{found}");
    assert_eq!(found[0]["tmdbId"], 8080);
    // A number that is only a show's is no movie: the stub, as for any
    // unmapped id.
    let stub = get_json(
        app.clone(),
        "/radarr/api/v3/movie/lookup?term=tmdb:9090",
        RADARR_KEY,
    )
    .await;
    assert_eq!(stub[0]["titleSlug"], "tmdb-9090", "{stub}");

    let (status, body) = post_json(
        app.clone(),
        "/radarr/api/v3/movie",
        RADARR_KEY,
        json!({ "tmdbId": 8080, "title": "The Real Movie", "monitored": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(tracked_anilist_ids(&db).await, vec![71002, 71003]);

    // What Seerr's Radarr scan reads back: the movie under its movie
    // id, and the series under none. Its show id reported here would
    // mark whichever film has that number as available.
    let listed = get_json(app, "/radarr/api/v3/movie", RADARR_KEY).await;
    let tmdb_of = |slug: &str| -> serde_json::Value {
        listed
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["titleSlug"] == slug)
            .unwrap_or_else(|| panic!("{slug} listed: {listed}"))["tmdbId"]
            .clone()
    };
    assert_eq!(tmdb_of("ryokan-71002"), 8080);
    assert_eq!(tmdb_of("ryokan-71003"), 0);

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn radarr_add_movie_returns_400_when_no_mapping_and_no_title() {
    let _gate = ENV_LOCK.lock().await;
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(&[], &[]).await;

    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);

    let (status, _body) = post_json(
        app,
        "/radarr/api/v3/movie",
        RADARR_KEY,
        json!({
            "tmdbId": 9999,
            "title": "",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn radarr_add_movie_pins_monitor_mode_to_none_when_seerr_unmonitors() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_tmdb_movies_for_tests(&[(7070, Some(22222), None)]).await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(media_detail_response(22222, "Unmonitored Movie")),
        )
        .mount(&mock)
        .await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    let state = build_test_app_state(db.clone(), None);
    let app = radarr_router(state);

    let (status, _body) = post_json(
        app,
        "/radarr/api/v3/movie",
        RADARR_KEY,
        json!({
            "tmdbId": 7070,
            "title": "Unmonitored Movie",
            "monitored": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let row = series::get_by_anilist_id(&db, 22222)
        .await
        .unwrap()
        .expect("series row");
    assert_eq!(row.monitor_mode, "none");

    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

// ─── AniList entries sharing a MAL id ──────────────────────────────

/// MAL 61469's own detail, what the shims fall back to while AniList
/// is down. AniList splits it into Steel Ball Run's 1st STAGE (190327)
/// and 2nd - 3rd STAGE (210482).
fn split_mal_detail() -> anilist::AnimeDetail {
    let mut detail: anilist::AnimeDetail = serde_json::from_value(json!({
        "id": -61469,
        "id_mal": 61469,
        "title_romaji": "STEEL BALL RUN",
        "title_english": "STEEL BALL RUN",
        "title_native": "",
        "cover_url": "",
        "banner_url": "",
        "format": "ONA",
        "status": "RELEASING",
        "status_display": "",
        "episodes": 12,
        "duration": null,
        "season": "",
        "season_year": 2026,
        "end_year": null,
        "description": "",
        "genres": [],
        "average_score": null,
        "average_score_display": null,
        "score_is_ten_point": false,
        "score_class": "",
        "next_airing_episode": null,
        "next_airing_at": null,
        "synonyms": [],
        "streaming_episodes": [],
        "relations": []
    }))
    .unwrap();
    detail.id_mal = Some(61469);
    detail
}

/// AniList down for every request, MAL's detail cached, and 1st STAGE
/// already in the library under MAL 61469, unmonitored.
async fn anilist_down_with_first_stage_tracked(db: &SqlitePool) -> (MockServer, i64) {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
        .mount(&mock)
        .await;
    point_providers_at(&mock);
    ryokan::services::jikan::seed_detail_cache_for_tests(61469, split_mal_detail()).await;
    let first = ryokan::test_support::seed_series(db, 190327, "1st STAGE").await;
    sqlx::query("UPDATE series SET mal_id = 61469, monitor_mode = 'none' WHERE id = ?")
        .bind(first)
        .execute(db)
        .await
        .unwrap();
    (mock, first)
}

async fn assert_first_stage_untouched(db: &SqlitePool, first: i64) {
    let row = series::get_by_id(db, first).await.unwrap().unwrap();
    assert_eq!((row.anilist_id, row.title.as_str()), (190327, "1st STAGE"));
    assert_eq!(
        row.monitor_mode, "none",
        "the request's monitoring landed on 1st STAGE"
    );
    assert_eq!(series::tvdb_ids(db, first).await.unwrap(), None);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    let warned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' \
         AND message LIKE 'Seerr add: skipped AniList 210482.%'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(warned, 1);
}

async fn reset_split_fixture() {
    ryokan::services::jikan::clear_detail_cache_entry_for_tests(61469).await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn sonarr_add_never_lands_on_a_sibling_sharing_the_mal_id() {
    // Seerr asks for 2nd - 3rd STAGE while AniList is down. The MAL
    // fallback names the whole MAL entry, and `upsert` would answer
    // with the 1st STAGE row.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_external_mappings_for_tests(
        &[
            (9100, 6, Some(190327), Some(61469)),
            (9100, 7, Some(210482), Some(61469)),
        ],
        &[],
    )
    .await;
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let (_mock, first) = anilist_down_with_first_stage_tracked(&db).await;

    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/api/v3/series",
        SONARR_KEY,
        json!({
            "tvdbId": 9100,
            "title": "STEEL BALL RUN",
            "seasons": [{"seasonNumber": 7, "monitored": true}],
            "monitored": true,
        }),
    )
    .await;
    reset_split_fixture().await;

    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_first_stage_untouched(&db, first).await;
}

#[tokio::test]
async fn radarr_add_never_lands_on_a_sibling_sharing_the_mal_id() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_tmdb_movies_for_tests(&[(5200, Some(210482), Some(61469))]).await;
    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    let (_mock, first) = anilist_down_with_first_stage_tracked(&db).await;

    let app = radarr_router(build_test_app_state(db.clone(), None));
    let (status, body) = post_json(
        app,
        "/radarr/api/v3/movie",
        RADARR_KEY,
        json!({ "tmdbId": 5200, "title": "STEEL BALL RUN", "monitored": true }),
    )
    .await;
    reset_split_fixture().await;

    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_first_stage_untouched(&db, first).await;
}

#[tokio::test]
async fn shim_ids_never_borrow_a_split_siblings_mapping_through_the_mal_id() {
    // The mappings know 1st STAGE only. 2nd - 3rd STAGE shares its MAL
    // id, and the MAL-keyed TVDB / TMDB answer is 1st STAGE's.
    let _gate = ENV_LOCK.lock().await;
    anibridge::seed_external_mappings_for_tests(
        &[(9100, 6, Some(190327), Some(61469))],
        &[(5100, 1, Some(190327), Some(61469))],
    )
    .await;
    assert_eq!(
        anibridge::resolve_tvdb(190327, Some(61469)).await,
        Some((9100, 6))
    );
    assert_eq!(anibridge::resolve_tvdb(210482, Some(61469)).await, None);
    assert_eq!(
        anibridge::resolve_tvdb(-61469, Some(61469)).await,
        Some((9100, 6))
    );
    assert_eq!(anibridge::resolve_tmdb_id(210482, Some(61469)).await, 0);
    assert_eq!(anibridge::resolve_tmdb_id(-61469, Some(61469)).await, 5100);
    // A MAL id the mappings tie to no AniList entry still answers.
    anibridge::seed_external_mappings_for_tests(&[(9300, 1, None, Some(777))], &[]).await;
    assert_eq!(
        anibridge::resolve_tvdb(4040, Some(777)).await,
        Some((9300, 1))
    );
    anibridge::clear_cache_for_tests().await;
}

// ─── Whose season numbers a request carries ─────────────────────────

const BLEACH: i64 = 74796;
const ONE_PIECE: i64 = 81797;
/// Every record of these shows, as the mappings have them.
const MAPPINGS: &str = include_str!("fixtures/anibridge_seerr_seasons.json");

/// AniList with real episode counts for the two long entries (One Piece
/// has none, only its next episode), and 13 for any other. One Piece is
/// what every title search finds.
async fn mock_anilist_series() -> MockServer {
    let media = |id: i64| {
        let mut answer = media_detail_response(id, &format!("Fan Show {id}"));
        let mut media = answer["data"]["Media"].take();
        media["format"] = json!("TV");
        media["episodes"] = json!(13);
        match id {
            269 => media["episodes"] = json!(366),
            21 => {
                media["episodes"] = json!(null);
                media["status"] = json!("RELEASING");
                media["nextAiringEpisode"] =
                    json!({"episode": 1181, "airingAt": 4_000_000_000_i64});
            }
            _ => {}
        }
        media
    };
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let asked = &body["variables"];
            let page = |ids: &[i64]| {
                let media: Vec<_> = ids.iter().map(|id| media(*id)).collect();
                json!({"data": {"Page": {"media": media}}})
            };
            let answer = if let Some(ids) = asked["ids"].as_array() {
                page(&ids.iter().filter_map(|id| id.as_i64()).collect::<Vec<_>>())
            } else if let Some(id) = asked["id"].as_i64() {
                json!({"data": {"Media": media(id)}})
            } else if body.to_string().contains("SEARCH_MATCH") {
                page(&[21])
            } else {
                return ResponseTemplate::new(404);
            };
            // Requests are spaced by the limit AniList names.
            ResponseTemplate::new(200)
                .insert_header("X-RateLimit-Limit", "600")
                .insert_header("X-RateLimit-Remaining", "600")
                .set_body_json(answer)
        })
        .mount(&mock)
        .await;
    mock
}

async fn monitored_episodes(db: &SqlitePool, anilist_id: i64) -> Vec<i32> {
    let row = series::get_by_anilist_id(db, anilist_id)
        .await
        .unwrap()
        .expect("in the library");
    ryokan::models::monitoring::get_monitored_episode_numbers(db, row.id)
        .await
        .unwrap()
}

async fn request_seasons(db: &SqlitePool, tvdb_id: i64, seasons: &[i32]) -> serde_json::Value {
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let request = seerr_request(tvdb_id, seasons);
    let (status, body) = post_json(app, "/api/v3/series", SONARR_KEY, request).await;
    assert_eq!(status, StatusCode::OK, "TVDB {tvdb_id} {seasons:?}: {body}");
    body
}

/// Request one season of each show from an empty library, as a stock
/// Seerr: `(TVDB id, season, the AniList entries it is)`.
async fn assert_seasons_add(requests: &[(i64, i32, &[i64])]) {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(MAPPINGS).await;
    let mock = mock_anilist_series().await;
    point_providers_at(&mock);

    for &(tvdb_id, season, entries) in requests {
        let db = in_memory_pool().await;
        seed_sonarr_state(&db).await;
        let body = request_seasons(&db, tvdb_id, &[season]).await;
        assert_eq!(tracked_anilist_ids(&db).await, entries, "TVDB {tvdb_id}");
        for id in entries {
            let row = series::get_by_anilist_id(&db, *id).await.unwrap().unwrap();
            assert_eq!(row.monitor_mode, "all", "AniList {id}");
            assert_eq!(monitored_episodes(&db, *id).await.len(), 13);
            // What Seerr finds the request again by.
            assert_eq!(
                series::tvdb_ids(&db, row.id).await.unwrap(),
                Some((tvdb_id, season))
            );
        }
        assert_eq!(body["tvdbId"], tvdb_id);
        assert_eq!(body["seasons"][0]["seasonNumber"], season);
    }
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_requested_season_is_the_one_seerr_shows() {
    // Seerr's numbers are TMDB's. Bleach season 2 is Thousand-Year Blood
    // War there, and episodes 21 to 41 of the first series on TVDB.
    assert_seasons_add(&[(BLEACH, 2, &[116674, 159322, 169755, 185874])]).await;
}

#[tokio::test]
async fn a_second_series_tvdb_numbers_later_is_added_by_its_tmdb_season() {
    assert_seasons_add(&[
        // Monogatari's OFF & MONSTER, not the entries TVDB has in 5.
        (102261, 5, &[173533]),
        // The second series of Medabots and of Yu-Gi-Oh! ZEXAL.
        (76906, 2, &[4052]),
        (248049, 2, &[15489]),
    ])
    .await;
}

#[tokio::test]
async fn a_season_both_sites_cut_alike_is_added_as_before() {
    assert_seasons_add(&[
        (377543, 2, &[145064]),
        // With a second cour that only its AniDB record places.
        (358181, 1, &[103302, 108891]),
    ])
    .await;
}

#[tokio::test]
async fn a_request_for_one_season_of_a_long_series_monitors_that_season() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(MAPPINGS).await;
    let mock = mock_anilist_series().await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;

    request_seasons(&db, ONE_PIECE, &[2]).await;
    assert_eq!(tracked_anilist_ids(&db).await, [21]);
    let season_2: Vec<i32> = (62..=77).collect();
    assert_eq!(monitored_episodes(&db, 21).await, season_2);
    // Seerr asks for another season with another add.
    request_seasons(&db, ONE_PIECE, &[1]).await;
    let both: Vec<i32> = (1..=77).collect();
    assert_eq!(monitored_episodes(&db, 21).await, both);

    // A mode picked in Ryokan ends that.
    let row = series::get_by_anilist_id(&db, 21).await.unwrap().unwrap();
    ryokan::services::monitoring::apply_monitor_mode(
        &db,
        row.id,
        ryokan::models::monitoring::MonitorMode::Existing,
    )
    .await
    .unwrap();
    request_seasons(&db, ONE_PIECE, &[3]).await;
    assert!(monitored_episodes(&db, 21).await.is_empty());
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_specials_request_takes_only_the_specials_of_a_long_series() {
    // TVDB has One Piece's episode 542 among the Specials, so the series
    // is listed there beside the real ones.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(MAPPINGS).await;
    let mock = mock_anilist_series().await;
    point_providers_at(&mock);

    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    request_seasons(&db, ONE_PIECE, &[2]).await;
    request_seasons(&db, ONE_PIECE, &[0]).await;
    let season_2_and_special: Vec<i32> = (62..=77).chain([542]).collect();
    assert_eq!(monitored_episodes(&db, 21).await, season_2_and_special);

    // The same with nothing in the library. A special that is an entry of
    // its own is monitored whole.
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    request_seasons(&db, ONE_PIECE, &[0]).await;
    assert_eq!(monitored_episodes(&db, 21).await, [542]);
    assert_eq!(monitored_episodes(&db, 466).await.len(), 13);
    anibridge::clear_cache_for_tests().await;
}

/// Every record of twelve shows with an episode 0 that AniList counts, as
/// the mappings have them.
const EPISODE_ZERO: &str = include_str!("fixtures/anibridge_episode_zero.json");
const MUSHOKU_TENSEI: i64 = 371310;

#[tokio::test]
async fn a_specials_request_takes_an_episode_zero_and_not_its_season() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(EPISODE_ZERO).await;
    let mock = mock_anilist_series().await;
    mount_mal_shorts(&mock).await;
    point_providers_at(&mock);
    let whole: Vec<i32> = (1..=13).collect();

    for (tvdb_id, expected) in [
        // The episode 0 is an entry on MAL alone.
        (
            MUSHOKU_TENSEI,
            vec![(-55818, vec![1]), (141534, whole.clone())],
        ),
        // Fate/stay night: Unlimited Blade Works.
        (278626, vec![(-27821, vec![1]), (21318, whole)]),
        // Dusk Beyond the End of the World, where it is the entry's first.
        (465214, vec![(195153, vec![1])]),
    ] {
        let db = in_memory_pool().await;
        seed_sonarr_state(&db).await;
        request_seasons(&db, tvdb_id, &[0]).await;
        let ids: Vec<i64> = expected.iter().map(|(id, _)| *id).collect();
        assert_eq!(tracked_anilist_ids(&db).await, ids, "TVDB {tvdb_id}");
        for (id, episodes) in expected {
            assert_eq!(monitored_episodes(&db, id).await, episodes, "{id}");
        }
    }
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_specials_request_leaves_the_season_after_an_episode_zero_off() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(EPISODE_ZERO).await;
    let mock = mock_anilist_series().await;
    mount_mal_shorts(&mock).await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;

    request_seasons(&db, MUSHOKU_TENSEI, &[2]).await;
    assert_eq!(tracked_anilist_ids(&db).await, [146065, 166873]);
    let twelve: Vec<i32> = (1..=12).collect();
    assert_eq!(monitored_episodes(&db, 146065).await, twelve);

    let season = series::get_by_anilist_id(&db, 146065).await.unwrap();
    ryokan::services::monitoring::apply_monitor_mode(
        &db,
        season.unwrap().id,
        ryokan::models::monitoring::MonitorMode::None,
    )
    .await
    .unwrap();
    request_seasons(&db, MUSHOKU_TENSEI, &[0]).await;
    let with_specials = [-55818, 141534, 146065, 166873];
    assert_eq!(tracked_anilist_ids(&db).await, with_specials);
    assert!(monitored_episodes(&db, 146065).await.is_empty());
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_title_guess_leaves_a_requested_part_alone() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(MAPPINGS).await;
    let mock = mock_anilist_series().await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;

    request_seasons(&db, ONE_PIECE, &[2]).await;
    // An episode switched off by hand stays off through all of this.
    let row = series::get_by_anilist_id(&db, 21).await.unwrap().unwrap();
    ryokan::models::monitoring::set_episode_monitored(&db, row.id, 62, false)
        .await
        .unwrap();
    // A show the mappings lack, whose title search lands on One Piece: that
    // one has a TVDB id of its own, so the request is not for it.
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let request = seerr_request(999_999, &[1]);
    let (status, _) = post_json(app, "/api/v3/series", SONARR_KEY, request).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(tracked_anilist_ids(&db).await, [21]);
    let left: Vec<i32> = (63..=77).collect();
    assert_eq!(monitored_episodes(&db, 21).await, left);
    request_seasons(&db, ONE_PIECE, &[1]).await;
    let both: Vec<i32> = (1..=77).filter(|n| *n != 62).collect();
    assert_eq!(monitored_episodes(&db, 21).await, both);
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_seerr_on_thetvdb_is_read_by_thetvdbs_numbers() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(MAPPINGS).await;
    let mock = mock_anilist_series().await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    ryokan::models::config::set_sonarr_season_numbers(&db, anibridge::SeasonNumbers::Tvdb)
        .await
        .unwrap();

    request_seasons(&db, BLEACH, &[2]).await;
    assert_eq!(tracked_anilist_ids(&db).await, [269]);
    let season_2: Vec<i32> = (21..=41).collect();
    assert_eq!(monitored_episodes(&db, 269).await, season_2);
    request_seasons(&db, BLEACH, &[17]).await;
    assert_eq!(
        tracked_anilist_ids(&db).await,
        [269, 116674, 159322, 169755, 185874]
    );
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn the_lookup_offers_a_season_only_tmdb_numbers() {
    // Seerr's request is the lookup's season list with the wanted ones
    // marked, so a number missing from it can't be asked for.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(
        r#"{
            "anilist:71001": {"tmdb_show:71:s1": {"1-13": "1-13"}, "tvdb_show:72:s1": {"1-13": "1-13"}},
            "anilist:71002": {"tmdb_show:71:s2": {"1-13": "1-13"}, "tvdb_show:72:s1": {"1-13": "14-26"}}
        }"#,
    )
    .await;
    let mock = mock_anilist_series().await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;

    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let found = get_json(app, "/api/v3/series/lookup?term=tvdb:72", SONARR_KEY).await;
    let numbers: Vec<i64> = found[0]["seasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["seasonNumber"].as_i64().unwrap())
        .collect();
    assert_eq!(numbers, [1, 2]);
    request_seasons(&db, 72, &[2]).await;
    assert_eq!(tracked_anilist_ids(&db).await, [71002]);
    anibridge::clear_cache_for_tests().await;
}

// ─── A request the mappings lack ────────────────────────────────────

/// `(AniList id, romaji, english, format, episodes, year)`.
type Hit = (
    i64,
    &'static str,
    &'static str,
    &'static str,
    Option<i32>,
    Option<i32>,
);

/// AniList answering any title search with `hits`, and each one's detail.
async fn mock_title_search(hits: &'static [Hit]) -> MockServer {
    let mock = MockServer::start().await;
    let media = |(id, romaji, english, format, episodes, year): &Hit| {
        json!({
            "id": id,
            "idMal": null,
            "title": {"romaji": romaji, "english": english, "native": ""},
            "coverImage": {"large": "https://example/cover.jpg"},
            "format": format,
            "status": "FINISHED",
            "episodes": episodes,
            "seasonYear": year,
            "averageScore": null,
        })
    };
    let found: Vec<serde_json::Value> = hits.iter().map(media).collect();
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": {"Page": {"media": found}}})),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let id = body["variables"]["id"].as_i64().unwrap_or(0);
            let mut answer = media_detail_response(id, "");
            for (key, value) in hits
                .iter()
                .filter(|hit| hit.0 == id)
                .flat_map(|hit| media(hit).as_object().cloned().unwrap_or_default())
            {
                if key != "coverImage" {
                    answer["data"]["Media"][key] = value;
                }
            }
            ResponseTemplate::new(200).set_body_json(answer)
        })
        .mount(&mock)
        .await;
    mock
}

/// What Seerr posts for season 1 of a show it found nothing about in the
/// lookup, and the answer's status.
async fn request_show(db: &SqlitePool, tvdb_id: i64, title: &str, kind: &str) -> StatusCode {
    let app = sonarr_router(build_test_app_state(db.clone(), None));
    let request = json!({
        "tvdbId": tvdb_id,
        "title": title,
        "seasons": [{"seasonNumber": 1, "monitored": true}],
        "monitored": true,
        "seriesType": kind,
        "addOptions": {"ignoreEpisodesWithFiles": true, "searchForMissingEpisodes": false},
    });
    post_json(app, "/api/v3/series", SONARR_KEY, request)
        .await
        .0
}

async fn request_film(db: &SqlitePool, tmdb_id: i64, title: &str, year: i32) -> StatusCode {
    let app = radarr_router(build_test_app_state(db.clone(), None));
    let request = json!({
        "title": title,
        "titleSlug": tmdb_id.to_string(),
        "minimumAvailability": "released",
        "tmdbId": tmdb_id,
        "year": year,
        "monitored": true,
        "addOptions": {"searchForMovie": false},
    });
    post_json(app, "/radarr/api/v3/movie", RADARR_KEY, request)
        .await
        .0
}

async fn refusals_logged(db: &SqlitePool, title: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message LIKE ?")
        .bind(format!("%nothing added for {title}.%"))
        .fetch_one(db)
        .await
        .unwrap()
}

/// Why the last request was refused, from the log.
async fn last_refusal(db: &SqlitePool) -> String {
    sqlx::query_scalar(
        "SELECT detail FROM logs WHERE message LIKE '%nothing added for%' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_request_for_something_that_is_no_anime_adds_nothing() {
    // Seerr sends its one Sonarr and its one Radarr every request. The
    // hits are AniList's real first ones (more of them beside
    // `arr_title_match::fits`).
    let _gate = ENV_LOCK.lock().await;
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    for (tvdb_id, title, hits) in [
        (
            371572,
            "House of the Dragon",
            &[(
                112376,
                "Dragon, Ie wo Kau.",
                "Dragon Goes House-Hunting",
                "TV",
                Some(12),
                Some(2021),
            )][..],
        ),
        (
            416744,
            "The Bear",
            &[(
                104131,
                "Mori no Kuma-san",
                "The Bear",
                "MOVIE",
                Some(1),
                None,
            )],
        ),
        (12, "A Show AniList Lacks", &[]),
    ] {
        // Also when Seerr is set to send every series as anime.
        for kind in ["standard", "anime"] {
            anilist::reset_state_for_tests();
            anibridge::seed_external_mappings_for_tests(&[], &[]).await;
            point_providers_at(&mock_title_search(hits).await);
            let status = request_show(&db, tvdb_id, title, kind).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{title}, {kind}");
        }
        assert_eq!(refusals_logged(&db, title).await, 2, "{title}");
    }
    assert!(tracked_anilist_ids(&db).await.is_empty());

    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    for (tmdb_id, title, year, hits) in [
        (
            402431,
            "Wicked",
            2024,
            &[(
                1107,
                "Youjuu Toshi",
                "Wicked City",
                "MOVIE",
                Some(1),
                Some(1987),
            )][..],
        ),
        (
            823219,
            "Flow",
            2024,
            &[(148590, "Flow", "Flow", "MOVIE", Some(1), None)],
        ),
    ] {
        anilist::reset_state_for_tests();
        anibridge::seed_external_mappings_for_tests(&[], &[]).await;
        point_providers_at(&mock_title_search(hits).await);
        let status = request_film(&db, tmdb_id, title, year).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{title}");
        assert_eq!(refusals_logged(&db, title).await, 1, "{title}");
    }
    assert!(tracked_anilist_ids(&db).await.is_empty());
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_live_action_remake_is_not_the_anime() {
    // The live-action One Piece has the anime's title, and an id of its
    // own. The anime is in the library, kept at None.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(MAPPINGS).await;
    let mock = mock_title_search(&[(21, "ONE PIECE", "ONE PIECE", "TV", None, Some(1999))]).await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    let id = ryokan::test_support::seed_series(&db, 21, "ONE PIECE").await;
    sqlx::query("UPDATE series SET episodes = 1180, monitor_mode = 'none' WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();

    for kind in ["standard", "anime"] {
        let status = request_show(&db, 392276, "ONE PIECE", kind).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{kind}");
    }
    let why = last_refusal(&db).await;
    assert!(why.contains("(21) under TVDB 81797."), "{why}");
    let row = series::get_by_id(&db, id).await.unwrap().unwrap();
    assert_eq!(row.monitor_mode, "none");
    assert!(monitored_episodes(&db, 21).await.is_empty());

    // A remake film, twenty years on.
    anilist::reset_state_for_tests();
    anibridge::seed_tmdb_movies_for_tests(&[(9323, Some(43), None)]).await;
    let mock = mock_title_search(&[(
        43,
        "GHOST IN THE SHELL: Koukaku Kidoutai",
        "Ghost in the Shell",
        "MOVIE",
        Some(1),
        Some(1995),
    )])
    .await;
    point_providers_at(&mock);
    seed_radarr_state(&db).await;
    for year in [2017, 1995] {
        let status = request_film(&db, 315837, "Ghost in the Shell", year).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{year}");
    }
    let why = last_refusal(&db).await;
    assert!(why.contains("(43) under TMDB 9323."), "{why}");
    assert_eq!(tracked_anilist_ids(&db).await, [21]);
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn a_new_anime_seerr_knows_by_another_tvdb_record_is_added() {
    // TheTVDB had two records of each of these (December 2026), and TMDB,
    // where Seerr takes the id from, names the one the mappings lack.
    let _gate = ENV_LOCK.lock().await;
    anibridge::seed_mappings_for_tests(
        r#"{
            "anilist:196187": {"mal:62076": {"1-12": "1-12"}, "tmdb_show:296286:s1": {"1-12": "1-12"}, "tvdb_show:465973:s1": {"1-12": "1-12"}},
            "anilist:196223": {"mal:62079": {"1-3": "1-3"}, "tvdb_show:473269:s1": {"1-3": "1-3"}}
        }"#,
    )
    .await;
    let this_year = ryokan::services::datetime::today().year();
    for (tvdb_id, title, romaji, english, format, episodes, id) in [
        (
            483430,
            "Smoking Behind the Supermarket with You",
            "Super no Ura de Yani Suu Futari",
            "Smoking Behind the Supermarket with You",
            "TV",
            12,
            196187,
        ),
        (
            475815,
            "Cyborg 009 Nemesis",
            "Cyborg 009: Nemesis",
            "",
            "ONA",
            3,
            196223,
        ),
    ] {
        anilist::reset_state_for_tests();
        let hit = |id, year| (id, romaji, english, format, Some(episodes), Some(year));
        let hits: &'static [Hit] = Vec::leak(vec![hit(id, this_year)]);
        point_providers_at(&mock_title_search(hits).await);
        let db = in_memory_pool().await;
        seed_sonarr_state(&db).await;
        // Such as a live-action one of the same name.
        assert_eq!(
            request_show(&db, tvdb_id, title, "standard").await,
            StatusCode::NOT_FOUND,
            "{title}"
        );
        assert_eq!(
            request_show(&db, tvdb_id, title, "anime").await,
            StatusCode::OK,
            "{title}"
        );
        assert_eq!(tracked_anilist_ids(&db).await, [id]);
        assert_eq!(
            monitored_episodes(&db, id).await.len(),
            episodes as usize,
            "{title}"
        );
        let row = series::get_by_anilist_id(&db, id).await.unwrap().unwrap();
        assert_eq!(
            series::tvdb_ids(&db, row.id).await.unwrap(),
            Some((tvdb_id, 1)),
            "{title}"
        );
    }

    // An older anime of the name: the record may be either one's.
    anilist::reset_state_for_tests();
    anibridge::seed_external_mappings_for_tests(
        &[(4500, 1, Some(64101), None), (4600, 1, Some(64102), None)],
        &[],
    )
    .await;
    let show = |id, year| (id, "Fan Show", "", "TV", Some(12), Some(year));
    let hits: &'static [Hit] = Vec::leak(vec![show(64101, 1996), show(64102, this_year)]);
    point_providers_at(&mock_title_search(hits).await);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    assert_eq!(
        request_show(&db, 4700, "Fan Show", "anime").await,
        StatusCode::NOT_FOUND
    );
    let why = last_refusal(&db).await;
    assert!(why.contains("more than one AniList series"), "{why}");
    assert!(tracked_anilist_ids(&db).await.is_empty());
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn an_anime_the_mappings_lack_is_added_by_its_own_title() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    // 64001 is a show the mappings have, of the same name as the new one.
    anibridge::seed_external_mappings_for_tests(&[(4400, 1, Some(64001), None)], &[]).await;
    let mock = mock_title_search(&[
        (64000, "Fan Show Movie", "", "MOVIE", Some(1), Some(2026)),
        (64001, "Fan Show", "", "TV", Some(26), Some(1996)),
        (
            64002,
            "Fan Show",
            "The Fan Show",
            "TV",
            Some(12),
            Some(2026),
        ),
        (64003, "Fan Show", "", "MUSIC", Some(1), Some(2026)),
        (64004, "Fan Show 2nd Season", "", "TV", None, None),
    ])
    .await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    assert_eq!(
        request_show(&db, 4401, "Fan Show", "anime").await,
        StatusCode::OK
    );
    assert_eq!(tracked_anilist_ids(&db).await, [64002]);
    assert_eq!(monitored_episodes(&db, 64002).await.len(), 12);
    let row = series::get_by_anilist_id(&db, 64002)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        series::tvdb_ids(&db, row.id).await.unwrap(),
        Some((4401, 1))
    );
    // Seerr says it is no anime.
    assert_eq!(
        request_show(&db, 4402, "Fan Show", "standard").await,
        StatusCode::NOT_FOUND
    );

    let db = in_memory_pool().await;
    seed_radarr_state(&db).await;
    assert_eq!(
        request_film(&db, 4403, "Fan Show Movie", 2025).await,
        StatusCode::OK
    );
    assert_eq!(tracked_anilist_ids(&db).await, [64000]);

    // Two entries of that name the mappings lack: neither is certain.
    anilist::reset_state_for_tests();
    let mock = mock_title_search(&[
        (64005, "Fan Pair", "", "TV", Some(12), Some(2026)),
        (64006, "Fan Pair", "", "ONA", Some(12), Some(2025)),
    ])
    .await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    assert_eq!(
        request_show(&db, 4404, "Fan Pair", "anime").await,
        StatusCode::NOT_FOUND
    );
    assert!(tracked_anilist_ids(&db).await.is_empty());
    anibridge::clear_cache_for_tests().await;
}

#[tokio::test]
async fn quis_title_lookups_stop_at_the_library() {
    // qui looks up every torrent in its client, two a second.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
    anibridge::seed_external_mappings_for_tests(&[(4242, 1, Some(100), None)], &[]).await;
    anibridge::seed_tmdb_movies_for_tests(&[(777, Some(200), None)]).await;
    let mock = mock_title_search(&[(300, "Another Show", "", "TV", Some(12), Some(2026))]).await;
    point_providers_at(&mock);
    let db = in_memory_pool().await;
    seed_sonarr_state(&db).await;
    seed_radarr_state(&db).await;
    for (anilist_id, title, format, episodes) in
        [(100, "Test Show", "TV", 12), (200, "Test Film", "MOVIE", 1)]
    {
        let id = seed_series(&db, anilist_id, title).await;
        sqlx::query("UPDATE series SET format = ?, episodes = ? WHERE id = ?")
            .bind(format)
            .bind(episodes)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }
    let state = build_test_app_state(db, None);
    let sonarr = (sonarr_router(state.clone()), "/api/v3/series", SONARR_KEY);
    let radarr = (radarr_router(state), "/radarr/api/v3/movie", RADARR_KEY);
    let look_up =
        async |(app, route, key): &(axum::Router, &str, &str), term: &str, agent: &str| {
            let request = Request::builder()
                .uri(format!("{route}/lookup?term={}", urlencoding::encode(term)))
                .header("x-api-key", *key)
                .header("user-agent", agent)
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{route} {term} {agent}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()
        };
    let searches = async || mock.received_requests().await.unwrap().len();

    let qui = "qui/v1.40.0 (linux amd64)";
    let show = look_up(&sonarr, "Test Show", qui).await;
    assert_eq!(show[0]["tvdbId"], 4242, "{show}");
    let film = look_up(&radarr, "Test Film", qui).await;
    assert_eq!(film[0]["tmdbId"], 777, "{film}");
    for (app, term) in [
        (&sonarr, "Another Show"),
        (&radarr, "Another Show"),
        (&radarr, "Test Show"),
    ] {
        assert_eq!(look_up(app, term, qui).await, json!([]), "{term}");
    }
    assert_eq!(searches().await, 0);

    // Seerr looks for what isn't there yet.
    let found = look_up(&sonarr, "Another Show", "axios/1.13.2").await;
    assert_eq!(found[0]["title"], "Another Show", "{found}");
    assert_eq!(searches().await, 1);

    // cross-seed hands a blank IMDb id on to the trackers.
    for shown in [&show[0], &film[0], &found[0]] {
        assert!(shown.get("imdbId").is_none(), "{shown}");
    }
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;
}
