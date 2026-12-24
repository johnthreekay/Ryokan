//! Wiremock coverage for the network-bound parts of `services::jikan`,
//! pointed at by `JIKAN_API_BASE`. Tests hold `ENV_LOCK` while they set
//! the variable.

use ryokan::services::jikan;
use serde_json::json;
use std::sync::LazyLock;
use tokio::sync::Mutex;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// Minimal Jikan v4 search response: only the fields the parser reads.
fn search_response(mal_id: i64, title: &str, score: f64) -> serde_json::Value {
    json!({
        "data": [{
            "mal_id": mal_id,
            "title": title,
            "title_english": title,
            "title_japanese": null,
            "type": "TV",
            "status": "Finished Airing",
            "episodes": 12,
            "score": score,
            "year": 2020,
            "images": {
                "jpg": {
                    "image_url": "https://example/jpg.jpg",
                    "small_image_url": "https://example/small.jpg",
                    "large_image_url": "https://example/large.jpg",
                }
            }
        }]
    })
}

/// Minimal Jikan v4 `/anime/{id}/full` response.
fn full_response(mal_id: i64, title: &str) -> serde_json::Value {
    json!({
        "data": {
            "mal_id": mal_id,
            "title": title,
            "title_english": title,
            "title_japanese": null,
            "type": "TV",
            "status": "Finished Airing",
            "episodes": 12,
            "score": 8.5,
            "year": 2020,
            "season": "spring",
            "duration": "24 min per ep",
            "images": {
                "jpg": {
                    "image_url": "https://example/jpg.jpg",
                    "small_image_url": "https://example/small.jpg",
                    "large_image_url": "https://example/large.jpg",
                }
            },
            "synopsis": "A test synopsis.",
            "background": null,
            "trailer": null,
            "aired": { "from": "2020-04-01T00:00:00+00:00", "to": "2020-06-21T00:00:00+00:00" },
            "genres": [{"name": "Action"}],
            "themes": [],
            "demographics": [],
            "relations": []
        }
    })
}

