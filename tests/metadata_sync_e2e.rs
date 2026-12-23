//! Wiremock coverage for `services::metadata_sync`'s full refresh: the
//! AniList fetch, the series row, `metadata_cache`, relations and the
//! episode cache. Tests hold `ENV_LOCK` while they set the process-wide
//! `RYOKAN_ANILIST_API_BASE`.
//!
//! The basic fixtures stay self-contained: a one-episode MOVIE asks no
//! episode provider, empty `relations.edges` walks nothing, and `idMal:
//! null` with blank titles gives the AniList failure paths no fallback.

use ryokan::models::{config, local_metadata, metadata_cache, series};
use ryokan::services::{anibridge, anilist, metadata_sync, monitoring, rss};
use ryokan::test_support::{build_test_app_state, in_memory_pool};
use serde_json::json;
use sqlx::SqlitePool;
use std::sync::LazyLock;
use tokio::sync::Mutex;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serializes tests that set the process-wide provider base variables.
static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Detail response for AniList `Media(id: $id, idMal: $idMal)`: a
/// one-episode MOVIE, so the episode cache asks no provider.
fn media_detail_response(id: i64) -> serde_json::Value {
    json!({
        "data": {
            "Media": {
                "id": id,
                "idMal": null,
                "title": {
                    "romaji": "Test Movie",
                    "english": "Test Movie EN",
                    "native": "テスト"
                },
                "synonyms": [],
                "coverImage": {
                    "large": "https://example/cover.jpg",
                    "extraLarge": "https://example/cover-xl.jpg"
                },
                "bannerImage": "https://example/banner.jpg",
                "format": "MOVIE",
                "status": "FINISHED",
                "episodes": 1,
                "duration": 120,
                "season": null,
                "seasonYear": 2020,
                "endDate": { "year": 2020 },
                "description": "Self-contained AL fixture for metadata_sync.",
                "genres": ["Action", "Drama"],
                "averageScore": 75,
                "nextAiringEpisode": null,
                "streamingEpisodes": [],
                "relations": { "edges": [] }
            }
        }
    })
}

/// Seed one series row and return its id. Titles are blank so the
/// failure path has no title to search Kitsu with.
async fn seed_minimal_series(db: &SqlitePool, anilist_id: i64) -> i64 {
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name, status, format) \
         VALUES (?, '', '', '', 'FINISHED', 'MOVIE')",
    )
    .bind(anilist_id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query_scalar::<_, i64>("SELECT id FROM series WHERE anilist_id = ?")
        .bind(anilist_id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// TV variant of the seed helper, so the episode cache asks the episode
/// providers.
async fn seed_minimal_series_tv(db: &SqlitePool, anilist_id: i64) -> i64 {
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name, status, format) \
         VALUES (?, '', '', '', 'FINISHED', 'TV')",
    )
    .bind(anilist_id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query_scalar::<_, i64>("SELECT id FROM series WHERE anilist_id = ?")
        .bind(anilist_id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn refresh_series_metadata_writes_cache_on_happy_al_response() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    // AniList's "temporarily disabled" 403 refuses any request without a
    // Referer, so a call site that bypasses `anilist_post` 404s here
    // instead of quietly landing on the MAL fallback in production.
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("referer", anilist::ANILIST_REFERER))
        .and(body_string_contains("Media(id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(media_detail_response(2026)))
        .mount(&mock)
        .await;
    // No Jikan call for a one-episode MOVIE: `fetch_mal_episodes` asks
    // only for an episodic format or more than one episode.
    Mock::given(method("GET"))
        .and(path("/anime/1/episodes")) // unreached path, just a sentinel
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/anime/\d+/episodes$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;
    // Nor Kitsu: a one-episode entry needs no backfill.
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    // SAFETY: serialized via ENV_LOCK; other test binaries are other
    // processes.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 2026).await;
    let tracked = series::get_by_id(&db, series_id)
        .await
        .unwrap()
        .expect("seeded series exists");

    let detail = metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("refresh should succeed against the wiremock fixture");

    assert_eq!(detail.id, 2026);
    assert_eq!(detail.title_english, "Test Movie EN");
    assert_eq!(detail.format, "MOVIE");

    let cached = metadata_cache::get_by_series_id(&db, series_id)
        .await
        .unwrap()
        .expect("metadata_cache row should exist");
    assert_eq!(cached.detail.id, 2026);
    assert_eq!(cached.detail.title_english, "Test Movie EN");

    let genres: Vec<String> =
        sqlx::query_scalar("SELECT genre FROM series_genres WHERE series_id = ? ORDER BY genre")
            .bind(series_id)
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(genres, vec!["Action".to_string(), "Drama".to_string()]);

    let refreshed = series::get_by_id(&db, series_id)
        .await
        .unwrap()
        .expect("series row");
    assert_eq!(refreshed.title_english, "Test Movie EN");
    assert_eq!(refreshed.season_year, Some(2020));
    assert_eq!(refreshed.end_year, Some(2020));
    assert_eq!(refreshed.episodes, Some(1));

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_series_metadata_returns_error_on_al_5xx_with_no_fallback_signal() {
    // AniList down, and a series with no MAL id and no titles has no
    // fallback, so the refresh returns Err.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 7777).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;
    assert!(result.is_err(), "5xx without fallback signal must Err");

    let cached = metadata_cache::get_by_series_id(&db, series_id)
        .await
        .unwrap();
    assert!(cached.is_none(), "5xx must not poison metadata_cache");

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_series_metadata_returns_rate_limit_error_on_al_429() {
    // A throttled AniList is waited for, not replaced by MAL data (that
    // would burn Jikan's budget on every sweep). The Err is tagged for
    // `is_rate_limit_error` and the refresh defers.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    // AniList's 429 carries X-RateLimit-Remaining=0 and
    // X-RateLimit-Reset=<epoch>, from which the cooldown is computed.
    let reset_at = (std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 60) as i64;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("X-RateLimit-Limit", "30")
                .insert_header("X-RateLimit-Remaining", "0")
                .insert_header("X-RateLimit-Reset", reset_at.to_string()),
        )
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 8888).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;
    let err = result.expect_err("429 must surface as Err");
    assert!(
        anilist::is_rate_limit_error(&err),
        "expected rate-limit-tagged error, got: {err}"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// MOVIE response with caller-chosen titles, for the episode cache's
/// English, then romaji, then native title fallback.
fn movie_detail_response_with_titles(
    id: i64,
    romaji: &str,
    english: &str,
    native: &str,
) -> serde_json::Value {
    json!({
        "data": {
            "Media": {
                "id": id,
                "idMal": null,
                "title": {
                    "romaji": romaji,
                    "english": english,
                    "native": native,
                },
                "synonyms": [],
                "coverImage": {
                    "large": "https://example/cover.jpg",
                    "extraLarge": "https://example/cover-xl.jpg"
                },
                "bannerImage": "https://example/banner.jpg",
                "format": "MOVIE",
                "status": "FINISHED",
                "episodes": 1,
                "duration": 120,
                "season": null,
                "seasonYear": 2020,
                "endDate": { "year": 2020 },
                "description": "Title-fallback fixture for build_episode_cache.",
                "genres": [],
                "averageScore": null,
                "nextAiringEpisode": null,
                "streamingEpisodes": [],
                "relations": { "edges": [] }
            }
        }
    })
}

/// A three-episode TV show with a MAL id, so the episode cache asks
/// Jikan.
fn tv_media_detail_response(id: i64, mal_id: i64) -> serde_json::Value {
    tv_media_detail_response_with_format(id, mal_id, "TV", 3)
}

/// `tv_media_detail_response` with a chosen format and episode count,
/// for `fetch_mal_episodes`' gate (`episodic_format || episodes > 1`).
fn tv_media_detail_response_with_format(
    id: i64,
    mal_id: i64,
    format: &str,
    episodes: i32,
) -> serde_json::Value {
    json!({
        "data": {
            "Media": {
                "id": id,
                "idMal": mal_id,
                "title": {
                    "romaji": "Test TV Show",
                    "english": "Test TV Show EN",
                    "native": "テスト"
                },
                "synonyms": [],
                "coverImage": {
                    "large": "https://example/cover.jpg",
                    "extraLarge": "https://example/cover-xl.jpg"
                },
                "bannerImage": "https://example/banner.jpg",
                "format": format,
                "status": "FINISHED",
                "episodes": episodes,
                "duration": 24,
                "season": "WINTER",
                "seasonYear": 2024,
                "endDate": { "year": 2024 },
                "description": "TV-shape fixture for the build_episode_cache path.",
                "genres": ["Action"],
                "averageScore": 80,
                "nextAiringEpisode": null,
                "streamingEpisodes": [],
                "relations": { "edges": [] }
            }
        }
    })
}

#[tokio::test]
async fn refresh_series_metadata_tv_format_merges_jikan_episode_titles() {
    // A TV show with a MAL id gets its episode titles from Jikan; the
    // fallbacks apply only where Jikan has none.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(tv_media_detail_response(5555, 99999)),
        )
        .mount(&mock)
        .await;

    // Three episodes with distinct titles.
    Mock::given(method("GET"))
        .and(path("/anime/99999/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                { "mal_id": 1, "episode_id": 1, "title": "Pilot Episode",
                  "aired": "2024-01-01T00:00:00+00:00" },
                { "mal_id": 2, "episode_id": 2, "title": "Second Steps",
                  "aired": "2024-01-08T00:00:00+00:00" },
                { "mal_id": 3, "episode_id": 3, "title": "Resolution",
                  "aired": "2024-01-15T00:00:00+00:00" },
            ]
        })))
        .expect(1..)
        .mount(&mock)
        .await;
    // Every Jikan title is present, so Kitsu is not asked.
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, 5555).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    let detail = metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("TV refresh should succeed against the wiremock fixture");
    assert_eq!(detail.id, 5555);
    assert_eq!(detail.format, "TV");
    assert_eq!(detail.id_mal, Some(99999));

    let episodes = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .expect("episode-map fetch");
    assert_eq!(episodes.len(), 3, "all 3 episodes must be cached");
    assert_eq!(
        episodes.get(&1).map(|e| e.title.as_str()),
        Some("Pilot Episode")
    );
    assert_eq!(
        episodes.get(&2).map(|e| e.title.as_str()),
        Some("Second Steps")
    );
    assert_eq!(
        episodes.get(&3).map(|e| e.title.as_str()),
        Some("Resolution")
    );
    // The per-episode source column, which the UI shows.
    assert_eq!(
        episodes.get(&1).map(|e| e.source.as_str()),
        Some("jikan"),
        "Jikan-sourced episodes must be tagged accordingly"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_series_metadata_movie_with_single_episode_skips_jikan_fetch() {
    // A one-episode MOVIE fails both halves of `fetch_mal_episodes`'
    // gate, so Jikan is never asked (`.expect(0)`). The MAL id is set so
    // a wrongly open gate would show as a Jikan call.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    let mut detail = media_detail_response(7200);
    detail["data"]["Media"]["idMal"] = serde_json::json!(72001);
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(detail))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/anime/\d+/episodes$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 7200).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("MOVIE+1ep refresh succeeds without Jikan fetch");

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_series_metadata_movie_format_with_multi_episodes_still_fetches_jikan() {
    // A three-episode MOVIE is not an episodic format but has more than
    // one episode, so Jikan is asked: the gate is an OR.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            tv_media_detail_response_with_format(7100, 71001, "MOVIE", 3),
        ))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/71001/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                { "mal_id": 1, "episode_id": 1, "title": "Part One",
                  "aired": "2024-01-01T00:00:00+00:00" },
                { "mal_id": 2, "episode_id": 2, "title": "Part Two",
                  "aired": "2024-01-08T00:00:00+00:00" },
                { "mal_id": 3, "episode_id": 3, "title": "Part Three",
                  "aired": "2024-01-15T00:00:00+00:00" },
            ]
        })))
        .expect(1..)
        .mount(&mock)
        .await;
    // Jikan returned every title, so no Kitsu backfill.
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 7100).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("MOVIE+ep_count>1 refresh succeeds via Jikan path");

    let episodes = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .expect("episode-map fetch");
    assert_eq!(episodes.len(), 3);
    assert_eq!(
        episodes.get(&1).map(|e| e.title.as_str()),
        Some("Part One"),
        "MOVIE+multi-episode must hit the Jikan-first merge ladder"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_series_metadata_tv_format_falls_back_to_series_title_when_jikan_empty() {
    // Jikan returns no episodes. For a multi-episode show the series
    // title is no fallback, so episodes are cached with empty titles.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(tv_media_detail_response(6666, 88888)),
        )
        .mount(&mock)
        .await;
    // Jikan answers with no episodes.
    Mock::given(method("GET"))
        .and(path("/anime/88888/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(1..)
        .mount(&mock)
        .await;
    // Jikan had no titles, so Kitsu is asked, through its `/mappings`
    // lookup by MAL id (no mapping here). The title search below must
    // stay untouched when a MAL id is known.
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "included": []})))
        .expect(1..)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, 6666).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("TV refresh succeeds even when Jikan has no episodes");

    let episodes = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .expect("episode-map fetch");
    assert_eq!(episodes.len(), 3, "episode rows must still be created");
    // Empty titles, source tagged as the series-level fallback.
    for ep_num in 1..=3 {
        let ep = episodes.get(&ep_num).expect("episode row present");
        assert!(
            ep.title.is_empty(),
            "TV episode without Jikan title must be empty (got {:?})",
            ep.title
        );
        assert_eq!(
            ep.source.as_str(),
            "series",
            "fallback rows must be tagged 'series'"
        );
    }

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_series_metadata_movie_falls_back_to_romaji_when_english_empty() {
    // A one-episode entry with no English title takes the romaji one
    // as its episode title.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(movie_detail_response_with_titles(
                7001,
                "Test Romaji",
                "",
                "テスト",
            )),
        )
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 7001).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("refresh");

    let episodes = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .expect("episode-map fetch");
    let ep1 = episodes.get(&1).expect("episode 1 present");
    assert_eq!(
        ep1.title, "Test Romaji",
        "empty title_english must fall through to title_romaji"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_series_metadata_movie_falls_back_to_native_when_english_and_romaji_empty() {
    // With no English and no romaji title, the native one is used.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(movie_detail_response_with_titles(
                7002,
                "",
                "",
                "テスト",
            )),
        )
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 7002).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("refresh");

    let episodes = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .expect("episode-map fetch");
    let ep1 = episodes.get(&1).expect("episode 1 present");
    assert_eq!(
        ep1.title, "テスト",
        "both english and romaji empty must fall through to title_native"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// A request that adds several series (a Seerr request for a show of
/// several seasons) asks AniList for their air dates once, and for the
/// kept year only when one of them can have a slot in it
/// (`airing_refresh::past_to_ask`), not once per series.
#[tokio::test]
async fn the_air_dates_of_one_request_s_series_are_asked_for_together() {
    use ryokan::services::airing_refresh;
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("airingSchedules"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "Page": { "pageInfo": { "hasNextPage": false }, "airingSchedules": [] } }
        })))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    let mut ids = Vec::new();
    for (anilist_id, status, end_year) in [
        (71001, "FINISHED", Some(2015)),
        (71002, "FINISHED", Some(2016)),
        (71003, "NOT_YET_RELEASED", None),
        // Held under MyAnimeList alone: AniList has no schedule for it.
        (-71004, "CURRENTLY_AIRING", None),
    ] {
        let id =
            ryokan::test_support::seed_series(&db, anilist_id, &format!("S{anilist_id}")).await;
        sqlx::query("UPDATE series SET status = ?, end_year = ? WHERE id = ?")
            .bind(status)
            .bind(end_year)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        ids.push(id);
    }
    // Two seasons that ended years ago and one that has not started:
    // nothing of theirs is in the kept year, so the usual stretch is all
    // there is to ask, once for the three of them.
    airing_refresh::refresh_for_added(&db, &ids).await.unwrap();
    let asked = mock.received_requests().await.unwrap();
    assert_eq!(asked.len(), 1);
    let body = String::from_utf8_lossy(&asked[0].body).to_string();
    assert!(body.contains("71001") && body.contains("71002") && body.contains("71003"));
    assert!(!body.contains("71004"), "{body}");

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn refresh_all_series_metadata_skips_when_anilist_is_unreachable() {
    // A series whose fetch fails is counted as failed and the sweep
    // goes on; the (refreshed, failed) counts are what the System
    // handler reports.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    seed_minimal_series(&db, 9999).await;

    let (refreshed, failed) = metadata_sync::refresh_all_series_metadata(&db)
        .await
        .expect("no other sweep holds the lock");
    assert_eq!(refreshed, 0);
    assert_eq!(failed, 1);

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// One `episode_cache` row shaped like the Jikan negative-cache
/// sentinel (`episode_number = 0`, `title = "__RYOKAN_EMPTY__"`), the
/// state a `data: []` Tenrai answer leaves behind for seven days.
async fn seed_jikan_sentinel(db: &SqlitePool, mal_id: i64) {
    sqlx::query(
        "INSERT INTO episode_cache (mal_id, episode_number, title, aired) \
         VALUES (?, 0, '__RYOKAN_EMPTY__', '')",
    )
    .bind(mal_id)
    .execute(db)
    .await
    .unwrap();
}

async fn jikan_sentinel_rows(db: &SqlitePool, mal_id: i64) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM episode_cache WHERE mal_id = ? AND episode_number = 0")
        .bind(mal_id)
        .fetch_one(db)
        .await
        .unwrap()
}

