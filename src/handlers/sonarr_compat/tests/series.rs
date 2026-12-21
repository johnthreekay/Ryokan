//! Resource endpoints (`/series`, `/series/{id}`, `/series/lookup`,
//! `/command`): what Seerr does once it requests a series. Title lookup
//! goes to AniList and isn't covered here; the TVDB lookup falls through
//! to the stub because tests load no mappings.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use crate::test_support::{
    build_test_app_state, in_memory_pool, seed_series, seed_sonarr_enabled,
    sonarr_router_with_series,
};

const KEY: &str = "test-sonarr-key-01234567";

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

// ─── /series/lookup ─────────────────────────────────────────────────

#[tokio::test]
async fn series_lookup_by_tvdb_returns_stub_when_anibridge_has_no_mapping() {
    // Seerr sends a `tvdb:` term first. With no mappings loaded the stub
    // comes back, so the add step can go on to the title search.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);
    let body = get_json(app, "/api/v3/series/lookup?term=tvdb:0").await;
    assert!(body.is_array());
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["title"], "TVDB:0");
    assert_eq!(body[0]["titleSlug"], "tvdb-0");
}

#[tokio::test]
async fn series_lookup_by_tvdb_with_non_numeric_id_returns_400() {
    // A malformed id is a 400, not a 500.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);
    let status = get_status(app, "/api/v3/series/lookup?term=tvdb:notanumber").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

// ─── /series (GET) ──────────────────────────────────────────────────

#[tokio::test]
async fn list_series_returns_empty_array_for_empty_library() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);
    let body = get_json(app, "/api/v3/series").await;
    assert_eq!(body, json!([]));
}

#[tokio::test]
async fn list_series_returns_one_entry_per_tracked_row() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    seed_series(&db, 1001, "Show A").await;
    seed_series(&db, 1002, "Show B").await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);
    let body = get_json(app, "/api/v3/series").await;
    let arr = body.as_array().expect("array");
    assert_eq!(arr.len(), 2);
    let titles: Vec<&str> = arr.iter().map(|e| e["title"].as_str().unwrap()).collect();
    assert!(titles.contains(&"Show A"));
    assert!(titles.contains(&"Show B"));
}

// ─── /series/{id} ───────────────────────────────────────────────────

#[tokio::test]
async fn get_series_returns_payload_for_tracked_id() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 2001, "Solo Show").await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);

    let body = get_json(app, &format!("/api/v3/series/{series_id}")).await;
    assert_eq!(body["title"], "Solo Show");
    assert_eq!(body["id"], series_id);
    // Shape Seerr's validator depends on:
    assert!(body["seasons"].is_array());
    assert_eq!(body["seriesType"], "anime");
    assert!(body["titleSlug"].as_str().unwrap().starts_with("ryokan-"));
}

#[tokio::test]
async fn get_series_returns_404_for_unknown_id() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);

    let status = get_status(app, "/api/v3/series/9999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ─── /series (PUT) ──────────────────────────────────────────────────

#[tokio::test]
async fn update_series_flips_monitor_mode_to_none_when_unmonitored() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 3001, "Show").await;
    let state = build_test_app_state(db.clone(), None);
    let app = sonarr_router_with_series(state);

    let (status, _body) = put_json(
        app,
        "/api/v3/series",
        json!({
            "id": series_id,
            "monitored": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Checked on the DB column: the response is built from the row read
    // before the update.
    let mode: String = sqlx::query_scalar("SELECT monitor_mode FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(mode, "none");
}

#[tokio::test]
async fn update_series_flips_monitor_mode_to_all_when_monitored_true() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 3002, "Show").await;
    sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let app = sonarr_router_with_series(state);

    let (status, _body) = put_json(
        app,
        "/api/v3/series",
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
async fn update_series_leaves_a_series_that_is_already_monitored() {
    // "Monitored" is true of every mode that monitors the series' own
    // episodes, so an update saying so must not flatten Missing Episodes,
    // or hand-set episodes, to All Episodes.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 3004, "Show").await;
    sqlx::query("UPDATE series SET monitor_mode = 'missing', episodes = 3 WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    crate::models::monitoring::set_episode_monitored(&db, series_id, 2, false)
        .await
        .unwrap();
    let app = sonarr_router_with_series(build_test_app_state(db.clone(), None));

    let (status, _body) = put_json(
        app,
        "/api/v3/series",
        json!({ "id": series_id, "monitored": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mode: String = sqlx::query_scalar("SELECT monitor_mode FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(mode, "missing");
    let states = crate::models::monitoring::get_series_states(&db, series_id)
        .await
        .unwrap();
    assert_eq!(states.len(), 1, "no row was rebuilt");
    assert!(!states[0].monitored);
}

#[tokio::test]
async fn update_series_returns_404_for_unknown_id() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);

    let (status, _body) = put_json(
        app,
        "/api/v3/series",
        json!({
            "id": 99999,
            "monitored": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn update_series_with_no_monitored_field_is_a_noop_on_state() {
    // Seerr may send an update without `monitored` (tag changes): no
    // monitoring change.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let series_id = seed_series(&db, 3003, "Show").await;
    let state = build_test_app_state(db.clone(), None);
    let app = sonarr_router_with_series(state);

    let (status, _body) = put_json(
        app,
        "/api/v3/series",
        json!({
            "id": series_id,
            "tags": [],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let mode: String = sqlx::query_scalar("SELECT monitor_mode FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
    // Unchanged from the schema default.
    assert_eq!(mode, "future");
}

// ─── /command ───────────────────────────────────────────────────────

#[tokio::test]
async fn command_series_search_returns_queued_envelope() {
    // Seerr sends SeriesSearch after an add. The handler answers a
    // `queued` envelope at once and searches in the background (not
    // checked here: that needs a Nyaa mock).
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);

    let (status, body) = post_json(
        app,
        "/api/v3/command",
        json!({
            "name": "SeriesSearch",
            "seriesId": 42,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "SeriesSearch");
    assert_eq!(body["commandName"], "SeriesSearch");
    assert_eq!(body["status"], "queued");
    assert!(
        body["queued"].is_string(),
        "queued must be an RFC3339 string"
    );
    assert_eq!(body["id"], 1);
}

#[tokio::test]
async fn command_with_no_name_returns_envelope_with_empty_name() {
    // A command without `name` answers with an empty name, not a 500.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router_with_series(state);

    let (status, body) = post_json(app, "/api/v3/command", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "");
    assert_eq!(body["status"], "queued");
}
