//! Settings → Connections → Downloads CRUD handlers (multi-client
//! refactor). Companion module to `models::download_clients`.
//!
//! Surface mirrors the indexers handler shape: form-driven upsert +
//! delete + set-default that redirect back to the Connections tab.
//! A separate JSON test endpoint at `/api/download-clients/test`
//! lets the user verify a configuration before saving without
//! mutating any DB row.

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
    DownloadClientForm, DownloadClientRow, delete, get_by_id, insert, list_all, set_default, update,
};
use crate::models::log::LogCategory;
use crate::services::download_client::{
    DownloadClient, deluge, qbittorrent, rtorrent, sabnzbd, transmission,
};
use crate::services::logger;

/// `kind` discriminators accepted on the form. Mirrors the values
/// `services::download_client::rebuild_clients_cache` dispatches on
/// — keep these strings in sync if a new client is added.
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

/// Pretty-print the wire `kind` discriminator for the per-card badge
/// in `templates/partials/settings/download_clients/list.html`.
/// Public because Askama calls it via the `crate::handlers::...`
/// path from the template.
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

/// Per-kind copy (placeholders, hint text, label names, visibility)
/// for the Add/Edit form body. This is the only copy of it. The form
/// is rendered with the selected kind's values, so the dialog opens
/// in the right shape, and every `<option>` of the Kind dropdown
/// carries its own kind's values as `data-` attributes
/// ([`kind_options`], `partials/settings/download_clients/kind_options.html`),
/// which is what `applyDcKindCopy` in `static/js/settings.js` reads
/// when the user picks another kind. The script used to hold a second
/// copy of this table (`DC_KIND_COPY`) that had to be kept in step
/// with this one by hand.
pub struct DcKindCopy {
    pub url_placeholder: &'static str,
    pub url_hint: &'static str,
    pub username_visible: bool,
    pub username_hint: &'static str,
    pub password_label: &'static str,
    /// HTML `input type` — `password` masks, `text` reveals (used
    /// for SAB API keys where visual verification of the pasted
    /// value is more useful than masking).
    pub password_type: &'static str,
    pub password_hint: &'static str,
    pub label_label: &'static str,
    pub label_hint: &'static str,
}