fn jikan_three_episodes() -> serde_json::Value {
    json!({
        "data": [
            { "mal_id": 1, "episode_id": 1, "title": "Pilot Episode",
              "aired": "2024-01-01T00:00:00+00:00" },
            { "mal_id": 2, "episode_id": 2, "title": "Second Steps",
              "aired": "2024-01-08T00:00:00+00:00" },
            { "mal_id": 3, "episode_id": 3, "title": "Resolution",
              "aired": "2024-01-15T00:00:00+00:00" },
        ]
    })
}

#[tokio::test]
async fn manual_rebuild_drops_the_jikan_negative_cache_and_refetches_titles() {
    // "Rebuild metadata cache" drops the series' Jikan episode cache
    // first, the 7-day empty sentinel included, and reads Tenrai again
    // (`.expect(1..)` on the episodes mock).
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(tv_media_detail_response(5556, 88888)),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/88888/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jikan_three_episodes()))
        .expect(1..)
        .mount(&mock)
        .await;
    // Neither Kitsu surface may be touched once Tenrai has titles.
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "included": []})))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, 5556).await;
    seed_jikan_sentinel(&db, 88888).await;

    let (rebuilt, skipped, failed) = metadata_sync::rebuild_cached_metadata_for_all(&db)
        .await
        .expect("no other sweep holds the lock");
    assert_eq!((rebuilt, skipped, failed), (1, 0, 0));

    assert_eq!(
        jikan_sentinel_rows(&db, 88888).await,
        0,
        "the rebuild must drop the negative-cache sentinel"
    );
    let episodes = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .unwrap();
    assert_eq!(episodes.len(), 3);
    assert_eq!(
        episodes
            .get(&1)
            .map(|e| (e.title.as_str(), e.source.as_str())),
        Some(("Pilot Episode", "jikan"))
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn manual_rebuild_forgets_kitsu_s_answer_for_the_series_mal_id() {
    // The episode-title fallback remembers Kitsu's "no mapping" for
    // three days in memory. "Rebuild metadata cache" promises to ask
    // the providers again, so it forgets that answer for each series'
    // MAL id, as it drops the Jikan episode cache: the next fallback
    // asks Kitsu's `/mappings` again. `.expect(2)` is the assertion.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(tv_media_detail_response(5558, 66660)),
        )
        .mount(&mock)
        .await;
    // Tenrai has the titles, so the rebuild itself never reaches Kitsu.
    Mock::given(method("GET"))
        .and(path("/anime/66660/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jikan_three_episodes()))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            "66660",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "included": []})))
        .expect(2)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    seed_minimal_series_tv(&db, 5558).await;

    // Kitsu says it has no mapping, and that is remembered: a second
    // lookup sends nothing.
    for _ in 0..2 {
        assert!(
            ryokan::services::kitsu::fetch_episode_titles_fallback(&db, Some(66660))
                .await
                .is_empty()
        );
    }

    let (rebuilt, skipped, failed) = metadata_sync::rebuild_cached_metadata_for_all(&db)
        .await
        .expect("no other sweep holds the lock");
    assert_eq!((rebuilt, skipped, failed), (1, 0, 0));

    // Asked again after the rebuild.
    assert!(
        ryokan::services::kitsu::fetch_episode_titles_fallback(&db, Some(66660))
            .await
            .is_empty()
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn manual_rebuild_asks_the_image_hosts_again_and_a_refresh_does_not() {
    // The image host's freshness (a month on AniList's) keeps a refresh
    // from asking about a cover for up to a week. The rebuild asks about
    // the series' own images again, conditionally, so an unchanged cover
    // is not downloaded.
    use sha2::{Digest, Sha256};
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    let mut cover = b"\xFF\xD8\xFF\xE0".to_vec();
    cover.extend_from_slice(format!("rebuild-asks-{}", std::process::id()).as_bytes());
    let cover_url = format!("{}/img/cover.jpg", mock.uri());
    let mut detail = media_detail_response(5561);
    detail["data"]["Media"]["coverImage"] = json!({ "large": cover_url, "extraLarge": cover_url });
    detail["data"]["Media"]["bannerImage"] = json!(null);
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(detail))
        .mount(&mock)
        .await;
    let fresh_for_a_month = "public, max-age=2678400";
    Mock::given(method("GET"))
        .and(path("/img/cover.jpg"))
        .and(wiremock::matchers::header_exists("if-modified-since"))
        .respond_with(ResponseTemplate::new(304).insert_header("cache-control", fresh_for_a_month))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/img/cover.jpg"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(cover.clone())
                .insert_header("last-modified", "Wed, 25 Nov 2026 07:35:48 GMT")
                .insert_header("cache-control", fresh_for_a_month),
        )
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, 5561).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    // (downloads, conditional requests) of the cover so far.
    let cover_requests = || async {
        let requests = mock.received_requests().await.unwrap();
        let of_cover = requests.iter().filter(|r| r.url.path() == "/img/cover.jpg");
        let conditional = of_cover
            .clone()
            .filter(|r| r.headers.contains_key("if-modified-since"))
            .count();
        (of_cover.count() - conditional, conditional)
    };

    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("first refresh");
    let (downloads, conditional) = cover_requests().await;
    assert!(downloads >= 1, "the cover was never downloaded");
    assert_eq!(conditional, 0);

    // A second refresh a day later, past the six hours every image
    // gets: the host called the image fresh, so nothing is asked.
    sqlx::query("UPDATE image_refs SET ask_after = ask_after - 86400")
        .execute(&db)
        .await
        .unwrap();
    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("second refresh");
    assert_eq!(cover_requests().await, (downloads, 0));

    // The rebuild asks about the series' own cover, once, and the 304
    // means no download.
    let (rebuilt, skipped, failed) = metadata_sync::rebuild_cached_metadata_for_all(&db)
        .await
        .expect("no other sweep holds the lock");
    assert_eq!((rebuilt, skipped, failed), (1, 0, 0));
    assert_eq!(cover_requests().await, (downloads, 1));

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
    let _ = std::fs::remove_file(
        ryokan::services::artwork::media_cache_dir()
            .join("blobs")
            .join(format!("{}.jpg", hex::encode(Sha256::digest(&cover)))),
    );
}

#[tokio::test]
async fn refresh_with_a_jikan_sentinel_takes_kitsu_titles_by_mal_id_not_by_title() {
    // The periodic refresh honors the sentinel (no Tenrai call), so the
    // Kitsu fallback runs. It resolves through Kitsu's MAL-id mapping,
    // never the title search, which matched "Gabriel DropOut Specials"
    // for "Dropout" (`.expect(0)` on `/anime`).
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(tv_media_detail_response(5557, 77777)),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/77777/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(jikan_three_episodes()))
        .expect(0)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            "77777",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": "4242",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Right Show",
                    "titles": { "en_jp": "Right Show" },
                    "subtype": "TV",
                    "status": "finished",
                    "episodeCount": 3,
                    "startDate": "2024-01-01"
                }
            }]
        })))
        .expect(1..)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/4242/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                { "id": "1", "type": "episodes", "attributes": {
                    "canonicalTitle": "Kitsu One", "number": 1, "relativeNumber": 1,
                    "airDate": "2024-01-01" } },
                { "id": "2", "type": "episodes", "attributes": {
                    "canonicalTitle": "Kitsu Two", "number": 2, "relativeNumber": 2,
                    "airDate": "2024-01-08" } },
                { "id": "3", "type": "episodes", "attributes": {
                    "canonicalTitle": "Kitsu Three", "number": 3, "relativeNumber": 3,
                    "airDate": "2024-01-15" } }
            ],
            "links": {}
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, 5557).await;
    seed_jikan_sentinel(&db, 77777).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("refresh should succeed against the wiremock fixture");

    assert_eq!(
        jikan_sentinel_rows(&db, 77777).await,
        1,
        "a plain refresh keeps the sentinel; only the rebuild drops it"
    );
    let episodes = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .unwrap();
    assert_eq!(episodes.len(), 3);
    assert_eq!(
        episodes
            .get(&2)
            .map(|e| (e.title.as_str(), e.source.as_str())),
        Some(("Kitsu Two", "kitsu"))
    );
    // The hand-off is visible in System → Logs.
    let kitsu_lines: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT level, message, detail FROM logs WHERE category = 'kitsu' ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(!kitsu_lines.is_empty(), "expected a Kitsu hand-off line");
    assert_eq!(kitsu_lines[0].0, "info");
    assert_eq!(
        kitsu_lines[0].1,
        "Episode titles for Test TV Show EN came from Kitsu"
    );
    assert!(
        kitsu_lines[0].2.contains("mal_id=Some(77777)")
            && kitsu_lines[0].2.contains("reason=mal_empty"),
        "{}",
        kitsu_lines[0].2
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// A series held under MyAnimeList alone: `anilist_id = -mal_id`. A
/// one-episode film, so the episode cache asks no provider.
async fn seed_mal_sourced_movie(db: &SqlitePool, mal_id: i64, title: &str) -> i64 {
    sqlx::query(
        "INSERT INTO series \
         (anilist_id, mal_id, title, title_romaji, folder_name, status, format, episodes) \
         VALUES (?, ?, ?, ?, '', 'FINISHED', 'MOVIE', 1)",
    )
    .bind(-mal_id)
    .bind(mal_id)
    .bind(title)
    .bind(title)
    .execute(db)
    .await
    .unwrap();
    sqlx::query_scalar::<_, i64>("SELECT id FROM series WHERE mal_id = ?")
        .bind(mal_id)
        .fetch_one(db)
        .await
        .unwrap()
}

/// What a refresh of a MAL-sourced series may ask while MAL is down:
/// AniList nothing at all, MAL's detail (which fails), then Kitsu.
async fn mal_is_down_for(mock: &MockServer, mal_id: i64) {
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/anime/{mal_id}/full")))
        .respond_with(ResponseTemplate::new(500))
        .expect(1..)
        .mount(mock)
        .await;
}

#[tokio::test]
async fn a_mal_sourced_series_refreshed_from_kitsu_keeps_its_mal_id() {
    // MAL is down and Kitsu knows the MAL id through its mapping. The
    // Kitsu detail carries Kitsu's own id (4244), which must not replace
    // the row's `-mal_id`: every AniList reader would take it for an
    // AniList entry.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    mal_is_down_for(&mock, 66101).await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            "66101",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": "4244",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Kitsu Title",
                    "titles": { "en_jp": "Kitsu Title" },
                    "subtype": "movie",
                    "status": "finished",
                    "episodeCount": 1,
                    "startDate": "2021-01-01"
                }
            }]
        })))
        .expect(1..)
        .mount(&mock)
        .await;
    // The mapping answered, so the title search is never reached.
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_mal_sourced_movie(&db, 66101, "Seeded Title").await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    let detail = metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("Kitsu's answer is a refresh");
    assert_eq!(detail.id, -66101, "the detail takes the MAL entry's id");
    assert_eq!(detail.id_mal, Some(66101));

    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(row.anilist_id, -66101);
    assert_eq!(row.mal_id, Some(66101));
    // It is the series' own entry, so its data is written.
    assert_eq!(row.title_romaji, "Kitsu Title");

    let cached = metadata_cache::get_by_series_id(&db, series_id)
        .await
        .unwrap()
        .expect("the refresh caches the detail");
    assert_eq!(cached.provider_id, -66101);
    assert_eq!(cached.detail.id, -66101);
    assert_eq!(cached.detail.id_mal, Some(66101));

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn a_mal_sourced_series_only_kitsu_answers_for_keeps_what_only_mal_names() {
    // A second season held under its MAL id, cached by a walk while MAL
    // was up. MAL is down now and Kitsu answers, naming no relations. Its
    // record is taken, but the links to the first season, the offset
    // counted over them and MAL's episode titles stay.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            "66202",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": "4245",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Kitsu Title Season 2",
                    "titles": { "en_jp": "Kitsu Title Season 2" },
                    "subtype": "TV",
                    "status": "finished",
                    "episodeCount": 2,
                    "startDate": "2021-01-01"
                }
            }]
        })))
        .expect(1..)
        .mount(&mock)
        .await;
    Mock::given(wiremock::matchers::any())
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO series \
         (anilist_id, mal_id, title, title_romaji, folder_name, status, format, episodes, \
          cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_known) \
         VALUES (-66202, 66202, 'Second', 'Second', '', 'FINISHED', 'TV', 2, 12, 'walk', 1)",
    )
    .execute(&db)
    .await
    .unwrap();
    let entry: anilist::AnimeDetail = serde_json::from_value(json!({
        "id": -66202, "id_mal": 66202, "title_romaji": "Second",
        "title_english": "", "title_native": "", "cover_url": "", "banner_url": "",
        "format": "TV", "status": "FINISHED", "status_display": "",
        "episodes": 2, "duration": null, "season": "", "season_year": 2021,
        "end_year": 2021, "description": "", "genres": [], "average_score": null,
        "average_score_display": null, "score_is_ten_point": false, "score_class": "",
        "next_airing_episode": null, "next_airing_at": null, "synonyms": [],
        "streaming_episodes": [], "relations": [{
            "id": -66201, "id_mal": 66201, "title_romaji": "First",
            "title_english": "", "title_native": "", "cover_url": "",
            "format": "TV", "status": "FINISHED", "status_display": "",
            "episodes": 12, "relation_type": "PREQUEL",
            "season_year": 2020, "media_type": "ANIME"
        }]
    }))
    .unwrap();
    metadata_cache::upsert_provider(&db, -66202, Some(66202), &entry)
        .await
        .unwrap();
    local_metadata::replace_relations_for_provider(&db, -66202, &entry)
        .await
        .unwrap();
    for (n, title) in [(1, "MAL One"), (2, "MAL Two")] {
        sqlx::query(
            "INSERT INTO episode_cache (mal_id, episode_number, title, aired) VALUES (66202, ?, ?, '')",
        )
        .bind(n)
        .bind(title)
        .execute(&db)
        .await
        .unwrap();
    }
    let links = async || -> Vec<(i64, i64, String)> {
        sqlx::query_as(
            "SELECT provider_id, related_provider_id, relation_type \
             FROM provider_relations_cache ORDER BY provider_id",
        )
        .fetch_all(&db)
        .await
        .unwrap()
    };
    let before = links().await;
    assert_eq!(before.len(), 2);

    for rebuild in [false, true] {
        if rebuild {
            let counts = metadata_sync::rebuild_cached_metadata_for_all(&db)
                .await
                .expect("no other sweep holds the lock");
            assert_eq!(counts, (1, 0, 0));
        } else {
            let counts = metadata_sync::refresh_all_series_metadata(&db)
                .await
                .expect("no other sweep holds the lock");
            assert_eq!(counts, (1, 0));
        }
        let row = series::get_by_anilist_id(&db, -66202)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title_romaji, "Kitsu Title Season 2");
        assert_eq!(row.cumulative_prior_episodes, 12, "rebuild: {rebuild}");
        assert_eq!(links().await, before, "rebuild: {rebuild}");
        let related: Vec<i64> = metadata_cache::get_by_series_id(&db, row.id)
            .await
            .unwrap()
            .expect("the refresh caches the detail")
            .detail
            .relations
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(related, [-66201], "rebuild: {rebuild}");
        let episodes = local_metadata::get_episode_map_for_series(&db, row.id)
            .await
            .unwrap();
        assert_eq!(
            [1, 2].map(|n| episodes[&n].title.as_str()),
            ["MAL One", "MAL Two"],
            "rebuild: {rebuild}"
        );
    }

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn a_kitsu_title_match_is_not_written_over_a_mal_sourced_series() {
    // MAL is down and Kitsu has no mapping for the MAL id, which leaves
    // Kitsu's title search: a fuzzy match (here the show's specials)
    // under Kitsu's own id. It must not replace the series' title,
    // format, episode count or id.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    mal_is_down_for(&mock, 66102).await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "included": []})))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "999",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Fuzzy Target Specials",
                    "titles": { "en_jp": "Fuzzy Target Specials" },
                    "subtype": "special",
                    "status": "finished",
                    "episodeCount": 3,
                    "startDate": "2019-01-01"
                }
            }]
        })))
        .expect(1..)
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_mal_sourced_movie(&db, 66102, "Fuzzy Target").await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();

    let detail = metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("a fallback answer that is not written is still an answer");
    assert_eq!(detail.id, 999, "the title search's answer keeps Kitsu's id");

    let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    assert_eq!(row.anilist_id, -66102);
    assert_eq!(
        (row.title.as_str(), row.format.as_str(), row.episodes),
        ("Fuzzy Target", "MOVIE", Some(1)),
        "a fuzzy match is never the series' own data"
    );
    assert!(
        metadata_cache::get_by_series_id(&db, series_id)
            .await
            .unwrap()
            .is_none(),
        "nothing is cached from it either"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// One `Page.media` node for the by-MAL-id detail query.
fn split_node(id: i64, mal_id: i64, english: &str) -> serde_json::Value {
    json!({
        "id": id,
        "idMal": mal_id,
        "title": { "romaji": english, "english": english, "native": "" },
        "synonyms": [],
        "coverImage": { "large": "", "extraLarge": "" },
        "format": "ONA",
        "status": "RELEASING",
        "episodes": 1,
        "seasonYear": 2026,
        "endDate": { "year": null },
        "genres": [],
        "streamingEpisodes": [],
        "relations": { "edges": [] }
    })
}

#[tokio::test]
async fn reconcile_leaves_a_split_mal_entry_as_a_mal_series() {
    // AniList splits MAL 61469 into Steel Ball Run's 1st STAGE and
    // 2nd - 3rd STAGE. `Media(idMal:)` answers with just one of them;
    // the `Page` query sees both, so the row stays a MAL series. A MAL
    // id with one AniList entry is promoted.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("media(idMal"))
        .and(body_string_contains(r#""idMal":61469"#))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "Page": { "media": [
                split_node(190327, 61469, "SBR 1st STAGE"),
                split_node(210482, 61469, "SBR 2nd - 3rd STAGE"),
            ] } }
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("media(idMal"))
        .and(body_string_contains(r#""idMal":1}"#))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "Page": { "media": [split_node(1, 1, "Cowboy Bebop")] } }
        })))
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    for (mal_id, title) in [(61469, "STEEL BALL RUN"), (1, "Cowboy Bebop")] {
        sqlx::query(
            "INSERT INTO series (anilist_id, mal_id, title, title_romaji, folder_name) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(-mal_id)
        .bind(mal_id)
        .bind(title)
        .bind(title)
        .bind(title)
        .execute(&db)
        .await
        .unwrap();
    }
    let state = ryokan::test_support::build_test_app_state(db.clone(), None);
    let axum::Json(report) =
        ryokan::handlers::library::crud::reconcile_fallbacks(axum::extract::State(state))
            .await
            .unwrap();

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }

    assert_eq!(report["checked"], 2, "{report}");
    assert_eq!(report["upgraded"], 1, "{report}");
    let split = series::get_by_mal_id(&db, 61469).await.unwrap().unwrap();
    assert_eq!(
        split.anilist_id, -61469,
        "a split MAL entry is never guessed"
    );
    let bebop = series::get_by_mal_id(&db, 1).await.unwrap().unwrap();
    assert_eq!(bebop.anilist_id, 1);
    let warned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' \
         AND message LIKE 'STEEL BALL RUN stays a MyAnimeList series%' \
         AND detail LIKE '%anilist_ids=190327, 210482%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(warned, 1);
    // What was learned here holds for an add of one of the entries too.
    let part = series::get_by_mal_id_for_entry(&db, 210482, 61469)
        .await
        .unwrap();
    assert!(part.is_none(), "the MAL series is neither part");
}

