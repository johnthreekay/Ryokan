//! Settings delete handlers answer both paths: HTMX gets a swap response
//! (an empty 200 for the row's `hx-swap="outerHTML"`, or the re-rendered
//! section), a plain form POST gets a 303 to the settings tab with a
//! flash message. Handlers are called directly, not through the router.

use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum_htmx::HxRequest;
use sqlx::SqlitePool;

use ryokan::handlers::settings::custom_formats::{
    CustomFormatDeleteForm, settings_custom_formats_delete,
};
use ryokan::handlers::settings::download_clients::{
    DownloadClientIdForm, settings_download_clients_delete,
};
use ryokan::handlers::settings::indexers::{IndexerDeleteForm, settings_indexers_delete};
use ryokan::handlers::settings::{GroupDeleteForm, settings_groups_delete};
use ryokan::models::custom_formats as cf_model;
use ryokan::models::download_clients::{DownloadClientForm, insert as insert_dc};
use ryokan::models::group_source_map;
use ryokan::models::indexers::{IndexerForm, insert as insert_indexer};
use ryokan::services::source::Source;
use ryokan::test_support::{build_test_app_state, in_memory_pool};

fn extract_location(resp: &axum::response::Response) -> Option<String> {
    resp.headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

async fn seed_indexer(db: &SqlitePool) -> i64 {
    insert_indexer(
        db,
        IndexerForm {
            name: "TestIndex",
            kind: "torznab",
            url: "https://example.com/torznab",
            api_key: "abc",
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 1,
            request_timeout_secs: None,
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        },
    )
    .await
    .expect("seed indexer")
}

async fn seed_download_client(db: &SqlitePool) -> i64 {
    insert_dc(
        db,
        DownloadClientForm {
            name: "TestClient",
            kind: "qbittorrent",
            url: "http://qbit.local",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: false,
        },
    )
    .await
    .expect("seed download client")
}

async fn seed_custom_format(db: &SqlitePool) -> i64 {
    cf_model::insert(db, "TestCF", None, "{}", 0, "manual")
        .await
        .expect("seed custom format")
}

async fn seed_group(db: &SqlitePool) -> &'static str {
    let name = "TestGroup";
    group_source_map::upsert_user_edit(db, name, Source::BluRay, 1.0, "test seed")
        .await
        .expect("seed group");
    name
}

// ─── Indexers ──────────────────────────────────────────────────────────

