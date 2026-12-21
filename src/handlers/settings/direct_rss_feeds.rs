//! Settings → Direct RSS feeds: upsert and delete (redirecting to the
//! indexers tab) and a JSON Test endpoint.
//!
//! The Test endpoint always answers the JSON envelope
//! (`DirectRssFeedTestResponse`): a bare-string error parses as `{}` in
//! the frontend and leaves the test pill spinning.

use axum::{Form, Json, extract::State, response::Response};
use axum_htmx::HxRequest;
use serde::Deserialize;

use crate::handlers::responses::htmx_aware_redirect;

use crate::AppState;
use crate::models::direct_rss_feeds::{
    DirectRssFeedForm, delete, get_by_id, insert, set_detected_protocol, update,
};
use crate::models::log::LogCategory;
use crate::services::logger;
use crate::services::rss::{RssSource, feed};

/// Create (`id` None) or update a `direct_rss_feeds` row.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct DirectRssFeedUpsertForm {
    pub id: Option<i64>,
    pub name: String,
    pub url: String,
    /// A checkbox: present means true.
    pub enabled: Option<String>,
    /// Empty means the default client at grab time.
    pub download_client_id: Option<String>,
    /// Empty means the global default timeout.
    pub request_timeout_secs: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct DirectRssFeedDeleteForm {
    pub id: i64,
}

/// Test a saved feed by `id`, or a URL before saving. `id` wins.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct DirectRssFeedTestForm {
    pub id: Option<i64>,
    pub url: Option<String>,
}

fn parse_optional_i64(s: &Option<String>) -> Option<i64> {
    s.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok())
}

#[utoipa::path(
    post,
    path = "/settings/direct-rss-feeds/upsert",
    tag = "Settings",
    summary = "Create or update a direct RSS feed",
    description = "Form-driven upsert for the Direct RSS feeds section on the Settings → Indexers tab. Direct feeds are user-supplied RSS URLs that don't go through Prowlarr/Jackett (e.g. SubsPlease's per-quality feeds). Redirects back to the indexers tab.",
    responses(
        (status = 303, description = "Redirect to settings tab"),
    ),
)]
pub async fn settings_direct_rss_feeds_upsert(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<DirectRssFeedUpsertForm>,
) -> Response {
    let name = form.name.trim().to_string();
    let url = form.url.trim().to_string();
    if name.is_empty() || url.is_empty() {
        let msg = urlencoding::encode("Direct RSS feed: name and URL are required.").into_owned();
        return htmx_aware_redirect(is_htmx, &format!("/settings?tab=indexers&err={msg}"));
    }
    // Only http(s) reaches the table. `feed::fetch_user_feed` applies the
    // same rule on every poll, so an older row fails closed too.
    if let Err(e) = feed::validate_feed_url(&url) {
        let msg = urlencoding::encode(&format!("Direct RSS feed: {e}")).into_owned();
        return htmx_aware_redirect(is_htmx, &format!("/settings?tab=indexers&err={msg}"));
    }

    let download_client_id = parse_optional_i64(&form.download_client_id);

    // An edit of a feed deleted in another tab is refused, not answered
    // "updated" with nothing written.
    if let Some(id) = form.id
        && matches!(get_by_id(&state.db, id).await, Ok(None))
    {
        return htmx_aware_redirect(
            is_htmx,
            "/settings?tab=indexers&err=This+feed+was+deleted.+Nothing+was+saved.",
        );
    }
    // A client pin must match the protocol the Test detected, or the
    // mismatch only fails at grab time. A feed never tested has none, so
    // its first save (and every insert: the Add form has no client
    // picker) is unchecked. A failed read refuses the save.
    if let (Some(id), Some(client_id)) = (form.id, download_client_id) {
        let feed_row = match get_by_id(&state.db, id).await {
            Ok(Some(row)) => Some(row),
            Ok(None) => None, // intentional: row deleted between page-load and submit
            Err(e) => {
                let msg = urlencoding::encode(&format!(
                    "Couldn't verify protocol pin (DB error: {e}); please retry."
                ))
                .into_owned();
                return htmx_aware_redirect(is_htmx, &format!("/settings?tab=indexers&err={msg}"));
            }
        };
        if let Some(feed_row) = feed_row
            && !feed_row.detected_protocol.is_empty()
        {
            let client_row =
                match crate::models::download_clients::get_by_id(&state.db, client_id).await {
                    Ok(Some(row)) => Some(row),
                    Ok(None) => None, // intentional: client deleted between page-load and submit
                    Err(e) => {
                        let msg = urlencoding::encode(&format!(
                            "Couldn't verify protocol pin (DB error: {e}); please retry."
                        ))
                        .into_owned();
                        return htmx_aware_redirect(
                            is_htmx,
                            &format!("/settings?tab=indexers&err={msg}"),
                        );
                    }
                };
            if let Some(client_row) = client_row {
                let client_proto =
                    crate::services::download_client::protocol_for_client_kind(&client_row.kind);
                if let Some(cp) = client_proto
                    && feed_row.detected_protocol != cp
                {
                    let msg = urlencoding::encode(&format!(
                        "Can't pin a {} feed to a {} client (protocol mismatch — \
                         the feed delivers {} releases, {} accepts {})",
                        feed_row.detected_protocol,
                        client_row.kind,
                        feed_row.detected_protocol,
                        client_row.kind,
                        cp
                    ))
                    .into_owned();
                    return htmx_aware_redirect(
                        is_htmx,
                        &format!("/settings?tab=indexers&err={msg}"),
                    );
                }
            }
        }
    }

    let payload = DirectRssFeedForm {
        name: &name,
        url: &url,
        enabled: form.enabled.is_some(),
        download_client_id,
        request_timeout_secs: parse_optional_i64(&form.request_timeout_secs),
    };

    let result = match form.id {
        Some(id) => update(&state.db, id, payload).await.map(|_| id),
        None => insert(&state.db, payload).await,
    };

    match result {
        Ok(_id) => {
            let verb = if form.id.is_some() {
                "updated"
            } else {
                "added"
            };
            logger::info(
                &state.db,
                LogCategory::Rss,
                &format!("Direct RSS feed {verb}: {name}"),
                // The URL often carries the tracker passkey.
                &crate::services::sanitize::redact_url(&url),
            )
            .await;
            let msg =
                urlencoding::encode(&format!("Direct RSS feed '{name}' {verb}.")).into_owned();
            htmx_aware_redirect(is_htmx, &format!("/settings?tab=indexers&msg={msg}"))
        }
        Err(e) => {
            let err =
                urlencoding::encode(&format!("Direct RSS feed save failed: {e}")).into_owned();
            htmx_aware_redirect(is_htmx, &format!("/settings?tab=indexers&err={err}"))
        }
    }
}