/// A `Media` node for the relation-tree fixture: a one-episode movie
/// with no MAL id and no covers, so caching it fetches nothing else,
/// whose relations name `related` as anime.
fn tree_node(id: i64, related: &[i64]) -> serde_json::Value {
    let edges: Vec<serde_json::Value> = related
        .iter()
        .map(|rid| {
            json!({
                "relationType": "SIDE_STORY",
                "node": {
                    "id": rid,
                    "idMal": null,
                    "title": { "romaji": format!("Entry {rid}"), "english": null, "native": null },
                    "format": "MOVIE",
                    "status": "FINISHED",
                    "episodes": 1,
                    "coverImage": { "large": null },
                    "type": "ANIME",
                    "seasonYear": 2020
                }
            })
        })
        .collect();
    json!({
        "id": id,
        "idMal": null,
        "title": { "romaji": format!("Entry {id}"), "english": null, "native": null },
        "synonyms": [],
        "coverImage": { "large": null, "extraLarge": null },
        "bannerImage": null,
        "format": "MOVIE",
        "status": "FINISHED",
        "episodes": 1,
        "seasonYear": 2020,
        "endDate": { "year": 2020 },
        "genres": [],
        "streamingEpisodes": [],
        "relations": { "edges": edges }
    })
}

/// Answers the by-id detail query and the `id_in` batch query for a
/// fixed relation tree, counting each kind.
struct TreeResponder {
    tree: std::collections::HashMap<i64, Vec<i64>>,
    single: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    batch: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// When set, every node gets art on this host ([`with_art`]).
    art_base: Option<String>,
}

/// Gives a [`tree_node`] a cover and a banner, and each of its relation
/// edges a cover, at `<base>/img/<id>-<kind>.jpg`.
fn with_art(mut node: serde_json::Value, base: &str) -> serde_json::Value {
    let id = node["id"].as_i64().unwrap();
    node["coverImage"] = json!({
        "large": format!("{base}/img/{id}-large.jpg"),
        "extraLarge": format!("{base}/img/{id}-xl.jpg")
    });
    node["bannerImage"] = json!(format!("{base}/img/{id}-banner.jpg"));
    for edge in node["relations"]["edges"].as_array_mut().unwrap() {
        let rid = edge["node"]["id"].as_i64().unwrap();
        edge["node"]["coverImage"] = json!({ "large": format!("{base}/img/{rid}-edge.jpg") });
    }
    node
}

impl wiremock::Respond for TreeResponder {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        use std::sync::atomic::Ordering;
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let node = |id: i64| {
            let node = tree_node(id, self.tree.get(&id).map_or(&[][..], |v| v));
            match &self.art_base {
                Some(base) => with_art(node, base),
                None => node,
            }
        };
        if let Some(ids) = body["variables"]["ids"].as_array() {
            self.batch.fetch_add(1, Ordering::SeqCst);
            let media: Vec<_> = ids.iter().filter_map(|v| v.as_i64()).map(node).collect();
            return ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "Page": { "media": media } } }));
        }
        let id = body["variables"]["id"]
            .as_i64()
            .expect("a by-id detail query");
        self.single.fetch_add(1, Ordering::SeqCst);
        ResponseTemplate::new(200).set_body_json(json!({ "data": { "Media": node(id) } }))
    }
}

#[tokio::test]
async fn relation_tree_is_fetched_in_batches_not_one_request_per_entry() {
    // The root names 25 entries; the first of them names 5 more. Each
    // level of the walk goes in `id_in` batches of 25, so the 30
    // uncached relations cost 2 requests (25, then 5) beside the
    // root's own, not one request each.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    const ROOT: i64 = 7_700_000;
    let level_one: Vec<i64> = (1..=25).map(|n| ROOT + n).collect();
    let level_two: Vec<i64> = (26..=30).map(|n| ROOT + n).collect();
    let mut tree = std::collections::HashMap::new();
    tree.insert(ROOT, level_one.clone());
    // A link back to the root, as AniList's relations have, is not refetched.
    let mut first = level_two.clone();
    first.push(ROOT);
    tree.insert(level_one[0], first);

    let single = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let batch = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(TreeResponder {
            tree,
            single: single.clone(),
            batch: batch.clone(),
            art_base: None,
        })
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, ROOT).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    result.expect("refresh succeeds");

    use std::sync::atomic::Ordering;
    let (single, batch) = (single.load(Ordering::SeqCst), batch.load(Ordering::SeqCst));
    assert_eq!(
        (single, batch),
        (1, 2),
        "root by id, then one batch per level"
    );

    // Every entry of the tree is cached, as the per-id walk cached it.
    for id in level_one.iter().chain(&level_two) {
        assert!(
            metadata_cache::get_by_provider_id(&db, *id)
                .await
                .unwrap()
                .is_some(),
            "entry {id} cached"
        );
    }
}