pub fn copy_for_kind(kind: &str) -> DcKindCopy {
    // A line under a field says what its name and the field itself do
    // not: where to find a key, what a blank means. Most fields need
    // none. What a client does with the label, from each client's
    // module: qBittorrent and SABnzbd add under the category and list
    // by it, and list everything when it is blank; Deluge, Transmission
    // and rTorrent use "ryokan" for a blank one.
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

/// One entry of the form's Kind dropdown: the kind, its name in the
/// list, its protocol, and the copy the form shows while it is picked.
pub struct DcKindOption {
    pub value: &'static str,
    pub label: &'static str,
    /// "torrent" or "usenet": which per-protocol default the Default
    /// box follows when the kind changes.
    pub protocol: &'static str,
    pub copy: DcKindCopy,
}

/// The Kind dropdown, in the order it is shown. Called from the
/// template (`crate::handlers::...` path), like [`copy_for_kind`].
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

/// Section partial — the entire card list + add slot wrapped in
/// `#dc-section`. Every successful HTMX action (upsert / delete /
/// set-default) returns this so a single swap re-renders the
/// whole tab body without a page reload.
#[derive(Template)]
#[template(path = "partials/settings/download_clients/list.html")]
struct DownloadClientsListPartial {
    rows: Vec<DownloadClientRow>,
    // Per-protocol "first client" flags consumed by the inline
    // include of `add_form_body.html` at the bottom of `list.html`
    // (the section partial pre-renders the Add form body so the
    // modal opens fast on first click). Same data the GET-only
    // `DownloadClientAddFormPartial` carries; populated from the
    // section's `rows` so a fresh install pre-checks Default on
    // both protocols.
    first_torrent_client: bool,
    first_usenet_client: bool,
    /// Per-row cached probe status, keyed by `download_clients.id`.
    /// Populated from `AppState.dc_status_cache` for entries fresh
    /// within `DC_STATUS_CACHE_TTL`. When the row's id is present
    /// here, the template renders the full pill server-side (same
    /// shape as `partials/settings/download_clients/status_pill.html`)
    /// instead of emitting the `hx-trigger="load"` placeholder. When
    /// absent (cold cache, expired entry), the placeholder + JS-driven
    /// probe runs as before.
    cached_status: std::collections::HashMap<i64, crate::DcStatusEntry>,
}

impl DownloadClientsListPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Edit form body — the inner content of the shared modal when
/// the user is editing an existing row. Returned by `GET
/// /settings/download-clients/{id}/edit-form`; swapped into
/// `#dc-modal-body` (innerHTML) when the user clicks a card. The
/// surrounding modal-backdrop / modal-header come from the
/// section partial; this is just the form.
#[derive(Template)]
#[template(path = "partials/settings/download_clients/edit_form_body.html")]
struct DownloadClientEditFormPartial {
    row: DownloadClientRow,
    /// Same per-protocol "first client" flags as the Add partial.
    /// Used by the Default-checkbox initial-render condition AND by
    /// the JS kind-relabel helper after a kind change. Computed
    /// from the current DB state (including this row's contribution
    /// — if this row IS the default torrent, `first_torrent_client`
    /// resolves to false, and the template-side condition
    /// `row.is_default || first_<protocol>_client` lands on
    /// row.is_default for the checked state).
    first_torrent_client: bool,
    first_usenet_client: bool,
}

impl DownloadClientEditFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Inline error blurb rendered into `#dc-modal-body` when the edit
/// form fetch fails (404 stale-id, 500 DB error). Returns 200 + an
/// error partial INSTEAD of the prior 4xx/5xx because htmx 2.x's
/// default error policy skips the swap on non-200, leaving the
/// modal body showing the previous form while the modal title says
/// "Editing FooClient" — silent breakage.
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

/// Add form body — symmetric with the edit form but for fresh
/// inserts. Returned by `GET /api/download-clients/add-form`;
/// swapped into `#dc-modal-body` when the user clicks the "+
/// Add download client" tile.
///
/// `first_torrent_client` / `first_usenet_client` drive the
/// auto-check on the "Default client" checkbox. Per-protocol so the
/// first SAB added gets default-checked even when a torrent default
/// already exists (and vice versa) — without this, a user adding
/// SAB after qBit would end up with no usenet default until they
/// manually clicked Set Default. The kind-relabel JS in
/// `static/js/settings.js` reads both flags via data attributes on
/// the form and toggles the checkbox state when the user flips the
/// kind dropdown.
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

/// Status pill — probed live via the cached client's `test()`. Lives
/// on each card and loads via `hx-trigger="load"`. Always 200 so
/// HTMX swaps the pill in even on error (the failure pill carries
/// the error message in its title attribute).
#[derive(Template)]
#[template(path = "partials/settings/download_clients/status_pill.html")]
struct DownloadClientStatusPillPartial {
    /// `Some(version)` on success — combined with `kind_label`
    /// to render "qBittorrent 5.1.4". `None` on error.
    version: Option<String>,
    /// Tooltip on failure (`title=`); ignored on success.
    error: String,
    /// Pre-formatted kind label so the template doesn't need
    /// to call the helper itself.
    kind_label: &'static str,
}

impl DownloadClientStatusPillPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Helper — load the current rows and render the section partial.
/// Used by the success path of every state-changing endpoint plus
/// the `/api/download-clients/section` cancel-edit refresh route.
async fn render_section(state: &AppState) -> Response {
    let rows = list_all(&state.db).await.unwrap_or_default();
    use crate::models::download_clients::protocol_for_kind;
    let first_torrent_client = !rows
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("torrent"));
    let first_usenet_client = !rows
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("usenet"));
    // Snapshot fresh entries from the per-process cache so the
    // template can render the probed pill server-side and skip the
    // hx-trigger="load" placeholder for those cards. Stale entries
    // (older than DC_STATUS_CACHE_TTL) and disabled rows fall through
    // to the placeholder path. The lock window is tiny — a single
    // lookup per row, no async work — so a std Mutex is fine.
    let cached_status = snapshot_fresh_dc_status(&state.dc_status_cache);
    DownloadClientsListPartial {
        rows,
        first_torrent_client,
        first_usenet_client,
        cached_status,
    }
    .into_html_ok()
}

