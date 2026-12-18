//! Wiremock-driven coverage for `services::metadata_sync`. Pre-this-file
//! the only direct unit coverage was the pure helpers
//! (`is_authoritative_detail`, `title_candidates_for_series`,
//! `episode_needs_kitsu_backfill`) plus an empty-DB sweep contract.
//! These tests stand up a wiremock AL endpoint and exercise the full
//! `refresh_series_metadata` orchestration: AL fetch → series row
//! refresh → metadata_cache upsert → relations + episode cache merge.
//!
//! Mirrors the shape of `tests/external_sync_e2e.rs`, which uses the
//! same `RYOKAN_ANILIST_API_BASE` seam. A shared `tokio::sync::Mutex`
//! serializer prevents tests in this binary from racing on the
//! process-wide env var; tests in *other* binaries get their own
//! process so the seam doesn't leak across test crates.
//!
//! Each scenario is tuned to keep the wiremock self-contained:
//!   * MOVIE format + `episodes: 1` → `services::metadata_sync::
//!     build_episode_cache` early-returns without hitting Jikan, so we
//!     don't need a JIKAN_API_BASE override.
//!   * Empty `relations.edges` → `hydrate_relation_tree` fans out zero
//!     follow-up requests.
//!   * `idMal: null` + empty title fields → the AL-failure paths
//!     (5xx, rate-limit) don't fall back to Jikan / Kitsu.

use ryokan::models::{local_metadata, metadata_cache, series};
use ryokan::services::{anilist, metadata_sync};
use ryokan::test_support::in_memory_pool;
use serde_json::json;
use sqlx::SqlitePool;
use std::sync::LazyLock;
use tokio::sync::Mutex;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// One-at-a-time gate around `RYOKAN_ANILIST_API_BASE` writes so
/// tokio's parallel test scheduler can't race two tests on the
/// process-wide env var.
static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Detail response for AL `Media(id: $id, idMal: $idMal)`. MOVIE
/// format + 1 episode keeps the downstream `build_episode_cache` from
/// reaching Jikan — see the module header.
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

/// Seed a single tracked series row and return its id. Title fields
/// are deliberately blank so the failure-path fallback to Kitsu's
/// title-fuzz search no-ops (no candidates → final AL retry → same
/// Err returned).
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