#[tokio::test]
async fn a_refresh_caches_the_series_art_and_its_cards_but_no_relative_s_own_art() {
    // The relation walk caches no relative's own cover and banner (nor
    // the series' own a second time under its provider keys): only the
    // page of an entry outside the library reads them, and that page
    // caches them when viewed. Caching them on add cost 22.9 MB for
    // Attack on Titan.
    use sha2::{Digest, Sha256};
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    const ROOT: i64 = 7_800_000;
    let (a, b, c) = (ROOT + 1, ROOT + 2, ROOT + 3);
    // The root names a and b; a names c, which has relations of its own.
    let mut tree = std::collections::HashMap::new();
    tree.insert(ROOT, vec![a, b]);
    tree.insert(a, vec![c, ROOT]);
    tree.insert(c, vec![a, ROOT + 4]);

    let mock = MockServer::start().await;
    let mut image = b"\xFF\xD8\xFF\xE0".to_vec();
    image.extend_from_slice(format!("tree-art-{}", std::process::id()).as_bytes());
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/img/"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(image.clone()))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(TreeResponder {
            tree,
            single: Default::default(),
            batch: Default::default(),
            art_base: Some(mock.uri()),
        })
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, ROOT).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    let _ = std::fs::remove_file(
        ryokan::services::artwork::media_cache_dir()
            .join("blobs")
            .join(format!("{}.jpg", hex::encode(Sha256::digest(&image)))),
    );
    result.expect("refresh succeeds");
    for id in [a, b, c, ROOT + 4] {
        assert!(
            metadata_cache::get_by_provider_id(&db, id)
                .await
                .unwrap()
                .is_some(),
            "the walk still caches entry {id}"
        );
    }

    let keys: Vec<String> =
        sqlx::query_scalar("SELECT cache_key FROM image_refs ORDER BY cache_key")
            .fetch_all(&db)
            .await
            .unwrap();
    let mut want = vec![
        format!("series-{series_id}-banner"),
        format!("series-{series_id}-cover"),
        format!("series-{series_id}-relation-al-{a}-cover"),
        format!("series-{series_id}-relation-al-{b}-cover"),
    ];
    want.sort();
    assert_eq!(keys, want, "no provider- keys");

    let mut fetched: Vec<String> = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .filter(|p| p.starts_with("/img/"))
        .collect();
    fetched.sort();
    let mut want = vec![
        format!("/img/{ROOT}-xl.jpg"),
        format!("/img/{ROOT}-banner.jpg"),
        format!("/img/{a}-edge.jpg"),
        format!("/img/{b}-edge.jpg"),
    ];
    want.sort();
    assert_eq!(
        fetched, want,
        "the series' cover and banner and its direct relations' covers, once each"
    );
    anilist::reset_state_for_tests();
}

/// Answers the by-id detail query and the `id_in` batch query from
/// `nodes`, and writes down every id asked for, either way.
struct AskedResponder {
    nodes: std::collections::HashMap<i64, serde_json::Value>,
    asked: std::sync::Arc<std::sync::Mutex<Vec<i64>>>,
}

impl wiremock::Respond for AskedResponder {
    fn respond(&self, req: &wiremock::Request) -> ResponseTemplate {
        let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
        let mut asked = self.asked.lock().unwrap();
        if let Some(ids) = body["variables"]["ids"].as_array() {
            let ids: Vec<i64> = ids.iter().filter_map(|v| v.as_i64()).collect();
            asked.extend(&ids);
            let media: Vec<_> = ids.iter().filter_map(|id| self.nodes.get(id)).collect();
            return ResponseTemplate::new(200)
                .set_body_json(json!({ "data": { "Page": { "media": media } } }));
        }
        let id = body["variables"]["id"]
            .as_i64()
            .expect("a by-id detail query");
        asked.push(id);
        ResponseTemplate::new(200).set_body_json(json!({ "data": { "Media": self.nodes[&id] } }))
    }
}

/// `tree_node` with another status.
fn node_with_status(id: i64, related: &[i64], status: &str) -> serde_json::Value {
    let mut node = tree_node(id, related);
    node["status"] = json!(status);
    node
}

/// The detail a walk stored for `node` (an AniList `Media` node of the
/// [`tree_node`] shape), with its one-episode list, `age` ago.
async fn seed_walked_entry(db: &SqlitePool, node: &serde_json::Value, age: &str) {
    let id = node["id"].as_i64().unwrap();
    let related: Vec<serde_json::Value> = node["relations"]["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|edge| {
            let n = &edge["node"];
            json!({
                "id": n["id"], "id_mal": null, "title_romaji": n["title"]["romaji"],
                "title_english": "", "title_native": "", "cover_url": "",
                "format": n["format"], "status": n["status"], "status_display": "",
                "episodes": n["episodes"], "relation_type": edge["relationType"],
                "season_year": n["seasonYear"], "media_type": n["type"]
            })
        })
        .collect();
    let detail: anilist::AnimeDetail = serde_json::from_value(json!({
        "id": id, "id_mal": null, "title_romaji": node["title"]["romaji"],
        "title_english": "", "title_native": "", "cover_url": "", "banner_url": "",
        "format": node["format"], "status": node["status"], "status_display": "",
        "episodes": node["episodes"], "duration": null, "season": "", "season_year": 2020,
        "end_year": 2020, "description": "", "genres": [], "average_score": null,
        "average_score_display": null, "score_is_ten_point": false, "score_class": "",
        "next_airing_episode": null, "next_airing_at": null, "synonyms": [],
        "streaming_episodes": [], "relations": related
    }))
    .unwrap();
    metadata_cache::upsert_provider(db, id, None, &detail)
        .await
        .unwrap();
    local_metadata::replace_relations_for_provider(db, id, &detail)
        .await
        .unwrap();
    let title = detail.title_romaji.clone();
    local_metadata::replace_episode_metadata_for_provider(
        db,
        id,
        &[local_metadata::CachedEpisodeMetadata {
            episode_number: 1,
            title: title.clone(),
            title_romaji: title.clone(),
            title_english: title.clone(),
            title_native: title,
            aired: String::new(),
            source: "series".to_string(),
        }],
    )
    .await
    .unwrap();
    backdate_provider_row(db, id, age).await;
}

async fn backdate_provider_row(db: &SqlitePool, id: i64, age: &str) {
    sqlx::query(
        "UPDATE provider_metadata_cache SET cached_at = datetime('now', ?) WHERE provider_id = ?",
    )
    .bind(age)
    .bind(id)
    .execute(db)
    .await
    .unwrap();
}

async fn provider_cached_at(db: &SqlitePool, id: i64) -> String {
    metadata_cache::get_by_provider_id(db, id)
        .await
        .unwrap()
        .expect("cached entry")
        .cached_at
}

#[tokio::test]
async fn a_refresh_reads_fresh_relations_from_the_cache_and_a_rebuild_asks_again() {
    // The root names a finished entry and an airing one, both cached a
    // day ago, and a finished one cached six days and an hour ago. A
    // finished entry's copy stands for six days (a sweep interval and
    // more under the series page's 7-day "may be out of date" banner)
    // and an airing one's for six hours, so the refresh asks AniList
    // for the airing one and the older finished one only; the other
    // finished one's relations are walked from its cached copy (its
    // relative is asked for). The manual rebuild asks again.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    const ROOT: i64 = 7_900_000;
    let (done, airing, after_done, after_airing) = (ROOT + 1, ROOT + 2, ROOT + 3, ROOT + 4);
    let aged = ROOT + 5;
    let mut nodes = std::collections::HashMap::new();
    nodes.insert(ROOT, tree_node(ROOT, &[done, airing, aged]));
    nodes.insert(aged, tree_node(aged, &[ROOT]));
    nodes.insert(done, tree_node(done, &[after_done, ROOT]));
    nodes.insert(
        airing,
        node_with_status(airing, &[after_airing, ROOT], "RELEASING"),
    );
    nodes.insert(after_done, tree_node(after_done, &[done]));
    nodes.insert(after_airing, tree_node(after_airing, &[airing]));

    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes: nodes.clone(),
            asked: asked.clone(),
        })
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, ROOT).await;
    seed_walked_entry(&db, &nodes[&done], "-1 day").await;
    seed_walked_entry(&db, &nodes[&airing], "-1 day").await;
    seed_walked_entry(&db, &nodes[&aged], "-145 hours").await;
    let done_cached_at = provider_cached_at(&db, done).await;

    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let refreshed = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;
    let mut refresh_asked = std::mem::take(&mut *asked.lock().unwrap());
    refresh_asked.sort();
    let rebuilt = metadata_sync::rebuild_cached_metadata_for_all(&db).await;
    let rebuild_asked = std::mem::take(&mut *asked.lock().unwrap());

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    refreshed.expect("refresh succeeds");
    assert_eq!(
        refresh_asked,
        vec![ROOT, airing, after_done, after_airing, aged],
        "the finished entry's fresh copy is read from the cache"
    );
    assert_eq!(
        rebuilt.expect("no other sweep runs"),
        (1, 0, 0),
        "the rebuild refreshes the series"
    );
    // The root and the others are in AniList's detail cache by now; the
    // finished entry is the one the rebuild has to ask for.
    assert_eq!(rebuild_asked, vec![done], "the rebuild asks again");
    assert_ne!(
        provider_cached_at(&db, done).await,
        done_cached_at,
        "and caches it again"
    );
    anilist::reset_state_for_tests();
}

/// A TV entry still airing, ten episodes out, with MAL id `mal_id`.
fn airing_tv_node(id: i64, mal_id: i64, related: &[i64]) -> serde_json::Value {
    let mut node = node_with_status(id, related, "RELEASING");
    node["idMal"] = json!(mal_id);
    node["format"] = json!("TV");
    node["episodes"] = json!(null);
    node["nextAiringEpisode"] = json!({ "episode": 11, "airingAt": 4_000_000_000i64 });
    node
}

/// Mounts Tenrai's three-episode list for `mal_id`, asked `times`
/// times, and an empty answer for any other GET (Tenrai's relations,
/// Kitsu's mappings).
async fn mount_short_episode_list(mock: &MockServer, mal_id: i64, times: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/anime/{mal_id}/episodes")))
        .respond_with(ResponseTemplate::new(200).set_body_json(jikan_three_episodes()))
        .expect(times)
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "included": []})))
        .mount(mock)
        .await;
}

