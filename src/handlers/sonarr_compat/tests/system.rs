//! Snapshots of the Sonarr shim's responses. Seerr depends on their
//! exact shape, and a dropped or renamed field shows only as "indexer
//! offline" there. `cargo insta review` updates them on purpose.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::test_support::{
    build_test_app_state, in_memory_pool, seed_sonarr_enabled, sonarr_router,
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
        "endpoint should return 200 under a valid key"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).expect("response body is JSON")
}

// ─── system/status ─────────────────────────────────────────────────

#[tokio::test]
async fn system_status_shape_matches_seerr_expectations() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/system/status").await;
    insta::assert_json_snapshot!("sonarr_system_status", body);
}

#[tokio::test]
async fn system_status_reports_app_name_sonarr() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/system/status").await;
    // Seerr's status pill shows `appName`.
    assert_eq!(body["appName"], "Ryokan");
}

#[tokio::test]
async fn system_status_reports_linux_os_for_seerr_path_separator() {
    // Seerr picks the path separator from `osName`; "Windows" would make
    // it split Linux paths with backslashes and fail every root folder.
    // Fixed at "linux": Docker paths are Linux paths whatever the host.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/system/status").await;
    assert_eq!(body["osName"], "linux");
    assert_eq!(body["isLinux"], true);
    assert_eq!(body["isWindows"], false);
    assert_eq!(body["isOsx"], false);
}

// ─── qualityprofile / qualityProfile ───────────────────────────────

#[tokio::test]
async fn quality_profile_list_snapshot() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/qualityprofile").await;
    insta::assert_json_snapshot!("sonarr_quality_profile", body);
}

// ─── rootfolder ───────────────────────────────────────────────────

#[tokio::test]
async fn root_folder_uses_default_path_when_media_root_unset() {
    // An empty media root reports `/media`.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/rootfolder").await;
    assert!(body.is_array());
    let first = &body[0];
    assert_eq!(first["path"], "/media");
    assert_eq!(first["id"], 1);
}

#[tokio::test]
async fn root_folder_reflects_user_media_root_when_set() {
    let db = in_memory_pool().await;
    let cfg = crate::models::config::Config {
        sonarr_enabled: true,
        sonarr_api_key: KEY.to_string(),
        media_root: "/srv/anime".to_string(),
        ..crate::models::config::Config::default()
    };
    crate::models::config::save_config(&db, &cfg).await.unwrap();
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/rootfolder").await;
    assert_eq!(body[0]["path"], "/srv/anime");
}

// ─── languageprofile ──────────────────────────────────────────────

#[tokio::test]
async fn language_profile_list_snapshot() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/languageprofile").await;
    insta::assert_json_snapshot!("sonarr_language_profile", body);
}

// ─── tag ───────────────────────────────────────────────────────────

#[tokio::test]
async fn tag_list_returns_empty_array() {
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/tag").await;
    assert_eq!(body, serde_json::json!([]));
}

// ─── downloadclient ───────────────────────────────────────────────

#[tokio::test]
async fn download_client_returns_empty_when_no_client_configured() {
    // No default client: an empty list, as Sonarr answers for an unset
    // slot.
    let db = in_memory_pool().await;
    seed_sonarr_enabled(&db, KEY).await;
    let state = build_test_app_state(db, None);
    let app = sonarr_router(state);
    let body = get_json(app, "/api/v3/downloadclient").await;
    assert_eq!(body, serde_json::json!([]));
}