/// TV variant of the seed helper. Format = TV so build_episode_cache's
/// `episodic_format` gate fires and the function reaches the
/// jikan/kitsu episode-titles fetch (the surface this file's TV
/// fixture wants to exercise).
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
    // The Referer matcher pins the header on the wire: AniList's
    // "temporarily disabled" 403 refuses any request without one, so a
    // call site that bypasses `anilist_post` would 404 here instead of
    // quietly landing on the MAL fallback in production.
    Mock::given(method("POST"))
        .and(path("/"))
        .and(header("referer", anilist::ANILIST_REFERER))
        .and(body_string_contains("Media(id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(media_detail_response(2026)))
        .mount(&mock)
        .await;
    // Jikan must NOT be called for MOVIE+episodes=1: episodic_format
    // is false AND ep_count > 1 is false, so should_fetch_jikan is
    // false. Pins line 232's `delete !` on episodic_format (mutation
    // would set it to true, triggering Jikan) and line 233's `> with
    // >=` (mutation would let ep_count=1 satisfy the gate).
    Mock::given(method("GET"))
        .and(path("/anime/1/episodes")) // unreached path, just a sentinel
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;
    // Wide-path Jikan match — any /anime/*/episodes call should fail.
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/anime/\d+/episodes$"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;
    // Kitsu must NOT be called either (ep_count > 1 is false).
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(0)
        .mount(&mock)
        .await;

    // SAFETY: serialized via ENV_LOCK; no concurrent reader/writer
    // within this binary, and other test binaries get their own
    // process.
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

    // metadata_cache row written inline by refresh_series_metadata_inner.
    let cached = metadata_cache::get_by_series_id(&db, series_id)
        .await
        .unwrap()
        .expect("metadata_cache row should exist");
    assert_eq!(cached.detail.id, 2026);
    assert_eq!(cached.detail.title_english, "Test Movie EN");

    // series_genres side table populated from detail.genres.
    let genres: Vec<String> =
        sqlx::query_scalar("SELECT genre FROM series_genres WHERE series_id = ? ORDER BY genre")
            .bind(series_id)
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(genres, vec!["Action".to_string(), "Drama".to_string()]);

    // Series core columns refreshed from the AL detail.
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
    // 5xx is the "AL is down" case — `fetch_live_detail` would
    // normally fall back to MAL/Kitsu, but a series with no mal_id
    // and no title candidates has nowhere to fall back to. The final
    // arm re-calls AL, hits the same 5xx, and returns Err.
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

    // No cache row was written when the fetch failed.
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
    // 429 is the load-bearing case the AL state machine guards
    // against — a rate-limit must NOT silently substitute MAL data
    // (would burn through Jikan's 3 req/s budget on every refresh
    // sweep). Caller gets back an `is_rate_limit_error`-tagged Err
    // and the metadata refresh defers.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    // AL signals the throttle via X-RateLimit-Remaining=0 +
    // X-RateLimit-Reset=<epoch> on 429. The state machine reads those
    // headers and computes the cooldown.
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

/// MOVIE-format AL response with caller-controlled title fields. The
/// existing `media_detail_response` hard-codes "Test Movie" / "Test
/// Movie EN" / "テスト" — handy for the happy-path test, but unable
/// to exercise the `if !detail.title_english.trim().is_empty() ...
/// else if !detail.title_romaji ...` fallback chain in
/// `build_episode_cache`. This lets a test populate any subset of
/// the three title slots.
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

/// AL fixture for a TV-format show that build_episode_cache will
/// follow up on with a Jikan episodes fetch. `idMal` is set so the
/// `should_fetch_jikan` branch fires; `episodes: 3` keeps the response
/// payload + downstream loops short.
fn tv_media_detail_response(id: i64, mal_id: i64) -> serde_json::Value {
    tv_media_detail_response_with_format(id, mal_id, "TV", 3)
}

/// Caller-controlled variant of `tv_media_detail_response`. Lets tests
/// pin specific (format, episode-count) combinations needed to exercise
/// the boolean assembly of `should_fetch_jikan` (line 233 of
/// build_episode_cache: `episodic_format || ep_count > 1`).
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
    // Drives the build_episode_cache path that the existing happy-path
    // test (MOVIE format) deliberately skips. With format=TV +
    // idMal=Some(...), `should_fetch_jikan` fires and the function
    // hits Jikan for the per-episode titles. Pins the
    //
    //     jikan_eps.remove(&ep_num).map(...).or_else(...)
    //
    // merge ladder at line ~304: the Jikan title takes precedence
    // when present, the fallback chain only fires when Jikan is empty.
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

    // Jikan episodes fixture — 3 episodes with distinct titles so the
    // assertions can verify the per-episode title round-trips. The
    // .expect(1..) pins line 233's `should_fetch_jikan = episodic_format
    // || ep_count > 1` boolean: a mutation flipping `||` to `&&` would
    // need BOTH conditions true, but TV+ep_count=3 has both anyway —
    // so the call-count distinguishes the gate from a `delete !` that
    // inverts episodic_format.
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
    // Kitsu must NOT be called: with all Jikan titles populated,
    // episode_needs_kitsu_backfill returns false → should_try_kitsu
    // is false → no Kitsu fetch. Pins line 251's
    // `.map(|info| !info.title.trim().is_empty())` closure: a
    // mutation `delete !` would invert it (true when title IS empty),
    // making episode_needs_kitsu_backfill return true even with all
    // titles present, triggering an unwanted Kitsu fetch that
    // .expect(0) catches.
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

    // The episode cache must round-trip the Jikan titles.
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
    // Source label must be `jikan` since that's where the title came
    // from. Pins the per-episode source-attribution column the UI
    // uses to badge "from MAL/Jikan" vs "from AL/Kitsu/series".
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
    // Pins line 232's `delete !` on `episodic_format = !matches!(...)`
    // and line 233's `> with >=` on `ep_count > 1`. Both control
    // should_fetch_jikan = episodic_format || ep_count > 1.
    //
    // With MOVIE+episodes=1: original gate is false || false = false;
    // mutated either side flips at least one operand to true. To
    // observe the difference, the AL response must carry idMal=Some(_)
    // so that fetch_live_detail_for_ids reaches Jikan via mal_id when
    // the gate fires (without idMal, fetch_episode_titles_for_detail
    // short-circuits regardless of the gate, hiding the mutation).
    //
    // The .expect(0) on the Jikan mock is the assertion: any unwanted
    // call (mutation triggers the gate) fails the test on mock drop.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();

    let mock = MockServer::start().await;
    let mut detail = media_detail_response(7200);
    // Set idMal so the gate's outcome is observable via Jikan calls.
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
    // Pins line 233's OR operator: `should_fetch_jikan = episodic_format
    // || ep_count > 1`. A mutation `||→&&` would require BOTH conditions
    // (episodic AND ep_count>1). MOVIE format makes episodic_format
    // false; episodes=3 makes ep_count>1 true. Original: should_fetch
    // = false || true = true → Jikan called. Mutated: false && true =
    // false → Jikan NOT called.
    //
    // Also pins line 233's `>` operator on ep_count: `replace > with
    // <=/==/<` would skip the Jikan fetch for ep_count=3.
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
    // Jikan MUST be called. Mutations to either OR or > would skip it.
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
    // Kitsu must NOT be called (ep_count > 1 AND Jikan returned all
    // titles → no backfill needed).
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
    // When Jikan returns no episodes (e.g. the show isn't indexed in
    // MAL despite an idMal being set), build_episode_cache's per-
    // episode loop falls through to the empty `local` branch and the
    // fallback_title kicks in. For TV format with episodes > 1, the
    // fallback_title is empty (line ~272: `String::new()` because the
    // ep_count > 1 branch doesn't compute one). This pins the empty-
    // title default — episodes still get cached, but with empty
    // titles instead of Jikan ones.
    //
    // The mutation surface here is the `if ep_count <= 1` guard at
    // line 264 of metadata_sync.rs and the fallback ladder around it.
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
    // Jikan returns empty data — no episodes cached upstream. Pinning
    // `.expect(1..)` doubles as a check that should_fetch_jikan still
    // fires for TV+ep_count>1.
    Mock::given(method("GET"))
        .and(path("/anime/88888/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
        .expect(1..)
        .mount(&mock)
        .await;
    // Kitsu has no mapping for the MAL id — without this, the fallback
    // hits real kitsu.io. .expect(1..) pins line 247's
    // `force_kitsu_fallback || backfill` OR + line 251's closure: when
    // Jikan returns empty, all closure results are false → backfill
    // needed → Kitsu IS consulted. Since #235 that consultation is the
    // `/mappings` lookup by MAL id; the title search below must stay
    // untouched when a MAL id is known.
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
    // Pin line 265's `if !detail.title_english.trim().is_empty()` guard
    // in build_episode_cache. With title_english = "" and a non-empty
    // title_romaji, the original code falls through to the romaji
    // branch (line 267) and writes "Test Romaji" as the episode
    // title. A `delete !` mutation flips the guard to "fire when
    // title_english IS empty," which would write the empty string.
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
    // Pin line 267's `if !detail.title_romaji.trim().is_empty()` guard.
    // With both english and romaji empty, the chain falls through to
    // the title_native else-arm (line 270). A `delete !` mutation on
    // line 267 would prefer the empty title_romaji over the populated
    // title_native.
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
/// (`airing_refresh::past_to_ask`). Each series used to be asked for by
/// itself, five stretches of the year each.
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
    // Drives `run_metadata_sweep` end-to-end with one tracked series
    // whose AL fetch fails. `run_metadata_sweep` MUST NOT panic on a
    // failing series; it counts the failure and continues. The
    // sweep's (refreshed, failed) tuple is part of the
    // `system::api_metadata_refresh` handler contract.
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
    // #235: a sentinel left by an empty Tenrai answer survived every
    // manual rebuild for its 7-day TTL, so "Rebuild metadata cache"
    // kept serving the Kitsu fallback's titles. The rebuild path now
    // drops the series' Jikan episode cache first and reads Tenrai
    // again; `.expect(1..)` on the episodes mock is the assertion.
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
    // An image host's own word on freshness (a month on AniList's)
    // keeps a refresh from asking about a cover for up to a week.
    // "Rebuild metadata cache" promises a fresh fetch, so it asks about
    // the series' own images again. The question is a conditional one,
    // so the unchanged cover is still not downloaded.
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
    // The periodic refresh still honors the sentinel (no Tenrai call),
    // so the Kitsu fallback runs. It must resolve the entry through
    // Kitsu's MAL-id mapping and never the title search: #235's wrong
    // titles came from the fuzz picking "Gabriel DropOut Specials"
    // for "Dropout". `.expect(0)` on `/anime` is the assertion.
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
    // Kitsu detail carries Kitsu's own id (4244), which the refresh
    // used to store as the series' AniList id: the row left the MAL
    // sentinel for a number every AniList reader took for an entry.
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
async fn a_kitsu_title_match_is_not_written_over_a_mal_sourced_series() {
    // MAL is down and Kitsu has no mapping for the MAL id, which leaves
    // Kitsu's title search: a fuzzy match (here the show's specials)
    // under Kitsu's own id. A MAL-sourced series took any detail as its
    // own, so the match replaced its title, format and episode count,
    // and its id became the series' AniList id.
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
    // #292: AniList splits MAL 61469 into Steel Ball Run's 1st STAGE
    // and 2nd - 3rd STAGE. `Media(idMal:)` answers with one of them, so
    // a MAL-fallback row was promoted to whichever came back. The
    // `Page` query sees both and the row stays a MAL series; a MAL id
    // with one AniList entry is promoted as before.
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
    // root's own. Before the fix the prefetch ran only while the queue
    // held the root, and each relation was its own request: 31 in all.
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
    // Adding Attack on Titan downloaded 22.9 MB from AniList's image
    // host: the relation tree walk cached every relative's cover and
    // banner (and the series' own a second time, under its provider
    // keys), which only the page of an entry outside the library reads.
    // That page now caches them when it is viewed.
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
    // list asks it again. The refresh used to build the series' list
    // three times (for its entry, again when the walk reached the
    // root, and for the series); `.expect(1)` is the assertion.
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
    // The series' own list, asked after the walk, came back empty, and
    // a series added a moment ago kept untitled rows until the next
    // refresh. It is asked before the walk, once.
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
    // #303: three AniList parts of one MAL entry, one episode each. The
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

    const ROOT: i64 = 7_930_000;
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
    // puts the SEQUEL edge into the prequel's rows; rewriting those from
    // the old copy dropped that edge for as long as the copy stood. The
    // walk asks AniList again instead, and the edge stays.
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
    // search answers with a sequel. The row and the relations were
    // kept, but the episode list was rebuilt from the match all the
    // same: 24 rows with no title and no air date, which is what
    // Missing and Future Episodes are decided from.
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
    // "Rebuild metadata cache" asks every provider afresh. It is no
    // reason to trust a title match: the rebuild used to write it over
    // the row, its relations and the AniList entry's cached copy.
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    ryokan::services::jikan::reset_state_for_tests().await;
    let _mock = anilist_fails_and_kitsu_guesses(403).await;

    let db = in_memory_pool().await;
    let series_id = seed_anilist_tv_with_list(&db, 5602, "Guessed Show").await;
    metadata_sync::rebuild_cached_metadata_for_all(&db)
        .await
        .expect("no other sweep holds the lock");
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
    // Every provider is unreachable. The answer used to be the last
    // fallback's, "Kitsu returned no matching anime": the show cannot
    // be found, said of an outage.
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
    // refuses the second, which MAL then answers for. MAL's answer was
    // cached under the second season's AniList id, relations and all,
    // so the walk stopped there and the offset became 13.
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