#[tokio::test]
async fn a_refresh_builds_the_series_episode_list_once() {
    // Tenrai lists 3 of the 10 aired episodes, so each build of the
    // list asks it again. The refresh builds the series' list once
    // (`.expect(1)`), not again when the walk reaches the root.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    const ROOT: i64 = 7_910_000;
    const MAL: i64 = 7_910_001;
    let mut nodes = std::collections::HashMap::new();
    nodes.insert(ROOT, airing_tv_node(ROOT, MAL, &[]));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes,
            asked: Default::default(),
        })
        .mount(&mock)
        .await;
    mount_short_episode_list(&mock, MAL, 1).await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, ROOT).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    result.expect("refresh succeeds");
    let own = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .unwrap();
    let entry = local_metadata::get_episode_map_for_provider(&db, ROOT)
        .await
        .unwrap();
    assert_eq!(own.len(), 10, "every aired episode has a row");
    assert_eq!(own.get(&1).map(|e| e.title.as_str()), Some("Pilot Episode"));
    let titles = |m: &std::collections::HashMap<i32, local_metadata::CachedEpisodeMetadata>| {
        let mut v: Vec<(i32, String, String)> = m
            .values()
            .map(|e| (e.episode_number, e.title.clone(), e.source.clone()))
            .collect();
        v.sort();
        v
    };
    assert_eq!(titles(&own), titles(&entry), "both lists from one build");
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn a_relative_that_arms_the_jikan_cooldown_leaves_the_series_its_titles() {
    // The walk asks Tenrai for each relative it caches; this one's list
    // answers 429 until the cooldown is armed (about 5 s of retries).
    // The series' own list is asked before the walk, once, so the
    // cooldown can't leave a new series with untitled rows.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    const ROOT: i64 = 7_915_000;
    const MAL: i64 = 7_915_001;
    const REL: i64 = 7_915_002;
    const REL_MAL: i64 = 7_915_003;
    let mut nodes = std::collections::HashMap::new();
    nodes.insert(ROOT, airing_tv_node(ROOT, MAL, &[REL]));
    nodes.insert(REL, airing_tv_node(REL, REL_MAL, &[ROOT]));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes,
            asked: Default::default(),
        })
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/anime/{REL_MAL}/episodes")))
        .respond_with(ResponseTemplate::new(429).set_body_string("rate limit"))
        .with_priority(1)
        .expect(1..)
        .mount(&mock)
        .await;
    mount_short_episode_list(&mock, MAL, 1).await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, ROOT).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    ryokan::services::jikan::reset_state_for_tests().await;
    result.expect("refresh succeeds");
    let own = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .unwrap();
    let entry = local_metadata::get_episode_map_for_provider(&db, ROOT)
        .await
        .unwrap();
    assert_eq!(own.get(&1).map(|e| e.title.as_str()), Some("Pilot Episode"));
    assert_eq!(
        entry.get(&1).map(|e| e.title.as_str()),
        Some("Pilot Episode")
    );
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn a_split_the_walk_reveals_renumbers_the_series_list() {
    // Three AniList parts of one MAL entry, one episode each. The
    // third part's own relations name only the second, so its list is
    // built at a split of 1 before the walk; the walk caches the second
    // part's relations, which add the first part's episode. The list is
    // renumbered from the MAL list in hand: the third part's episode 1
    // is MAL's episode 3, and Tenrai is asked once.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    const MAL: i64 = 7_916_000;
    let (first, second, third) = (7_916_001, 7_916_002, 7_916_003);
    let part = |id: i64, edges: &[(i64, &str)]| {
        let ids: Vec<i64> = edges.iter().map(|(rid, _)| *rid).collect();
        let mut node = tree_node(id, &ids);
        node["idMal"] = json!(MAL);
        node["format"] = json!("TV");
        let rendered = node["relations"]["edges"].as_array_mut().unwrap();
        for (edge, (_, kind)) in rendered.iter_mut().zip(edges) {
            edge["relationType"] = json!(kind);
            edge["node"]["idMal"] = json!(MAL);
            edge["node"]["format"] = json!("TV");
        }
        node
    };
    let mut nodes = std::collections::HashMap::new();
    nodes.insert(first, part(first, &[(second, "SEQUEL")]));
    nodes.insert(
        second,
        part(second, &[(first, "PREQUEL"), (third, "SEQUEL")]),
    );
    nodes.insert(third, part(third, &[(second, "PREQUEL")]));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes,
            asked: Default::default(),
        })
        .mount(&mock)
        .await;
    mount_short_episode_list(&mock, MAL, 1).await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, third).await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    result.expect("refresh succeeds");
    let own = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .unwrap();
    let entry = local_metadata::get_episode_map_for_provider(&db, third)
        .await
        .unwrap();
    assert_eq!(own.get(&1).map(|e| e.title.as_str()), Some("Resolution"));
    assert_eq!(entry.get(&1).map(|e| e.title.as_str()), Some("Resolution"));
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn a_sweep_caches_an_entry_two_series_share_once() {
    // Two library series name the same airing entry, whose episode list
    // Tenrai answers short (so each build asks again). Even in a manual
    // rebuild, which reads no cached copy as fresh, the second series'
    // walk reuses what the first one cached minutes before.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    const FIRST: i64 = 7_920_000;
    const SECOND: i64 = 7_920_001;
    const SHARED: i64 = 7_920_002;
    const SHARED_MAL: i64 = 7_920_003;
    let mut nodes = std::collections::HashMap::new();
    nodes.insert(FIRST, tree_node(FIRST, &[SHARED]));
    nodes.insert(SECOND, tree_node(SECOND, &[SHARED]));
    nodes.insert(SHARED, airing_tv_node(SHARED, SHARED_MAL, &[FIRST, SECOND]));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes,
            asked: Default::default(),
        })
        .mount(&mock)
        .await;
    mount_short_episode_list(&mock, SHARED_MAL, 1).await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    seed_minimal_series(&db, FIRST).await;
    seed_minimal_series(&db, SECOND).await;
    let rebuilt = metadata_sync::rebuild_cached_metadata_for_all(&db).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    assert_eq!(rebuilt.expect("no other sweep runs"), (2, 0, 0));
    let entry = local_metadata::get_episode_map_for_provider(&db, SHARED)
        .await
        .unwrap();
    assert_eq!(entry.len(), 10, "the shared entry's list is cached");
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn a_relative_read_from_the_cache_still_writes_its_edges_back() {
    // A side story names the series as its parent; the series does not
    // name it back, and the walk reaches it through another entry. Its
    // parent edge is stored in the series' rows too (as SIDE_STORY), and
    // writing the series' own relations drops that row. Read from the
    // cache, the side story still writes its relations, which puts the
    // row back, as when it was fetched.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    const ROOT: i64 = 7_935_000;
    let (via, side) = (ROOT + 1, ROOT + 2);
    let mut side_node = tree_node(side, &[ROOT, via]);
    side_node["relations"]["edges"][0]["relationType"] = json!("PARENT");
    let mut nodes = std::collections::HashMap::new();
    nodes.insert(ROOT, tree_node(ROOT, &[via]));
    nodes.insert(via, tree_node(via, &[side]));
    nodes.insert(side, side_node);
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes: nodes.clone(),
            asked: asked.clone(),
        })
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, ROOT).await;
    seed_walked_entry(&db, &nodes[&side], "-1 day").await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    result.expect("refresh succeeds");
    assert!(
        !asked.lock().unwrap().contains(&side),
        "the side story is read from the cache"
    );
    let mut own: Vec<(i64, String)> = local_metadata::get_relations_for_provider(&db, ROOT)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.id, r.relation_type))
        .collect();
    own.sort();
    assert_eq!(
        own,
        vec![
            (via, "SIDE_STORY".to_string()),
            (side, "SIDE_STORY".to_string())
        ],
        "the series' rows keep the side story's edge"
    );
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn a_relative_whose_copy_misses_a_new_neighbor_is_asked_again() {
    // The series is a new sequel. Its prequel finished long ago and was
    // cached a day ago, before AniList linked the sequel to it, so its
    // copy names only its own prequel. Writing the series' relations
    // puts the SEQUEL edge into the prequel's rows, and rewriting those
    // from the old copy would drop it. The walk asks AniList again, and
    // the edge stays.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    const ROOT: i64 = 7_940_000;
    let (prev, older) = (ROOT + 1, ROOT + 2);
    let with_types = |mut node: serde_json::Value, types: &[&str]| {
        for (i, t) in types.iter().enumerate() {
            node["relations"]["edges"][i]["relationType"] = json!(t);
        }
        node
    };
    let mut nodes = std::collections::HashMap::new();
    nodes.insert(ROOT, with_types(tree_node(ROOT, &[prev]), &["PREQUEL"]));
    nodes.insert(
        prev,
        with_types(tree_node(prev, &[older, ROOT]), &["PREQUEL", "SEQUEL"]),
    );
    nodes.insert(older, with_types(tree_node(older, &[prev]), &["SEQUEL"]));
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes: nodes.clone(),
            asked: asked.clone(),
        })
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series(&db, ROOT).await;
    let old_copy = with_types(tree_node(prev, &[older]), &["PREQUEL"]);
    seed_walked_entry(&db, &old_copy, "-1 day").await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let result = metadata_sync::refresh_series_metadata(&db, &tracked, false).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    result.expect("refresh succeeds");
    assert!(
        asked.lock().unwrap().contains(&prev),
        "the prequel's old copy is not read from the cache"
    );
    let mut rows: Vec<(i64, String)> = local_metadata::get_relations_for_provider(&db, prev)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.id, r.relation_type))
        .collect();
    rows.sort();
    assert_eq!(
        rows,
        vec![(ROOT, "SEQUEL".to_string()), (older, "PREQUEL".to_string())],
        "the prequel's rows keep the series as its sequel"
    );
    anilist::reset_state_for_tests();
}

// ── A fallback answer that is not the series' own ──

/// An AniList series with no MAL id, twelve episodes, each titled and
/// dated: what a refresh must leave alone when all it gets back is
/// Kitsu's title search.
async fn seed_anilist_tv_with_list(db: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
    sqlx::query(
        "INSERT INTO series \
         (anilist_id, title, title_romaji, folder_name, status, format, episodes) \
         VALUES (?, ?, ?, '', 'RELEASING', 'TV', 12)",
    )
    .bind(anilist_id)
    .bind(title)
    .bind(title)
    .execute(db)
    .await
    .unwrap();
    let id: i64 = sqlx::query_scalar("SELECT id FROM series WHERE anilist_id = ?")
        .bind(anilist_id)
        .fetch_one(db)
        .await
        .unwrap();
    let list: Vec<local_metadata::CachedEpisodeMetadata> = (1..=12)
        .map(|n| {
            let title = format!("Own Episode {n}");
            local_metadata::CachedEpisodeMetadata {
                episode_number: n,
                title: title.clone(),
                title_romaji: title.clone(),
                title_english: title.clone(),
                title_native: title,
                aired: format!("2026-01-{:02}", n + 1),
                source: "jikan".to_string(),
            }
        })
        .collect();
    local_metadata::replace_episode_metadata(db, id, &list)
        .await
        .unwrap();
    id
}

/// AniList answers every request with `status`, and Kitsu's title
/// search finds a 24-episode show under its own id.
async fn anilist_fails_and_kitsu_guesses(status: u16) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(status).set_body_string("no"))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "4242",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Guessed Show 2nd Season",
                    "titles": { "en_jp": "Guessed Show 2nd Season" },
                    "subtype": "TV",
                    "status": "finished",
                    "episodeCount": 24,
                    "startDate": "2024-01-01"
                }
            }]
        })))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }
    mock
}

async fn assert_own_list_and_row_untouched(db: &SqlitePool, series_id: i64) {
    let row = series::get_by_id(db, series_id).await.unwrap().unwrap();
    assert_eq!(
        (row.title.as_str(), row.format.as_str(), row.episodes),
        ("Guessed Show", "TV", Some(12)),
        "a title match is never the series' own data"
    );
    let list = local_metadata::get_episode_map_for_series(db, series_id)
        .await
        .unwrap();
    assert_eq!(list.len(), 12, "the episode list keeps its length");
    for n in 1..=12 {
        let ep = &list[&n];
        assert_eq!(ep.title, format!("Own Episode {n}"));
        assert_eq!(ep.aired, format!("2026-01-{:02}", n + 1));
    }
}

