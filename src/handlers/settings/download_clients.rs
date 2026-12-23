//! Settings → Connections → Downloads handlers: upsert, delete and
//! set-default, plus a JSON Test endpoint that saves nothing.

use askama::Template;
use axum::{
    Form,
    extract::{Path, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;

use crate::AppState;
use crate::models::download_clients::{
    DownloadClientForm, DownloadClientRow, delete, get_by_id, insert, list_all, list_enabled,
    set_default, update,
};
use crate::models::log::LogCategory;
use crate::services::download_client::{
    DownloadClient, deluge, qbittorrent, rtorrent, sabnzbd, split_test_warnings, transmission,
};
use crate::services::logger;

/// `kind` values the form accepts. Keep in step with the kinds
/// `services::download_client::rebuild_clients_cache` dispatches on.
const KIND_QBITTORRENT: &str = "qbittorrent";
const KIND_DELUGE: &str = "deluge";
const KIND_TRANSMISSION: &str = "transmission";
const KIND_RTORRENT: &str = "rtorrent";
const KIND_SABNZBD: &str = "sabnzbd";

fn is_known_kind(kind: &str) -> bool {
    matches!(
        kind,
        KIND_QBITTORRENT | KIND_DELUGE | KIND_TRANSMISSION | KIND_RTORRENT | KIND_SABNZBD
    )
}

/// Display name of a `kind`, for the card badge. Public for the template.
pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        KIND_QBITTORRENT => "qBittorrent",
        KIND_DELUGE => "Deluge",
        KIND_TRANSMISSION => "Transmission",
        KIND_RTORRENT => "rTorrent",
        KIND_SABNZBD => "SABnzbd",
        _ => "Unknown",
    }
}

/// Per-kind copy (placeholders, hints, labels, visibility) for the
/// Add/Edit form, and its only home. The form renders with the selected
/// kind's copy, and every Kind `<option>` carries its own as `data-`
/// attributes ([`kind_options`]) for `applyDcKindCopy` in
/// `static/js/settings.js` to read on a change. Don't copy it into JS.
pub struct DcKindCopy {
    pub url_placeholder: &'static str,
    pub url_hint: &'static str,
    pub username_visible: bool,
    pub username_hint: &'static str,
    pub password_label: &'static str,
    /// The input `type`: `text` for SAB's API key, where seeing the pasted
    /// value helps more than masking it.
    pub password_type: &'static str,
    pub password_hint: &'static str,
    pub label_label: &'static str,
    pub label_hint: &'static str,
}

pub fn copy_for_kind(kind: &str) -> DcKindCopy {
    // A hint says only what the field's name doesn't: where to find a key,
    // what a blank means. On the label: qBittorrent and SABnzbd list by
    // it and list everything when blank; Deluge, Transmission and rTorrent
    // use "ryokan" for a blank one.
    const LABEL_HINT: &str =
        "Ryokan gives its downloads this label and ignores the rest. Blank uses ryokan.";
    match kind {
        KIND_DELUGE => DcKindCopy {
            url_placeholder: "http://localhost:8112",
            url_hint: "",
            username_visible: false,
            username_hint: "",
            password_label: "Password",
            password_type: "password",
            password_hint: "",
            label_label: "Label",
            label_hint: "Ryokan gives its downloads this label and ignores the rest. Blank uses ryokan. Needs Deluge's Label plugin, which Ryokan turns on.",
        },
        KIND_TRANSMISSION => DcKindCopy {
            url_placeholder: "http://localhost:9091",
            url_hint: "",
            username_visible: true,
            username_hint: "",
            password_label: "Password",
            password_type: "password",
            password_hint: "",
            label_label: "Label",
            label_hint: LABEL_HINT,
        },
        KIND_RTORRENT => DcKindCopy {
            url_placeholder: "http://localhost/RPC2",
            url_hint: "The XML-RPC address, usually ending in /RPC2.",
            username_visible: true,
            username_hint: "Blank unless the address asks for a sign-in.",
            password_label: "Password",
            password_type: "password",
            password_hint: "",
            label_label: "Label",
            label_hint: LABEL_HINT,
        },
        KIND_SABNZBD => DcKindCopy {
            url_placeholder: "http://localhost:8080",
            url_hint: "With SABnzbd's URL base when it has one, as in http://host:8080/sabnzbd.",
            username_visible: false,
            username_hint: "",
            password_label: "API key",
            password_type: "text",
            password_hint: "In SABnzbd under Config \u{2192} General \u{2192} Security.",
            label_label: "Category",
            label_hint: "Ryokan adds its downloads to this category and ignores the rest. Blank looks at every download in SABnzbd.",
        },
        // qBit + unknown fall through to the qBit default.
        _ => DcKindCopy {
            url_placeholder: "http://localhost:8080",
            url_hint: "",
            username_visible: true,
            username_hint: "",
            password_label: "Password",
            password_type: "password",
            password_hint: "",
            label_label: "Category",
            label_hint: "Ryokan adds its downloads to this category and ignores the rest. Blank looks at every torrent in qBittorrent.",
        },
    }
}

/// One entry of the Kind dropdown, with the copy the form shows while it
/// is picked.
pub struct DcKindOption {
    pub value: &'static str,
    pub label: &'static str,
    /// "torrent" or "usenet": which per-protocol default the Default box
    /// follows.
    pub protocol: &'static str,
    pub copy: DcKindCopy,
}

/// The Kind dropdown, in display order. Called from the template.
pub fn kind_options() -> Vec<DcKindOption> {
    [
        (KIND_QBITTORRENT, "qBittorrent"),
        (KIND_DELUGE, "Deluge"),
        (KIND_TRANSMISSION, "Transmission"),
        (KIND_RTORRENT, "rTorrent"),
        (KIND_SABNZBD, "SABnzbd"),
    ]
    .into_iter()
    .map(|(value, label)| DcKindOption {
        value,
        label,
        protocol: crate::models::download_clients::protocol_for_kind(value).unwrap_or("torrent"),
        copy: copy_for_kind(value),
    })
    .collect()
}

/// The whole section (`#dc-section`), which every successful upsert,
/// delete and set-default returns for one swap.
#[derive(Template)]
#[template(path = "partials/settings/download_clients/list.html")]
struct DownloadClientsListPartial {
    rows: Vec<DownloadClientRow>,
    // Per-protocol "no default yet" flags for the Add form body the
    // section pre-renders, so a fresh install pre-checks Default.
    first_torrent_client: bool,
    first_usenet_client: bool,
    /// Fresh cached probe results by row id. A row found here gets its
    /// pill rendered server-side; the rest get the `hx-trigger="load"`
    /// placeholder.
    cached_status: std::collections::HashMap<i64, crate::DcStatusEntry>,
}

impl DownloadClientsListPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// The Edit form body, swapped into `#dc-modal-body`.
#[derive(Template)]
#[template(path = "partials/settings/download_clients/edit_form_body.html")]
struct DownloadClientEditFormPartial {
    row: DownloadClientRow,
    /// Per-protocol "no default yet" flags, computed over every row
    /// including this one, so the template's
    /// `row.is_default || first_<protocol>_client` keeps this row's own
    /// state when it is the default.
    first_torrent_client: bool,
    first_usenet_client: bool,
}

impl DownloadClientEditFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Error blurb for `#dc-modal-body` when the edit form can't load. A 200,
/// because htmx skips the swap on an error status and the modal would
/// show the previous form under the new title.
#[derive(Template)]
#[template(path = "partials/settings/modal_error.html")]
struct ModalErrorPartial {
    message: String,
}

impl ModalErrorPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// The Add form body, swapped into `#dc-modal-body`.
///
/// `first_torrent_client` / `first_usenet_client` pre-check Default
/// per protocol, so the first SAB added becomes the usenet default even
/// beside a torrent default. `static/js/settings.js` reads both to
/// update the box when the kind changes.
#[derive(Template)]
#[template(path = "partials/settings/download_clients/add_form_body.html")]
struct DownloadClientAddFormPartial {
    first_torrent_client: bool,
    first_usenet_client: bool,
}

impl DownloadClientAddFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// A card's status pill, probed through the pooled client's `test()`.
/// Always 200 so htmx swaps it in; a failure carries its error in
/// `title`.
#[derive(Template)]
#[template(path = "partials/settings/download_clients/status_pill.html")]
struct DownloadClientStatusPillPartial {
    /// `Some(version)` on success, shown as "qBittorrent 5.1.4".
    version: Option<String>,
    /// Tooltip on failure.
    error: String,
    kind_label: &'static str,
}

impl DownloadClientStatusPillPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Load the rows and render the section partial.
async fn render_section(state: &AppState) -> Response {
    let rows = list_all(&state.db).await.unwrap_or_default();
    use crate::models::download_clients::protocol_for_kind;
    let first_torrent_client = !rows
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("torrent"));
    let first_usenet_client = !rows
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("usenet"));
    // Fresh cache entries render their pill server-side. Stale entries
    // and disabled rows get the placeholder.
    let cached_status = snapshot_fresh_dc_status(&state.dc_status_cache);
    DownloadClientsListPartial {
        rows,
        first_torrent_client,
        first_usenet_client,
        cached_status,
    }
    .into_html_ok()
}

