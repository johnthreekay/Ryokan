//! Direct-handler tests for the settings modal-form endpoints: invoke the
//! handler with `State + Form` (or the test-app router for header-bearing
//! responses) and assert on the response shape. Not browser tests: these
//! are plain form POST / GET handlers with no JS interaction, and the
//! browser variants were flaky in Firefox.

use axum::body::to_bytes;
use axum::extract::{Form, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;

use axum::extract::Path as AxumPath;
use ryokan::handlers::settings::download_clients::{
    settings_download_clients_add_form, settings_download_clients_edit_form,
};
use ryokan::handlers::settings::indexers::{
    AddFormQuery, IndexerStatelessTestForm, settings_indexers_add_form,
    settings_indexers_edit_form, settings_indexers_test_stateless,
};
use ryokan::handlers::settings::notifications::notifications_add_form;
use ryokan::models::download_clients::{DownloadClientForm, insert as insert_dc};
use ryokan::test_support::{build_test_app_state, in_memory_pool};

/// `POST /api/indexers/test`'s validation failures still answer 200 with
/// `HX-Trigger: {"ryokan-indexer-test-result": ...}`, or the Test button
/// gives no feedback.
#[tokio::test]
async fn indexer_stateless_test_empty_url_returns_hx_trigger() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let resp = settings_indexers_test_stateless(
        State(state),
        Form(IndexerStatelessTestForm {
            id: None,
            kind: "torznab".to_string(),
            url: String::new(), // empty — triggers the early-fail path
            api_key: "k".to_string(),
        }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    let trigger = resp
        .headers()
        .get("HX-Trigger")
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default();
    assert!(
        trigger.contains("ryokan-indexer-test-result"),
        "validation-fail path must still set HX-Trigger; got: {trigger:?}"
    );
    assert!(
        trigger.contains("\"ok\":false"),
        "validation-fail must report ok:false in the trigger payload; got: {trigger:?}"
    );
}

/// An invalid `kind` takes a different validation branch to the same
/// trigger.
#[tokio::test]
async fn indexer_stateless_test_unknown_kind_returns_hx_trigger() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let resp = settings_indexers_test_stateless(
        State(state),
        Form(IndexerStatelessTestForm {
            id: None,
            kind: "nonsense".to_string(),
            url: "http://example.local/torznab".to_string(),
            api_key: String::new(),
        }),
    )
    .await
    .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    let trigger = resp
        .headers()
        .get("HX-Trigger")
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default();
    assert!(
        trigger.contains("ryokan-indexer-test-result"),
        "unknown-kind validation must still set HX-Trigger; got: {trigger:?}"
    );
}

/// `GET /api/download-clients/add-form` sets `data-first-torrent` /
/// `data-first-usenet` from the pool; `static/js/settings.js` reads them
/// to pre-check Default for the first client of a protocol. With a
/// torrent client and no usenet one, only usenet is first.
#[tokio::test]
async fn add_dl_client_form_marks_first_of_protocol_correctly() {
    let db = in_memory_pool().await;
    insert_dc(
        &db,
        DownloadClientForm {
            name: "Test qBit",
            kind: "qbittorrent",
            url: "http://qbit.local",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .expect("seed qbit");

    let state = build_test_app_state(db, None);
    let resp = settings_download_clients_add_form(State(state))
        .await
        .into_response();

    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let html = std::str::from_utf8(&body_bytes).expect("utf-8");

    assert!(
        html.contains("data-first-torrent=\"0\""),
        "torrent default already exists → data-first-torrent must be \"0\"; body:\n{html}"
    );
    assert!(
        html.contains("data-first-usenet=\"1\""),
        "no usenet client yet → data-first-usenet must be \"1\" so SAB Add gets default-checked; body:\n{html}"
    );
}

/// Empty pool: both `data-first-*` attributes are `"1"`.
#[tokio::test]
async fn add_dl_client_form_marks_first_of_both_protocols_when_pool_empty() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let resp = settings_download_clients_add_form(State(state))
        .await
        .into_response();

    let body_bytes = to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let html = std::str::from_utf8(&body_bytes).expect("utf-8");

    assert!(html.contains("data-first-torrent=\"1\""));
    assert!(html.contains("data-first-usenet=\"1\""));
}

/// `GET /settings/download-clients/{id}/edit-form` for an unknown id
/// answers 200 with `ModalErrorPartial`, not a 404: htmx skips the swap
/// on an error status, which would leave the previous client's form in
/// the modal with no error shown.
#[tokio::test]
async fn dc_edit_form_unknown_id_returns_200_with_error_partial() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let resp = settings_download_clients_edit_form(State(state), AxumPath(99_999))
        .await
        .into_response();

    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "stale-id edit-form fetch must return 200 (htmx skips swap on non-2xx, leaving silent UI breakage)"
    );
    let body_bytes = to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let html = std::str::from_utf8(&body_bytes).expect("utf-8");
    assert!(
        html.contains("no longer exists") || html.contains("Failed to load"),
        "modal-error partial must explain the failure visibly; got: {html}"
    );
}

/// The same for `GET /settings/indexers/{id}/edit-form`.
#[tokio::test]
async fn indexer_edit_form_unknown_id_returns_200_with_error_partial() {
    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let resp = settings_indexers_edit_form(State(state), AxumPath(99_999))
        .await
        .into_response();

    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "stale-id edit-form fetch must return 200 — htmx 2.x skips swap on 4xx/5xx"
    );
    let body_bytes = to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read body");
    let html = std::str::from_utf8(&body_bytes).expect("utf-8");
    assert!(
        html.contains("no longer exists") || html.contains("Failed to load"),
        "modal-error partial must explain the failure visibly; got: {html}"
    );
}

/// A second click on Add while the first is out waits in htmx's queue and
/// is sent after it, saving a second row, so the button is off until the
/// answer is in.
#[tokio::test]
async fn an_add_dialogs_button_is_off_while_its_save_is_out() {
    let state = build_test_app_state(in_memory_pool().await, None);
    let forms = [
        (
            "/settings/notifications/upsert",
            notifications_add_form(State(state.clone())).await,
        ),
        (
            "/settings/download-clients/upsert",
            settings_download_clients_add_form(State(state.clone())).await,
        ),
        (
            "/settings/indexers/upsert",
            settings_indexers_add_form(State(state), Query(AddFormQuery { template: None })).await,
        ),
    ];
    for (action, resp) in forms {
        let body = to_bytes(resp.into_body(), 256 * 1024).await.unwrap();
        assert_turns_its_button_off(std::str::from_utf8(&body).unwrap(), action);
    }
    // Drawn with its page, not fetched.
    assert_turns_its_button_off(
        include_str!("../templates/partials/settings/indexers.html"),
        "/settings/direct-rss-feeds/upsert",
    );
}

fn assert_turns_its_button_off(html: &str, action: &str) {
    let form = html
        .split("<form ")
        .find(|form| form.contains(&format!("action=\"{action}\"")))
        .unwrap_or_else(|| panic!("no form for {action}"));
    let (tag, rest) = form.split_once('>').unwrap();
    assert!(
        tag.contains("hx-disable=\"find button[type=submit]\""),
        "{action}: {tag}"
    );
    let inside = rest.split("</form>").next().unwrap();
    assert!(inside.contains("<button type=\"submit\""), "{action}");
}