#[tokio::test]
async fn a_refresh_answered_by_a_title_match_keeps_the_series_episode_list() {
    // AniList is down, the series has no MAL id, and Kitsu's title
    // search answers with a sequel. The episode list (which Missing and
    // Future Episodes are decided from) must not be rebuilt from it.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
    let _mock = anilist_fails_and_kitsu_guesses(403).await;

    let db = in_memory_pool().await;
    let series_id = seed_anilist_tv_with_list(&db, 5601, "Guessed Show").await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let detail = metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("a fallback answer that is not written is still an answer");
    assert_eq!(detail.id, 4242);
    assert_own_list_and_row_untouched(&db, series_id).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn a_rebuild_answered_by_a_title_match_writes_nothing_of_it() {
    // "Rebuild metadata cache" asks every provider afresh, but still
    // writes no title match over the row, its relations or the AniList
    // entry's cached copy.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
    let _mock = anilist_fails_and_kitsu_guesses(403).await;

    let db = in_memory_pool().await;
    let series_id = seed_anilist_tv_with_list(&db, 5602, "Guessed Show").await;
    let counts = metadata_sync::rebuild_cached_metadata_for_all(&db)
        .await
        .expect("no other sweep holds the lock");
    assert_eq!(counts, (0, 1, 0), "not counted as rebuilt");
    assert_own_list_and_row_untouched(&db, series_id).await;
    assert!(
        metadata_cache::get_by_provider_id(&db, 5602)
            .await
            .unwrap()
            .is_none(),
        "the match is not stored as the AniList entry's copy"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn a_failed_refresh_says_which_provider_failed_first() {
    // Every provider is unreachable: the error says outage, not the
    // last fallback's "Kitsu returned no matching anime".
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(403).set_body_string("no"))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(502))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_anilist_tv_with_list(&db, 5603, "Outage Show").await;
    let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
    let err = metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect_err("nothing answered");
    assert!(err.starts_with("AniList unavailable"), "{err}");
    assert!(err.contains("Kitsu"), "{err}");
    assert!(!err.contains("no matching anime"), "{err}");

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// A TV `Media` node with one PREQUEL.
fn tv_node_with_prequel(
    id: i64,
    episodes: i32,
    prequel: Option<(i64, i64, i32)>,
) -> serde_json::Value {
    let edges: Vec<serde_json::Value> = prequel
        .into_iter()
        .map(|(rid, rmal, reps)| {
            json!({
                "relationType": "PREQUEL",
                "node": {
                    "id": rid,
                    "idMal": rmal,
                    "title": { "romaji": format!("Season {rid}"), "english": null, "native": null },
                    "format": "TV",
                    "status": "FINISHED",
                    "episodes": reps,
                    "coverImage": { "large": null },
                    "type": "ANIME",
                    "seasonYear": 2019
                }
            })
        })
        .collect();
    json!({
        "id": id,
        "idMal": null,
        "title": { "romaji": format!("Season {id}"), "english": null, "native": null },
        "synonyms": [],
        "coverImage": { "large": null, "extraLarge": null },
        "bannerImage": null,
        "format": "TV",
        "status": "FINISHED",
        "episodes": episodes,
        "seasonYear": 2022,
        "endDate": { "year": 2022 },
        "genres": [],
        "streamingEpisodes": [],
        "relations": { "edges": edges }
    })
}

#[tokio::test]
async fn a_relative_anilist_fails_for_keeps_its_anilist_relations_and_the_offset() {
    // The third season's offset is the second's 13 episodes plus the
    // first's 12. On this refresh AniList answers for the third and
    // refuses the second, which MAL then answers for. MAL's answer
    // must not be cached under the second season's AniList id, or the
    // walk stops there and the offset becomes 13.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(|req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if body["variables"]["id"].as_i64() == Some(9003) {
                let node = tv_node_with_prequel(9003, 12, Some((9002, 7002, 13)));
                return ResponseTemplate::new(200).set_body_json(json!({"data": {"Media": node}}));
            }
            ResponseTemplate::new(403).set_body_string("no")
        })
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/7002/full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "mal_id": 7002,
                "title": "Season Two",
                "title_english": "Season Two",
                "title_japanese": null,
                "type": "TV",
                "status": "Finished Airing",
                "episodes": 13,
                "year": 2019,
                "relations": []
            }
        })))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO series \
         (anilist_id, title, title_romaji, folder_name, status, format, episodes, \
          cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_known) \
         VALUES (9003, 'Season 9003', 'Season 9003', '', 'FINISHED', 'TV', 12, 25, 'walk', 1)",
    )
    .execute(&db)
    .await
    .unwrap();
    // The second season as an earlier walk cached it from AniList, too
    // long ago to stand in for asking again.
    let second: anilist::AnimeDetail = serde_json::from_value(json!({
        "id": 9002, "id_mal": 7002, "title_romaji": "Season 9002",
        "title_english": "", "title_native": "", "cover_url": "", "banner_url": "",
        "format": "TV", "status": "FINISHED", "status_display": "",
        "episodes": 13, "duration": null, "season": "", "season_year": 2019,
        "end_year": 2019, "description": "", "genres": [], "average_score": null,
        "average_score_display": null, "score_is_ten_point": false, "score_class": "",
        "next_airing_episode": null, "next_airing_at": null, "synonyms": [],
        "streaming_episodes": [], "relations": [{
            "id": 9001, "id_mal": null, "title_romaji": "Season 9001",
            "title_english": "", "title_native": "", "cover_url": "",
            "format": "TV", "status": "FINISHED", "status_display": "",
            "episodes": 12, "relation_type": "PREQUEL",
            "season_year": 2016, "media_type": "ANIME"
        }]
    }))
    .unwrap();
    metadata_cache::upsert_provider(&db, 9002, Some(7002), &second)
        .await
        .unwrap();
    local_metadata::replace_relations_for_provider(&db, 9002, &second)
        .await
        .unwrap();
    backdate_provider_row(&db, 9002, "-30 days").await;

    let tracked = series::get_by_anilist_id(&db, 9003).await.unwrap().unwrap();
    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("the series' own entry answered");

    let prequels: Vec<i64> = sqlx::query_scalar(
        "SELECT related_provider_id FROM provider_relations_cache \
         WHERE provider_id = 9002 AND relation_type = 'PREQUEL'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(prequels, [9001], "the AniList relations stand");
    let row = series::get_by_anilist_id(&db, 9003).await.unwrap().unwrap();
    assert_eq!(row.cumulative_prior_episodes, 25);

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// A series' whole cached record, as text: its row, its detail, and its
/// relations and episode list under the series and under its entry.
async fn stored_record(db: &SqlitePool, anilist_id: i64) -> Vec<String> {
    let row = series::get_by_anilist_id(db, anilist_id)
        .await
        .unwrap()
        .unwrap();
    let detail = metadata_cache::get_by_series_id(db, row.id)
        .await
        .unwrap()
        .expect("a cached detail")
        .detail;
    let entry = metadata_cache::get_by_provider_id(db, anilist_id)
        .await
        .unwrap()
        .expect("the entry's cached detail")
        .detail;
    let list = local_metadata::get_episode_map_for_series(db, row.id)
        .await
        .unwrap();
    let mut episodes: Vec<String> = list
        .values()
        .map(|e| format!("{:02} {} {}", e.episode_number, e.title, e.aired))
        .collect();
    episodes.sort();
    vec![
        format!("{} {:?} {}", row.title, row.episodes, row.status),
        serde_json::to_string(&detail).unwrap(),
        serde_json::to_string(&entry).unwrap(),
        serde_json::to_string(
            &local_metadata::get_relations_for_series(db, row.id)
                .await
                .unwrap(),
        )
        .unwrap(),
        serde_json::to_string(
            &local_metadata::get_relations_for_provider(db, anilist_id)
                .await
                .unwrap(),
        )
        .unwrap(),
        episodes.join("\n"),
    ]
}

#[tokio::test]
async fn a_rebuild_only_kitsu_answers_keeps_every_series_own_record() {
    // AniList and MAL are both down and Kitsu finds each series by its
    // MAL id. Kitsu's record names no relations, and it is one
    // 12-episode entry for the two parts AniList makes of Steel Ball
    // Run. Neither part may take its count, lose its link to the other
    // or lose its episode list: MAL's for the second, and the series' own
    // title for the first, since a one-episode ONA is not asked about.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    const MAL: i64 = 61469;
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(403).set_body_string("no"))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            MAL.to_string(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": "49847",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Steel Ball Run: JoJo no Kimyou na Bouken",
                    "titles": { "en_jp": "Steel Ball Run: JoJo no Kimyou na Bouken" },
                    "subtype": "ONA",
                    "status": "finished",
                    "episodeCount": 12,
                    "startDate": "2026-03-19",
                    "endDate": "2026-12-04"
                }
            }]
        })))
        .expect(1..)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let detail = |id: i64, title: &str, episodes: i32, other: (i64, &str, i32, &str)| {
        serde_json::from_value::<anilist::AnimeDetail>(json!({
            "id": id, "id_mal": MAL, "title_romaji": title,
            "title_english": title, "title_native": "", "cover_url": "", "banner_url": "",
            "format": "ONA", "status": "FINISHED", "status_display": "",
            "episodes": episodes, "duration": null, "season": "", "season_year": 2026,
            "end_year": 2026, "description": "", "genres": [], "average_score": null,
            "average_score_display": null, "score_is_ten_point": false, "score_class": "",
            "next_airing_episode": null, "next_airing_at": null, "synonyms": [],
            "streaming_episodes": [], "relations": [{
                "id": other.0, "id_mal": MAL, "title_romaji": other.1,
                "title_english": other.1, "title_native": "", "cover_url": "",
                "format": "ONA", "status": "FINISHED", "status_display": "",
                "episodes": other.2, "relation_type": other.3,
                "season_year": 2026, "media_type": "ANIME"
            }]
        }))
        .unwrap()
    };
    let (first, second) = ("Steel Ball Run 1st STAGE", "Steel Ball Run 2nd - 3rd STAGE");
    let parts = [
        detail(190327, first, 1, (210482, second, 11, "SEQUEL")),
        detail(210482, second, 11, (190327, first, 1, "PREQUEL")),
    ];
    // MAL's list, which a rebuild may drop only when it can ask again.
    for n in 1..=12 {
        sqlx::query(
            "INSERT INTO episode_cache (mal_id, episode_number, title, aired) VALUES (?, ?, ?, ?)",
        )
        .bind(MAL)
        .bind(n)
        .bind(format!("Entry Episode {n}"))
        .bind(format!("2026-03-{:02}", n + 1))
        .execute(&db)
        .await
        .unwrap();
    }
    for (part, list) in parts.iter().zip([1..=1, 2..=12]) {
        sqlx::query(
            "INSERT INTO series \
             (anilist_id, mal_id, title, title_romaji, folder_name, status, format, episodes) \
             VALUES (?, ?, ?, ?, '', 'FINISHED', 'ONA', ?)",
        )
        .bind(part.id)
        .bind(MAL)
        .bind(&part.title_romaji)
        .bind(&part.title_romaji)
        .bind(part.episodes)
        .execute(&db)
        .await
        .unwrap();
        let id = series::get_by_anilist_id(&db, part.id)
            .await
            .unwrap()
            .unwrap()
            .id;
        metadata_cache::upsert(&db, id, part.id, part.id_mal, part)
            .await
            .unwrap();
        metadata_cache::upsert_provider(&db, part.id, part.id_mal, part)
            .await
            .unwrap();
        local_metadata::replace_relations_for_series(&db, id, part)
            .await
            .unwrap();
        local_metadata::replace_relations_for_provider(&db, part.id, part)
            .await
            .unwrap();
        let episodes: Vec<local_metadata::CachedEpisodeMetadata> = list
            .enumerate()
            .map(|(i, mal_number)| {
                let listed = part.episodes != Some(1);
                let title = if listed {
                    format!("Entry Episode {mal_number}")
                } else {
                    part.title_english.clone()
                };
                local_metadata::CachedEpisodeMetadata {
                    episode_number: i as i32 + 1,
                    title: title.clone(),
                    title_romaji: title.clone(),
                    title_english: title.clone(),
                    title_native: title,
                    aired: if listed {
                        format!("2026-03-{:02}", mal_number + 1)
                    } else {
                        String::new()
                    },
                    source: if listed { "jikan" } else { "series" }.to_string(),
                }
            })
            .collect();
        local_metadata::replace_episode_metadata(&db, id, &episodes)
            .await
            .unwrap();
    }
    let before = [
        stored_record(&db, 190327).await,
        stored_record(&db, 210482).await,
    ];

    let counts = metadata_sync::rebuild_cached_metadata_for_all(&db)
        .await
        .expect("no other sweep holds the lock");

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    assert_eq!(stored_record(&db, 190327).await, before[0]);
    assert_eq!(stored_record(&db, 210482).await, before[1]);
    assert_eq!(
        counts,
        (0, 2, 0),
        "a series whose record was kept is not reported as rebuilt"
    );
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// One entry as the detail query answers it.
fn tv_entry(id: i64, mal: i64, titles: [&str; 2], episodes: i32, year: i32) -> serde_json::Value {
    let mut media = media_detail_response(id)["data"]["Media"].clone();
    media["idMal"] = json!(mal);
    media["title"] = json!({ "romaji": titles[0], "english": titles[1], "native": "" });
    media["format"] = json!("TV");
    media["episodes"] = json!(episodes);
    media["seasonYear"] = json!(year);
    media["endDate"] = json!({ "year": year });
    media
}

/// AniList counts the episode 0 of Mushoku Tensei II among its 13. The
/// releases run `S2 - 00` to `S2 - 12`, and `S2 - 13` opens Part 2, so a
/// thirteenth episode of this entry would be filled with Part 2's first.
#[tokio::test]
async fn an_episode_zero_anilist_counts_leaves_no_last_episode_to_fill() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::seed_mappings_for_tests(
        &json!({
            "anilist:146065": {
                "mal:51179": {"2-13": "1-12"},
                "tvdb_show:371310:s0": {"1": "2"},
                "tvdb_show:371310:s2": {"2-13": "1-12"}
            },
            "anilist:166873": {
                "mal:55888": {"1-12": "1-12"},
                "tvdb_show:371310:s2": {"1-12": "13-24"}
            }
        })
        .to_string(),
    )
    .await;

    let titles = [
        "Mushoku Tensei II: Isekai Ittara Honki Dasu",
        "Mushoku Tensei: Jobless Reincarnation Season 2",
    ];
    let mut season = tv_entry(146065, 51179, titles, 13, 2023);
    season["synonyms"] = json!(["Mushoku Tensei: Isekai Ittara Honki Dasu 2nd Season"]);
    let mut part_2 = tv_entry(
        166873,
        55888,
        [
            "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
            "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
        ],
        12,
        2024,
    );
    let mut node = part_2.clone();
    node["type"] = json!("ANIME");
    season["relations"] = json!({ "edges": [{ "relationType": "SEQUEL", "node": node }] });
    let mut node = season.clone();
    node["type"] = json!("ANIME");
    part_2["relations"] = json!({ "edges": [{ "relationType": "PREQUEL", "node": node }] });

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let body: serde_json::Value = request.body_json().unwrap();
            let variables = &body["variables"];
            let data = if variables["ids"].is_array() {
                json!({ "Page": { "media": [season, part_2] } })
            } else if variables["id"] == 146065 {
                json!({ "Media": season })
            } else {
                json!({ "Media": part_2 })
            };
            ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
        })
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK. Every GET (the MAL and Kitsu
    // episode lists) answers 404.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let (id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 146065,
            mal_id: Some(51179),
            title: titles[1],
            title_romaji: titles[0],
            title_english: titles[1],
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(13),
            season_year: Some(2023),
            end_year: Some(2023),
        },
    )
    .await
    .unwrap();
    sqlx::query("UPDATE series SET monitor_mode = 'all' WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    // The row of the count before the refresh: thirteen wanted episodes.
    monitoring::recompute_series_monitoring(&db, id)
        .await
        .unwrap();
    let tracked = series::get_by_id(&db, id).await.unwrap().unwrap();
    metadata_sync::refresh_series_metadata(&db, &tracked, false)
        .await
        .expect("refresh");

    let row = series::get_by_id(&db, id).await.unwrap().unwrap();
    assert_eq!(row.episodes, Some(12));
    let listed = local_metadata::get_episode_map_for_series(&db, id)
        .await
        .unwrap();
    assert_eq!(listed.keys().max(), Some(&12));
    // Part 2's offset is summed from the same count.
    let relations: Option<i32> = sqlx::query_scalar(
        "SELECT episodes FROM provider_relations_cache \
         WHERE provider_id = 166873 AND related_provider_id = 146065",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(relations, Some(12));

    let state = build_test_app_state(db, None);
    let cfg = config::Config::default();
    let push = async |title: &str| rss::judge_push(&state, &cfg, title, "", "", 0, None).await;
    let last = push("[SubsPlease] Mushoku Tensei S2 - 12 (1080p) [BAA0EBAD].mkv")
        .await
        .map(|grab| grab.episodes);
    assert_eq!(last, Ok(vec![12]));
    let next = push("[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv")
        .await
        .map(|grab| grab.episodes);
    assert!(
        next.as_ref()
            .is_err_and(|why| why.contains("Isekai Ittara Honki Dasu Part 2")),
        "{next:?}"
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anibridge::clear_cache_for_tests().await;
    anilist::reset_state_for_tests();
}

// ── A part of a split MAL entry while AniList is down ──

/// One AniList part of MAL 61469 as an AniList refresh left it: its own
/// episode count and list, and a relation naming the other part.
async fn seed_steel_ball_run_part(
    db: &SqlitePool,
    (anilist_id, title, episodes): (i64, &str, i32),
    (other_id, relation, other_episodes): (i64, &str, i32),
) -> i64 {
    sqlx::query(
        "INSERT INTO series \
         (anilist_id, mal_id, title, title_romaji, folder_name, status, format, episodes) \
         VALUES (?, 61469, ?, ?, ?, 'FINISHED', 'ONA', ?)",
    )
    .bind(anilist_id)
    .bind(title)
    .bind(title)
    .bind(title)
    .bind(episodes)
    .execute(db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO provider_relations_cache \
         (provider_id, related_provider_id, related_mal_id, episodes, format, relation_type, media_type) \
         VALUES (?, ?, 61469, ?, 'ONA', ?, 'ANIME')",
    )
    .bind(anilist_id)
    .bind(other_id)
    .bind(other_episodes)
    .bind(relation)
    .execute(db)
    .await
    .unwrap();
    let id = series::get_by_anilist_id(db, anilist_id)
        .await
        .unwrap()
        .unwrap()
        .id;
    let list: Vec<local_metadata::CachedEpisodeMetadata> = (1..=episodes)
        .map(|n| local_metadata::CachedEpisodeMetadata {
            episode_number: n,
            title: format!("Own Episode {n}"),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            aired: String::new(),
            source: "series".to_string(),
        })
        .collect();
    local_metadata::replace_episode_metadata(db, id, &list)
        .await
        .unwrap();
    id
}

/// MAL's one entry for both parts, with `episodes` as its count.
fn mal_steel_ball_run(status: &str, episodes: Option<i32>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "data": {
            "mal_id": 61469,
            "title": "Steel Ball Run: JoJo no Kimyou na Bouken",
            "title_english": "Steel Ball Run: JoJo's Bizarre Adventure",
            "title_japanese": null,
            "type": "ONA",
            "status": status,
            "episodes": episodes,
            "year": 2026,
            "relations": []
        }
    }))
}