/// The status cache's entries still within TTL, evicting the stale ones
/// on the way so the map can't grow without bound.
pub(super) fn snapshot_fresh_dc_status(
    cache: &crate::DcStatusCache,
) -> std::collections::HashMap<i64, crate::DcStatusEntry> {
    use std::time::Instant;
    let mut guard = cache.lock().unwrap();
    let now = Instant::now();
    let ttl = crate::DC_STATUS_CACHE_TTL;
    guard.retain(|_, (probed_at, _)| now.duration_since(*probed_at) < ttl);
    guard
        .iter()
        .map(|(id, (_, entry))| (*id, entry.clone()))
        .collect()
}

/// Create (`id` None) or update. The model trims the URL and download
/// path and drops a trailing `/`.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct DownloadClientUpsertForm {
    pub id: Option<i64>,
    pub name: String,
    pub kind: String,
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// qBit category, Deluge label, etc.
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub download_path: String,
    /// A checkbox: present means true.
    pub enabled: Option<String>,
    pub is_default: Option<String>,
    /// Remove imported downloads once they finish seeding (usenet: right
    /// after import).
    #[serde(default)]
    pub remove_completed: Option<String>,
    /// Remove a download the client reported as failed, files included,
    /// before searching again (Sonarr's "Remove Failed Downloads"). Default
    /// on.
    #[serde(default)]
    pub remove_failed: Option<String>,
    /// Delete a usenet job that turned out to be a misgrab, files included.
    /// Default on.
    #[serde(default)]
    pub remove_misgrabs: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct DownloadClientIdForm {
    pub id: i64,
}

/// The sources set to use client `row` that it could not serve as a
/// `new_kind`: a torrent source and SABnzbd, or the other way round. Each
/// source's own form checks its client's protocol, which a change of the
/// client's Type goes around. A feed whose protocol is not known yet is left
/// to the check made per release (`AppState::client_for_source`).
async fn pins_it_would_strand(
    state: &AppState,
    row: &DownloadClientRow,
    new_kind: &str,
) -> Result<Vec<String>, sqlx::Error> {
    use crate::services::download_client::{protocol_for_client_kind, protocol_for_indexer_kind};
    let new = protocol_for_client_kind(new_kind);
    if new == protocol_for_client_kind(&row.kind) {
        return Ok(Vec::new());
    }
    let mut sources = Vec::new();
    let nyaa_pin = crate::models::config::get_config(&state.db)
        .await?
        .and_then(|cfg| cfg.nyaa_download_client_id);
    if nyaa_pin == Some(row.id) && new != Some("torrent") {
        sources.push("Nyaa".to_string());
    }
    for indexer in crate::models::indexers::list_all(&state.db).await? {
        let protocol = protocol_for_indexer_kind(&indexer.kind);
        if indexer.download_client_id == Some(row.id) && protocol.is_some() && protocol != new {
            sources.push(indexer.name);
        }
    }
    for feed in crate::models::direct_rss_feeds::list_all(&state.db).await? {
        let protocol = Some(feed.detected_protocol.as_str()).filter(|p| !p.is_empty());
        if feed.download_client_id == Some(row.id) && protocol.is_some() && protocol != new {
            sources.push(feed.name);
        }
    }
    Ok(sources)
}

#[utoipa::path(
    post,
    path = "/settings/download-clients/upsert",
    tag = "Settings",
    summary = "Create or update a download client",
    description = "Form-driven upsert for the Connections → Downloads list. Creates a new row when `id` is omitted; updates the row identified by `id` otherwise. Validates kind ∈ {qbittorrent, deluge, transmission, rtorrent, sabnzbd}. Refreshes the in-process pool so the new/edited client is usable on the next grab without a process restart.",
    responses(
        (status = 303, description = "Redirect back to the Connections tab"),
    ),
)]
pub async fn settings_download_clients_upsert(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<DownloadClientUpsertForm>,
) -> Response {
    let name = form.name.trim();
    if name.is_empty() {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            "/settings?tab=downloads&err=Name+required",
        );
    }
    if !is_known_kind(&form.kind) {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            "/settings?tab=downloads&err=Invalid+client+kind",
        );
    }
    let url = form.url.trim();
    if url.is_empty() {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            "/settings?tab=downloads&err=URL+required",
        );
    }
    if form.kind == KIND_DELUGE
        && let Some(e) = deluge::label_error(&form.label)
    {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            &format!("/settings?tab=downloads&err={}", urlencoding::encode(&e)),
        );
    }
    // Permissive: each client normalizes the URL itself (adding `http://`
    // for a scheme-less local address).
    if reqwest::Url::parse(url).is_err() && reqwest::Url::parse(&format!("http://{url}")).is_err() {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            "/settings?tab=downloads&err=Invalid+URL+syntax",
        );
    }

    if let Err(e) = check_label(&form.kind, form.label.trim()) {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            &format!("/settings?tab=downloads&err={}", urlencoding::encode(e)),
        );
    }

    // The password is write-only (`handlers::secret_field`). A failed
    // lookup is an error, not "no saved row", or a blank field would wipe
    // the stored password.
    let stored = match form.id {
        Some(id) => match get_by_id(&state.db, id).await {
            Ok(row) => row,
            Err(e) => {
                let msg = format!("Couldn't read the saved client, so nothing was saved: {e}");
                return crate::handlers::responses::htmx_aware_redirect(
                    is_htmx,
                    &format!("/settings?tab=downloads&err={}", urlencoding::encode(&msg)),
                );
            }
        },
        None => None,
    };
    // An edit of a row deleted in another tab is refused, not answered as
    // a save with nothing written.
    if form.id.is_some() && stored.is_none() {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            "/settings?tab=downloads&err=This+client+was+deleted.+Nothing+was+saved.",
        );
    }
    if let Some(row) = &stored {
        match pins_it_would_strand(&state, row, &form.kind).await {
            Ok(sources) if sources.is_empty() => {}
            answer => {
                let msg = match answer {
                    Ok(sources) => format!(
                        "{} is the client for {}, whose releases the new type can't download. \
                         Choose another client there first, or add a new client instead. \
                         Nothing was saved.",
                        row.name,
                        sources.join(", ")
                    ),
                    Err(e) => {
                        format!("Couldn't read what uses this client, so nothing was saved: {e}")
                    }
                };
                return crate::handlers::responses::htmx_aware_redirect(
                    is_htmx,
                    &format!("/settings?tab=downloads&err={}", urlencoding::encode(&msg)),
                );
            }
        }
    }
    let password = match crate::handlers::secret_field::resolve(
        &form.password,
        stored
            .as_ref()
            .map(|r| (r.password.as_str(), r.url.as_str())),
        url,
    ) {
        Ok(p) => p,
        Err(e) => {
            return crate::handlers::responses::htmx_aware_redirect(
                is_htmx,
                &format!("/settings?tab=downloads&err={}", urlencoding::encode(&e)),
            );
        }
    };
    let payload = DownloadClientForm {
        name,
        kind: form.kind.as_str(),
        url,
        username: form.username.trim(),
        password: &password,
        label: form.label.trim(),
        download_path: form.download_path.as_str(),
        enabled: form.enabled.is_some(),
        is_default: form.is_default.is_some(),
    };

    let result = match form.id {
        Some(id) => update(&state.db, id, payload).await.map(|_| id),
        None => insert(&state.db, payload).await,
    };

    match result {
        Ok(id) => {
            if let Err(e) = crate::models::download_clients::set_remove_completed(
                &state.db,
                id,
                form.remove_completed.is_some(),
            )
            .await
            {
                // The column defaults to on, so a lost "off" is the destructive
                // direction: say so.
                logger::error(
                    &state.db,
                    LogCategory::System,
                    "Download client saved but its remove-completed switch was not",
                    &format!("id={id}: {e}"),
                )
                .await;
            }
            if let Err(e) = crate::models::download_clients::set_remove_failed(
                &state.db,
                id,
                form.remove_failed.is_some(),
            )
            .await
            {
                logger::error(
                    &state.db,
                    LogCategory::System,
                    "Download client saved but its remove-failed switch was not",
                    &format!("id={id}: {e}"),
                )
                .await;
            }
            if let Err(e) = crate::models::download_clients::set_remove_misgrabs(
                &state.db,
                id,
                form.remove_misgrabs.is_some(),
            )
            .await
            {
                logger::error(
                    &state.db,
                    LogCategory::System,
                    "Download client saved but its switch for wrong downloads was not",
                    &format!("id={id}: {e}"),
                )
                .await;
            }
            let verb = if form.id.is_some() {
                "updated"
            } else {
                "added"
            };
            logger::info(
                &state.db,
                LogCategory::System,
                &format!("Download client {verb}: {name} ({})", form.kind),
                &format!("id={id}"),
            )
            .await;
            crate::services::download_client::rebuild_clients_cache(
                &state.download_clients,
                &state.db,
            )
            .await;
            // Re-probe the edited row's credentials on its next render.
            state.dc_status_cache.lock().unwrap().clear();
            if is_htmx {
                // The whole section: the new card, a moved default badge, the
                // Add slot.
                render_section(&state).await
            } else {
                let msg =
                    urlencoding::encode(&format!("Download client '{name}' {verb}")).into_owned();
                Redirect::to(&format!("/settings?tab=downloads&msg={msg}")).into_response()
            }
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Download client upsert failed",
                &e.to_string(),
            )
            .await;
            crate::handlers::responses::htmx_aware_redirect(
                is_htmx,
                "/settings?tab=downloads&err=Save+failed",
            )
        }
    }
}