/// Pre-warm the DC status cache at server startup so the first-paint
/// of Settings → Connections doesn't flash through the "Probing…"
/// placeholder. Probes every client in the active pool in parallel
/// (one tokio task per client) and writes results into the cache.
/// Failures are captured as "Unreachable" entries; the cache reflects
/// current reality and the user sees a stable pill on first visit
/// either way.
///
/// Called once from `main.rs` after `rebuild_clients_cache` populates
/// the pool. Runs in the background so a slow probe (e.g. SAB on a
/// tarpitting tracker) can't delay the listener bind.
///
/// **A client that does not answer is asked once more when the startup
/// grace is over** (`notifications::DC_UNREACHABLE_STARTUP_GRACE_SECS`),
/// and reported then if it is still down. The first probe runs within a
/// second of the start, when a client started alongside Ryokan is not
/// listening yet: its failure is not reported, and the second answer
/// replaces it in the cache, so the pill does not say "Unreachable" for
/// ten minutes about a client that came up seconds later.
pub async fn prewarm_dc_status_cache(state: &AppState) {
    let pool = state.download_clients.read().await.clone();
    let all: Vec<i64> = pool.clients.keys().copied().collect();
    drop(pool);
    let down = probe_into_status_cache(state, &all).await;
    if down.is_empty() {
        return;
    }
    // Past the grace already (never at a real start): the failures
    // above were reported as they came.
    let Some(wait) = crate::services::notifications::dc_unreachable_grace_left(state) else {
        return;
    };
    tokio::time::sleep(wait).await;
    probe_into_status_cache(state, &down).await;
}

/// Probe these clients, as the pool holds them now, store each answer
/// in the status cache and report each failure ("Download client
/// unreachable": once an hour for each client, and not inside the
/// startup grace). Returns the ids that did not answer.
///
/// The status pill answers from this cache for its whole TTL, so
/// without the report a client that was down when Ryokan started was
/// never reported at all.
async fn probe_into_status_cache(state: &AppState, ids: &[i64]) -> Vec<i64> {
    let pool = state.download_clients.read().await.clone();
    let probes: Vec<_> = ids
        .iter()
        .filter_map(|id| pool.clients.get(id).map(|client| (*id, client.clone())))
        .map(|(id, client)| async move { (id, client.test().await) })
        .collect();
    drop(pool);
    let results = futures_util::future::join_all(probes).await;
    let mut down = Vec::new();
    for (id, res) in &results {
        let Err(reason) = res else { continue };
        down.push(*id);
        if let Ok(Some(row)) = get_by_id(&state.db, *id).await {
            crate::services::notifications::emit_download_client_unreachable(
                state, *id, &row.kind, reason,
            )
            .await;
        }
    }
    let mut guard = state.dc_status_cache.lock().unwrap();
    let now = std::time::Instant::now();
    for (id, res) in results {
        let entry = match res {
            Ok(version) => crate::DcStatusEntry {
                version: Some(version),
                error: String::new(),
            },
            Err(e) => crate::DcStatusEntry {
                version: None,
                error: e,
            },
        };
        guard.insert(id, (now, entry));
    }
    down
}

/// Walk the DC status cache and return only the entries still within
/// TTL. Stale entries get evicted on the same pass so the map can't
/// grow unboundedly across hours of use without a server restart
/// (the entries themselves are small but a never-evicting cache is a
/// latent leak). `pub(super)` so the parent settings module's full-
/// page render path can read the same cache for its inline include
/// of `download_clients/list.html`.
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