/// The numbers of the series' cached episode list, in order.
async fn listed_episodes(db: &SqlitePool, series_id: i64) -> Vec<i32> {
    let mut listed: Vec<i32> = local_metadata::get_episode_map_for_series(db, series_id)
        .await
        .unwrap()
        .into_keys()
        .collect();
    listed.sort_unstable();
    listed
}

#[tokio::test]
async fn a_split_part_keeps_its_count_when_mal_then_kitsu_stand_in() {
    // AniList is down for two refreshes of Steel Ball Run 1st STAGE, one
    // episode. MAL answers the first, for the whole entry and with no
    // count; Kitsu answers the second with the whole entry's twelve.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(403).set_body_string("no"))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/61469/full"))
        .respond_with(mal_steel_ball_run("Currently Airing", None))
        .up_to_n_times(1)
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            "61469",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": "4245",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Steel Ball Run: JoJo no Kimyou na Bouken",
                    "titles": { "en_jp": "Steel Ball Run: JoJo no Kimyou na Bouken" },
                    "subtype": "ONA",
                    "status": "current",
                    "episodeCount": 12,
                    "startDate": "2026-03-19"
                }
            }]
        })))
        .expect(1..)
        .mount(&mock)
        .await;
    let kitsu_list: Vec<serde_json::Value> = (1..=12)
        .map(|n| {
            json!({ "id": n.to_string(), "type": "episodes", "attributes": {
                "canonicalTitle": format!("Episode {n}"), "number": n, "relativeNumber": n,
                "airDate": "2026-03-19" } })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path("/anime/4245/episodes"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": kitsu_list, "links": {} })),
        )
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_steel_ball_run_part(
        &db,
        (190327, "STEEL BALL RUN 1st STAGE", 1),
        (210482, "SEQUEL", 11),
    )
    .await;

    let mut seen = Vec::new();
    for _ in 0..2 {
        // The next scheduled refresh: MAL's remembered answer has expired.
        ryokan::services::jikan::reset_state_for_tests().await;
        anilist::reset_state_for_tests();
        let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let answered = metadata_sync::refresh_series_metadata(&db, &tracked, false)
            .await
            .map(|detail| detail.id);
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        seen.push((
            answered,
            row.episodes,
            listed_episodes(&db, series_id).await,
        ));
    }

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    assert_eq!(
        seen,
        [(Ok(-61469), Some(1), vec![1]), (Ok(4245), Some(1), vec![1]),],
        "MAL's answer, then Kitsu's"
    );
}

#[tokio::test]
async fn a_split_part_does_not_take_the_whole_mal_entrys_count() {
    // MAL counts the finished entry's twelve episodes. Steel Ball Run
    // 2nd - 3rd STAGE is the last eleven of them.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(403).set_body_string("no"))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/61469/full"))
        .respond_with(mal_steel_ball_run("Finished Airing", Some(12)))
        .mount(&mock)
        .await;
    let mal_list: Vec<serde_json::Value> = (1..=12)
        .map(|n| json!({ "mal_id": n, "title": format!("MAL Title {n}"), "aired": null }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/anime/61469/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": mal_list,
            "pagination": { "last_visible_page": 1, "has_next_page": false }
        })))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }

    let db = in_memory_pool().await;
    let series_id = seed_steel_ball_run_part(
        &db,
        (210482, "STEEL BALL RUN 2nd - 3rd STAGE", 11),
        (190327, "PREQUEL", 1),
    )
    .await;
    // The split an AniList refresh stored: MAL's relations, written by
    // this one, no longer show it.
    series::update_cumulative_prior_episodes(
        &db,
        series_id,
        1,
        ryokan::services::numbering::OffsetSource::Split,
        None,
        true,
    )
    .await
    .unwrap();

    // Twice: the second time only the entry's stored titles still say that
    // AniList split it.
    let mut seen = Vec::new();
    for _ in 0..2 {
        let tracked = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let answered = metadata_sync::refresh_series_metadata(&db, &tracked, false)
            .await
            .map(|detail| detail.id);
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        seen.push((
            answered,
            row.episodes,
            listed_episodes(&db, series_id).await,
        ));
    }
    let list = local_metadata::get_episode_map_for_series(&db, series_id)
        .await
        .unwrap();

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    let own: Vec<i32> = (1..=11).collect();
    assert_eq!(
        seen,
        [
            (Ok(-61469), Some(11), own.clone()),
            (Ok(-61469), Some(11), own),
        ]
    );
    assert_eq!(list[&1].title, "MAL Title 2");
    assert_eq!(list[&11].title, "MAL Title 12");
}

// ── MAL or Kitsu can't be asked while AniList answers ──

/// `(title, air date)` of one episode of Yoru no Kurage wa Oyogenai, by
/// the week it aired. Two titles are MAL's, the others stand for theirs.
fn kurage_episode(n: i32) -> (String, String) {
    let title = match n {
        4 => "Double A-Side".to_string(),
        5 => "Viewer Comments".to_string(),
        n => format!("Listed {n}"),
    };
    const AIRED: [&str; 12] = [
        "2024-04-07",
        "2024-04-14",
        "2024-04-21",
        "2024-04-28",
        "2024-05-05",
        "2024-05-12",
        "2024-05-19",
        "2024-05-26",
        "2024-06-02",
        "2024-06-09",
        "2024-06-16",
        "2024-06-23",
    ];
    (title, AIRED[n as usize - 1].to_string())
}

/// The twelve episodes as an earlier refresh stored them from `source`.
fn kurage_list(source: &str) -> Vec<local_metadata::CachedEpisodeMetadata> {
    (1..=12)
        .map(|n| {
            let (title, aired) = kurage_episode(n);
            local_metadata::CachedEpisodeMetadata {
                episode_number: n,
                title: title.clone(),
                title_romaji: title.clone(),
                title_english: title.clone(),
                title_native: title,
                aired,
                source: source.to_string(),
            }
        })
        .collect()
}

/// MAL's list for `mal_id` in Ryokan's cache since `age`, all twelve
/// episodes of it.
async fn seed_kurage_mal_cache(db: &SqlitePool, mal_id: i64, age: &str) {
    for n in 1..=12 {
        let (title, aired) = kurage_episode(n);
        sqlx::query(
            "INSERT INTO episode_cache (mal_id, episode_number, title, aired, cached_at) \
             VALUES (?, ?, ?, ?, datetime('now', ?))",
        )
        .bind(mal_id)
        .bind(n)
        .bind(title)
        .bind(aired)
        .bind(age)
        .execute(db)
        .await
        .unwrap();
    }
}

/// A finished twelve-episode show on AniList.
fn kurage_node(id: i64, mal_id: i64, related: &[i64]) -> serde_json::Value {
    let mut node = tree_node(id, related);
    node["idMal"] = json!(mal_id);
    node["title"]["romaji"] = json!("Yoru no Kurage wa Oyogenai");
    node["format"] = json!("TV");
    node["episodes"] = json!(12);
    for edge in node["relations"]["edges"].as_array_mut().unwrap() {
        edge["node"]["format"] = json!("TV");
        edge["node"]["episodes"] = json!(12);
    }
    node
}

/// AniList answering for `nodes`, with every provider pointed at the
/// mock. The variables stay set afterwards: a late task then finds a
/// closed port, not a live provider.
async fn anilist_answers(nodes: Vec<serde_json::Value>) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes: nodes
                .into_iter()
                .map(|node| (node["id"].as_i64().unwrap(), node))
                .collect(),
            asked: Default::default(),
        })
        .mount(&mock)
        .await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }
    mock
}

/// Kitsu's mapping of `mal_id` to its entry `kitsu_id`.
async fn mount_kitsu_mapping(mock: &MockServer, mal_id: i64, kitsu_id: i64) {
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            mal_id.to_string(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": kitsu_id.to_string(),
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Yoru no Kurage wa Oyogenai",
                    "titles": { "en_jp": "Yoru no Kurage wa Oyogenai" },
                    "subtype": "TV",
                    "status": "finished",
                    "episodeCount": 12,
                    "startDate": "2024-04-07"
                }
            }]
        })))
        .mount(mock)
        .await;
}

type Listed = std::collections::BTreeMap<i32, (String, String, String)>;

/// `(title, aired, source)` by episode.
fn listed(rows: impl IntoIterator<Item = local_metadata::CachedEpisodeMetadata>) -> Listed {
    rows.into_iter()
        .map(|ep| (ep.episode_number, (ep.title, ep.aired, ep.source)))
        .collect()
}

async fn series_list(db: &SqlitePool, series_id: i64) -> Listed {
    let map = local_metadata::get_episode_map_for_series(db, series_id)
        .await
        .unwrap();
    listed(map.into_values())
}

async fn entry_list(db: &SqlitePool, anilist_id: i64) -> Listed {
    let map = local_metadata::get_episode_map_for_provider(db, anilist_id)
        .await
        .unwrap();
    listed(map.into_values())
}

async fn refresh_once(db: &SqlitePool, series_id: i64) {
    let tracked = series::get_by_id(db, series_id).await.unwrap().unwrap();
    metadata_sync::refresh_series_metadata(db, &tracked, false)
        .await
        .expect("AniList answers");
}

/// A series and a relative of it, both titled, when MAL and Kitsu answer
/// 503. An episode imported now is named from this list, for good.
#[tokio::test]
async fn a_refresh_while_mal_and_kitsu_are_down_keeps_every_title_and_air_date() {
    let _gate = ENV_LOCK.lock().await;
    const RELATIVE: i64 = 7_930_900;

    // Where the stored titles came from, how old MAL's cached list is (none
    // for a show MAL lists no episodes of), and the button pressed.
    let cases = [
        (
            "a scheduled refresh past the TTL",
            "jikan",
            Some("-8 days"),
            false,
        ),
        ("a rebuild within the TTL", "jikan", Some("-1 day"), true),
        ("titles that only Kitsu had", "kitsu", None, false),
        ("a rebuild of those", "kitsu", None, true),
    ];
    for (n, (case, source, cache_age, rebuild)) in cases.into_iter().enumerate() {
        anilist::reset_state_for_tests();
        ryokan::services::jikan::reset_state_for_tests().await;
        let own = 7_930_000 + n as i64;
        let (mal, relative_mal) = (7_931_000 + n as i64, 7_932_000 + n as i64);
        let relative = RELATIVE + n as i64;
        let mock = anilist_answers(vec![
            kurage_node(own, mal, &[relative]),
            kurage_node(relative, relative_mal, &[own]),
        ])
        .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&mock)
            .await;

        let db = in_memory_pool().await;
        let series_id = seed_minimal_series_tv(&db, own).await;
        let stored = kurage_list(source);
        local_metadata::replace_episode_metadata(&db, series_id, &stored)
            .await
            .unwrap();
        for id in [own, relative] {
            local_metadata::replace_episode_metadata_for_provider(&db, id, &stored)
                .await
                .unwrap();
        }
        if let Some(age) = cache_age {
            seed_kurage_mal_cache(&db, mal, age).await;
            seed_kurage_mal_cache(&db, relative_mal, age).await;
        }

        if rebuild {
            let counts = metadata_sync::rebuild_cached_metadata_for_all(&db)
                .await
                .expect("no other sweep holds the lock");
            assert_eq!(counts, (1, 0, 0), "{case}");
        } else {
            refresh_once(&db, series_id).await;
        }

        let before = listed(stored);
        assert_eq!(series_list(&db, series_id).await, before, "{case}");
        assert_eq!(entry_list(&db, own).await, before, "{case}");
        assert_eq!(entry_list(&db, relative).await, before, "{case}: relative");
        // Twice: what the first refresh kept, the second one finds.
        refresh_once(&db, series_id).await;
        assert_eq!(series_list(&db, series_id).await, before, "{case}: again");
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// MAL is down and Kitsu is up. Kitsu names an untitled episode
/// `Episode 5`, so its list doesn't replace the titles MAL gave. It fills
/// the episode MAL had no title for yet.
#[tokio::test]
async fn kitsu_fills_only_what_mal_never_titled_while_mal_is_down() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
    const OWN: i64 = 7_933_000;
    const MAL: i64 = 7_933_001;
    const KITSU: i64 = 7_933_002;

    let mock = anilist_answers(vec![kurage_node(OWN, MAL, &[])]).await;
    mount_kitsu_mapping(&mock, MAL, KITSU).await;
    let episodes: Vec<serde_json::Value> = (1..=12)
        .map(|n| {
            json!({ "id": n.to_string(), "type": "episodes", "attributes": {
                "canonicalTitle": if n == 12 { Some("Kitsu Twelve") } else { None },
                "number": n, "relativeNumber": n, "airDate": null } })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("/anime/{KITSU}/episodes")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": episodes, "links": {} })),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let series_id = seed_minimal_series_tv(&db, OWN).await;
    seed_kurage_mal_cache(&db, MAL, "-8 days").await;
    sqlx::query("UPDATE episode_cache SET title = '' WHERE episode_number = 12")
        .execute(&db)
        .await
        .unwrap();
    refresh_once(&db, series_id).await;

    let mut wanted = listed(kurage_list("jikan"));
    wanted.insert(12, ("Kitsu Twelve".into(), "-".into(), "kitsu".into()));
    assert_eq!(series_list(&db, series_id).await, wanted);
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

/// MAL lists no episodes of a show, so its titles are Kitsu's. They stay
/// while Kitsu fails. When both say they have none, the titles go: they
/// were another entry's (a MAL id AniList has corrected).
#[tokio::test]
async fn titles_go_only_when_both_providers_have_answered() {
    let _gate = ENV_LOCK.lock().await;
    const KITSU: i64 = 7_934_100;

    for (n, kitsu_answers) in [false, true].into_iter().enumerate() {
        anilist::reset_state_for_tests();
        ryokan::services::jikan::reset_state_for_tests().await;
        let (own, mal) = (7_934_000 + n as i64, 7_934_010 + n as i64);
        let mock = anilist_answers(vec![kurage_node(own, mal, &[])]).await;
        if kitsu_answers {
            Mock::given(method("GET"))
                .and(path("/mappings"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({ "data": [], "included": [] })),
                )
                .mount(&mock)
                .await;
        } else {
            mount_kitsu_mapping(&mock, mal, KITSU).await;
            for route in [format!("/anime/{KITSU}/episodes"), "/episodes".to_string()] {
                Mock::given(method("GET"))
                    .and(path(route))
                    .respond_with(ResponseTemplate::new(503))
                    .mount(&mock)
                    .await;
            }
        }
        // MAL: no episodes, no sequels.
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
            .mount(&mock)
            .await;

        let db = in_memory_pool().await;
        let series_id = seed_minimal_series_tv(&db, own).await;
        let stored = kurage_list("kitsu");
        local_metadata::replace_episode_metadata(&db, series_id, &stored)
            .await
            .unwrap();
        refresh_once(&db, series_id).await;

        let after = series_list(&db, series_id).await;
        if kitsu_answers {
            assert_eq!(after.len(), 12);
            assert!(
                after
                    .values()
                    .all(|(title, aired, _)| title.is_empty() && aired.is_empty()),
                "{after:?}"
            );
        } else {
            assert_eq!(after, listed(stored));
        }
    }
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
}

// ── An outage and a MAL entry AniList split ──

const SBR_MAL: i64 = 61469;
const SBR_1ST: i64 = 190327;
const SBR_2ND: i64 = 210482;

/// AniList's node for one part of Steel Ball Run, related to the other.
fn sbr_node(
    id: i64,
    stage: &str,
    episodes: i32,
    other: (i64, &str, &str, i32),
) -> serde_json::Value {
    let (other_id, kind, other_stage, other_episodes) = other;
    json!({
        "id": id,
        "idMal": SBR_MAL,
        "title": {
            "romaji": format!("JoJo no Kimyou na Bouken: Steel Ball Run - {stage}"),
            "english": format!("STEEL BALL RUN JoJo's Bizarre Adventure {stage}"),
            "native": ""
        },
        "synonyms": [],
        "coverImage": { "large": null, "extraLarge": null },
        "bannerImage": null,
        "format": "ONA",
        "status": "FINISHED",
        "episodes": episodes,
        "seasonYear": 2026,
        "endDate": { "year": 2026 },
        "genres": [],
        "streamingEpisodes": [],
        "relations": { "edges": [{
            "relationType": kind,
            "node": {
                "id": other_id,
                "idMal": SBR_MAL,
                "title": {
                    "romaji": format!("JoJo no Kimyou na Bouken: Steel Ball Run - {other_stage}"),
                    "english": null,
                    "native": null
                },
                "format": "ONA",
                "status": "FINISHED",
                "episodes": other_episodes,
                "coverImage": { "large": null },
                "type": "ANIME",
                "seasonYear": 2026
            }
        }] }
    })
}

/// MAL's `/full` answer: no episode count, and airing.
fn mal_full(mal_id: i64, title: &str, english: &str) -> serde_json::Value {
    json!({ "data": {
        "mal_id": mal_id,
        "title": title,
        "title_english": english,
        "type": "ONA",
        "status": "Currently Airing",
        "episodes": null,
        "relations": []
    } })
}

/// What MAL (when `mal_up`) and Kitsu answer. Kitsu maps the MAL id to
/// the whole twelve-episode entry.
async fn mount_mal_and_kitsu(mock: &MockServer, mal_up: bool, other_mal: i64) {
    if mal_up {
        for (mal_id, title, english) in [
            (
                SBR_MAL,
                "Steel Ball Run: JoJo no Kimyou na Bouken",
                "Steel Ball Run: JoJo's Bizarre Adventure",
            ),
            (other_mal, "MAL Title", "MAL Title"),
        ] {
            for path_of in ["", "/full"] {
                Mock::given(method("GET"))
                    .and(path(format!("/anime/{mal_id}{path_of}")))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(mal_full(mal_id, title, english)),
                    )
                    .mount(mock)
                    .await;
            }
            let episodes: Vec<serde_json::Value> = (1..=12)
                .map(|n| json!({ "mal_id": n, "title": format!("MAL {n}"), "aired": null }))
                .collect();
            Mock::given(method("GET"))
                .and(path(format!("/anime/{mal_id}/episodes")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": episodes })))
                .mount(mock)
                .await;
        }
    } else {
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex(r"^/anime/\d+"))
            .respond_with(ResponseTemplate::new(502))
            .mount(mock)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/mappings"))
        .and(wiremock::matchers::query_param(
            "filter[externalId]",
            SBR_MAL.to_string(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "id": "1", "type": "mappings" }],
            "included": [{
                "id": "4245",
                "type": "anime",
                "attributes": {
                    "canonicalTitle": "Steel Ball Run",
                    "titles": { "en_jp": "Steel Ball Run" },
                    "subtype": "ONA",
                    "status": "current",
                    "episodeCount": 12,
                    "startDate": "2026-01-01"
                }
            }]
        })))
        .mount(mock)
        .await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [], "included": []})))
        .with_priority(10)
        .mount(mock)
        .await;
}

