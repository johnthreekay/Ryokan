//! The Radarr shim's `/movie`, `/movie/{id}`, `/movie/lookup` and
//! `/command`, without network (the title lookup goes to AniList and is
//! not covered here).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use crate::services::anibridge;
use crate::test_support::{
    build_test_app_state, in_memory_pool, radarr_router, seed_grabbed_torrent, seed_radarr_enabled,
    seed_series,
};

const KEY: &str = "test-radarr-key-01234567";

async fn get_json(app: axum::Router, uri: &str) -> serde_json::Value {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("x-api-key", KEY)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "GET {uri} should return 200"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).expect("JSON")
}

async fn get_status(app: axum::Router, uri: &str) -> StatusCode {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("x-api-key", KEY)
        .body(Body::empty())
        .unwrap();
    app.oneshot(req).await.unwrap().status()
}

async fn post_json(
    app: axum::Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("x-api-key", KEY)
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

async fn put_json(
    app: axum::Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method("PUT")
        .uri(uri)
        .header("x-api-key", KEY)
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

// ─── /movie/lookup ──────────────────────────────────────────────────

#[tokio::test]
async fn movie_lookup_by_tmdb_returns_stub_when_anibridge_has_no_mapping() {
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_external_mappings_for_tests(&[], &[]).await;
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);
    let body = get_json(app, "/radarr/api/v3/movie/lookup?term=tmdb:0").await;
    assert!(body.is_array());
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["title"], "TMDB:0");
    assert_eq!(body[0]["titleSlug"], "tmdb-0");
}

#[tokio::test]
async fn movie_lookup_by_tmdb_with_non_numeric_id_returns_400() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);
    let status = get_status(app, "/radarr/api/v3/movie/lookup?term=tmdb:notanumber").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ─── /movie (GET) ───────────────────────────────────────────────────

#[tokio::test]
async fn list_movies_returns_empty_array_for_empty_library() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);
    let body = get_json(app, "/radarr/api/v3/movie").await;
    assert_eq!(body, json!([]));
}

#[tokio::test]
async fn list_movies_returns_one_entry_per_tracked_row() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    seed_series(&db, 1101, "Movie A").await;
    seed_series(&db, 1102, "Movie B").await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);
    let body = get_json(app, "/radarr/api/v3/movie").await;
    let arr = body.as_array().expect("array");
    assert_eq!(arr.len(), 2);
    let titles: Vec<&str> = arr.iter().map(|e| e["title"].as_str().unwrap()).collect();
    assert!(titles.contains(&"Movie A"));
    assert!(titles.contains(&"Movie B"));
}

// ─── /movie/{id} ───────────────────────────────────────────────────

#[tokio::test]
async fn get_movie_returns_payload_for_tracked_id() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 2101, "Solo Movie").await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);

    let body = get_json(app, &format!("/radarr/api/v3/movie/{series_id}")).await;
    assert_eq!(body["title"], "Solo Movie");
    assert_eq!(body["id"], series_id);
    // Both rating slots, isAvailable, and the `ryokan-{anilist}` slug.
    assert!(body["ratings"]["imdb"]["value"].is_f64());
    assert!(body["ratings"]["tmdb"]["value"].is_f64());
    assert!(body["isAvailable"].is_boolean());
    assert!(body["titleSlug"].as_str().unwrap().starts_with("ryokan-"));
}