/// Form payload for create/update. `id == None` creates a new row;
/// `Some(n)` updates row `n`. Empty / unsanitized strings — the
/// model layer trims and trims_end_matches('/') the URL +
/// download_path before persisting.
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
    /// Label / category — qBit category, Deluge label, etc.
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub download_path: String,
    /// Checkbox semantics: only POSTed when checked.
    pub enabled: Option<String>,
    pub is_default: Option<String>,
    /// Issue #228: remove imported downloads from this client once they
    /// have finished seeding (usenet: right after import).
    #[serde(default)]
    pub remove_completed: Option<String>,
    /// Remove a download the client reported as failed, files
    /// included, before searching again (Sonarr's "Remove Failed
    /// Downloads"). Default on.
    #[serde(default)]
    pub remove_failed: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct DownloadClientIdForm {
    pub id: i64,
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
    // Validation errors route through `htmx_aware_redirect`: HTMX
    // callers get `HX-Redirect: /settings?tab=downloads&err=...` so
    // htmx triggers a real client-side navigation; non-HTMX callers
    // get a standard 303. The pre-Phase-A comment claiming "htmx
    // skips the swap on 4xx so a 303 works" was wrong post-boost —
    // boost intercepts every form-POST, follows the 3xx via fetch,
    // and inline-swaps the destination's HTML into the form's
    // target. The HX-Redirect header is the correct shape.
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
    // Permissive parse — each client impl normalizes the URL itself
    // (prepending `http://` for scheme-less local addresses), so we
    // only reject inputs the url crate can't make sense of at all.
    if reqwest::Url::parse(url).is_err() && reqwest::Url::parse(&format!("http://{url}")).is_err() {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            "/settings?tab=downloads&err=Invalid+URL+syntax",
        );
    }

    // The password field is write-only (`handlers::secret_field`). A
    // failed lookup is an error, not "no saved row": read as none, a
    // blank field resolved to an empty password and the save wiped it.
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
    // An edit of a row that is gone (deleted in another tab) is refused
    // in words. It used to answer as a save with nothing written.
    if form.id.is_some() && stored.is_none() {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            "/settings?tab=downloads&err=This+client+was+deleted.+Nothing+was+saved.",
        );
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
                // The column defaults to on, so a lost "off" is the
                // destructive direction; say so rather than swallow it.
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
            // Wipe the status cache so a freshly-edited row re-probes
            // on its next render rather than showing a stale "ok" pill
            // against the old credentials for up to DC_STATUS_CACHE_TTL.
            state.dc_status_cache.lock().unwrap().clear();
            if is_htmx {
                // Re-render the whole section in one swap — picks up
                // the new card, the moved "default" badge if the user
                // flipped that flag, and a refreshed "+ Add" button
                // (since the section partial re-emits the slot).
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
            // Wipe the status cache so a freshly-edited row re-probes
            // on its next render rather than showing a stale "ok" pill
            // against the old credentials for up to DC_STATUS_CACHE_TTL.
            state.dc_status_cache.lock().unwrap().clear();
            crate::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
            // HTMX redesign (#129 follow-up) — re-render the whole
            // section so the "+ Add" button + empty-state CTA both
            // surface correctly when the table goes from N to 0.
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
            // Wipe the status cache so a freshly-edited row re-probes
            // on its next render rather than showing a stale "ok" pill
            // against the old credentials for up to DC_STATUS_CACHE_TTL.
            state.dc_status_cache.lock().unwrap().clear();
            if is_htmx {
                // Section re-render so the "default" badge moves
                // between cards in one swap. Per-card swap would
                // require an OOB pair (clear old, set new) and
                // get fragile fast.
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

/// Form payload for the inline "Test connection" button on the
/// Connections → Downloads add/edit form. Doesn't touch the DB.
/// `#[serde(default)]` on every field — the surrounding upsert form
/// has more inputs than this endpoint cares about (id, name,
/// is_default, enabled, …) and `hx-include="closest form"` will pull
/// all of them. Serde drops unknown fields by default, so the extras
/// are silently ignored.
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
        KIND_DELUGE => {
            std::sync::Arc::new(deluge::DelugeClient::new(url, &password, form.label.trim()))
        }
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
        Ok(version) => test_result_response(true, &format!("Connected: {version}")),
        Err(err) => test_result_response(false, &err),
    }
}