/// Both parts as the library, RSS and the series page read them.
async fn sbr_state(db: &SqlitePool, ids: [i64; 2]) -> Vec<String> {
    let mut out = Vec::new();
    for id in ids {
        let row = series::get_by_id(db, id).await.unwrap().unwrap();
        let cached = metadata_cache::get_by_series_id(db, id)
            .await
            .unwrap()
            .expect("cached detail");
        let list: std::collections::BTreeMap<i32, String> =
            local_metadata::get_episode_map_for_series(db, id)
                .await
                .unwrap()
                .into_iter()
                .map(|(n, e)| (n, e.title))
                .collect();
        let related: Vec<i64> = local_metadata::get_relations_for_provider(db, row.anilist_id)
            .await
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        out.push(format!(
            "{} | {} | {} | {:?} | +{} {} | detail {} {:?} | related {related:?} | {list:?}",
            row.title,
            row.title_romaji,
            row.status,
            row.episodes,
            row.cumulative_prior_episodes,
            row.cumulative_offset_source,
            cached.detail.id,
            cached.detail.episodes,
        ));
    }
    // The release shape 2nd - 3rd STAGE's weeklies come in.
    for title in [
        "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 12 [1080p NF WEB-DL AVC AAC][MultiSub][26992A95]",
        "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 09 [1080p NF WEB-DL AVC AAC][MultiSub]",
    ] {
        let found = ryokan::services::rss::match_library_title(db, title, false).await;
        out.push(format!("{:?}", found.map(|(row, eps)| (row.id, eps))));
    }
    out
}

#[tokio::test]
async fn an_outage_keeps_the_parts_of_a_split_mal_entry_apart() {
    // Steel Ball Run is one MAL entry and two on AniList. While AniList
    // is down a refresh falls back to MAL, whose title, count and status
    // are the whole entry's. Written onto both parts, they made the rows
    // the same and every weekly of 2nd - 3rd STAGE went to 1st STAGE.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    const OTHER: i64 = 7_920_001;
    const OTHER_MAL: i64 = 7_920_002;
    let mut other = tree_node(OTHER, &[]);
    other["idMal"] = json!(OTHER_MAL);
    other["format"] = json!("ONA");
    let nodes = std::collections::HashMap::from([
        (
            SBR_1ST,
            sbr_node(
                SBR_1ST,
                "1st STAGE",
                1,
                (SBR_2ND, "SEQUEL", "2nd & 3rd STAGE", 11),
            ),
        ),
        (
            SBR_2ND,
            sbr_node(
                SBR_2ND,
                "2nd & 3rd STAGE",
                11,
                (SBR_1ST, "PREQUEL", "1st STAGE", 1),
            ),
        ),
        (OTHER, other),
    ]);
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(AskedResponder {
            nodes,
            asked: Default::default(),
        })
        .mount(&mock)
        .await;
    mount_mal_and_kitsu(&mock, true, OTHER_MAL).await;
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
    }
    ryokan::services::anibridge::seed_tvdb_placements_for_tests(&[
        (SBR_1ST, 262954, 6, Some(0)),
        (SBR_2ND, 262954, 6, Some(1)),
    ])
    .await;

    let db = in_memory_pool().await;
    let mut ids = Vec::new();
    for (anilist_id, mal_id) in [(SBR_1ST, SBR_MAL), (SBR_2ND, SBR_MAL), (OTHER, OTHER_MAL)] {
        let id = seed_minimal_series(&db, anilist_id).await;
        sqlx::query("UPDATE series SET mal_id = ?, folder_name = ? WHERE id = ?")
            .bind(mal_id)
            .bind(anilist_id.to_string())
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        ids.push(id);
    }
    let parts = [ids[0], ids[1]];
    let refresh_all = || async {
        for &id in &ids {
            let row = series::get_by_id(&db, id).await.unwrap().unwrap();
            metadata_sync::refresh_series_metadata(&db, &row, false)
                .await
                .expect("some provider answers");
        }
    };
    refresh_all().await;
    let healthy = sbr_state(&db, parts).await;
    assert_eq!(healthy[2], format!("{:?}", Some((ids[1], vec![11]))));
    assert_eq!(healthy[3], format!("{:?}", Some((ids[1], vec![8]))));

    // AniList goes down, MAL answers.
    let outage = |mal_up: bool| {
        let mock = &mock;
        async move {
            anilist::reset_state_for_tests();
            anilist::clear_detail_cache_for_tests().await;
            ryokan::services::jikan::reset_state_for_tests().await;
            mock.reset().await;
            Mock::given(method("POST"))
                .and(path("/"))
                .respond_with(ResponseTemplate::new(503).set_body_string("down"))
                .mount(mock)
                .await;
            mount_mal_and_kitsu(mock, mal_up, OTHER_MAL).await;
        }
    };
    outage(true).await;
    refresh_all().await;
    let after_mal = sbr_state(&db, parts).await;
    // An entry AniList did not split is MAL's too: its answer is written.
    let unsplit = series::get_by_id(&db, ids[2]).await.unwrap().unwrap();

    // The manual rebuild also writes what Kitsu has for the MAL id, when
    // MAL is down as well.
    outage(false).await;
    series::remove(&db, ids[2]).await.unwrap();
    metadata_sync::rebuild_cached_metadata_for_all(&db)
        .await
        .expect("no other sweep holds the lock");
    let after_kitsu = sbr_state(&db, parts).await;

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        std::env::remove_var("JIKAN_API_BASE");
        std::env::remove_var("RYOKAN_KITSU_API_BASE");
    }
    ryokan::services::anibridge::clear_cache_for_tests().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;

    assert_eq!(after_mal, healthy, "a refresh answered by MAL");
    assert_eq!(
        after_kitsu[..1],
        healthy[..1],
        "1st STAGE after a rebuild answered by Kitsu"
    );
    let head = |s: &str| s.rsplit_once(" | ").unwrap().0.to_string();
    assert_eq!(head(&after_kitsu[1]), head(&healthy[1]));
    assert_eq!(after_kitsu[2..], healthy[2..]);
    assert_eq!(
        (unsplit.title.as_str(), unsplit.status.as_str()),
        ("MAL Title", "CURRENTLY_AIRING")
    );
}

/// A sweep due at startup runs beside the load of the id mappings, which say
/// that AniList counts the episode 0 of Fate UBW. The first series it
/// refreshes is corrected too.
#[tokio::test]
async fn a_sweep_at_startup_waits_for_the_id_mappings() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    anilist::reset_state_for_tests();
    anibridge::clear_cache_for_tests().await;

    let titles = [
        "Fate/stay night: Unlimited Blade Works",
        "Fate/stay night [Unlimited Blade Works]",
    ];
    let season = tv_entry(19603, 22297, titles, 13, 2014);
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(move |request: &wiremock::Request| {
            let body: serde_json::Value = request.body_json().unwrap();
            let data = if body["variables"]["ids"].is_array() {
                json!({ "Page": { "media": [season] } })
            } else {
                json!({ "Media": season })
            };
            ResponseTemplate::new(200).set_body_json(json!({ "data": data }))
        })
        .mount(&mock)
        .await;
    // Slower than AniList.
    let mappings = json!({
        "anilist:19603": {
            "mal:22297": {"2-13": "1-12"},
            "tvdb_show:1:s0": {"1": "2"},
            "tvdb_show:1:s1": {"2-13": "1-12"}
        },
        "anilist:20792": {
            "mal:28701": {"1-13": "1-13"},
            "tvdb_show:1:s1": {"1-13": "13-25"}
        }
    });
    Mock::given(method("GET"))
        .and(wiremock::matchers::path("/mappings.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(mappings)
                .set_delay(std::time::Duration::from_millis(500)),
        )
        .mount(&mock)
        .await;
    let cache = tempfile::tempdir().unwrap();
    // SAFETY: serialized via ENV_LOCK.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", mock.uri());
        std::env::set_var("RYOKAN_KITSU_API_BASE", mock.uri());
        std::env::set_var(
            "RYOKAN_ANIBRIDGE_MAPPINGS_URL",
            format!("{}/mappings.json", mock.uri()),
        );
        std::env::set_var("RYOKAN_ANIBRIDGE_CACHE_DIR", cache.path());
    }

    let db = in_memory_pool().await;
    let (id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 19603,
            mal_id: Some(22297),
            title: titles[1],
            title_romaji: titles[0],
            title_english: titles[1],
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2014),
            end_year: Some(2014),
        },
    )
    .await
    .unwrap();

    // As `main` does.
    anibridge::expect_mappings();
    let load = tokio::spawn(anibridge::ensure_loaded());
    let swept = metadata_sync::refresh_all_series_metadata(&db).await;
    assert_eq!(swept, Ok((1, 0)));
    assert!(load.await.unwrap());

    let row = series::get_by_id(&db, id).await.unwrap().unwrap();
    assert_eq!(row.episodes, Some(12));
    // Nor does the 13 wait in memory for the next refresh.
    let kept = anilist::cached_anime_detail(19603).await.unwrap();
    assert_eq!(kept.episodes, Some(12));

    // The addresses stay set: what the sweep left running must not reach
    // the real providers.
    anibridge::clear_cache_for_tests().await;
    anilist::reset_state_for_tests();
}