#[utoipa::path(
    post,
    path = "/settings/download-clients/delete",
    tag = "Settings",
    summary = "Delete a download client",
    description = "Removes the download_clients row by id. Indexer pins (`indexers.download_client_id`) and the Nyaa pin (`config.nyaa_download_client_id`) that referenced it are NULLed in the same transaction so dangling pins don't silently fall through to the default at grab time.",
    responses(
        (status = 303, description = "Redirect back to the Connections tab"),
    ),
)]
pub async fn settings_download_clients_delete(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<DownloadClientIdForm>,
) -> Response {
    let display_name = crate::models::download_clients::get_by_id(&state.db, form.id)
        .await
        .ok()
        .flatten()
        .map(|r| r.name)
        .unwrap_or_else(|| format!("id={}", form.id));
    match delete(&state.db, form.id).await {
        Ok(_) => {
            logger::info(
                &state.db,
                LogCategory::System,
                &format!("Download client deleted: {display_name} (id={})", form.id),
                "",
            )
            .await;
            crate::services::download_client::rebuild_clients_cache(
                &state.download_clients,
                &state.db,
            )
            .await;
            // Re-probe on its next render.
            state.dc_status_cache.lock().unwrap().clear();
            crate::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
            // The whole section, so the empty state appears at zero rows.
            if is_htmx {
                render_section(&state).await
            } else {
                let msg = urlencoding::encode(&format!("Download client '{display_name}' deleted"))
                    .into_owned();
                Redirect::to(&format!("/settings?tab=downloads&msg={msg}")).into_response()
            }
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Download client delete failed",
                &e.to_string(),
            )
            .await;
            if is_htmx {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            } else {
                Redirect::to("/settings?tab=downloads&err=Delete+failed").into_response()
            }
        }
    }
}

#[utoipa::path(
    post,
    path = "/settings/download-clients/set-default",
    tag = "Settings",
    summary = "Mark a download client as the default",
    description = "Flips `is_default = 1` on the targeted row and clears the flag on every other row in one transaction. Used by the per-row \"Set default\" button on the Connections → Downloads list.",
    responses(
        (status = 303, description = "Redirect back to the Connections tab"),
    ),
)]
pub async fn settings_download_clients_set_default(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<DownloadClientIdForm>,
) -> Response {
    let display_name = get_by_id(&state.db, form.id)
        .await
        .ok()
        .flatten()
        .map(|r| r.name)
        .unwrap_or_else(|| format!("id={}", form.id));
    match set_default(&state.db, form.id).await {
        Ok(_) => {
            logger::info(
                &state.db,
                LogCategory::System,
                &format!(
                    "Default download client set: {display_name} (id={})",
                    form.id
                ),
                "",
            )
            .await;
            crate::services::download_client::rebuild_clients_cache(
                &state.download_clients,
                &state.db,
            )
            .await;
            // Re-probe on its next render.
            state.dc_status_cache.lock().unwrap().clear();
            if is_htmx {
                // The whole section, so the default badge moves in one swap.
                render_section(&state).await
            } else {
                let msg = urlencoding::encode(&format!("'{display_name}' is now the default"))
                    .into_owned();
                Redirect::to(&format!("/settings?tab=downloads&msg={msg}")).into_response()
            }
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Download client set-default failed",
                &e.to_string(),
            )
            .await;
            crate::handlers::responses::htmx_aware_redirect(
                is_htmx,
                "/settings?tab=downloads&err=Save+failed",
            )
        }
    }
}

/// Refuse a qBittorrent category that qBittorrent would drop.
fn check_label(kind: &str, label: &str) -> Result<(), &'static str> {
    match qbittorrent::category_error(label) {
        Some(e) if kind == KIND_QBITTORRENT => Err(e),
        _ => Ok(()),
    }
}

/// Log each enabled client saved with a category its form would refuse now.
/// The category is the user's to change.
pub async fn log_refused_labels(state: &AppState) {
    for row in list_enabled(&state.db).await.unwrap_or_default() {
        if let Err(e) = check_label(&row.kind, &row.label) {
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                &format!("Download client '{}': {e}", row.name),
                &format!(
                    "category={}. Ryokan sends it no grabs until the category is changed.",
                    row.label
                ),
            )
            .await;
        }
    }
}

/// The add/edit form's Test connection button; touches no row. Every
/// field defaults because `hx-include="closest form"` posts the whole
/// form, and unknown fields are ignored.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct DownloadClientTestForm {
    /// The saved row the Edit form is testing, so a blank (write-only)
    /// password can stand for the stored one.
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub label: String,
}

#[utoipa::path(
    post,
    path = "/api/download-clients/test",
    tag = "System",
    summary = "Test a download client configuration",
    description = "Instantiates the requested client kind with the provided credentials and runs \
                   its `test()` method. Doesn't persist anything. The Connections → Downloads \
                   add/edit form calls this before saving so the user gets immediate feedback on \
                   bad URLs / wrong passwords / missing categories. Phase 1.5 grab-bag (issue \
                   #129) — returns an HTML fragment for HTMX swap into the test-result span; \
                   always 200 so HTMX renders both success and failure (default error policy in \
                   2.x is skip-the-swap on 4xx/5xx).",
    request_body = DownloadClientTestForm,
    responses(
        (status = 200, description = "Result rendered as an HTML fragment (success or failure)"),
    ),
)]
pub async fn settings_download_clients_test(
    State(state): State<AppState>,
    Form(form): Form<DownloadClientTestForm>,
) -> Response {
    let url = form.url.trim();
    if url.is_empty() {
        return test_result_response(false, "URL required");
    }
    if let Err(e) = check_label(&form.kind, form.label.trim()) {
        return test_result_response(false, e);
    }
    let stored = match form.id {
        Some(id) => match get_by_id(&state.db, id).await {
            Ok(row) => row,
            Err(e) => {
                return test_result_response(
                    false,
                    &format!("Couldn't read the saved client: {e}"),
                );
            }
        },
        None => None,
    };
    let password = match crate::handlers::secret_field::resolve(
        &form.password,
        stored
            .as_ref()
            .map(|r| (r.password.as_str(), r.url.as_str())),
        url,
    ) {
        Ok(p) => p,
        Err(e) => return test_result_response(false, &e),
    };
    let client: std::sync::Arc<dyn DownloadClient> = match form.kind.as_str() {
        KIND_QBITTORRENT => std::sync::Arc::new(qbittorrent::QbitClient::new(
            url,
            form.username.trim(),
            &password,
            form.label.trim(),
        )),
        KIND_DELUGE => std::sync::Arc::new(
            deluge::DelugeClient::new(url, &password, form.label.trim())
                .with_last_daemon(stored.as_ref().map_or("", |r| &r.deluge_daemon)),
        ),
        KIND_TRANSMISSION => std::sync::Arc::new(transmission::TransmissionClient::new(
            url,
            form.username.trim(),
            &password,
            form.label.trim(),
        )),
        KIND_RTORRENT => std::sync::Arc::new(rtorrent::RtorrentClient::new(
            url,
            form.username.trim(),
            &password,
            form.label.trim(),
        )),
        KIND_SABNZBD => std::sync::Arc::new(sabnzbd::SabClient::new(
            url,
            form.username.trim(),
            &password,
            form.label.trim(),
        )),
        other => {
            return test_result_response(false, &format!("Unknown client kind: {other}"));
        }
    };

    match client.test().await {
        Ok(version) => {
            // SABnzbd's answer has its warnings in it already.
            let mut warned = split_test_warnings(&version).1.is_some();
            let mut message = format!("Connected: {version}");
            if !warned && let Some(warning) = client.settings_warning().await {
                warned = true;
                message = format!("{message}. Warning: {warning}");
            }
            test_answer(true, warned, &message)
        }
        Err(err) => test_result_response(false, &err),
    }
}

fn test_result_response(ok: bool, message: &str) -> Response {
    test_answer(ok, false, message)
}