/// Build the HTMX response for a Test-connection probe. Empty body
/// (the button has no hx-swap target now), `HX-Trigger` header carries
/// the result so the body-level listener in `static/js/settings.js`
/// fires a toast. This replaces the previous inline-span swap shape
/// — the inline span lived between the Test button and Cancel/Save
/// in the modal footer and grew its height by one line whenever a
/// long error came back, jittering the button row. Toasts surface
/// at the top of the viewport regardless of result length.
fn test_result_response(ok: bool, message: &str) -> Response {
    let payload = serde_json::json!({
        "ryokan-dc-test-result": {
            "ok": ok,
            "message": crate::handlers::responses::trigger_message(message),
        }
    });
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::OK;
    // The message is a client's or an indexer's own text (an error, a
    // release title), so it is escaped to ASCII for the header.
    resp.headers_mut().insert(
        "HX-Trigger",
        crate::handlers::responses::hx_trigger_value(&payload),
    );
    resp
}

// ── HTMX partial-fragment endpoints (Phase 7 follow-up) ────────────
//
// The Settings → Download Clients tab is rendered through three
// partials: `list.html` (the whole section, swapped on every state-
// changing action), `edit_form.html` (one card swapped in place
// when the user clicks Edit), and `add_form.html` (the slot
// expansion when the user clicks "+ Add"). These read-only
// endpoints surface those partials so HTMX can swap them in without
// a full page reload.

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
            // Same per-protocol "first client" probe the Add form
            // does, scoped to ALL rows (including this one). The
            // template's checkbox condition is
            // `row.is_default || first_<protocol>_client`, so when
            // this row IS the default the first-flag resolves to
            // false and the row's own state takes precedence; when
            // this row isn't the default but no other row of the
            // same protocol is, the first-flag flips on and the
            // checkbox auto-checks.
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
    // Per-protocol "no current default" probe — auto-checks Default
    // when no row of this protocol is marked is_default, so adding
    // SAB when no usenet default exists picks it up automatically
    // (and same for the first torrent client). Semantic-mirror with
    // the Edit partial so behavior is identical across the two
    // forms. DB-error fallback is false-on-both so a transient sqlx
    // hiccup doesn't silently steal an existing default's flag.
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
    // Look up the kind label first so even the "not in pool" path
    // can still say "qBittorrent" instead of "Unknown" — disabled
    // rows render with the right kind even though no probe runs.
    let row = get_by_id(&state.db, id).await.ok().flatten();
    let kind_label = row
        .as_ref()
        .map(|r| kind_label(&r.kind))
        .unwrap_or("Client");

    // Cache hit (entry within DC_STATUS_CACHE_TTL) → return the
    // cached pill without re-probing. Lets the placeholder swap
    // resolve in microseconds rather than the 50-500ms+ the
    // network probe takes, which is what the user perceived as
    // flashing on every boost-nav into Settings → Connections.
    // The render_section path also reads this cache and skips the
    // placeholder entirely; this branch handles cards whose
    // initial render predated the cache (cold first paint) or whose
    // cache entry expired between the placeholder render and the
    // hx-trigger="load" fire.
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
        // Drop expired entry on the way through so the lookup-then-
        // probe path doesn't leave a dead row behind.
        guard.remove(&id);
    }

    // Pull the cached `Arc<dyn DownloadClient>` out of the pool
    // under the read lock and clone it; release the lock before
    // running the network probe so a slow client can't stall a
    // sibling card's render. Pool is rebuilt on every CRUD so a
    // freshly-edited row's probe runs against the new credentials
    // without a process restart.
    let pool = state.download_clients.read().await.clone();
    let client = pool.clients.get(&id).cloned();
    drop(pool);

    let (version, error) = match client {
        Some(c) => match c.test().await {
            Ok(v) => (Some(v), String::new()),
            Err(e) => {
                // Opportunistic DownloadClientUnreachable notification
                // with per-id 1h dedup. Per-row `kind` is the wire
                // discriminator we already resolved at the top of the
                // handler; pass it through to the event payload so a
                // user with multiple qBit instances can correlate the
                // ping. The "Client not in active pool" arm below is
                // a configuration state, not a reachability failure,
                // so it deliberately doesn't fire.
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

    // Write the result back into the cache so render_section
    // (and the next probe within TTL) skip the network round-trip.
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
        // A client's own words (a version line, an error naming a
        // path) went into the header as raw UTF-8, which the browser
        // read as Latin-1, and under `http` 1.6 the header fell back
        // to a bare event name with no message at all.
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
        // Deluge, Transmission and rTorrent put a refused answer's
        // whole body into the error. Behind a proxy a header that large
        // turned the Test into a 502.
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

    /// A state whose startup grace for "Download client unreachable"
    /// has this long left. `build_test_app_state` pins the start to
    /// 2024, long past any grace.
    fn state_with_grace_left(db: sqlx::SqlitePool, left_ms: i64) -> AppState {
        use crate::services::notifications::DC_UNREACHABLE_STARTUP_GRACE_SECS;
        let mut state = build_test_app_state(db, None);
        state.start_time = crate::services::datetime::now()
            - time::SignedDuration::seconds(DC_UNREACHABLE_STARTUP_GRACE_SECS)
            + time::SignedDuration::milliseconds(left_ms);
        state
    }

    /// "Download client unreachable" was sent only by the status pill's
    /// own probe. The probe at startup stored its failure without a
    /// word, and the pill then answered from that for ten minutes, so a
    /// client that was down when Ryokan started was never reported.
    #[tokio::test]
    async fn the_startup_probe_reports_a_client_that_does_not_answer() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let receiver = unreachable_receiver(&state, &db).await;
        // Nothing listens on port 1.
        let mut form = upsert_form(None, "Down qBit");
        form.url = "http://127.0.0.1:1".to_string();
        let client_id = save_client(&state, &db, form).await;

        prewarm_dc_status_cache(&state).await;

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

    /// Ryokan and its download client usually start together, and the
    /// probe runs within a second of the start: every start of a
    /// compose stack sent "Download client unreachable" for a client
    /// that was listening a few seconds later. Inside the startup grace
    /// a failed probe is not reported; a client still down when the
    /// grace ends is, by the probe's second try.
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
            async move { prewarm_dc_status_cache(&state).await }
        });
        // The first try has failed and is what the pill shows, and
        // nothing has been sent.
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

    /// The other half: the client that was only slow to start. Its
    /// second answer replaces the first in the cache, and nothing is
    /// sent.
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

        prewarm_dc_status_cache(&state).await;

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

    /// o17: Save in the edit dialog of a client that was deleted in
    /// another tab answered as a save, and cleared the default flag of
    /// the protocol's real default on the way.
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

    #[tokio::test]
    async fn upsert_accepts_localhost_without_scheme() {
        // The picker's UX promise: typing `localhost:8085` works for
        // every client kind. Each impl's `normalize_base_url()`
        // prepends `http://` for local addresses; SAB used to be the
        // outlier (no normalize), which surfaced as "builder error
        // for url" at probe time. Pin the permissive shape so a
        // future stricter validator can't break the consistent UX.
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
        // HTMX-driven create: response body is the `#dc-section`
        // partial rendered with the new row included, not a 303.
        // This keeps the inline add slot working without a full
        // page reload.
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

    #[tokio::test]
    async fn a_failed_lookup_never_blanks_the_saved_password() {
        // The lookup error read as "no saved row", so a blank field
        // resolved to an empty password and the save wrote it.
        let (db, state, id) = seeded().await;
        // A column only the lookup reads: its SELECT fails, the UPDATE
        // the save runs would not.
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
    //! The per-kind copy has one home, [`copy_for_kind`]. The form is
    //! rendered from it for the selected kind, and every option of
    //! the Kind dropdown carries its kind's copy for the script to
    //! read when the user picks another kind.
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