#[utoipa::path(
    post,
    path = "/settings/direct-rss-feeds/delete",
    tag = "Settings",
    summary = "Delete a direct RSS feed",
    description = "Removes the direct_rss_feeds row by id. Existing `rss_seen` rows are left intact (audit trail per the plan §retention rationale).",
    responses(
        (status = 303, description = "Redirect to settings tab"),
    ),
)]
pub async fn settings_direct_rss_feeds_delete(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<DirectRssFeedDeleteForm>,
) -> Response {
    let name = match get_by_id(&state.db, form.id).await {
        Ok(Some(row)) => row.name,
        _ => "(unknown)".to_string(),
    };
    match delete(&state.db, form.id).await {
        Ok(()) => {
            logger::info(
                &state.db,
                LogCategory::Rss,
                &format!("Direct RSS feed deleted: {name}"),
                &format!("id={}", form.id),
            )
            .await;
            let msg =
                urlencoding::encode(&format!("Direct RSS feed '{name}' deleted.")).into_owned();
            htmx_aware_redirect(is_htmx, &format!("/settings?tab=indexers&msg={msg}"))
        }
        Err(e) => {
            let err = urlencoding::encode(&format!("Delete failed: {e}")).into_owned();
            htmx_aware_redirect(is_htmx, &format!("/settings?tab=indexers&err={err}"))
        }
    }
}

/// The envelope every Test answer uses, so the frontend toast can finish
/// on every branch.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct DirectRssFeedTestResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_count: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_title: Option<String>,
    /// `"torrent"` / `"usenet"`, from the first item's enclosure URL. Feeds
    /// the protocol guard on save.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detected_protocol: Option<String>,
}