#[tokio::test]
async fn a_search_result_with_no_season_year_takes_the_year_it_first_aired() {
    // MAL gives `year` to TV premieres only. A film or an OVA has its
    // start date, which is where its detail's year comes from too.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    let mut body = search_response(59369, "Friends Are Thieves of Time", 7.5);
    body["data"][0]["year"] = serde_json::Value::Null;
    body["data"][0]["aired"] = json!({ "from": "2025-02-28T00:00:00+00:00", "to": null });
    Mock::given(method("GET"))
        .and(path("/anime"))
        .and(query_param("q", "thieves of time"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let results = jikan::search_anime("thieves of time")
        .await
        .expect("search should succeed");
    assert_eq!(results[0].season_year, Some(2025));

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn search_anime_returns_mapped_entries_on_200() {
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .and(query_param("q", "naruto"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_response(20, "Naruto", 7.95)))
        .mount(&mock)
        .await;

    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let results = jikan::search_anime("naruto")
        .await
        .expect("search should succeed");
    assert_eq!(results.len(), 1);
    let entry = &results[0];
    // A MAL-sourced entry's id is `-mal_id`, so AniList-keyed paths
    // (which filter `id > 0`) skip it.
    assert_eq!(entry.id, -20);
    assert_eq!(entry.id_mal, Some(20));
    assert_eq!(entry.title_english, "Naruto");
    assert_eq!(entry.format, "TV");
    // 7.95 on MAL's 0-10 scale is 80 on AniList's 0-100.
    assert_eq!(entry.average_score, Some(80));
    assert_eq!(entry.source, "mal");
    // The Add New page names the series folder from the year.
    assert_eq!(entry.season_year, Some(2020));

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn search_anime_empty_query_returns_empty_without_http_call() {
    // No mock: an empty query returns before any request is built.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;

    let results = jikan::search_anime("   ").await.expect("ok empty");
    assert!(results.is_empty());

    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn search_anime_429_sets_cooldown_and_subsequent_call_short_circuits() {
    // After a 429 the next call must not hit Jikan again until the
    // cooldown ends.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .and(query_param("q", "throttle"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "60")
                .set_body_string("rate limited"),
        )
        .expect(1) // exactly one — the second call short-circuits
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let first = jikan::search_anime("throttle").await;
    assert!(first.is_err(), "429 must surface as Err");

    let second = jikan::search_anime("throttle").await;
    let err = second.expect_err("cooldown must short-circuit");
    assert!(
        err.to_lowercase().contains("rate-limited"),
        "expected rate-limit message, got: {err}"
    );

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn get_anime_detail_returns_animedetail_on_200() {
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/1234/full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full_response(1234, "Detail Show")))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let detail = jikan::get_anime_detail(1234).await.expect("ok");
    assert_eq!(detail.id, -1234, "Jikan path uses the negated-id sentinel");
    assert_eq!(detail.id_mal, Some(1234));
    assert_eq!(detail.title_english, "Detail Show");
    assert_eq!(detail.format, "TV");
    assert_eq!(detail.episodes, Some(12));
    // A detail keeps MAL's 0-10 score, rounded (unlike `search_anime`'s
    // ×10), and `score_is_ten_point` tells renderers which scale it is.
    assert_eq!(detail.average_score, Some(9));
    assert!(detail.score_is_ten_point);
    assert_eq!(detail.season, "SPRING");
    assert_eq!(detail.season_year, Some(2020));
    assert_eq!(detail.end_year, Some(2020));

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn get_anime_detail_returns_err_on_5xx() {
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/9999/full"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let result = jikan::get_anime_detail(9999).await;
    assert!(result.is_err(), "503 must surface as Err");

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn get_anime_detail_cached_short_circuits_second_call() {
    // The second call is served from memory: `expect(1)` fails the test
    // on a second request.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/777/full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full_response(777, "Cached")))
        .expect(1)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let first = jikan::get_anime_detail_cached(777).await.expect("first");
    assert_eq!(first.title_english, "Cached");
    let second = jikan::get_anime_detail_cached(777).await.expect("second");
    assert_eq!(second.id_mal, Some(777));

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

// ── episode cache: failures are not negative-cached ───────────────

use ryokan::test_support::in_memory_pool;

async fn episode_cache_rows(db: &sqlx::SqlitePool, mal_id: i64) -> Vec<(i32, String)> {
    sqlx::query_as("SELECT episode_number, title FROM episode_cache WHERE mal_id = ? ORDER BY 1")
        .bind(mal_id)
        .fetch_all(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn fetch_episode_titles_does_not_cache_a_failed_fetch() {
    // A 5xx leaves no row (not the 7-day `__RYOKAN_EMPTY__` sentinel,
    // which would hand the series to the Kitsu fallback for a week), so
    // the next call asks again.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/123/episodes"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;

    let eps = jikan::fetch_episode_titles(&db, 123).await;
    assert!(eps.is_empty());
    assert!(
        episode_cache_rows(&db, 123).await.is_empty(),
        "a failed fetch must not write the negative-cache sentinel"
    );
    // ...and it must say so where the user looks (System → Logs), not
    // only on the console.
    let logged: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT level, message, detail FROM logs WHERE category = 'jikan' ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0].0, "warn");
    assert_eq!(logged[0].1, "Episode list fetch failed for MAL 123");
    assert!(logged[0].2.contains("503"), "{}", logged[0].2);

    // Tenrai recovers: the next call fetches and caches for real.
    mock.reset().await;
    Mock::given(method("GET"))
        .and(path("/anime/123/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "mal_id": 1, "title": "Back Online", "aired": "2024-01-01T00:00:00+00:00" }]
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let eps = jikan::fetch_episode_titles(&db, 123).await;
    assert_eq!(eps.get(&1).map(|e| e.title.as_str()), Some("Back Online"));
    assert_eq!(
        episode_cache_rows(&db, 123).await,
        vec![(1, "Back Online".to_string())]
    );

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn fetch_episode_titles_still_negative_caches_a_real_empty_list() {
    // The sentinel is for MAL having no episode list: one request, then
    // the cache answers.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/124/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .expect(1)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;

    assert!(jikan::fetch_episode_titles(&db, 124).await.is_empty());
    assert_eq!(
        episode_cache_rows(&db, 124).await,
        vec![(0, "__RYOKAN_EMPTY__".to_string())]
    );
    assert!(jikan::fetch_episode_titles(&db, 124).await.is_empty());

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn fetch_episode_titles_skips_the_request_during_cooldown_without_caching() {
    // A 429 elsewhere sets the process-wide cooldown; the episode
    // fetch honors it like `search_anime` does, and the skipped call
    // leaves no sentinel behind.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(429).set_body_string("rate limit"))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/125/episodes"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{ "mal_id": 1, "title": "Unreached", "aired": null }]
        })))
        .expect(0)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;

    jikan::search_anime("anything")
        .await
        .expect_err("429 must surface as Err and arm the cooldown");

    assert!(jikan::fetch_episode_titles(&db, 125).await.is_empty());
    assert!(episode_cache_rows(&db, 125).await.is_empty());
    // The cooldown skip stays off System → Logs: the 429 that armed it
    // was the event, and a line per series after it is noise.
    let jikan_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE category = 'jikan'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(jikan_rows, 0);

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn get_anime_titles_makes_one_request_and_no_relation_fetches() {
    // The weekly title refresh for a split MAL entry: one `/anime/{id}`
    // request, never `/full` (whose relations cost up to eight more
    // requests 500 ms apart). `expect` fails the test on any other call.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/61469"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "mal_id": 61469,
                "title": "Steel Ball Run: JoJo no Kimyou na Bouken",
                "title_english": "STEEL BALL RUN JoJo's Bizarre Adventure",
                "title_japanese": null,
                "type": "ONA",
                "relations": [{
                    "relation": "Prequel",
                    "entry": [{"mal_id": 48661, "type": "anime", "name": "Stone Ocean"}]
                }]
            }
        })))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/61470"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": { "mal_id": 1, "title": "Cowboy Bebop" }
        })))
        .expect(1)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let titles = jikan::get_anime_titles(61469).await.expect("titles");
    assert_eq!(
        titles,
        (
            "Steel Ball Run: JoJo no Kimyou na Bouken".to_string(),
            "STEEL BALL RUN JoJo's Bizarre Adventure".to_string()
        )
    );
    // Another entry's payload is no answer.
    assert!(jikan::get_anime_titles(61470).await.is_err());

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn get_anime_titles_reads_the_detail_cache_first() {
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/778/full"))
        .respond_with(ResponseTemplate::new(200).set_body_json(full_response(778, "Cached")))
        .expect(1)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    jikan::get_anime_detail_cached(778).await.expect("detail");
    // Served from the cache: no `/anime/778` mock exists to answer it.
    let (_, english) = jikan::get_anime_titles(778).await.expect("titles");
    assert_eq!(english, "Cached");

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

// ── episode cache: a finished entry's short list is its list ──────

/// A detail with MAL id `mal_id`, AniList's count `episodes` and
/// `status`, as `fetch_episode_titles_for_detail` reads it.
fn detail_with(mal_id: i64, episodes: i32, status: &str) -> ryokan::services::anilist::AnimeDetail {
    ryokan::services::anilist::AnimeDetail {
        is_adult: false,
        id: 849,
        id_mal: Some(mal_id),
        title_romaji: "Suzumiya Haruhi no Yuuutsu (2009)".into(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".into(),
        status: status.into(),
        status_display: String::new(),
        episodes: Some(episodes),
        duration: Some(24),
        season: String::new(),
        season_year: Some(2009),
        end_year: Some(2009),
        description: String::new(),
        genres: vec![],
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: vec![],
        streaming_episodes: vec![],
        relations: vec![],
    }
}

/// `count` cached episode rows for `mal_id`, written now.
async fn seed_episode_cache(db: &sqlx::SqlitePool, mal_id: i64, count: i32) {
    for n in 1..=count {
        sqlx::query(
            "INSERT INTO episode_cache (mal_id, episode_number, title, aired) VALUES (?, ?, ?, '')",
        )
        .bind(mal_id)
        .bind(n)
        .bind(format!("Cached {n}"))
        .execute(db)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_finished_entry_with_a_short_cached_list_sends_no_request() {
    // MAL lists 14 episodes of Haruhi 2009 where AniList counts 28. A
    // finished entry's short list is its list: checking the count would
    // refetch it (and walk the sequel chain) on every sweep.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .expect(0)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    seed_episode_cache(&db, 4382, 14).await;

    for status in ["FINISHED", "CANCELLED"] {
        let eps = jikan::fetch_episode_titles_for_detail(&db, &detail_with(4382, 28, status)).await;
        assert_eq!(eps.len(), 14, "{status}");
        assert_eq!(eps.get(&14).map(|e| e.title.as_str()), Some("Cached 14"));
    }
    mock.verify().await;

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn an_airing_entry_with_a_short_cached_list_still_fetches() {
    // The count check stays for airing entries: their list grows.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    let page: Vec<serde_json::Value> = (1..=28)
        .map(|n| json!({ "mal_id": n, "title": format!("Fresh {n}"), "aired": null }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/anime/4383/episodes"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": page })))
        .expect(1)
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    seed_episode_cache(&db, 4383, 14).await;

    let eps =
        jikan::fetch_episode_titles_for_detail(&db, &detail_with(4383, 28, "RELEASING")).await;
    assert_eq!(eps.len(), 28);
    assert_eq!(eps.get(&28).map(|e| e.title.as_str()), Some("Fresh 28"));
    assert_eq!(episode_cache_rows(&db, 4383).await.len(), 28);

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn a_list_cut_short_by_a_failed_page_is_served_but_not_cached() {
    // A finished entry's cached list is no longer checked against its
    // count, so a list missing its later pages must not be stored.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    let page: Vec<serde_json::Value> = (1..=100)
        .map(|n| json!({ "mal_id": n, "title": format!("Ep {n}"), "aired": null }))
        .collect();
    Mock::given(method("GET"))
        .and(path("/anime/4384/episodes"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": page })))
        .expect(2)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime/4384/episodes"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;

    let detail = detail_with(4384, 150, "FINISHED");
    assert_eq!(
        jikan::fetch_episode_titles_for_detail(&db, &detail)
            .await
            .len(),
        100
    );
    assert!(episode_cache_rows(&db, 4384).await.is_empty());
    assert_eq!(jikan::fetch_episode_titles(&db, 4384).await.len(), 100);
    assert!(episode_cache_rows(&db, 4384).await.is_empty());
    mock.verify().await;

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

// ── episode cache: what a failed fetch falls back on ──────────────

/// `seed_episode_cache`, last written past the TTL.
async fn seed_expired_episode_cache(db: &sqlx::SqlitePool, mal_id: i64, count: i32) {
    seed_episode_cache(db, mal_id, count).await;
    sqlx::query("UPDATE episode_cache SET cached_at = datetime('now', '-8 days') WHERE mal_id = ?")
        .bind(mal_id)
        .execute(db)
        .await
        .unwrap();
}

/// Episodes 1 to `count` as one page of Tenrai's list.
fn episode_page(count: i32, title: &str) -> ResponseTemplate {
    let page: Vec<serde_json::Value> = (1..=count)
        .map(|n| json!({ "mal_id": n, "title": format!("{title} {n}"), "aired": null }))
        .collect();
    ResponseTemplate::new(200).set_body_json(json!({ "data": page }))
}

#[tokio::test]
async fn a_failed_fetch_serves_the_last_list_however_old() {
    // Past its TTL the list is asked for again, and only an answer may
    // replace it. A later page that fails leaves the pages before it new
    // and the rest as they were.
    let _gate = ENV_LOCK.lock().await;
    jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/anime/4385/episodes"))
        .and(query_param("page", "1"))
        .respond_with(episode_page(100, "Fresh"))
        .mount(&mock)
        .await;
    // Everything else: page 2, and every page of the other two.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    let db = in_memory_pool().await;
    seed_expired_episode_cache(&db, 4385, 150).await;
    seed_expired_episode_cache(&db, 4386, 150).await;
    sqlx::query(
        "INSERT INTO episode_cache (mal_id, episode_number, title, aired, cached_at) \
         VALUES (4387, 0, '__RYOKAN_EMPTY__', '', datetime('now', '-8 days'))",
    )
    .execute(&db)
    .await
    .unwrap();

    for (mal_id, first) in [(4385, "Fresh 1"), (4386, "Cached 1")] {
        let detail = detail_with(mal_id, 150, "FINISHED");
        let (eps, answered) = jikan::fetch_episode_list_for_detail(&db, &detail).await;
        assert!(!answered, "{mal_id}");
        assert_eq!(eps.len(), 150, "{mal_id}");
        assert_eq!(eps[&1].title, first);
        assert_eq!(eps[&150].title, "Cached 150");
        assert_eq!(jikan::fetch_episode_titles(&db, mal_id).await.len(), 150);
        assert_eq!(
            episode_cache_rows(&db, mal_id).await[0].1,
            "Cached 1",
            "the cut-short list is not stored"
        );
    }
    // "MAL lists none" is no list to fall back on.
    let (eps, answered) =
        jikan::fetch_episode_list_for_detail(&db, &detail_with(4387, 12, "FINISHED")).await;
    assert!(eps.is_empty() && !answered);

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}

#[tokio::test]
async fn a_sequel_that_fails_does_not_cost_the_list_its_later_episodes() {
    // AniList's 24 episodes are two MAL entries of 12. The first answers,
    // then either the request for its sequel or the sequel's own list
    // fails. Stored as it stood, the first twelve would be a finished
    // entry's whole list for seven days.
    let _gate = ENV_LOCK.lock().await;
    for relations_answer in [false, true] {
        jikan::reset_state_for_tests().await;
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anime/4388/episodes"))
            .respond_with(episode_page(12, "Fresh"))
            .mount(&mock)
            .await;
        if relations_answer {
            Mock::given(method("GET"))
                .and(path("/anime/4388/relations"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{
                    "relation": "Sequel",
                    "entry": [{ "mal_id": 4389, "type": "anime", "name": "Part 2", "url": "" }]
                }] })))
                .mount(&mock)
                .await;
        }
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&mock)
            .await;
        unsafe {
            std::env::set_var("JIKAN_API_BASE", mock.uri());
        }
        let detail = detail_with(4388, 24, "FINISHED");

        let db = in_memory_pool().await;
        seed_expired_episode_cache(&db, 4388, 24).await;
        let (eps, answered) = jikan::fetch_episode_list_for_detail(&db, &detail).await;
        assert!(!answered);
        assert_eq!(eps.len(), 24);
        assert_eq!(eps[&12].title, "Fresh 12");
        assert_eq!(eps[&24].title, "Cached 24");
        assert_eq!(episode_cache_rows(&db, 4388).await.len(), 24);

        // With no longer list to lose, the first entry's is stored.
        let db = in_memory_pool().await;
        let (eps, _) = jikan::fetch_episode_list_for_detail(&db, &detail).await;
        assert_eq!(eps.len(), 12);
        assert_eq!(episode_cache_rows(&db, 4388).await.len(), 12);
    }

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    jikan::reset_state_for_tests().await;
}