/// The Test answer: an empty body, with the result in `HX-Trigger` for
/// the toast listener in `static/js/settings.js`. `warned`: the message
/// asks for something to be changed, so the toast stays up.
fn test_answer(ok: bool, warned: bool, message: &str) -> Response {
    let payload = serde_json::json!({
        "ryokan-dc-test-result": {
            "ok": ok,
            "warned": warned,
            "message": crate::handlers::responses::trigger_message(message),
        }
    });
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::OK;
    // The message is a client's or indexer's own text, so it is escaped to
    // ASCII for the header.
    resp.headers_mut().insert(
        "HX-Trigger",
        crate::handlers::responses::hx_trigger_value(&payload),
    );
    resp
}

// ── HTMX partial endpoints ─────────────────────────────────────────
//
// Read-only endpoints serving the section, Edit form and Add form
// partials for swapping.

#[utoipa::path(
    get,
    path = "/api/download-clients/section",
    tag = "Settings",
    summary = "Render the Download Clients section partial",
    description = "Returns the cards-list + add-slot fragment that lives at #dc-section on the Download Clients tab. Used by Cancel buttons inside inline edit / add forms to restore the section to its baseline rendering without losing scroll position.",
    responses(
        (status = 200, description = "HTML fragment"),
    ),
)]
pub async fn settings_download_clients_section(State(state): State<AppState>) -> Response {
    render_section(&state).await
}

#[utoipa::path(
    get,
    path = "/settings/download-clients/{id}/edit-form",
    tag = "Settings",
    summary = "Render the edit form body for one download client",
    description = "Returns the edit_form_body.html fragment for the targeted row, prefilled with current values. Swapped into the shared modal body (`#dc-modal-body`) when the user clicks a card. Returns 404 when the row no longer exists (e.g. concurrent delete from another tab).",
    responses(
        (status = 200, description = "HTML fragment"),
        (status = 404, description = "Row not found"),
    ),
)]
pub async fn settings_download_clients_edit_form(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match get_by_id(&state.db, id).await {
        Ok(Some(row)) => {
            // "No default yet" over every row, this one included (see
            // `DownloadClientEditFormPartial::first_torrent_client`).
            let rows = list_all(&state.db).await.unwrap_or_default();
            use crate::models::download_clients::protocol_for_kind;
            let first_torrent_client = !rows
                .iter()
                .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("torrent"));
            let first_usenet_client = !rows
                .iter()
                .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("usenet"));
            DownloadClientEditFormPartial {
                row,
                first_torrent_client,
                first_usenet_client,
            }
            .into_html_ok()
        }
        Ok(None) => ModalErrorPartial {
            message:
                "This download client no longer exists. It may have been deleted in another tab."
                    .into(),
        }
        .into_html_ok(),
        Err(e) => ModalErrorPartial {
            message: format!("Failed to load download client: {e}"),
        }
        .into_html_ok(),
    }
}

#[utoipa::path(
    get,
    path = "/api/download-clients/add-form",
    tag = "Settings",
    summary = "Render the add form body",
    description = "Returns the add_form_body.html fragment swapped into the shared modal body (`#dc-modal-body`) when the user clicks the \"+ Add download client\" tile. The default-checkbox is pre-checked when no clients exist yet — first-row default is required or grabs surface \"no download client configured\" at routing time.",
    responses(
        (status = 200, description = "HTML fragment"),
    ),
)]
pub async fn settings_download_clients_add_form(State(state): State<AppState>) -> Response {
    // Pre-check Default for a protocol with no default yet. A DB error
    // reads as false on both, so a hiccup can't steal an existing
    // default's flag.
    let rows = list_all(&state.db).await.unwrap_or_default();
    use crate::models::download_clients::protocol_for_kind;
    let first_torrent_client = !rows
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("torrent"));
    let first_usenet_client = !rows
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("usenet"));
    DownloadClientAddFormPartial {
        first_torrent_client,
        first_usenet_client,
    }
    .into_html_ok()
}