#[utoipa::path(
    post,
    path = "/settings/direct-rss-feeds/test",
    tag = "Settings",
    summary = "Test-fetch a direct RSS feed",
    description = "Fires a single fetch against the supplied URL (or the URL of the row identified by `id`) and returns a JSON envelope describing the result: item count, first item's title, and the detected protocol (torrent/usenet) inferred from the first item's enclosure shape. Used by the Settings → Direct RSS feeds form's Test button.",
    responses(
        (status = 200, description = "Test result envelope", body = DirectRssFeedTestResponse),
    ),
)]
pub async fn settings_direct_rss_feeds_test(
    State(state): State<AppState>,
    Json(form): Json<DirectRssFeedTestForm>,
) -> Json<DirectRssFeedTestResponse> {
    // The saved URL wins over the form's, so a saved feed tests what is
    // stored.
    let url = if let Some(id) = form.id {
        match get_by_id(&state.db, id).await {
            Ok(Some(row)) => row.url,
            _ => {
                return Json(DirectRssFeedTestResponse {
                    ok: false,
                    error: Some(format!("No direct_rss_feeds row with id={id}")),
                    item_count: None,
                    first_title: None,
                    detected_protocol: None,
                });
            }
        }
    } else if let Some(url) = form.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        url.to_string()
    } else {
        return Json(DirectRssFeedTestResponse {
            ok: false,
            error: Some("Test request missing both id and url".into()),
            item_count: None,
            first_title: None,
            detected_protocol: None,
        });
    };

    let source = RssSource::UserFeed {
        id: form.id.unwrap_or(0),
        name: "test".to_string(),
    };
    match feed::fetch_user_feed(&url, source).await {
        Ok(items) => {
            let count = items.len() as i32;
            let first_title = items.first().map(|i| i.title.clone());
            let detected_protocol = items
                .first()
                .and_then(crate::services::rss::item_protocol)
                .map(str::to_string);

            // Stored for the save's protocol guard.
            if let (Some(id), Some(proto)) = (form.id, detected_protocol.as_deref()) {
                let _ = set_detected_protocol(&state.db, id, proto).await;
            }

            Json(DirectRssFeedTestResponse {
                ok: true,
                error: None,
                item_count: Some(count),
                first_title,
                detected_protocol,
            })
        }
        Err(err) => Json(DirectRssFeedTestResponse {
            ok: false,
            error: Some(err),
            item_count: None,
            first_title: None,
            detected_protocol: None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::response::IntoResponse;

    /// A save for a feed deleted in another tab is refused.
    #[tokio::test]
    async fn a_save_for_a_feed_that_was_deleted_says_so() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_direct_rss_feeds_upsert(
            State(state),
            HxRequest(false),
            Form(DirectRssFeedUpsertForm {
                id: Some(4242),
                name: "Ghost".into(),
                url: "https://x.example/rss".into(),
                enabled: Some("on".into()),
                download_client_id: None,
                request_timeout_secs: None,
            }),
        )
        .await
        .into_response();
        let location = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(location.contains("err="), "{location}");
        assert!(location.contains("deleted"), "{location}");
    }

    #[tokio::test]
    async fn upsert_rejects_empty_name_or_url() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let resp = settings_direct_rss_feeds_upsert(
            State(state),
            HxRequest(false),
            Form(DirectRssFeedUpsertForm {
                id: None,
                name: "".into(),
                url: "https://x.example/rss".into(),
                enabled: None,
                download_client_id: None,
                request_timeout_secs: None,
            }),
        )
        .await
        .into_response();
        let location = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(location.contains("err="));
    }

    #[tokio::test]
    async fn upsert_rejects_a_file_url_and_saves_nothing() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let resp = settings_direct_rss_feeds_upsert(
            State(state),
            HxRequest(false),
            Form(DirectRssFeedUpsertForm {
                id: None,
                name: "evil".into(),
                url: "file:///etc/passwd".into(),
                enabled: Some("on".into()),
                download_client_id: None,
                request_timeout_secs: None,
            }),
        )
        .await
        .into_response();
        let location = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(location.contains("err="), "{location}");
        assert!(location.contains("http"), "{location}");
        let rows = crate::models::direct_rss_feeds::list_all(&db)
            .await
            .unwrap();
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn test_endpoint_rejects_a_file_url_without_fetching() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let resp = settings_direct_rss_feeds_test(
            State(state),
            Json(DirectRssFeedTestForm {
                id: None,
                url: Some("file:///etc/passwd".into()),
            }),
        )
        .await;
        assert!(!resp.0.ok);
        assert!(resp.0.error.unwrap().contains("http://"));
    }

    #[tokio::test]
    async fn upsert_persists_new_row_then_lists_via_get_by_id() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_direct_rss_feeds_upsert(
            State(state),
            HxRequest(false),
            Form(DirectRssFeedUpsertForm {
                id: None,
                name: "SubsPlease 1080p".into(),
                url: "https://subsplease.org/rss/?r=1080".into(),
                enabled: Some("on".into()),
                download_client_id: None,
                request_timeout_secs: None,
            }),
        )
        .await;
        // Find by name via list.
        let rows = crate::models::direct_rss_feeds::list_all(&db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "SubsPlease 1080p");
        assert!(rows[0].enabled);
    }

    #[tokio::test]
    async fn test_endpoint_returns_json_envelope_with_error_for_missing_id() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let resp = settings_direct_rss_feeds_test(
            State(state),
            Json(DirectRssFeedTestForm {
                id: Some(9999),
                url: None,
            }),
        )
        .await;
        assert!(!resp.0.ok);
        assert!(resp.0.error.unwrap().contains("9999"));
    }

    #[tokio::test]
    async fn test_endpoint_rejects_request_without_id_or_url() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let resp = settings_direct_rss_feeds_test(
            State(state),
            Json(DirectRssFeedTestForm {
                id: None,
                url: None,
            }),
        )
        .await;
        assert!(!resp.0.ok);
    }

    #[tokio::test]
    async fn upsert_protocol_guard_rejects_torrent_feed_pinned_to_sab() {
        let db = in_memory_pool().await;
        let sab_id = crate::models::download_clients::insert(
            &db,
            crate::models::download_clients::DownloadClientForm {
                name: "SAB",
                kind: "sabnzbd",
                url: "http://sab",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: false,
            },
        )
        .await
        .unwrap();
        // A feed tested as torrent, then saved with a SAB pin: refused.
        let feed_id = crate::models::direct_rss_feeds::insert(
            &db,
            crate::models::direct_rss_feeds::DirectRssFeedForm {
                name: "SubsPlease",
                url: "https://subsplease.org/rss",
                enabled: true,
                download_client_id: None,
                request_timeout_secs: None,
            },
        )
        .await
        .unwrap();
        crate::models::direct_rss_feeds::set_detected_protocol(&db, feed_id, "torrent")
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let resp = settings_direct_rss_feeds_upsert(
            State(state),
            HxRequest(false),
            Form(DirectRssFeedUpsertForm {
                id: Some(feed_id),
                name: "SubsPlease".into(),
                url: "https://subsplease.org/rss".into(),
                enabled: Some("on".into()),
                download_client_id: Some(sab_id.to_string()),
                request_timeout_secs: None,
            }),
        )
        .await
        .into_response();
        let location = resp
            .headers()
            .get("location")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(
            location.contains("err=") && location.contains("protocol+mismatch")
                || location.contains("protocol%20mismatch"),
            "expected protocol-mismatch err in redirect: {location}"
        );

        // Verify the row's pin was NOT updated.
        let feed = crate::models::direct_rss_feeds::get_by_id(&db, feed_id)
            .await
            .unwrap()
            .unwrap();
        assert!(feed.download_client_id.is_none(), "pin must remain None");
    }

    #[tokio::test]
    async fn upsert_protocol_guard_permits_matching_protocol() {
        // A matching pin saves.
        let db = in_memory_pool().await;
        let qbit_id = crate::models::download_clients::insert(
            &db,
            crate::models::download_clients::DownloadClientForm {
                name: "qBit",
                kind: "qbittorrent",
                url: "http://qbit",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: false,
            },
        )
        .await
        .unwrap();
        let feed_id = crate::models::direct_rss_feeds::insert(
            &db,
            crate::models::direct_rss_feeds::DirectRssFeedForm {
                name: "SubsPlease",
                url: "https://subsplease.org/rss",
                enabled: true,
                download_client_id: None,
                request_timeout_secs: None,
            },
        )
        .await
        .unwrap();
        crate::models::direct_rss_feeds::set_detected_protocol(&db, feed_id, "torrent")
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let _ = settings_direct_rss_feeds_upsert(
            State(state),
            HxRequest(false),
            Form(DirectRssFeedUpsertForm {
                id: Some(feed_id),
                name: "SubsPlease".into(),
                url: "https://subsplease.org/rss".into(),
                enabled: Some("on".into()),
                download_client_id: Some(qbit_id.to_string()),
                request_timeout_secs: None,
            }),
        )
        .await;
        let feed = crate::models::direct_rss_feeds::get_by_id(&db, feed_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(feed.download_client_id, Some(qbit_id));
    }

    #[tokio::test]
    async fn upsert_protocol_guard_permissive_when_protocol_not_yet_detected() {
        // Not tested yet: no detected protocol, so any client is allowed.
        let db = in_memory_pool().await;
        let sab_id = crate::models::download_clients::insert(
            &db,
            crate::models::download_clients::DownloadClientForm {
                name: "SAB",
                kind: "sabnzbd",
                url: "http://sab",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: false,
            },
        )
        .await
        .unwrap();
        let feed_id = crate::models::direct_rss_feeds::insert(
            &db,
            crate::models::direct_rss_feeds::DirectRssFeedForm {
                name: "Untested",
                url: "https://untested.example/rss",
                enabled: true,
                download_client_id: None,
                request_timeout_secs: None,
            },
        )
        .await
        .unwrap();
        // detected_protocol is empty (no Test ran).

        let state = build_test_app_state(db.clone(), None);
        let _ = settings_direct_rss_feeds_upsert(
            State(state),
            HxRequest(false),
            Form(DirectRssFeedUpsertForm {
                id: Some(feed_id),
                name: "Untested".into(),
                url: "https://untested.example/rss".into(),
                enabled: Some("on".into()),
                download_client_id: Some(sab_id.to_string()),
                request_timeout_secs: None,
            }),
        )
        .await;
        let feed = crate::models::direct_rss_feeds::get_by_id(&db, feed_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            feed.download_client_id,
            Some(sab_id),
            "untested feed permits any pin; subsequent Test+Save will gate"
        );
    }
}