#[tokio::test]
async fn indexers_delete_returns_section_partial_for_htmx_request() {
    // Every state-changing HTMX action on the Indexers tab returns the
    // whole #indexer-section partial: cards without the deleted row, the
    // modal closed, and the empty-state CTA when none are left.
    let db = in_memory_pool().await;
    let id = seed_indexer(&db).await;
    let state = build_test_app_state(db.clone(), None);

    let resp = settings_indexers_delete(
        State(state.clone()),
        HxRequest(true),
        Form(IndexerDeleteForm { id }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let html = std::str::from_utf8(&body).expect("partial is utf-8");
    assert!(
        html.contains("id=\"indexer-section\""),
        "section root must be the swap target; got: {html}"
    );
    // Empty-state CTA renders since the deletion left the section at 0 rows.
    assert!(
        html.contains("No indexers configured"),
        "empty-state CTA must render after the only row is deleted; got: {html}"
    );

    let remaining = ryokan::models::indexers::list_all(&state.db).await.unwrap();
    assert!(
        remaining.is_empty(),
        "indexer row must be gone after delete"
    );
}

#[tokio::test]
async fn indexers_delete_returns_redirect_for_non_htmx_request() {
    let db = in_memory_pool().await;
    let id = seed_indexer(&db).await;
    let state = build_test_app_state(db, None);

    let resp = settings_indexers_delete(
        State(state),
        HxRequest(false),
        Form(IndexerDeleteForm { id }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = extract_location(&resp).unwrap_or_default();
    assert!(
        location.starts_with("/settings?tab=indexers"),
        "non-HTMX delete must redirect back to indexers tab; got: {location}"
    );
    assert!(
        location.contains("msg="),
        "non-HTMX redirect must include success flash; got: {location}"
    );
}

// ─── Download clients ──────────────────────────────────────────────────

#[tokio::test]
async fn download_clients_delete_returns_section_partial_for_htmx_request() {
    // Every state-changing HTMX action returns the whole #dc-section
    // partial: cards without the deleted row, the "+ Add" button, and the
    // empty-state CTA when none are left.
    let db = in_memory_pool().await;
    let id = seed_download_client(&db).await;
    let state = build_test_app_state(db.clone(), None);

    let resp = settings_download_clients_delete(
        State(state.clone()),
        HxRequest(true),
        Form(DownloadClientIdForm { id }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let html = std::str::from_utf8(&body).expect("partial is utf-8");
    assert!(
        html.contains("id=\"dc-section\""),
        "section root must be the swap target; got: {html}"
    );
    // Empty-state CTA renders since the deletion left the table at 0 rows.
    assert!(
        html.contains("No download clients configured"),
        "empty-state CTA must render after the only row is deleted; got: {html}"
    );
}

#[tokio::test]
async fn download_clients_delete_returns_redirect_for_non_htmx_request() {
    let db = in_memory_pool().await;
    let id = seed_download_client(&db).await;
    let state = build_test_app_state(db, None);

    let resp = settings_download_clients_delete(
        State(state),
        HxRequest(false),
        Form(DownloadClientIdForm { id }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = extract_location(&resp).unwrap_or_default();
    assert!(
        location.starts_with("/settings?tab=downloads"),
        "non-HTMX delete must redirect back to the Download Clients tab; got: {location}"
    );
}

// ─── Custom formats ────────────────────────────────────────────────────

#[tokio::test]
async fn custom_formats_delete_returns_hx_refresh_when_table_becomes_empty() {
    // The "Install bundled defaults" empty state is outside the row, so a
    // delete that empties the table answers `HX-Refresh: true` instead of
    // a row swap.
    let db = in_memory_pool().await;
    let id = seed_custom_format(&db).await;
    let state = build_test_app_state(db.clone(), None);

    let resp = settings_custom_formats_delete(
        State(state.clone()),
        HxRequest(true),
        Form(CustomFormatDeleteForm { id }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    let hx_refresh = resp
        .headers()
        .get("HX-Refresh")
        .and_then(|v| v.to_str().ok());
    assert_eq!(
        hx_refresh,
        Some("true"),
        "deleting the last CF must send HX-Refresh: true so the empty-state CTA renders"
    );
}

#[tokio::test]
async fn custom_formats_delete_returns_empty_200_when_rows_remain() {
    // With other CFs left, the per-row swap is enough.
    let db = in_memory_pool().await;
    let _keep = seed_custom_format(&db).await;
    let id_to_delete = cf_model::insert(&db, "Doomed", None, "{}", 0, "manual")
        .await
        .expect("seed second cf");
    let state = build_test_app_state(db.clone(), None);

    let resp = settings_custom_formats_delete(
        State(state.clone()),
        HxRequest(true),
        Form(CustomFormatDeleteForm { id: id_to_delete }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().get("HX-Refresh").is_none(),
        "non-empty-after-delete must NOT send HX-Refresh (per-row swap is sufficient)"
    );
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert!(body.is_empty());
}

#[tokio::test]
async fn custom_formats_delete_returns_redirect_for_non_htmx_request() {
    let db = in_memory_pool().await;
    let id = seed_custom_format(&db).await;
    let state = build_test_app_state(db, None);

    let resp = settings_custom_formats_delete(
        State(state),
        HxRequest(false),
        Form(CustomFormatDeleteForm { id }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = extract_location(&resp).unwrap_or_default();
    assert!(
        location.contains("tab=custom_formats"),
        "non-HTMX delete must redirect back to custom_formats tab; got: {location}"
    );
}

// ─── Groups ────────────────────────────────────────────────────────────

#[tokio::test]
async fn groups_delete_returns_empty_200_for_htmx_request() {
    let db = in_memory_pool().await;
    let name = seed_group(&db).await;
    let state = build_test_app_state(db.clone(), None);

    let resp = settings_groups_delete(
        State(state.clone()),
        HxRequest(true),
        Form(GroupDeleteForm {
            group_name: name.to_string(),
        }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert!(body.is_empty());
}

#[tokio::test]
async fn groups_delete_returns_redirect_for_non_htmx_request() {
    let db = in_memory_pool().await;
    let name = seed_group(&db).await;
    let state = build_test_app_state(db, None);

    let resp = settings_groups_delete(
        State(state),
        HxRequest(false),
        Form(GroupDeleteForm {
            group_name: name.to_string(),
        }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = extract_location(&resp).unwrap_or_default();
    assert!(
        location.starts_with("/settings?tab=groups"),
        "non-HTMX delete must redirect back to groups tab; got: {location}"
    );
}

#[tokio::test]
async fn groups_delete_with_empty_name_returns_400_for_htmx_request() {
    // An empty name is a form bug (the row has a hidden input): HTMX gets
    // a 400 so devtools shows it, a plain POST a no-op redirect.
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);

    let resp = settings_groups_delete(
        State(state),
        HxRequest(true),
        Form(GroupDeleteForm {
            group_name: "   ".to_string(),
        }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

// ─── Error paths ───────────────────────────────────────────────────
//
// A failed delete answers HTMX with a 5xx so the row stays put. Closing
// the pool first makes `delete()` return `sqlx::Error::PoolClosed`.

async fn closed_pool() -> SqlitePool {
    let pool = in_memory_pool().await;
    pool.close().await;
    pool
}

#[tokio::test]
async fn indexers_delete_returns_500_on_db_error_for_htmx_request() {
    let db = closed_pool().await;
    let state = build_test_app_state(db, None);

    let resp = settings_indexers_delete(
        State(state),
        HxRequest(true),
        Form(IndexerDeleteForm { id: 1 }),
    )
    .await
    .into_response();

    // A 5xx makes htmx skip the swap, so the row stays for a retry.
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn indexers_delete_returns_redirect_with_err_on_db_error_for_non_htmx_request() {
    let db = closed_pool().await;
    let state = build_test_app_state(db, None);

    let resp = settings_indexers_delete(
        State(state),
        HxRequest(false),
        Form(IndexerDeleteForm { id: 1 }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = extract_location(&resp).unwrap_or_default();
    assert!(
        location.contains("err="),
        "non-HTMX failure must surface an err= flash; got: {location}"
    );
}

#[tokio::test]
async fn download_clients_delete_returns_500_on_db_error_for_htmx_request() {
    let db = closed_pool().await;
    let state = build_test_app_state(db, None);

    let resp = settings_download_clients_delete(
        State(state),
        HxRequest(true),
        Form(DownloadClientIdForm { id: 1 }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn download_clients_delete_returns_redirect_with_err_on_db_error_for_non_htmx_request() {
    let db = closed_pool().await;
    let state = build_test_app_state(db, None);

    let resp = settings_download_clients_delete(
        State(state),
        HxRequest(false),
        Form(DownloadClientIdForm { id: 1 }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = extract_location(&resp).unwrap_or_default();
    assert!(
        location.contains("err="),
        "non-HTMX failure must surface an err= flash; got: {location}"
    );
}

#[tokio::test]
async fn custom_formats_delete_returns_500_on_db_error_for_htmx_request() {
    let db = closed_pool().await;
    let state = build_test_app_state(db, None);

    let resp = settings_custom_formats_delete(
        State(state),
        HxRequest(true),
        Form(CustomFormatDeleteForm { id: 1 }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn custom_formats_delete_returns_redirect_with_err_on_db_error_for_non_htmx_request() {
    let db = closed_pool().await;
    let state = build_test_app_state(db, None);

    let resp = settings_custom_formats_delete(
        State(state),
        HxRequest(false),
        Form(CustomFormatDeleteForm { id: 1 }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = extract_location(&resp).unwrap_or_default();
    assert!(
        location.contains("err="),
        "non-HTMX failure must surface an err= flash; got: {location}"
    );
}