#[utoipa::path(
    get,
    path = "/api/download-clients/{id}/status",
    tag = "Settings",
    summary = "Probe live status (version) for one download client",
    description = "Calls the cached client's `test()` and returns a small status pill (`<span>`) carrying either the `kind version` text on success or `Unreachable` (with the error in `title=`) on failure. Each card on the Download Clients tab loads this on render via `hx-trigger=\"load\"`. Always 200 so HTMX swaps the pill in even on probe failure — the failure pill is the response, not the absence of one. Returns the not-in-pool pill (\"Unknown\") for ids the rebuild_clients_cache step skipped (disabled rows or unsupported kinds).",
    responses(
        (status = 200, description = "Status pill HTML fragment"),
    ),
)]
pub async fn settings_download_clients_status(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    // The kind label first, so a disabled row (no probe) still names its
    // kind.
    let row = get_by_id(&state.db, id).await.ok().flatten();
    let kind_label = row
        .as_ref()
        .map(|r| kind_label(&r.kind))
        .unwrap_or("Client");

    // A fresh cache entry answers without probing. This covers cards
    // rendered before the cache was warm or whose entry expired before
    // the placeholder fired.
    {
        let mut guard = state.dc_status_cache.lock().unwrap();
        if let Some((probed_at, entry)) = guard.get(&id)
            && probed_at.elapsed() < crate::DC_STATUS_CACHE_TTL
        {
            return DownloadClientStatusPillPartial {
                version: entry.version.clone(),
                error: entry.error.clone(),
                kind_label,
            }
            .into_html_ok();
        }
        // Drop the expired entry on the way through.
        guard.remove(&id);
    }

    // Clone the client out and release the read lock before the probe, so
    // a slow client can't stall another card.
    let pool = state.download_clients.read().await.clone();
    let client = pool.clients.get(&id).cloned();
    drop(pool);

    let (version, error) = match client {
        Some(c) => match c.test().await {
            Ok(v) => (Some(v), String::new()),
            Err(e) => {
                // Deduped per client for an hour. "Client not in active pool"
                // below is configuration, not reachability, so it doesn't fire.
                if let Some(r) = row.as_ref() {
                    crate::services::notifications::emit_download_client_unreachable(
                        &state, id, &r.kind, &e,
                    )
                    .await;
                }
                (None, e)
            }
        },
        None => (
            None,
            "Client not in active pool (disabled or invalid kind)".into(),
        ),
    };

    // Stored for `render_section` and the next probe within TTL.
    state.dc_status_cache.lock().unwrap().insert(
        id,
        (
            std::time::Instant::now(),
            crate::DcStatusEntry {
                version: version.clone(),
                error: error.clone(),
            },
        ),
    );

    DownloadClientStatusPillPartial {
        version,
        error,
        kind_label,
    }
    .into_html_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::download_clients::{DownloadClientForm, get_by_id, get_default, list_all};
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::extract::{Form, State};

    #[test]
    fn a_test_result_with_text_outside_ascii_reaches_the_toast_whole() {
        // A client's own words in non-ASCII must reach the toast intact.
        let message = "Connected: qBittorrent v5.3.0, 保存先 /メディア";
        let resp = test_result_response(true, message);
        let header = resp
            .headers()
            .get("HX-Trigger")
            .unwrap()
            .to_str()
            .expect("ASCII only");
        let payload: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(payload["ryokan-dc-test-result"]["ok"], true);
        assert_eq!(payload["ryokan-dc-test-result"]["message"], message);
    }

    #[test]
    fn a_whole_error_page_from_a_client_is_cut_for_the_header() {
        // Deluge, Transmission and rTorrent put a refused answer's whole body
        // into the error. A header that large is a 502 behind a proxy.
        let page = format!("HTTP 502: <html>{}</html>", "エラー ".repeat(2_000));
        let resp = test_result_response(false, &page);
        let header = resp.headers().get("HX-Trigger").unwrap();
        assert!(header.len() < 4096, "{}", header.len());
        let payload: serde_json::Value = serde_json::from_str(header.to_str().unwrap()).unwrap();
        let shown = payload["ryokan-dc-test-result"]["message"]
            .as_str()
            .unwrap();
        assert!(shown.starts_with("HTTP 502: <html>エラー "));
        assert!(shown.ends_with('…'));
    }

    /// A client that answers but whose own settings keep downloads from
    /// being imported is not shown as simply connected.
    #[test]
    fn the_pill_of_a_client_with_a_warning_carries_it() {
        let pill = |version: &str| {
            DownloadClientStatusPillPartial {
                version: Some(version.to_string()),
                error: String::new(),
                kind_label: "SABnzbd",
            }
            .render()
            .unwrap()
        };
        let warned = pill("5.2.0 (warning: Set History Retention to Keep all jobs)");
        assert!(warned.contains("dc-status-pill-warn"), "{warned}");
        assert!(
            warned.contains(r#"title="Set History Retention to Keep all jobs""#),
            "{warned}"
        );
        assert!(warned.contains("SABnzbd 5.2.0: warning"), "{warned}");
        let fine = pill("5.2.0");
        assert!(fine.contains("dc-status-pill-ok"), "{fine}");
        assert!(fine.contains("SABnzbd 5.2.0<"), "{fine}");
    }

    fn upsert_form(id: Option<i64>, name: &str) -> DownloadClientUpsertForm {
        DownloadClientUpsertForm {
            id,
            name: name.to_string(),
            kind: "qbittorrent".to_string(),
            url: "http://localhost:8080".to_string(),
            username: "u".to_string(),
            password: "p".to_string(),
            label: "anime".to_string(),
            download_path: "/downloads".to_string(),
            enabled: Some("on".to_string()),
            is_default: None,
            remove_completed: Some("on".to_string()),
            remove_failed: Some("on".to_string()),
            remove_misgrabs: Some("on".to_string()),
        }
    }

    /// "Remove wrong downloads" is saved as it is ticked, and drawn
    /// for SABnzbd alone.
    #[tokio::test]
    async fn the_switch_for_wrong_downloads_is_sabnzbds_and_is_saved() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let mut id = None;
        for (kind, ticked) in [
            ("sabnzbd", true),
            ("sabnzbd", false),
            ("sabnzbd", true),
            ("qbittorrent", true),
        ] {
            let form = DownloadClientUpsertForm {
                kind: kind.to_string(),
                remove_misgrabs: ticked.then(|| "on".to_string()),
                ..upsert_form(id, "client")
            };
            settings_download_clients_upsert(State(state.clone()), HxRequest(false), Form(form))
                .await;
            let rows = list_all(&db).await.unwrap();
            let [row] = rows.as_slice() else {
                panic!("one client is saved: {}", rows.len());
            };
            assert_eq!(row.remove_misgrabs, ticked, "{kind}");
            assert!(row.remove_failed, "the other switches stay");
            id = Some(row.id);

            let form = settings_download_clients_edit_form(State(state.clone()), Path(row.id));
            let page = axum::body::to_bytes(form.await.into_body(), usize::MAX).await;
            let page = String::from_utf8(page.unwrap().to_vec()).unwrap();
            let checked = if ticked { "checked" } else { "" };
            assert!(
                page.contains(&format!(r#"name="remove_misgrabs" {checked}>"#)),
                "{page}"
            );
            let hidden = page.contains(r#"<div data-dc-usenet-only style="display:none">"#);
            assert_eq!(hidden, kind != "sabnzbd");
        }
    }

    fn extract_location(resp: axum::response::Response) -> String {
        resp.headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .unwrap_or_default()
    }

    /// A webhook receiver that takes "Download client unreachable",
    /// installed as the state's one notification provider.
    async fn unreachable_receiver(state: &AppState, db: &sqlx::SqlitePool) -> wiremock::MockServer {
        use wiremock::matchers::{header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let receiver = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("X-Ryokan-Event", "DownloadClientUnreachable"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&receiver)
            .await;
        let provider_id: i64 = sqlx::query_scalar(
            "INSERT INTO notification_providers (name, kind, enabled, config_json)
             VALUES ('hook', 'webhook', 1, '{}') RETURNING id",
        )
        .fetch_one(db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO notification_settings (provider_id, event_kind, enabled)
             VALUES (?, 'DownloadClientUnreachable', 1)",
        )
        .bind(provider_id)
        .execute(db)
        .await
        .unwrap();
        let hook = crate::services::notifications::webhook::WebhookProvider::new(
            provider_id,
            "hook".into(),
            crate::services::notifications::webhook::WebhookConfig {
                url: format!("{}/hook", receiver.uri()),
                secret: None,
                headers: Vec::new(),
            },
        );
        *state.notification_providers.write().await =
            std::sync::Arc::new(vec![std::sync::Arc::new(hook)
                as std::sync::Arc<dyn crate::services::notifications::NotificationProvider>]);
        receiver
    }

    /// How many notifications the receiver has, waiting up to two
    /// seconds for `want` of them: the send runs in a task of its own.
    async fn received(receiver: &wiremock::MockServer, want: usize) -> usize {
        let mut count = 0;
        for _ in 0..40 {
            count = receiver.received_requests().await.unwrap_or_default().len();
            if count >= want {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        count
    }

    /// One client, saved as the form saves it (the row, and the pool
    /// rebuilt), with nothing cached about it. Returns its id.
    async fn save_client(
        state: &AppState,
        db: &sqlx::SqlitePool,
        form: DownloadClientUpsertForm,
    ) -> i64 {
        settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(form),
        )
        .await;
        let id = list_all(db).await.unwrap()[0].id;
        state.dc_status_cache.lock().unwrap().clear();
        crate::services::notifications::reset_dc_unreachable_dedup_for_tests(id);
        id
    }

    /// A state whose startup grace for "Download client unreachable" has
    /// this long left. `build_test_app_state` starts long past any grace.
    fn state_with_grace_left(db: sqlx::SqlitePool, left_ms: i64) -> AppState {
        use crate::services::notifications::DC_UNREACHABLE_STARTUP_GRACE_SECS;
        let mut state = build_test_app_state(db, None);
        state.start_time = crate::services::datetime::now()
            - time::SignedDuration::seconds(DC_UNREACHABLE_STARTUP_GRACE_SECS)
            + time::SignedDuration::milliseconds(left_ms);
        state
    }

    /// What a start does: a look, and another once the grace is over.
    async fn start_up(state: &AppState) {
        log_refused_labels(state).await;
        let mut watch = crate::services::health::Watch::default();
        watch.look(state, false).await;
        if let Some(left) = crate::services::notifications::dc_unreachable_grace_left(state) {
            tokio::time::sleep(left).await;
            watch.look(state, false).await;
        }
    }

    /// A client down when Ryokan started is reported: the startup probe's
    /// failure would otherwise sit in the cache unreported for its TTL.
    #[tokio::test]
    async fn the_startup_probe_reports_a_client_that_does_not_answer() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let receiver = unreachable_receiver(&state, &db).await;
        // Nothing listens on port 1.
        let mut form = upsert_form(None, "Down qBit");
        form.url = "http://127.0.0.1:1".to_string();
        let client_id = save_client(&state, &db, form).await;

        start_up(&state).await;

        let cached = state
            .dc_status_cache
            .lock()
            .unwrap()
            .get(&client_id)
            .cloned();
        assert!(
            cached.is_some_and(|(_, entry)| entry.version.is_none() && !entry.error.is_empty()),
            "the failure is what the pill shows"
        );
        assert_eq!(
            received(&receiver, 1).await,
            1,
            "one notification for the client that is down"
        );
    }

    /// Inside the startup grace a failed probe is not reported (a client
    /// started with Ryokan is often listening seconds later). A client
    /// still down when the grace ends is reported by the second try.
    #[tokio::test]
    async fn a_client_down_at_the_start_is_reported_only_after_the_grace() {
        let db = in_memory_pool().await;
        let state = state_with_grace_left(db.clone(), 1500);
        let receiver = unreachable_receiver(&state, &db).await;
        let mut form = upsert_form(None, "Down qBit");
        form.url = "http://127.0.0.1:1".to_string();
        let client_id = save_client(&state, &db, form).await;

        let probe = tokio::spawn({
            let state = state.clone();
            async move { start_up(&state).await }
        });
        // The first try failed, shows on the pill, and sent nothing.
        let mut shown = false;
        for _ in 0..20 {
            shown = state
                .dc_status_cache
                .lock()
                .unwrap()
                .contains_key(&client_id);
            if shown {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(shown, "the first probe's answer is in the cache");
        assert_eq!(
            receiver.received_requests().await.unwrap_or_default().len(),
            0,
            "a failed probe inside the startup grace is not reported"
        );
        // The status pill's own probe is held to the same grace.
        crate::services::notifications::emit_download_client_unreachable(
            &state,
            client_id,
            "qbittorrent",
            "connection refused",
        )
        .await;

        probe.await.unwrap();
        assert_eq!(
            received(&receiver, 1).await,
            1,
            "still down when the grace is over: reported, once"
        );
    }

    /// A client only slow to start: its second answer replaces the first
    /// in the cache, and nothing is sent.
    #[tokio::test]
    async fn a_client_that_comes_up_during_the_grace_is_not_reported() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let db = in_memory_pool().await;
        let state = state_with_grace_left(db.clone(), 1000);
        let receiver = unreachable_receiver(&state, &db).await;

        // A SABnzbd that refuses its first request and answers after.
        let sab = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "version"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&sab)
            .await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "version"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"version": "4.5.5"})),
            )
            .mount(&sab)
            .await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "queue"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"queue": {"slots": []}})),
            )
            .mount(&sab)
            .await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .and(query_param("mode", "get_cats"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"categories": ["*", "anime"]})),
            )
            .mount(&sab)
            .await;
        let mut form = upsert_form(None, "Slow SAB");
        form.kind = "sabnzbd".to_string();
        form.url = sab.uri();
        let client_id = save_client(&state, &db, form).await;

        start_up(&state).await;

        let cached = state
            .dc_status_cache
            .lock()
            .unwrap()
            .get(&client_id)
            .cloned();
        assert!(
            cached.is_some_and(|(_, entry)| entry.version.as_deref() == Some("4.5.5")),
            "the pill shows the client as it is now, not as it was in the first second"
        );
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            receiver.received_requests().await.unwrap_or_default().len(),
            0,
            "a client that was only slow to start is not reported"
        );
    }

    /// Save in the edit dialog of a client deleted in another tab is
    /// refused, and leaves the protocol's real default alone.
    #[tokio::test]
    async fn a_save_for_a_client_that_was_deleted_says_so_and_changes_nothing() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let mut real = upsert_form(None, "Real");
        real.is_default = Some("on".to_string());
        settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(real),
        )
        .await;
        let kept = get_default(&db).await.unwrap().expect("a default").id;

        let mut ghost = upsert_form(Some(kept + 100), "Ghost");
        ghost.is_default = Some("on".to_string());
        let resp = settings_download_clients_upsert(
            State(state),
            axum_htmx::HxRequest(false),
            Form(ghost),
        )
        .await;
        let location = extract_location(resp);
        assert!(location.contains("err="), "{location}");
        assert!(location.contains("deleted"), "{location}");
        assert_eq!(list_all(&db).await.unwrap().len(), 1);
        assert_eq!(
            get_default(&db).await.unwrap().map(|row| row.id),
            Some(kept),
            "the default keeps its flag"
        );
    }

    #[tokio::test]
    async fn upsert_insert_persists_row_and_redirects_back() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(upsert_form(None, "Local qBit")),
        )
        .await;
        let location = extract_location(resp);
        assert!(location.contains("tab=downloads"));
        assert!(location.contains("msg="));

        let rows = list_all(&state.db).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Local qBit");
        assert_eq!(rows[0].kind, "qbittorrent");
    }

    #[tokio::test]
    async fn upsert_update_renames_existing_row() {
        let db = in_memory_pool().await;
        let id = crate::models::download_clients::insert(
            &db,
            DownloadClientForm {
                name: "Original",
                kind: "qbittorrent",
                url: "http://localhost:8080",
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
        let state = build_test_app_state(db, None);
        let _ = settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(upsert_form(Some(id), "Renamed")),
        )
        .await;
        let row = get_by_id(&state.db, id).await.unwrap().unwrap();
        assert_eq!(row.name, "Renamed");
    }

    #[tokio::test]
    async fn upsert_rejects_invalid_kind() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let mut form = upsert_form(None, "Bad");
        form.kind = "premiumize".to_string();
        let resp = settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(form),
        )
        .await;
        let location = extract_location(resp);
        assert!(location.contains("err=Invalid+client+kind"));
        assert_eq!(list_all(&state.db).await.unwrap().len(), 0);
    }

    /// Deluge's Label plugin takes `[a-z0-9_-.]` after lower-casing: a
    /// label it refuses is refused at save, a capital letter or a dot is
    /// fine.
    #[tokio::test]
    async fn upsert_refuses_a_deluge_label_deluge_cannot_hold() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let mut form = upsert_form(None, "Deluge");
        form.kind = "deluge".to_string();
        form.label = "My Anime".to_string();
        let resp = settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(form),
        )
        .await;
        let location = extract_location(resp);
        assert!(location.contains("err=Deluge%20label"), "{location}");
        assert_eq!(list_all(&state.db).await.unwrap().len(), 0);

        for (n, label) in ["Anime", "anime.hd"].into_iter().enumerate() {
            let mut form = upsert_form(None, &format!("Deluge {n}"));
            form.kind = "deluge".to_string();
            form.label = label.to_string();
            let resp = settings_download_clients_upsert(
                State(state.clone()),
                axum_htmx::HxRequest(false),
                Form(form),
            )
            .await;
            let location = extract_location(resp);
            assert!(!location.contains("err="), "{label}: {location}");
            assert_eq!(list_all(&state.db).await.unwrap().len(), n + 1);
        }
    }

    #[tokio::test]
    async fn upsert_rejects_blank_name() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(upsert_form(None, "  ")),
        )
        .await;
        assert!(extract_location(resp).contains("err=Name+required"));
    }

    #[tokio::test]
    async fn upsert_rejects_malformed_url() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let mut form = upsert_form(None, "qbit");
        form.url = "not a url".into();
        let resp =
            settings_download_clients_upsert(State(state), axum_htmx::HxRequest(false), Form(form))
                .await;
        assert!(extract_location(resp).contains("err=Invalid+URL+syntax"));
    }

    /// Save and Test both refuse a category qBittorrent would drop.
    #[tokio::test]
    async fn a_category_qbittorrent_drops_is_refused() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        for label in ["Anime/", "/anime", "a//b", "anime\\ryokan", "/"] {
            let mut form = upsert_form(None, "qbit");
            form.label = label.into();
            let resp = settings_download_clients_upsert(
                State(state.clone()),
                axum_htmx::HxRequest(false),
                Form(form),
            )
            .await;
            let location = extract_location(resp);
            assert!(
                location.contains("allow%20this%20category"),
                "{label}: {location}"
            );

            let resp = settings_download_clients_test(
                State(state.clone()),
                Form(DownloadClientTestForm {
                    id: None,
                    kind: "qbittorrent".into(),
                    url: "http://127.0.0.1:9".into(),
                    username: String::new(),
                    password: String::new(),
                    label: label.into(),
                }),
            )
            .await;
            let trigger = resp.headers()["HX-Trigger"].to_str().unwrap();
            assert!(
                trigger.contains("allow this category"),
                "{label}: {trigger}"
            );
        }
        assert!(list_all(&db).await.unwrap().is_empty());

        // Names qBittorrent keeps, and another client's own rules.
        for (kind, label) in [
            ("qbittorrent", ""),
            ("qbittorrent", "tv/anime"),
            ("qbittorrent", "Anime & Co+1#x"),
            ("qbittorrent", "アニメ"),
            ("transmission", "Anime/"),
        ] {
            let mut form = upsert_form(None, "client");
            form.kind = kind.into();
            form.label = label.into();
            let resp = settings_download_clients_upsert(
                State(state.clone()),
                axum_htmx::HxRequest(false),
                Form(form),
            )
            .await;
            let location = extract_location(resp);
            assert!(location.contains("msg="), "{kind} {label}: {location}");
        }
    }

    /// A client saved with such a category before the form refused it: its
    /// card and the log at the start say what the form says, and the
    /// category stays as saved.
    #[tokio::test]
    async fn a_saved_category_qbittorrent_drops_is_on_the_pill_and_in_the_log() {
        use axum::extract::Path;
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        async fn body(resp: Response) -> String {
            let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                .await
                .unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }
        let qbit = MockServer::start().await;
        Mock::given(path("/api/v2/auth/login"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
            .mount(&qbit)
            .await;
        Mock::given(path("/api/v2/app/version"))
            .respond_with(ResponseTemplate::new(200).set_body_string("v5.3.0"))
            .mount(&qbit)
            .await;
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let url = qbit.uri();
        let mut ids = Vec::new();
        for (name, url, label, enabled) in [
            ("saved", url.as_str(), "Anime/", true),
            ("nested", url.as_str(), "tv/anime", true),
            // Nothing listens on port 1.
            ("down", "http://127.0.0.1:1", "/anime", true),
            ("off", url.as_str(), "a//b", false),
        ] {
            let form = DownloadClientForm {
                name,
                kind: "qbittorrent",
                url,
                username: "u",
                password: "p",
                label,
                download_path: "",
                enabled,
                is_default: false,
            };
            ids.push(insert(&db, form).await.unwrap());
        }
        crate::services::download_client::rebuild_clients_cache(&state.download_clients, &db).await;

        start_up(&state).await;

        let warned = "can&#39;t start or end with";
        let section = body(render_section(&state).await).await;
        assert_eq!(section.matches("dc-status-pill-warn").count(), 1);
        assert_eq!(section.matches(warned).count(), 1, "{section}");
        assert_eq!(section.matches("dc-status-pill-ok").count(), 1);
        assert_eq!(section.matches("dc-status-pill-err").count(), 1);

        // The card's own probe, once the cached answer is gone.
        state.dc_status_cache.lock().unwrap().clear();
        let mut pills = Vec::new();
        for id in &ids[..2] {
            let resp = settings_download_clients_status(State(state.clone()), Path(*id)).await;
            pills.push(body(resp).await);
        }
        assert!(
            pills[0].contains("qBittorrent v5.3.0: warning"),
            "{pills:?}"
        );
        assert!(pills[0].contains(warned), "{pills:?}");
        assert!(pills[1].contains("dc-status-pill-ok"), "{pills:?}");

        let logged: Vec<String> = sqlx::query_scalar(
            "SELECT message FROM logs WHERE message LIKE '%allow this category%' ORDER BY id",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert!(logged[0].starts_with("Download client 'saved': qBittorrent doesn't allow"));
        assert!(logged[1].starts_with("Download client 'down': "));
        assert_eq!(
            get_by_id(&db, ids[0]).await.unwrap().unwrap().label,
            "Anime/"
        );
    }

    #[tokio::test]
    async fn upsert_accepts_localhost_without_scheme() {
        // `localhost:8085` must work for every kind: each client's
        // `normalize_base_url()` adds `http://` for a local address.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let mut form = upsert_form(None, "sab");
        form.kind = "sabnzbd".into();
        form.url = "localhost:8085".into();
        let resp =
            settings_download_clients_upsert(State(state), axum_htmx::HxRequest(false), Form(form))
                .await;
        assert!(
            extract_location(resp).contains("msg="),
            "scheme-less localhost URL must be accepted; the client impl normalizes it"
        );
        let rows = list_all(&db).await.unwrap();
        assert_eq!(rows.len(), 1, "row must persist with the user-entered URL");
    }

    #[tokio::test]
    async fn upsert_returns_section_partial_when_htmx() {
        // An htmx create answers with the `#dc-section` partial, new row
        // included, not a 303.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(true),
            Form(upsert_form(None, "Local qBit")),
        )
        .await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains("id=\"dc-section\""), "section root missing");
        assert!(
            html.contains("Local qBit"),
            "freshly-added row should appear in the response: {html}"
        );
    }

    /// A torrent client saved as SABnzbd would be sent its torrent sources'
    /// magnets. The save is refused while a source names it.
    #[tokio::test]
    async fn a_type_change_is_refused_while_a_source_needs_the_old_one() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let _ = settings_download_clients_upsert(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(upsert_form(None, "Seedbox")),
        )
        .await;
        let id: i64 = sqlx::query_scalar("SELECT id FROM download_clients")
            .fetch_one(&db)
            .await
            .unwrap();
        crate::models::config::save_config(&db, &Default::default())
            .await
            .unwrap();
        let sources = [
            (
                "Tracker",
                "INSERT INTO indexers (name, kind, url, download_client_id) \
                 VALUES ('Tracker', 'torznab', 'http://t', ?)",
                "DELETE FROM indexers",
            ),
            (
                "Nyaa",
                "UPDATE config SET nyaa_download_client_id = ?",
                "UPDATE config SET nyaa_download_client_id = NULL",
            ),
            (
                "Feed",
                "INSERT INTO direct_rss_feeds (name, url, detected_protocol, download_client_id) \
                 VALUES ('Feed', 'http://f', 'torrent', ?)",
                "DELETE FROM direct_rss_feeds",
            ),
        ];
        let save_as = async |kind: &str| {
            let mut form = upsert_form(Some(id), "Seedbox");
            form.kind = kind.to_string();
            let resp = settings_download_clients_upsert(
                State(state.clone()),
                axum_htmx::HxRequest(false),
                Form(form),
            )
            .await;
            let kind = get_by_id(&db, id).await.unwrap().unwrap().kind;
            (extract_location(resp), kind)
        };

        for (source, pin, unpin) in sources {
            sqlx::query(pin).bind(id).execute(&db).await.unwrap();
            let (answer, kind) = save_as("sabnzbd").await;
            assert!(answer.contains("err="), "{source}: {answer}");
            assert!(answer.contains(source), "{answer}");
            assert_eq!(kind, "qbittorrent", "{source}: nothing is saved");
            // Another torrent client in its place serves the source as well.
            assert_eq!(save_as("deluge").await.1, "deluge");
            assert_eq!(save_as("qbittorrent").await.1, "qbittorrent");
            sqlx::query(unpin).execute(&db).await.unwrap();
        }
        assert_eq!(save_as("sabnzbd").await.1, "sabnzbd");

        // A row that is mismatched already can be put right.
        sqlx::query(sources[0].1)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(save_as("qbittorrent").await.1, "qbittorrent");
    }

    /// What was sent to the torrent client is not in SABnzbd, whose list
    /// would mark the grab removed.
    #[tokio::test]
    async fn a_type_change_takes_the_clients_id_off_its_grabs() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let id = crate::models::download_clients::insert(
            &db,
            DownloadClientForm {
                name: "Seedbox",
                kind: "qbittorrent",
                url: "http://localhost:8080",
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
        let series = crate::test_support::seed_series(&db, 77, "Show").await;
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let grab =
            crate::test_support::seed_grabbed_torrent(&db, series, hash, "Show - 01", &[1]).await;
        crate::models::grabbed_torrents::set_download_client(&db, grab, Some(id))
            .await
            .unwrap();
        for (kind, stamp) in [("deluge", Some(id)), ("sabnzbd", None)] {
            let mut form = upsert_form(Some(id), "Seedbox");
            form.kind = kind.to_string();
            let _ = settings_download_clients_upsert(
                State(state.clone()),
                axum_htmx::HxRequest(false),
                Form(form),
            )
            .await;
            let row = crate::models::grabbed_torrents::get_by_id(&db, grab)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.download_client_id, stamp, "{kind}");
        }
    }

    #[tokio::test]
    async fn delete_removes_row_and_nulls_indexer_pins() {
        let db = in_memory_pool().await;
        let id = crate::models::download_clients::insert(
            &db,
            DownloadClientForm {
                name: "X",
                kind: "qbittorrent",
                url: "http://x",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        // Pin an indexer to the soon-to-be-deleted client.
        crate::models::indexers::insert(
            &db,
            crate::models::indexers::IndexerForm {
                name: "AB",
                kind: crate::models::indexers::KIND_TORZNAB,
                url: "https://prowlarr.local/1/api",
                api_key: "k",
                priority: 25,
                enabled: true,
                is_private_tracker: true,
                seed_ratio: None,
                seed_time_minutes: None,
                min_seeders: 0,
                request_timeout_secs: None,
                download_client_id: Some(id),
                rss_enabled: false,
                categories: "",
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        let _ = settings_download_clients_delete(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(DownloadClientIdForm { id }),
        )
        .await;
        assert!(get_by_id(&state.db, id).await.unwrap().is_none());
        let pin: Option<i64> =
            sqlx::query_scalar("SELECT download_client_id FROM indexers WHERE name = 'AB'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert!(
            pin.is_none(),
            "indexer pin must be NULLed when client deleted"
        );
    }

    #[tokio::test]
    async fn set_default_promotes_one_row_and_demotes_others() {
        let db = in_memory_pool().await;
        let a = crate::models::download_clients::insert(
            &db,
            DownloadClientForm {
                name: "A",
                kind: "qbittorrent",
                url: "http://a",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        let b = crate::models::download_clients::insert(
            &db,
            DownloadClientForm {
                name: "B",
                kind: "deluge",
                url: "http://b",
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
        let state = build_test_app_state(db, None);
        let _ = settings_download_clients_set_default(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Form(DownloadClientIdForm { id: b }),
        )
        .await;
        let default_row = get_default(&state.db).await.unwrap().unwrap();
        assert_eq!(default_row.id, b);
        let a_row = get_by_id(&state.db, a).await.unwrap().unwrap();
        assert!(!a_row.is_default);
    }
}

#[cfg(test)]
mod write_only_secret_tests {
    //! The saved password never reaches the page, and a blank field
    //! stands for it only while the URL keeps its host
    //! (`handlers::secret_field`).
    use super::*;
    use crate::handlers::secret_field::{CLEAR, KEEP_PLACEHOLDER};
    use crate::test_support::{build_test_app_state, in_memory_pool};

    async fn body(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn upsert(id: i64, url: &str, password: &str) -> DownloadClientUpsertForm {
        DownloadClientUpsertForm {
            id: Some(id),
            name: "qbit".into(),
            kind: "qbittorrent".into(),
            url: url.into(),
            username: "u".into(),
            password: password.into(),
            label: "anime".into(),
            download_path: String::new(),
            enabled: Some("on".into()),
            is_default: Some("on".into()),
            remove_completed: None,
            remove_failed: None,
            remove_misgrabs: None,
        }
    }

    async fn seeded() -> (sqlx::SqlitePool, AppState, i64) {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let id = insert(
            &db,
            DownloadClientForm {
                name: "qbit",
                kind: "qbittorrent",
                url: "http://qbit:8080",
                username: "u",
                password: "dc-secret-123",
                label: "anime",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        (db, state, id)
    }

    #[tokio::test]
    async fn the_edit_form_never_carries_the_saved_password() {
        let (_db, state, id) = seeded().await;
        let page = body(settings_download_clients_edit_form(State(state), Path(id)).await).await;
        assert!(!page.contains("dc-secret-123"), "{page}");
        assert!(page.contains(KEEP_PLACEHOLDER));
    }

    #[tokio::test]
    async fn blank_keeps_the_password_only_for_the_same_host() {
        let (db, state, id) = seeded().await;
        let password = |db: sqlx::SqlitePool| async move {
            get_by_id(&db, id).await.unwrap().unwrap().password
        };
        settings_download_clients_upsert(
            State(state.clone()),
            HxRequest(false),
            Form(upsert(id, "http://qbit:8080/", "")),
        )
        .await;
        assert_eq!(password(db.clone()).await, "dc-secret-123");

        // A new host with a blank password is refused whole.
        settings_download_clients_upsert(
            State(state.clone()),
            HxRequest(false),
            Form(upsert(id, "http://evil.example:8080", "")),
        )
        .await;
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(
            (row.url.as_str(), row.password.as_str()),
            ("http://qbit:8080/", "dc-secret-123")
        );

        settings_download_clients_upsert(
            State(state),
            HxRequest(false),
            Form(upsert(id, "http://qbit:8080", CLEAR)),
        )
        .await;
        assert_eq!(password(db).await, "");
    }

    #[tokio::test]
    async fn test_never_sends_the_saved_password_to_a_new_host() {
        let (_db, state, id) = seeded().await;
        let resp = settings_download_clients_test(
            State(state),
            Form(DownloadClientTestForm {
                id: Some(id),
                kind: "qbittorrent".into(),
                url: "http://evil.example:8080".into(),
                username: "u".into(),
                password: String::new(),
                label: String::new(),
            }),
        )
        .await;
        let trigger = resp
            .headers()
            .get("HX-Trigger")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(trigger.contains("address changed"), "{trigger}");
    }

    /// qBittorrent removing a finished torrent at a seeding limit takes
    /// it before the import sees it. Test connects, and says so.
    #[tokio::test]
    async fn test_warns_when_qbittorrent_removes_torrents_at_a_seeding_limit() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for (action, warns) in [(3, true), (0, false)] {
            let qbit = MockServer::start().await;
            let limits = serde_json::json!({
                "max_ratio_enabled": true, "max_ratio": 0, "max_ratio_act": action
            });
            for (verb, at, answer) in [
                (
                    "POST",
                    "/api/v2/auth/login",
                    ResponseTemplate::new(200).set_body_string("Ok."),
                ),
                (
                    "GET",
                    "/api/v2/app/version",
                    ResponseTemplate::new(200).set_body_string("v5.3.0"),
                ),
                (
                    "GET",
                    "/api/v2/app/preferences",
                    ResponseTemplate::new(200).set_body_json(limits),
                ),
            ] {
                Mock::given(method(verb))
                    .and(path(at))
                    .respond_with(answer)
                    .mount(&qbit)
                    .await;
            }
            let state = build_test_app_state(in_memory_pool().await, None);
            let resp = settings_download_clients_test(
                State(state),
                Form(DownloadClientTestForm {
                    id: None,
                    kind: "qbittorrent".into(),
                    url: qbit.uri(),
                    username: "admin".into(),
                    password: "adminadmin".into(),
                    label: "ryokan".into(),
                }),
            )
            .await;
            let trigger = resp.headers()["HX-Trigger"].to_str().unwrap();
            let result: serde_json::Value = serde_json::from_str(trigger).unwrap();
            let result = &result["ryokan-dc-test-result"];
            let message = result["message"].as_str().unwrap();
            assert_eq!(result["ok"], true);
            assert_eq!(result["warned"], warns);
            assert!(message.starts_with("Connected: v5.3.0"), "{message}");
            assert_eq!(message.contains("seeding limit"), warns, "{message}");
            // The toast's length cap leaves the advice whole.
            assert!(!warns || message.ends_with("instead."), "{message}");
        }
    }

    /// SABnzbd's warnings come inside its version answer.
    #[tokio::test]
    async fn test_says_when_sabnzbd_answered_with_a_warning() {
        use wiremock::matchers::query_param;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        for (retention, warns) in [("all-delete", true), ("all", false)] {
            let sab = MockServer::start().await;
            for (mode, answer) in [
                ("version", serde_json::json!({"version": "5.2.0"})),
                ("queue", serde_json::json!({"queue": {"slots": []}})),
                (
                    "get_cats",
                    serde_json::json!({"categories": ["*", "ryokan"]}),
                ),
                (
                    "get_config",
                    serde_json::json!({"config": {"misc": {"history_retention_option": retention}}}),
                ),
            ] {
                Mock::given(query_param("mode", mode))
                    .respond_with(ResponseTemplate::new(200).set_body_json(answer))
                    .mount(&sab)
                    .await;
            }
            let state = build_test_app_state(in_memory_pool().await, None);
            let resp = settings_download_clients_test(
                State(state),
                Form(DownloadClientTestForm {
                    id: None,
                    kind: "sabnzbd".into(),
                    url: sab.uri(),
                    username: String::new(),
                    password: "key".into(),
                    label: "ryokan".into(),
                }),
            )
            .await;
            let trigger = resp.headers()["HX-Trigger"].to_str().unwrap();
            let result: serde_json::Value = serde_json::from_str(trigger).unwrap();
            let result = &result["ryokan-dc-test-result"];
            assert_eq!(result["ok"], true, "{trigger}");
            assert_eq!(result["warned"], warns, "{trigger}");
        }
    }

    #[tokio::test]
    async fn a_failed_lookup_never_blanks_the_saved_password() {
        // A failed lookup must not read as "no saved row" and wipe it.
        let (db, state, id) = seeded().await;
        // A column only the lookup reads: its SELECT fails, the save's
        // UPDATE would not.
        sqlx::query(
            "ALTER TABLE download_clients RENAME COLUMN remove_failed TO remove_failed_gone",
        )
        .execute(&db)
        .await
        .unwrap();
        let saved = settings_download_clients_upsert(
            State(state.clone()),
            HxRequest(false),
            Form(upsert(id, "http://qbit:8080", "")),
        )
        .await;
        let location = saved
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(
            location.contains("read%20the%20saved%20client"),
            "{location}"
        );
        let test = settings_download_clients_test(
            State(state),
            Form(DownloadClientTestForm {
                id: Some(id),
                kind: "qbittorrent".into(),
                url: "http://qbit:8080".into(),
                username: "u".into(),
                password: String::new(),
                label: String::new(),
            }),
        )
        .await;
        let trigger = test
            .headers()
            .get("HX-Trigger")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(trigger.contains("read the saved client"), "{trigger}");
        let password: String =
            sqlx::query_scalar("SELECT password FROM download_clients WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(password, "dc-secret-123");
    }
}

#[cfg(test)]
mod kind_copy_tests {
    //! The per-kind copy has one home, [`copy_for_kind`]: the form renders
    //! from it, and each Kind option carries its copy for the script.
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    async fn body(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// The `<option ...>` tag for `kind` in a rendered form.
    fn option_tag<'a>(html: &'a str, kind: &str) -> &'a str {
        let start = html
            .find(&format!("<option value=\"{kind}\""))
            .unwrap_or_else(|| panic!("no option for {kind}"));
        let end = html[start..].find('>').unwrap() + start;
        &html[start..=end]
    }

    #[test]
    fn the_dropdown_lists_every_kind_the_handler_accepts() {
        let options = kind_options();
        let values: Vec<&str> = options.iter().map(|o| o.value).collect();
        assert_eq!(
            values,
            [
                KIND_QBITTORRENT,
                KIND_DELUGE,
                KIND_TRANSMISSION,
                KIND_RTORRENT,
                KIND_SABNZBD
            ]
        );
        for option in &options {
            assert!(is_known_kind(option.value));
            // The protocol the Default box follows is the model's own.
            assert_eq!(
                Some(option.protocol),
                crate::models::download_clients::protocol_for_kind(option.value)
            );
        }
    }

    #[tokio::test]
    async fn the_add_form_puts_each_kinds_copy_on_its_option() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let html = body(settings_download_clients_add_form(State(state)).await).await;

        // The form opens as a qBittorrent one.
        assert!(option_tag(&html, "qbittorrent").contains(" selected"));
        assert!(!option_tag(&html, "sabnzbd").contains(" selected"));

        // SABnzbd's option says what the form turns into when picked:
        // an API key shown as typed, no username, the usenet default.
        let sab = option_tag(&html, "sabnzbd");
        let copy = copy_for_kind(KIND_SABNZBD);
        assert!(sab.contains("data-protocol=\"usenet\""), "{sab}");
        assert!(sab.contains("data-password-label=\"API key\""), "{sab}");
        assert!(sab.contains("data-password-type=\"text\""), "{sab}");
        assert!(sab.contains("data-username-visible=\"0\""), "{sab}");
        assert!(
            sab.contains(&format!(
                "data-url-placeholder=\"{}\"",
                copy.url_placeholder
            )),
            "{sab}"
        );

        // Every kind has the full set, so the script never reads a
        // missing attribute as "undefined" into a label.
        for option in kind_options() {
            let tag = option_tag(&html, option.value);
            for attr in [
                "data-protocol=",
                "data-url-placeholder=",
                "data-url-hint=",
                "data-username-visible=",
                "data-username-hint=",
                "data-password-label=",
                "data-password-type=",
                "data-password-hint=",
                "data-label-label=",
                "data-label-hint=",
            ] {
                assert!(tag.contains(attr), "{} lacks {attr}: {tag}", option.value);
            }
        }
    }
}