#[tokio::test]
async fn get_movie_returns_404_for_unknown_id() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);

    let status = get_status(app, "/radarr/api/v3/movie/9999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ─── /movie (PUT) ───────────────────────────────────────────────────

#[tokio::test]
async fn update_movie_flips_monitor_mode_to_none_when_unmonitored() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 3101, "Movie").await;
    let state = build_test_app_state(db.clone(), None);
    let app = radarr_router(state);

    let (status, _body) = put_json(
        app,
        "/radarr/api/v3/movie",
        json!({
            "id": series_id,
            "monitored": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // The response shows the state before the write; check the row.
    let mode: String = sqlx::query_scalar("SELECT monitor_mode FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(mode, "none");
}

#[tokio::test]
async fn update_movie_flips_monitor_mode_to_all_when_monitored_true() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 3102, "Movie").await;
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let app = radarr_router(state);

    let (status, _body) = put_json(
        app,
        "/radarr/api/v3/movie",
        json!({
            "id": series_id,
            "monitored": true,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mode: String = sqlx::query_scalar("SELECT monitor_mode FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(mode, "all");
}

#[tokio::test]
async fn update_movie_returns_404_for_unknown_id() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);

    let (status, _body) = put_json(
        app,
        "/radarr/api/v3/movie",
        json!({
            "id": 99999,
            "monitored": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ─── /command ───────────────────────────────────────────────────────

#[tokio::test]
async fn command_movies_search_returns_queued_envelope() {
    // Seerr sends `MoviesSearch` (plural) with `movieIds`; the answer
    // comes back at once with the searches queued.
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);

    let (status, body) = post_json(
        app,
        "/radarr/api/v3/command",
        json!({
            "name": "MoviesSearch",
            "movieIds": [42, 43],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "MoviesSearch");
    assert_eq!(body["commandName"], "MoviesSearch");
    assert_eq!(body["status"], "queued");
    assert!(body["queued"].is_string());
    assert_eq!(body["id"], 1);
}

#[tokio::test]
async fn command_with_no_name_returns_envelope_with_empty_name() {
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = radarr_router(state);

    let (status, body) = post_json(app, "/radarr/api/v3/command", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "");
    assert_eq!(body["status"], "queued");
}

// ─── What Bazarr and cross-seed read ────────────────────────────────

/// A film in the library with a file, and the id it has.
async fn seed_film(db: &sqlx::SqlitePool, root: &std::path::Path, anilist_id: i64) -> i64 {
    sqlx::query("UPDATE config SET media_root = ?")
        .bind(root.to_string_lossy())
        .execute(db)
        .await
        .unwrap();
    let title = format!("Film {anilist_id}");
    let id = seed_series(db, anilist_id, &title).await;
    sqlx::query("UPDATE series SET episodes = 1, format = 'MOVIE' WHERE id = ?")
        .bind(id)
        .execute(db)
        .await
        .unwrap();
    let folder = root.join(&title);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join(format!("{title} [Bluray-1080p][Group].mkv")),
        "film",
    )
    .unwrap();
    id
}

#[tokio::test]
async fn a_film_says_which_file_it_is_and_what_was_grabbed() {
    let _gate = anibridge::TEST_CACHE_LOCK.lock().await;
    let db = in_memory_pool().await;
    seed_radarr_enabled(&db, KEY).await;
    let root = tempfile::tempdir().unwrap();
    let film = seed_film(&db, root.path(), 100).await;
    // The same film under a second AniList entry.
    let twin = seed_film(&db, root.path(), 200).await;
    let unmapped = seed_film(&db, root.path(), 300).await;
    anibridge::seed_tvdb_placements_for_tests(&[]).await;
    anibridge::seed_tmdb_movies_for_tests(&[(777, Some(100), None), (777, Some(200), None)]).await;
    let grab = seed_grabbed_torrent(&db, film, "aa", "[Group] Film 100 [BD]", &[1]).await;
    let app = radarr_router(build_test_app_state(db, None));

    let listed = get_json(app.clone(), "/radarr/api/v3/movie").await;
    let of = |id: i64| {
        let list = listed.as_array().unwrap();
        list.iter().find(|m| m["id"] == id).unwrap().clone()
    };
    let file = &of(film)["movieFile"];
    let path = root
        .path()
        .join("Film 100/Film 100 [Bluray-1080p][Group].mkv");
    assert_eq!(file["path"], json!(path.to_string_lossy()));
    assert_eq!(file["quality"]["quality"]["name"], "Bluray-1080p");
    // Bazarr keeps one film for each TMDB id, and reads any `movieFile` there.
    assert!(of(twin).get("movieFile").is_none(), "{}", of(twin));
    assert!(of(unmapped).get("movieFile").is_none());
    let alone = get_json(app.clone(), &format!("/radarr/api/v3/movie/{film}")).await;
    assert_eq!(&alone["movieFile"], file);

    let uri = format!("/radarr/api/v3/history?eventType=1&movieIds={film}");
    let history = get_json(app.clone(), &uri).await;
    assert_eq!(history["totalRecords"], 1);
    assert_eq!(history["records"][0]["id"], grab);
    assert_eq!(history["records"][0]["movieId"], film);
    assert_eq!(
        history["records"][0]["sourceTitle"],
        "[Group] Film 100 [BD]"
    );

    let parsed = get_json(app.clone(), "/radarr/api/v3/parse?title=Film%20100").await;
    assert_eq!(parsed["movie"]["tmdbId"], 777, "{parsed}");
    let subtitled =
        "/radarr/api/v3/parse?title=%5BGroup%5D%20Film%20100%20-%20The%20Return%20(BD%201080p)";
    let parsed = get_json(app.clone(), subtitled).await;
    let of_the_title = &parsed["parsedMovieInfo"];
    assert_eq!(of_the_title["movieTitle"], "Film 100 - The Return");
    let none = get_json(app.clone(), "/radarr/api/v3/parse?title=Film%20300").await;
    assert!(none.get("movie").is_none(), "{none}");

    let body = json!({"name": "RescanMovie", "movieId": film});
    let (status, answer) = post_json(app, "/radarr/api/v3/command", body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["name"], "RescanMovie");
    anibridge::clear_cache_for_tests().await;
}
