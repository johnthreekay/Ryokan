//! Settings → Indexers handlers: torznab/newznab rows (upsert, delete,
//! Test), the built-in Nyaa card, and the modal partials.

use askama::Template;
use axum::{
    Form, Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;

use crate::AppState;
use crate::models::config;
use crate::models::download_clients::DownloadClientRow;
use crate::models::indexers::{
    Indexer, IndexerForm, KIND_NEWZNAB, KIND_TORZNAB, delete, insert, list_all, update,
};
use crate::models::log::LogCategory;
use crate::services::indexer_catalog::{SEEDED, SeededIndexer, find_seed};
use crate::services::logger;

/// Per-kind API key hint and URL placeholder, rendered server-side so the
/// form opens with the right copy. These are the only copy: each Kind
/// `<option>` carries its pair as `data-` attributes ([`kind_options`])
/// for `applyIndexerKindCopy` in `static/js/settings.js` to read on a
/// change. Don't copy them into JS.
pub const TORZNAB_API_KEY_HINT: &str =
    "In Prowlarr under Settings \u{2192} General, or on Jackett's dashboard.";
pub const NEWZNAB_API_KEY_HINT: &str = "In Prowlarr under Settings \u{2192} General, or from the indexer's own site when this is its address.";

/// The API key hint for a kind; torznab's for an unknown one.
pub fn api_key_hint_for_kind(kind: &str) -> &'static str {
    match kind {
        KIND_NEWZNAB => NEWZNAB_API_KEY_HINT,
        _ => TORZNAB_API_KEY_HINT,
    }
}

/// The URL placeholder for a kind.
pub fn url_placeholder_for_kind(kind: &str) -> &'static str {
    match kind {
        KIND_NEWZNAB => "https://nzb.indexer.example/api",
        _ => "https://prowlarr.local/{N}/api",
    }
}

/// One entry of the form's Kind dropdown, with the copy the form shows
/// while it is picked.
pub struct IndexerKindOption {
    pub value: &'static str,
    /// The type's name in the list.
    pub label: &'static str,
    pub api_key_hint: &'static str,
    pub url_placeholder: &'static str,
}

/// The Kind dropdown, in display order. Called from the template.
pub fn kind_options() -> [IndexerKindOption; 2] {
    [(KIND_TORZNAB, "Torznab"), (KIND_NEWZNAB, "Newznab")].map(|(value, label)| IndexerKindOption {
        value,
        label,
        api_key_hint: api_key_hint_for_kind(value),
        url_placeholder: url_placeholder_for_kind(value),
    })
}

/// The whole Indexers section (catalog, cards, shared modal), which every
/// successful upsert and delete returns for one swap.
#[derive(Template)]
#[template(path = "partials/settings/indexers/list.html")]
struct IndexerSectionPartial {
    indexers: Vec<Indexer>,
    download_clients: Vec<DownloadClientRow>,
    indexer_catalog: &'static [SeededIndexer],
    /// The built-in Nyaa card reads its fields off the config row; Nyaa is
    /// not an `indexers` row.
    config: config::Config,
}

impl IndexerSectionPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// The Edit form body, swapped into `#indexer-modal-body`.
#[derive(Template)]
#[template(path = "partials/settings/indexers/edit_form_body.html")]
struct IndexerEditFormPartial {
    row: Indexer,
    /// The cached caps' categories, shown as chips the user can click.
    reported_categories: Vec<crate::services::indexers::ReportedCategory>,
    download_clients: Vec<DownloadClientRow>,
}

impl IndexerEditFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Error blurb for `#indexer-modal-body` when the edit form can't load.
/// A 200, like `download_clients::ModalErrorPartial`, because htmx skips
/// the swap on an error status.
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

/// The Add form body for `GET /settings/indexers/add-form?template=<slug>`.
/// No seed (no template, or an unknown slug) is a blank form.
#[derive(Template)]
#[template(path = "partials/settings/indexers/add_form_body.html")]
struct IndexerAddFormPartial {
    seed: Option<&'static SeededIndexer>,
    download_clients: Vec<DownloadClientRow>,
}

impl IndexerAddFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Load the rows and download clients and render the section partial.
async fn render_section(state: &AppState) -> Response {
    let indexers = list_all(&state.db).await.unwrap_or_default();
    let download_clients = crate::models::download_clients::list_all(&state.db)
        .await
        .unwrap_or_default();
    let config = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    IndexerSectionPartial {
        indexers,
        download_clients,
        indexer_catalog: SEEDED,
        config,
    }
    .into_html_ok()
}

// ── The built-in Nyaa card ──────────────────────────────────────────
//
// Nyaa is never an `indexers` row: the `Indexer` trait is for torznab /
// newznab, and the source classifier reads Nyaa's description body
// directly. Its settings live on `config`. This endpoint is the only
// writer of those seven columns; every tab form preserves them
// (`settings_submit`, `settings_general_submit`,
// `settings_quality_submit`), so a General save can't clobber a Nyaa
// change made a moment earlier.

/// Modal body for the built-in Nyaa card.
#[derive(Template)]
#[template(path = "partials/settings/indexers/nyaa_form_body.html")]
struct NyaaFormPartial {
    config: config::Config,
    download_clients: Vec<DownloadClientRow>,
}

impl NyaaFormPartial {
    fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// The Nyaa card's form. Checkboxes post only when checked, so every
/// field is optional.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct NyaaSettingsForm {
    /// The built-in search as a whole.
    #[serde(default)]
    pub enabled: Option<String>,
    /// Poll the Nyaa anime feed on every RSS sync.
    #[serde(default)]
    pub rss_enabled: Option<String>,
    /// `english` (Nyaa's English-translated category) or `all` (every
    /// anime category). Anything else reads as `english`.
    #[serde(default)]
    pub categories: Option<String>,
    /// Skip Japanese, Chinese and Korean titles in automatic searches of the
    /// English-translated category.
    #[serde(default)]
    pub skip_native_script_queries: Option<String>,
    /// Torrent client that receives Nyaa grabs. Empty = the default.
    #[serde(default)]
    pub download_client_id: Option<String>,
    /// Only take releases from this Nyaa account. Empty = any.
    #[serde(default)]
    pub default_restrict_to_uploader: Option<String>,
}

#[utoipa::path(
    get,
    path = "/settings/indexers/nyaa/edit-form",
    tag = "Settings",
    summary = "Render the edit form body for the built-in Nyaa card",
    description = "Returns the nyaa_form_body.html fragment, prefilled from the config row, swapped into the shared indexer modal body when the user clicks the Nyaa card on the Indexers tab.",
    responses(
        (status = 200, description = "HTML fragment"),
    ),
)]
pub async fn settings_indexers_nyaa_form(State(state): State<AppState>) -> Response {
    let config = match config::get_config(&state.db).await {
        Ok(cfg) => cfg.unwrap_or_default(),
        Err(e) => {
            return ModalErrorPartial {
                message: format!("Failed to load settings: {e}"),
            }
            .into_html_ok();
        }
    };
    let download_clients = crate::models::download_clients::list_all(&state.db)
        .await
        .unwrap_or_default();
    NyaaFormPartial {
        config,
        download_clients,
    }
    .into_html_ok()
}

#[utoipa::path(
    post,
    path = "/settings/indexers/nyaa",
    tag = "Settings",
    summary = "Save the built-in Nyaa card",
    description = "Writes the Nyaa-only settings (`nyaa_enabled`, the Nyaa RSS toggle, the category choice, the native-script title skip, the download client pin, and the default uploader restriction) in one place. A usenet client pin is refused: Nyaa returns torrents. HTMX callers get the re-rendered Indexers section; others are redirected back to the tab.",
    responses(
        (status = 200, description = "Re-rendered Indexers section (HTMX)"),
        (status = 303, description = "Redirect back to the Indexers tab"),
    ),
)]
pub async fn settings_indexers_nyaa_save(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<NyaaSettingsForm>,
) -> Response {
    let pin: Option<i64> = form
        .download_client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<i64>().ok());
    // Nyaa grabs are torrents: a usenet pin would fail at the client, so
    // refuse it. A DB error fails closed; a client deleted since page load
    // is allowed (the pin falls back to the default at grab time).
    if let Some(client_id) = pin {
        let row = match crate::models::download_clients::get_by_id(&state.db, client_id).await {
            Ok(row) => row,
            Err(e) => {
                let msg = urlencoding::encode(&format!(
                    "Couldn't verify the download client (DB error: {e}); please retry."
                ))
                .into_owned();
                return error_redirect(is_htmx, &msg);
            }
        };
        if let Some(row) = row
            && let Some(client_proto) =
                crate::services::download_client::protocol_for_client_kind(&row.kind)
            && client_proto != "torrent"
        {
            let msg = urlencoding::encode(&format!(
                "Can't send Nyaa grabs to a {} client (Nyaa returns torrents; {} accepts {client_proto})",
                row.kind, row.kind
            ))
            .into_owned();
            return error_redirect(is_htmx, &msg);
        }
    }

    // Under the tab forms' lock, so a General save in flight can't write
    // back values it read before this one.
    let _guard = super::CONFIG_WRITE_LOCK.lock().await;
    let mut cfg = match config::get_config(&state.db).await {
        Ok(cfg) => cfg.unwrap_or_default(),
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Nyaa settings save failed",
                &e.to_string(),
            )
            .await;
            return error_redirect(is_htmx, "Save+failed");
        }
    };
    let rss_on = form.rss_enabled.is_some();
    cfg.nyaa_enabled = form.enabled.is_some();
    cfg.rss_enabled = rss_on;
    cfg.disable_nyaa_rss = !rss_on;
    cfg.allow_non_english = form.categories.as_deref() == Some("all");
    cfg.skip_native_script_queries = form.skip_native_script_queries.is_some();
    cfg.nyaa_download_client_id = pin;
    cfg.default_restrict_to_uploader = form
        .default_restrict_to_uploader
        .unwrap_or_default()
        .trim()
        .to_string();
    // `save_config` deliberately leaves `nyaa_download_client_id` alone
    // (it has one dedicated writer), so the pin is written here, still
    // under the lock.
    let saved = match config::save_config(&state.db, &cfg).await {
        Ok(()) => sqlx::query("UPDATE config SET nyaa_download_client_id = ? WHERE id = 1")
            .bind(pin)
            .execute(&state.db)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    match saved {
        Ok(()) => {
            logger::info(
                &state.db,
                LogCategory::System,
                "Nyaa settings updated",
                &format!(
                    "enabled={}, rss={}, categories={}, skip_native_titles={}, download_client_id={pin:?}, uploader={:?}",
                    cfg.nyaa_enabled,
                    rss_on,
                    if cfg.allow_non_english {
                        "all"
                    } else {
                        "english"
                    },
                    cfg.skip_native_script_queries,
                    cfg.default_restrict_to_uploader
                ),
            )
            .await;
            drop(_guard);
            if is_htmx {
                render_section(&state).await
            } else {
                crate::handlers::responses::htmx_aware_redirect(
                    is_htmx,
                    "/settings?tab=indexers&msg=Nyaa+settings+saved",
                )
            }
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Nyaa settings save failed",
                &e,
            )
            .await;
            error_redirect(is_htmx, "Save+failed")
        }
    }
}

/// Create (`id` None) or update.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct IndexerUpsertForm {
    pub id: Option<i64>,
    pub name: String,
    pub kind: String,
    pub url: String,
    pub api_key: String,
    /// Sonarr's priority, 1 to 50. Empty or out of range is 25.
    pub priority: Option<String>,
    /// A checkbox: present means true.
    pub enabled: Option<String>,
    pub is_private_tracker: Option<String>,
    /// Empty means the default seed rules.
    pub seed_ratio: Option<String>,
    pub seed_time_minutes: Option<String>,
    pub min_seeders: Option<String>,
    pub request_timeout_secs: Option<String>,
    /// The download client this indexer routes to. Empty means the default
    /// client at grab time.
    pub download_client_id: Option<String>,
    /// Comma-separated torznab category ids; blank means automatic.
    #[serde(default)]
    pub categories: Option<String>,
    /// Include this indexer in RSS sync. A checkbox.
    pub rss_enabled: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct IndexerDeleteForm {
    pub id: i64,
}

#[utoipa::path(
    post,
    path = "/settings/indexers/upsert",
    tag = "Settings",
    summary = "Create or update an indexer",
    description = "Form-driven upsert for the Settings → Indexers tab. Creates a new row when `id` is omitted; updates the row identified by `id` otherwise. Validates kind ∈ {torznab, newznab}, priority ∈ [1, 50], min_seeders ≥ 0. Out-of-range numerics coerce to safe defaults rather than rejecting the submission. Redirects back to the indexers tab.",
    responses(
        (status = 303, description = "Redirect back to the indexers tab"),
    ),
)]
pub async fn settings_indexers_upsert(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<IndexerUpsertForm>,
) -> Response {
    let name = form.name.trim();
    if name.is_empty() {
        return error_redirect(is_htmx, "Name+required");
    }
    let kind = match form.kind.as_str() {
        KIND_TORZNAB | KIND_NEWZNAB => form.kind.as_str(),
        _ => {
            return error_redirect(is_htmx, "Invalid+kind");
        }
    };
    let url = form.url.trim();
    if url.is_empty() {
        return error_redirect(is_htmx, "URL+required");
    }
    // Catch a malformed URL at save time, with the parser the client uses,
    // rather than at the next search.
    if reqwest::Url::parse(url).is_err() {
        return error_redirect(is_htmx, "Invalid+URL+syntax");
    }
    let priority = parse_priority(&form.priority);
    let min_seeders = parse_optional_i32(&form.min_seeders, 1).max(0);
    let request_timeout_secs = parse_optional_secs(&form.request_timeout_secs);
    // The API key is write-only (`handlers::secret_field`). A failed lookup
    // is an error, not "no saved row", or a blank field would wipe the key.
    let stored = match form.id {
        Some(id) => match crate::models::indexers::get_by_id(&state.db, id).await {
            Ok(row) => row,
            Err(e) => {
                let msg = format!("Couldn't read the saved indexer, so nothing was saved: {e}");
                return error_redirect(is_htmx, &urlencoding::encode(&msg));
            }
        },
        None => None,
    };
    // An edit of a row deleted in another tab is refused, not answered
    // "updated" with nothing written.
    if form.id.is_some() && stored.is_none() {
        return error_redirect(is_htmx, "This+indexer+was+deleted.+Nothing+was+saved.");
    }
    let api_key = match crate::handlers::secret_field::resolve(
        form.api_key.trim(),
        stored
            .as_ref()
            .map(|r| (r.api_key.as_str(), r.url.as_str())),
        url,
    ) {
        Ok(key) => key,
        Err(e) => return error_redirect(is_htmx, &urlencoding::encode(&e)),
    };
    let api_key = api_key.as_str();
    let download_client_id = parse_optional_i64(&form.download_client_id);

    // Torznab routes torrents and newznab NZBs: a pin to the other
    // protocol's client would only fail at grab time, so refuse the save
    // (Sonarr checks the same). A DB error fails closed; a client deleted
    // since page load is allowed.
    if let Some(client_id) = download_client_id {
        let row = match crate::models::download_clients::get_by_id(&state.db, client_id).await {
            Ok(Some(row)) => Some(row),
            Ok(None) => None, // intentional: client deleted between page-load and submit
            Err(e) => {
                let msg = urlencoding::encode(&format!(
                    "Couldn't verify protocol pin (DB error: {e}); please retry."
                ))
                .into_owned();
                return error_redirect(is_htmx, &msg);
            }
        };
        if let Some(row) = row {
            let indexer_proto = crate::services::download_client::protocol_for_indexer_kind(kind);
            let client_proto =
                crate::services::download_client::protocol_for_client_kind(&row.kind);
            if let (Some(ip), Some(cp)) = (indexer_proto, client_proto)
                && ip != cp
            {
                let msg = urlencoding::encode(&format!(
                    "Can't pin a {kind} indexer to a {} client (protocol mismatch; \
                     {kind} returns {ip} URLs, {} accepts {cp})",
                    row.kind, row.kind
                ))
                .into_owned();
                return error_redirect(is_htmx, &msg);
            }
        }
    }

    let payload = IndexerForm {
        name,
        kind,
        url,
        api_key,
        priority,
        enabled: form.enabled.is_some(),
        is_private_tracker: form.is_private_tracker.is_some(),
        seed_ratio: parse_optional_f64(&form.seed_ratio),
        seed_time_minutes: parse_optional_i64(&form.seed_time_minutes),
        min_seeders,
        request_timeout_secs,
        download_client_id,
        rss_enabled: form.rss_enabled.is_some(),
        categories: form.categories.as_deref().unwrap_or("").trim(),
    };

    let result = match form.id {
        Some(id) => update(&state.db, id, payload).await.map(|_| id),
        None => insert(&state.db, payload).await,
    };

    match result {
        Ok(id) => {
            let verb = if form.id.is_some() {
                "updated"
            } else {
                "added"
            };
            logger::info(
                &state.db,
                LogCategory::System,
                &format!("Indexer {verb}: {name} ({kind})"),
                &format!("id={id}, priority={priority}"),
            )
            .await;
            // Rebuild the indexer cache so the next search sees the row.
            crate::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
            // The whole section: the card and the reset modal in one swap.
            if is_htmx {
                render_section(&state).await
            } else {
                let msg = urlencoding::encode(&format!("Indexer '{name}' {verb}")).into_owned();
                Redirect::to(&format!("/settings?tab=indexers&msg={msg}")).into_response()
            }
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Indexer upsert failed",
                &e.to_string(),
            )
            .await;
            error_redirect(is_htmx, "Save+failed")
        }
    }
}

/// Back to the Indexers tab with `&err=<msg>` (through
/// `htmx_aware_redirect`).
fn error_redirect(is_htmx: bool, encoded_msg: &str) -> Response {
    let url = format!("/settings?tab=indexers&err={encoded_msg}");
    crate::handlers::responses::htmx_aware_redirect(is_htmx, &url)
}

#[utoipa::path(
    post,
    path = "/settings/indexers/delete",
    tag = "Settings",
    summary = "Delete an indexer",
    description = "Removes the indexer row by id. Existing grabbed_torrents and pending_grabs rows referencing this indexer have their indexer_id NULLed in the same transaction, so grab history is preserved with the FK cleared. SQLite can't enforce a real ON DELETE SET NULL via ALTER TABLE so the model layer (`models::indexers::delete`) handles it explicitly.",
    responses(
        (status = 303, description = "Redirect back to the indexers tab"),
    ),
)]
pub async fn settings_indexers_delete(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<IndexerDeleteForm>,
) -> Response {
    // The name first, for the toast; a failed lookup falls back to the
    // id. The delete also nulls `grabbed_torrents.indexer_id` and
    // `pending_grabs.indexer_id` in one transaction.
    let display_name = crate::models::indexers::get_by_id(&state.db, form.id)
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
                &format!("Indexer deleted: {display_name} (id={})", form.id),
                "",
            )
            .await;
            crate::services::indexers::refresh_cache_in_place(&state.indexers, &state.db).await;
            // The whole section, so the empty state appears at zero rows.
            if is_htmx {
                render_section(&state).await
            } else {
                let msg =
                    urlencoding::encode(&format!("Indexer '{display_name}' deleted")).into_owned();
                Redirect::to(&format!("/settings?tab=indexers&msg={msg}")).into_response()
            }
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Indexer delete failed",
                &e.to_string(),
            )
            .await;
            // A failure is a banner (a 5xx for htmx, so the row stays put),
            // never a quiet success-looking redirect.
            if is_htmx {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            } else {
                Redirect::to("/settings?tab=indexers&err=Delete+failed").into_response()
            }
        }
    }
}

// ── Test RSS feed for indexers ──────────────────────────────────────

/// Both Test buttons' answer for an indexer Ryokan never asks
/// (`Indexer::is_searched`).
const NOTHING_TO_SEARCH: &str = "Ryokan doesn't search this indexer. It lists no category for video. To search it anyway, fill in Categories.";

/// The indexer-RSS Test request: one empty-`q` `?t=tvsearch` against the
/// saved row, answering the item count and first title.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct IndexerRssTestForm {
    pub id: i64,
}

/// The indexer-RSS Test answer, shaped like the direct feeds' so the
/// toast shares its renderer.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct IndexerRssTestResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_count: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_title: Option<String>,
}

#[utoipa::path(
    post,
    path = "/settings/indexers/test-rss",
    tag = "Settings",
    summary = "Test-fetch an indexer's RSS endpoint",
    description = "Fires the same request the next RSS poll would (`?t=tvsearch` with empty `q`, asking for anime plus Movies or XXX when a tracked series needs them, or the indexer's Categories override) against the indexer identified by id and returns a JSON envelope describing the result: item count and first item's title. Used by the Settings → Indexers form's per-row Test RSS button. Indexer protocol kind is already known from the row (torznab/newznab → torrent/usenet) so no protocol detection step is needed here, unlike the direct-feed Test.",
    responses(
        (status = 200, description = "Test result envelope", body = IndexerRssTestResponse),
    ),
)]
pub async fn settings_indexers_test_rss(
    State(state): State<AppState>,
    Json(form): Json<IndexerRssTestForm>,
) -> Json<IndexerRssTestResponse> {
    // The cached indexer, so the test reuses the sync path's client and
    // cooldown state.
    let snapshot = state.indexers.read().await.clone();
    let Some(indexer) = snapshot.iter().find(|i| i.id() == form.id).cloned() else {
        return Json(IndexerRssTestResponse {
            ok: false,
            error: Some(format!(
                "Indexer id={} not in cache (try Save before Test, or check Enabled)",
                form.id
            )),
            item_count: None,
            first_title: None,
        });
    };

    if !indexer.is_searched() {
        return Json(IndexerRssTestResponse {
            ok: false,
            error: Some(NOTHING_TO_SEARCH.to_string()),
            item_count: None,
            first_title: None,
        });
    }
    let categories = crate::services::indexers::rss_categories_for_library(&state.db).await;
    match crate::services::indexers::fetch_indexer_rss(&*indexer, &categories).await {
        Ok(items) => {
            let count = items.len() as i32;
            let first_title = items.first().map(|i| i.title.clone());
            Json(IndexerRssTestResponse {
                ok: true,
                error: None,
                item_count: Some(count),
                first_title,
            })
        }
        Err(err) => Json(IndexerRssTestResponse {
            ok: false,
            error: Some(err),
            item_count: None,
            first_title: None,
        }),
    }
}

// ── Modal-form GET endpoints ──────────────────────────────────────
//
// `/settings/indexers/section` re-renders the whole section; the two
// form-body endpoints fill `#indexer-modal-body`.

#[utoipa::path(
    get,
    path = "/settings/indexers/section",
    tag = "Settings",
    summary = "Render the Indexers section partial",
    description = "Returns the catalog grid + existing-indexer cards + shared modal fragment that lives at #indexer-section on the Indexers tab. Mirrors `/api/download-clients/section`.",
    responses(
        (status = 200, description = "HTML fragment"),
    ),
)]
pub async fn settings_indexers_section(State(state): State<AppState>) -> Response {
    render_section(&state).await
}

#[utoipa::path(
    get,
    path = "/settings/indexers/{id}/edit-form",
    tag = "Settings",
    summary = "Render the edit form body for one indexer",
    description = "Returns the edit_form_body.html fragment for the targeted row, prefilled with current values. Swapped into the shared modal body (`#indexer-modal-body`) when the user clicks an existing-indexer card. Returns 404 when the row no longer exists (e.g. concurrent delete from another tab).",
    responses(
        (status = 200, description = "HTML fragment"),
        (status = 404, description = "Row not found"),
    ),
)]
pub async fn settings_indexers_edit_form(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match crate::models::indexers::get_by_id(&state.db, id).await {
        Ok(Some(row)) => {
            let download_clients = crate::models::download_clients::list_all(&state.db)
                .await
                .unwrap_or_default();
            IndexerEditFormPartial {
                reported_categories: crate::services::indexers::reported_categories(&row.caps_json),
                row,
                download_clients,
            }
            .into_html_ok()
        }
        Ok(None) => ModalErrorPartial {
            message: "This indexer no longer exists. It may have been deleted in another tab."
                .into(),
        }
        .into_html_ok(),
        Err(e) => ModalErrorPartial {
            message: format!("Failed to load indexer: {e}"),
        }
        .into_html_ok(),
    }
}

#[derive(Deserialize)]
pub struct AddFormQuery {
    /// A catalog seed slug. A known one pre-fills the form (name, kind,
    /// private flag, priority, min seeders, suggested seed ratio).
    pub template: Option<String>,
}

#[utoipa::path(
    get,
    path = "/settings/indexers/add-form",
    tag = "Settings",
    summary = "Render the add form body",
    description = "Returns the add_form_body.html fragment swapped into the shared modal body (`#indexer-modal-body`) when the user clicks one of the catalog seed cards. The optional `template` query param resolves a seed and pre-fills the form; an unknown / missing template renders a blank Add form.",
    responses(
        (status = 200, description = "HTML fragment"),
    ),
)]
pub async fn settings_indexers_add_form(
    State(state): State<AppState>,
    Query(q): Query<AddFormQuery>,
) -> Response {
    let seed = q.template.as_deref().and_then(find_seed);
    let download_clients = crate::models::download_clients::list_all(&state.db)
        .await
        .unwrap_or_default();
    IndexerAddFormPartial {
        seed,
        download_clients,
    }
    .into_html_ok()
}

/// The stateless `/api/indexers/test`: probes the form's settings
/// without a save (`/settings/indexers/test-rss` needs a saved row).
/// Every field defaults because `hx-include="closest form"` posts the
/// whole form.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct IndexerStatelessTestForm {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    /// The saved row being edited, if any.
    #[serde(default)]
    pub id: Option<i64>,
}

#[utoipa::path(
    post,
    path = "/api/indexers/test",
    tag = "Settings",
    summary = "Test-fetch a torznab/newznab indexer (stateless)",
    description = "Stateless variant of `/settings/indexers/test-rss` that accepts form fields instead of an id, so the Add/Edit modal can probe an unsaved row. Builds a transient TorznabIndexer from the supplied URL + API key and runs an empty-q tvsearch against it. Returns the JSON test envelope with item count + first title or the error message. Toast-rendered on the frontend.",
    request_body = IndexerStatelessTestForm,
    responses(
        (status = 200, description = "Test result envelope", body = IndexerRssTestResponse),
    ),
)]
pub async fn settings_indexers_test_stateless(
    State(state): State<AppState>,
    Form(form): Form<IndexerStatelessTestForm>,
) -> Response {
    // An empty URL or unknown kind would only give a confusing builder
    // error later.
    let kind = form.kind.trim();
    if !matches!(kind, "torznab" | "newznab") {
        return indexer_test_trigger(
            false,
            &format!("Invalid kind: {kind:?} (expected torznab or newznab)"),
        );
    }
    let url = form.url.trim();
    if url.is_empty() {
        return indexer_test_trigger(false, "URL required");
    }
    if reqwest::Url::parse(url).is_err() {
        return indexer_test_trigger(false, &format!("Invalid URL syntax: {url}"));
    }

    // The API key field is write-only: blank stands for the saved key
    // while the URL keeps its host (`handlers::secret_field`).
    let stored = match form.id {
        Some(id) => match crate::models::indexers::get_by_id(&state.db, id).await {
            Ok(row) => row,
            Err(e) => {
                return indexer_test_trigger(
                    false,
                    &format!("Couldn't read the saved indexer: {e}"),
                );
            }
        },
        None => None,
    };
    let api_key = match crate::handlers::secret_field::resolve(
        form.api_key.trim(),
        stored
            .as_ref()
            .map(|r| (r.api_key.as_str(), r.url.as_str())),
        url,
    ) {
        Ok(key) => key,
        Err(e) => return indexer_test_trigger(false, &e),
    };
    // The cached client only when the form names exactly what is saved: an
    // edited URL or key is tested as typed.
    let unchanged = stored
        .as_ref()
        .is_some_and(|r| r.url == url && r.api_key == api_key && r.kind == kind);
    let cached = if unchanged {
        let snapshot = state.indexers.read().await.clone();
        form.id
            .and_then(|id| snapshot.iter().find(|i| i.id() == id).cloned())
    } else {
        None
    };
    let indexer: std::sync::Arc<dyn crate::services::indexers::Indexer> = match cached {
        Some(cached) => cached,
        None => match build_transient_indexer(transient_indexer_id(kind, url), kind, url, &api_key)
        {
            Ok(c) => c,
            Err(e) => {
                return indexer_test_trigger(
                    false,
                    &format!("Failed to build indexer client: {e}"),
                );
            }
        },
    };

    if !indexer.is_searched() {
        return indexer_test_trigger(false, NOTHING_TO_SEARCH);
    }
    let categories = crate::services::indexers::rss_categories_for_library(&state.db).await;
    match crate::services::indexers::fetch_indexer_rss(&*indexer, &categories).await {
        Ok(items) => {
            // The first item's title confirms something parses. Titles often
            // hold kanji, so the payload is escaped to ASCII for the header
            // (`responses::hx_trigger_value`).
            let msg = if items.is_empty() {
                "Connected. 0 items returned (try a real query to confirm grabs work).".to_string()
            } else {
                let first = items
                    .first()
                    .map(|i| i.title.as_str())
                    .unwrap_or("(no title)");
                format!("Connected. {} item(s). First: {}", items.len(), first)
            };
            indexer_test_trigger(true, &msg)
        }
        Err(err) => indexer_test_trigger(false, &err),
    }
}

/// The Test answer: an empty body, with the result in `HX-Trigger`
/// (`ryokan-indexer-test-result`) for the toast listener in
/// `static/js/settings.js`.
fn indexer_test_trigger(ok: bool, message: &str) -> Response {
    let payload = serde_json::json!({
        "ryokan-indexer-test-result": {
            "ok": ok,
            "message": crate::handlers::responses::trigger_message(message),
        }
    });
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = StatusCode::OK;
    // The message is the indexer's own text, so it is escaped to ASCII for
    // the header.
    resp.headers_mut().insert(
        "HX-Trigger",
        crate::handlers::responses::hx_trigger_value(&payload),
    );
    resp
}

/// The id an unsaved indexer is tested under, which keys its 429
/// cooldown (`services::indexers::cooldown`): negative, so never a saved
/// row's, and derived from what is tested, so one address's 429 doesn't
/// block the Test of another.
pub(crate) fn transient_indexer_id(kind: &str, url: &str) -> i64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (kind, url).hash(&mut hasher);
    -((hasher.finish() >> 1) as i64) - 1
}

/// A transient TorznabIndexer built from the form, like `from_row`, so an
/// unsaved configuration can be probed. Its id is
/// [`transient_indexer_id`]; it never goes through the dedup pass.
pub(crate) fn build_transient_indexer(
    id: i64,
    kind: &str,
    url: &str,
    api_key: &str,
) -> Result<std::sync::Arc<dyn crate::services::indexers::Indexer>, String> {
    let row = crate::models::indexers::Indexer {
        id,
        name: "Test".to_string(),
        kind: kind.to_string(),
        url: url.to_string(),
        api_key: api_key.to_string(),
        priority: 25,
        enabled: true,
        is_private_tracker: false,
        seed_ratio: None,
        seed_time_minutes: None,
        min_seeders: 0,
        request_timeout_secs: Some(15),
        download_client_id: None,
        rss_enabled: false,
        rss_last_polled_at: None,
        rss_last_poll_error: String::new(),
        rss_last_item_count: 0,
        categories: String::new(),
        caps_json: String::new(),
        caps_refreshed_at: None,
        created_at: 0,
        updated_at: 0,
    };
    crate::services::indexers::torznab::TorznabIndexer::from_row_arc(&row)
}

/// The priority field, 1 to 50. Anything else (or unparseable) is the
/// default 25 rather than a refused save.
pub(crate) fn parse_priority(raw: &Option<String>) -> i32 {
    let parsed = raw
        .as_deref()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .unwrap_or(25);
    parsed.clamp(1, 50)
}

fn parse_optional_i32(raw: &Option<String>, default: i32) -> i32 {
    raw.as_deref()
        .and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<i32>().ok()
            }
        })
        .unwrap_or(default)
}

fn parse_optional_i64(raw: &Option<String>) -> Option<i64> {
    raw.as_deref().and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            trimmed.parse::<i64>().ok()
        }
    })
}

fn parse_optional_f64(raw: &Option<String>) -> Option<f64> {
    raw.as_deref().and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            trimmed.parse::<f64>().ok()
        }
    })
}

/// Per-indexer search timeout, `None` for the default. Under 1 s or over
/// 600 s is `None`: either would fail or stall every search.
fn parse_optional_secs(raw: &Option<String>) -> Option<i64> {
    parse_optional_i64(raw).filter(|n| (1..=600).contains(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_result_naming_a_japanese_title_reaches_the_toast_whole() {
        // "First:" is the indexer's newest release, often not ASCII. It must
        // reach the toast intact.
        let message = "Connected. 3 item(s). First: [Group] 葬送のフリーレン - 01";
        let resp = indexer_test_trigger(true, message);
        let header = resp
            .headers()
            .get("HX-Trigger")
            .unwrap()
            .to_str()
            .expect("ASCII only");
        let payload: serde_json::Value = serde_json::from_str(header).unwrap();
        assert_eq!(payload["ryokan-indexer-test-result"]["ok"], true);
        assert_eq!(payload["ryokan-indexer-test-result"]["message"], message);
    }

    #[test]
    fn unsaved_indexers_under_test_do_not_share_a_cooldown() {
        // One address's 429 must not rate-limit the Test of another.
        use crate::services::indexers::cooldown;
        let limited = transient_indexer_id("torznab", "http://one.example/429/api");
        let other = transient_indexer_id("torznab", "http://two.example/ok/api");
        assert!(limited < 0 && other < 0, "never a saved row's id");
        assert_ne!(limited, other);
        assert_eq!(
            limited,
            transient_indexer_id("torznab", "http://one.example/429/api"),
            "the same address keeps its own cooldown"
        );

        cooldown::record_429(limited, Some(300));
        assert!(cooldown::remaining(limited).is_some());
        assert!(
            cooldown::remaining(other).is_none(),
            "another address is still contacted"
        );
        assert!(cooldown::remaining(0).is_none());
        cooldown::remove_for_tests(limited);
    }

    #[test]
    fn parse_priority_clamps_into_sonarr_range() {
        assert_eq!(parse_priority(&Some("0".into())), 1);
        assert_eq!(parse_priority(&Some("51".into())), 50);
        assert_eq!(parse_priority(&Some("25".into())), 25);
        assert_eq!(parse_priority(&Some("-100".into())), 1);
    }

    #[test]
    fn parse_priority_falls_back_to_25_on_unparseable() {
        assert_eq!(parse_priority(&None), 25);
        assert_eq!(parse_priority(&Some(String::new())), 25);
        assert_eq!(parse_priority(&Some("garbage".into())), 25);
        assert_eq!(parse_priority(&Some("3.14".into())), 25);
    }

    #[test]
    fn parse_optional_secs_filters_out_of_range_values() {
        // Under 1 or over 600 is None.
        assert_eq!(parse_optional_secs(&Some("0".into())), None);
        assert_eq!(parse_optional_secs(&Some("601".into())), None);
        assert_eq!(parse_optional_secs(&Some("30".into())), Some(30));
    }

    #[test]
    fn parse_optional_i64_treats_empty_string_as_none() {
        assert_eq!(parse_optional_i64(&Some(String::new())), None);
        assert_eq!(parse_optional_i64(&Some("   ".into())), None);
        assert_eq!(parse_optional_i64(&Some("42".into())), Some(42));
    }

    #[test]
    fn parse_optional_f64_treats_empty_string_as_none() {
        assert_eq!(parse_optional_f64(&Some(String::new())), None);
        assert_eq!(parse_optional_f64(&Some("2.5".into())), Some(2.5));
    }

    /// A pin to the other protocol's client is refused at save time, not
    /// left to fail at grab time.
    mod protocol_guard {
        use super::super::*;
        use crate::models::download_clients::{DownloadClientForm, insert as insert_dc};
        use crate::test_support::{build_test_app_state, in_memory_pool};
        use axum::extract::{Form, State};

        fn extract_location(resp: axum::response::Response) -> String {
            resp.headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        }

        fn upsert_form(kind: &str, dc_id: i64) -> IndexerUpsertForm {
            IndexerUpsertForm {
                id: None,
                name: "Test".into(),
                kind: kind.to_string(),
                url: "https://prowlarr.local/1/api".into(),
                api_key: "k".into(),
                priority: Some("25".into()),
                enabled: Some("on".into()),
                is_private_tracker: None,
                seed_ratio: None,
                seed_time_minutes: None,
                min_seeders: Some("1".into()),
                request_timeout_secs: None,
                download_client_id: Some(dc_id.to_string()),
                rss_enabled: None,
                categories: None,
            }
        }

        async fn seed_clients(db: &sqlx::SqlitePool) -> (i64 /* qbit */, i64 /* sab */) {
            let qbit = insert_dc(
                db,
                DownloadClientForm {
                    name: "qBit",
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
            let sab = insert_dc(
                db,
                DownloadClientForm {
                    name: "SAB",
                    kind: "sabnzbd",
                    url: "http://sab.local",
                    username: "",
                    password: "key",
                    label: "tv",
                    download_path: "",
                    enabled: true,
                    is_default: false,
                },
            )
            .await
            .expect("seed sab");
            (qbit, sab)
        }

        #[tokio::test]
        async fn torznab_pinned_to_sab_is_rejected() {
            let db = in_memory_pool().await;
            let (_qbit, sab) = seed_clients(&db).await;
            let state = build_test_app_state(db.clone(), None);
            let resp = settings_indexers_upsert(
                State(state.clone()),
                HxRequest(false),
                Form(upsert_form("torznab", sab)),
            )
            .await;
            let location = extract_location(resp);
            assert!(
                location.contains("err=") && location.contains("protocol"),
                "expected protocol-mismatch err redirect, got: {location}"
            );
            // Row must NOT have been inserted.
            let rows = crate::models::indexers::list_all(&state.db).await.unwrap();
            assert!(
                rows.is_empty(),
                "torznab→SAB save must be rejected, not silently persisted: {rows:?}"
            );
        }

        #[tokio::test]
        async fn newznab_pinned_to_qbit_is_rejected() {
            let db = in_memory_pool().await;
            let (qbit, _sab) = seed_clients(&db).await;
            let state = build_test_app_state(db.clone(), None);
            let resp = settings_indexers_upsert(
                State(state.clone()),
                HxRequest(false),
                Form(upsert_form("newznab", qbit)),
            )
            .await;
            let location = extract_location(resp);
            assert!(
                location.contains("err=") && location.contains("protocol"),
                "expected protocol-mismatch err redirect, got: {location}"
            );
            assert!(
                crate::models::indexers::list_all(&state.db)
                    .await
                    .unwrap()
                    .is_empty(),
                "newznab→qBit save must be rejected"
            );
        }

        #[tokio::test]
        async fn torznab_pinned_to_qbit_succeeds() {
            // A same-protocol pair saves.
            let db = in_memory_pool().await;
            let (qbit, _sab) = seed_clients(&db).await;
            let state = build_test_app_state(db.clone(), None);
            let resp = settings_indexers_upsert(
                State(state.clone()),
                HxRequest(false),
                Form(upsert_form("torznab", qbit)),
            )
            .await;
            let location = extract_location(resp);
            assert!(
                location.contains("msg=") && !location.contains("err="),
                "expected success redirect, got: {location}"
            );
            let rows = crate::models::indexers::list_all(&state.db).await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].download_client_id, Some(qbit));
        }

        #[tokio::test]
        async fn newznab_pinned_to_sab_succeeds() {
            let db = in_memory_pool().await;
            let (_qbit, sab) = seed_clients(&db).await;
            let state = build_test_app_state(db.clone(), None);
            let resp = settings_indexers_upsert(
                State(state.clone()),
                HxRequest(false),
                Form(upsert_form("newznab", sab)),
            )
            .await;
            let location = extract_location(resp);
            assert!(
                location.contains("msg=") && !location.contains("err="),
                "expected success redirect, got: {location}"
            );
            let rows = crate::models::indexers::list_all(&state.db).await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].download_client_id, Some(sab));
        }

        #[tokio::test]
        async fn no_pin_skips_validation() {
            // An empty pin (use default) has no client to check against.
            let db = in_memory_pool().await;
            let _ = seed_clients(&db).await;
            let state = build_test_app_state(db.clone(), None);
            let mut form = upsert_form("torznab", 0);
            form.download_client_id = None;
            let resp =
                settings_indexers_upsert(State(state.clone()), HxRequest(false), Form(form)).await;
            let location = extract_location(resp);
            assert!(
                location.contains("msg=") && !location.contains("err="),
                "expected success redirect, got: {location}"
            );
        }

        #[tokio::test]
        async fn db_error_during_pin_lookup_fails_closed() {
            // A DB error on the pin lookup must not skip the gate. Closing
            // the pool provokes one.
            let db = in_memory_pool().await;
            let (_qbit, sab) = seed_clients(&db).await;
            let state = build_test_app_state(db.clone(), None);
            db.close().await;
            let resp = settings_indexers_upsert(
                State(state.clone()),
                HxRequest(false),
                Form(upsert_form("torznab", sab)),
            )
            .await;
            let location = extract_location(resp);
            assert!(
                location.contains("err=")
                    && (location.contains("DB%20error") || location.contains("DB+error")),
                "expected fail-closed err redirect mentioning DB error, got: {location}"
            );
        }

        #[tokio::test]
        async fn htmx_protocol_mismatch_returns_hx_redirect_not_303() {
            // An htmx upsert with a validation error must answer 200 with
            // `HX-Redirect`. A 303 would be followed by htmx and the whole
            // page swapped into `#indexer-section`.
            let db = in_memory_pool().await;
            let (_qbit, sab) = seed_clients(&db).await;
            let state = build_test_app_state(db.clone(), None);
            let resp = settings_indexers_upsert(
                State(state.clone()),
                HxRequest(true),
                Form(upsert_form("torznab", sab)),
            )
            .await;
            assert_eq!(
                resp.status(),
                axum::http::StatusCode::OK,
                "HTMX error path must be 200 (no Location 303) so htmx doesn't \
                 silent-follow + nested-swap the full settings page"
            );
            let hx_redirect = resp
                .headers()
                .get("HX-Redirect")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            assert!(
                hx_redirect.contains("tab=indexers") && hx_redirect.contains("err="),
                "HTMX error path must carry HX-Redirect header pointing back to the \
                 Indexers tab with the err flash; got: {hx_redirect:?}"
            );
            // Sanity: still rejected the save.
            let rows = crate::models::indexers::list_all(&state.db).await.unwrap();
            assert!(
                rows.is_empty(),
                "save must be rejected on protocol mismatch"
            );
        }
    }

    /// The toasts name the indexer: `Indexer '<name>' added` / `updated` /
    /// `deleted`.
    mod toast_format {
        use super::super::*;
        use crate::models::indexers::{IndexerForm, KIND_TORZNAB, insert};
        use crate::test_support::{build_test_app_state, in_memory_pool};
        use axum::extract::{Form, State};

        fn extract_location(resp: axum::response::Response) -> String {
            resp.headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        }

        fn upsert_form(id: Option<i64>, name: &str) -> IndexerUpsertForm {
            IndexerUpsertForm {
                id,
                name: name.to_string(),
                kind: "torznab".to_string(),
                url: "https://prowlarr.local/1/api".to_string(),
                api_key: "k".to_string(),
                priority: Some("25".to_string()),
                enabled: Some("on".to_string()),
                is_private_tracker: None,
                seed_ratio: None,
                seed_time_minutes: None,
                min_seeders: Some("1".to_string()),
                request_timeout_secs: None,
                download_client_id: None,
                rss_enabled: None,
                categories: None,
            }
        }

        #[tokio::test]
        async fn upsert_insert_toast_names_added_indexer() {
            let db = in_memory_pool().await;
            let state = build_test_app_state(db, None);
            let resp = settings_indexers_upsert(
                State(state),
                HxRequest(false),
                Form(upsert_form(None, "Test Indexer")),
            )
            .await;
            let location = extract_location(resp);
            // `'` percent-encodes to %27 via urlencoding::encode.
            assert!(
                location.contains("msg=Indexer%20%27Test%20Indexer%27%20added")
                    || location.contains("msg=Indexer+%27Test+Indexer%27+added"),
                "expected descriptive 'added' toast in redirect URL; got: {location}"
            );
        }

        /// A save for an indexer deleted in another tab is refused.
        #[tokio::test]
        async fn a_save_for_an_indexer_that_was_deleted_says_so() {
            let db = in_memory_pool().await;
            let state = build_test_app_state(db.clone(), None);
            let resp = settings_indexers_upsert(
                State(state),
                HxRequest(false),
                Form(upsert_form(Some(4242), "Ghost")),
            )
            .await;
            let location = extract_location(resp);
            assert!(location.contains("err="), "{location}");
            assert!(location.contains("deleted"), "{location}");
            assert!(list_all(&db).await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn upsert_update_toast_names_updated_indexer() {
            let db = in_memory_pool().await;
            // Seed an existing row so the update branch fires.
            let row_id = insert(
                &db,
                IndexerForm {
                    name: "Original Name",
                    kind: KIND_TORZNAB,
                    url: "https://prowlarr.local/1/api",
                    api_key: "k",
                    priority: 25,
                    enabled: true,
                    is_private_tracker: false,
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
            .expect("seed indexer");
            let state = build_test_app_state(db, None);
            let resp = settings_indexers_upsert(
                State(state),
                HxRequest(false),
                Form(upsert_form(Some(row_id), "Renamed")),
            )
            .await;
            let location = extract_location(resp);
            assert!(
                location.contains("msg=Indexer%20%27Renamed%27%20updated")
                    || location.contains("msg=Indexer+%27Renamed%27+updated"),
                "expected 'updated' toast naming the new value; got: {location}"
            );
        }

        #[tokio::test]
        async fn delete_toast_names_removed_indexer() {
            let db = in_memory_pool().await;
            let row_id = insert(
                &db,
                IndexerForm {
                    name: "Doomed",
                    kind: KIND_TORZNAB,
                    url: "https://prowlarr.local/1/api",
                    api_key: "k",
                    priority: 25,
                    enabled: true,
                    is_private_tracker: false,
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
            .expect("seed indexer");
            let state = build_test_app_state(db, None);
            let resp = settings_indexers_delete(
                State(state),
                axum_htmx::HxRequest(false),
                Form(IndexerDeleteForm { id: row_id }),
            )
            .await;
            use axum::response::IntoResponse;
            let resp = resp.into_response();
            let location = extract_location(resp);
            assert!(
                location.contains("msg=Indexer%20%27Doomed%27%20deleted")
                    || location.contains("msg=Indexer+%27Doomed%27+deleted"),
                "expected 'deleted' toast naming the removed row; got: {location}"
            );
        }

        #[tokio::test]
        async fn delete_toast_falls_back_to_id_for_missing_row() {
            // A delete of a missing row succeeds (SQLite's DELETE is a no-op)
            // and the toast falls back to the id: "Indexer 'id=9999' deleted".
            let db = in_memory_pool().await;
            let state = build_test_app_state(db, None);
            let resp = settings_indexers_delete(
                State(state),
                axum_htmx::HxRequest(false),
                Form(IndexerDeleteForm { id: 9999 }),
            )
            .await;
            use axum::response::IntoResponse;
            let resp = resp.into_response();
            let location = extract_location(resp);
            // `=` encodes to `%3D`; accept lowercase too.
            assert!(
                location.contains("Indexer%20%27id%3D9999%27%20deleted")
                    || location.contains("Indexer+%27id%3D9999%27+deleted")
                    || location.contains("Indexer%20%27id%3d9999%27%20deleted")
                    || location.contains("Indexer+%27id%3d9999%27+deleted"),
                "expected id-based fallback in deleted-toast; got: {location}"
            );
        }
    }

    mod nyaa_card {
        use super::*;
        use crate::models::download_clients::DownloadClientForm;
        use crate::test_support::{build_test_app_state, in_memory_pool};
        use axum::extract::{Form, State};
        use axum::response::IntoResponse;
        use axum_htmx::HxRequest;

        async fn client(db: &sqlx::SqlitePool, name: &str, kind: &str) -> i64 {
            crate::models::download_clients::insert(
                db,
                DownloadClientForm {
                    name,
                    kind,
                    url: "http://client.local",
                    username: "",
                    password: "key",
                    label: "",
                    download_path: "",
                    enabled: true,
                    is_default: false,
                },
            )
            .await
            .unwrap()
        }

        fn form(
            enabled: bool,
            rss: bool,
            categories: &str,
            pin: Option<i64>,
            uploader: &str,
        ) -> NyaaSettingsForm {
            NyaaSettingsForm {
                enabled: enabled.then(String::new),
                rss_enabled: rss.then(String::new),
                categories: Some(categories.to_string()),
                skip_native_script_queries: None,
                download_client_id: Some(pin.map(|p| p.to_string()).unwrap_or_default()),
                default_restrict_to_uploader: Some(uploader.to_string()),
            }
        }

        fn location(resp: Response) -> String {
            resp.headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string()
        }

        #[tokio::test]
        async fn save_writes_every_nyaa_field_and_clears_them_again() {
            let db = in_memory_pool().await;
            let qbit = client(&db, "qbit", "qbittorrent").await;
            let state = build_test_app_state(db.clone(), None);

            let resp = settings_indexers_nyaa_save(
                State(state.clone()),
                HxRequest(false),
                Form(NyaaSettingsForm {
                    skip_native_script_queries: Some("on".to_string()),
                    ..form(false, false, "all", Some(qbit), "  SubsPlease ")
                }),
            )
            .await
            .into_response();
            assert!(
                location(resp).contains("msg="),
                "a clean save redirects back to the tab with a message"
            );
            let saved = config::get_config(&db).await.unwrap().unwrap();
            assert!(!saved.nyaa_enabled);
            assert!(!saved.rss_enabled);
            assert!(saved.disable_nyaa_rss);
            assert!(saved.allow_non_english);
            assert!(saved.skip_native_script_queries);
            assert_eq!(saved.nyaa_download_client_id, Some(qbit));
            assert_eq!(saved.default_restrict_to_uploader, "SubsPlease");

            // Unchecked boxes arrive as `None`; a blank pin clears it.
            let _ = settings_indexers_nyaa_save(
                State(state.clone()),
                HxRequest(false),
                Form(form(true, true, "english", None, "")),
            )
            .await;
            let saved = config::get_config(&db).await.unwrap().unwrap();
            assert!(saved.nyaa_enabled);
            assert!(saved.rss_enabled);
            assert!(!saved.disable_nyaa_rss);
            assert!(!saved.allow_non_english);
            assert!(!saved.skip_native_script_queries);
            assert_eq!(saved.nyaa_download_client_id, None);
            assert_eq!(saved.default_restrict_to_uploader, "");
        }

        #[tokio::test]
        async fn save_leaves_every_other_setting_alone() {
            let db = in_memory_pool().await;
            let state = build_test_app_state(db.clone(), None);
            let seed = config::Config {
                media_root: "/seed/media".to_string(),
                rss_master_enabled: false,
                rss_interval_minutes: 42,
                default_custom_query_tokens: "bd 1080p".to_string(),
                ..Default::default()
            };
            config::save_config(&db, &seed).await.unwrap();

            let _ = settings_indexers_nyaa_save(
                State(state),
                HxRequest(false),
                Form(form(true, false, "english", None, "Erai-raws")),
            )
            .await;
            let saved = config::get_config(&db).await.unwrap().unwrap();
            assert_eq!(saved.media_root, "/seed/media");
            assert!(!saved.rss_master_enabled);
            assert_eq!(saved.rss_interval_minutes, 42);
            assert_eq!(saved.default_custom_query_tokens, "bd 1080p");
            assert_eq!(saved.default_restrict_to_uploader, "Erai-raws");
        }

        /// Nyaa's torrents can't go to a SAB client: the save is refused.
        #[tokio::test]
        async fn usenet_pin_is_refused_and_nothing_is_written() {
            let db = in_memory_pool().await;
            let sab = client(&db, "SAB", "sabnzbd").await;
            let state = build_test_app_state(db.clone(), None);
            let resp = settings_indexers_nyaa_save(
                State(state),
                HxRequest(false),
                Form(form(false, false, "all", Some(sab), "x")),
            )
            .await
            .into_response();
            let loc = location(resp);
            assert!(
                loc.contains("err=") && loc.contains("Nyaa"),
                "expected protocol-mismatch err redirect, got: {loc}"
            );
            let saved = config::get_config(&db).await.unwrap();
            assert!(
                saved
                    .map(|c| c.nyaa_enabled && c.nyaa_download_client_id.is_none())
                    .unwrap_or(true),
                "a refused save must not write any of the fields"
            );
        }

        /// A transient DB error on the pin's protocol lookup must not
        /// silently skip the gate.
        #[tokio::test]
        async fn db_error_during_pin_lookup_fails_closed() {
            let db = in_memory_pool().await;
            let sab = client(&db, "SAB", "sabnzbd").await;
            let state = build_test_app_state(db.clone(), None);
            db.close().await;
            let resp = settings_indexers_nyaa_save(
                State(state),
                HxRequest(false),
                Form(form(true, true, "english", Some(sab), "")),
            )
            .await
            .into_response();
            let loc = location(resp);
            assert!(
                loc.contains("err=") && (loc.contains("DB%20error") || loc.contains("DB+error")),
                "expected fail-closed err redirect mentioning DB error, got: {loc}"
            );
        }

        #[tokio::test]
        async fn edit_form_reflects_the_config_row() {
            let db = in_memory_pool().await;
            let qbit = client(&db, "qbit", "qbittorrent").await;
            let _sab = client(&db, "SAB", "sabnzbd").await;
            let seed = config::Config {
                nyaa_enabled: false,
                allow_non_english: true,
                skip_native_script_queries: true,
                default_restrict_to_uploader: "SubsPlease".to_string(),
                ..Default::default()
            };
            config::save_config(&db, &seed).await.unwrap();
            sqlx::query("UPDATE config SET nyaa_download_client_id = ? WHERE id = 1")
                .bind(qbit)
                .execute(&db)
                .await
                .unwrap();
            let state = build_test_app_state(db, None);

            let resp = settings_indexers_nyaa_form(State(state)).await;
            let body = String::from_utf8(
                axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap()
                    .to_vec(),
            )
            .unwrap();
            assert!(body.contains(r#"action="/settings/indexers/nyaa""#));
            assert!(!body.contains(r#"name="enabled" checked"#));
            assert!(body.contains(r#"value="all" selected"#));
            assert!(body.contains(r#"name="skip_native_script_queries" checked"#));
            assert!(body.contains(r#"value="SubsPlease""#));
            assert!(body.contains(">qbit<") || body.contains("qbit"));
            assert!(
                !body.contains("SAB"),
                "usenet clients are not offered for a torrent-only source"
            );
        }
    }
}

#[cfg(test)]
mod write_only_secret_tests {
    //! Same rules as the download client password
    //! (`handlers::secret_field`).
    use super::*;
    use crate::handlers::secret_field::KEEP_PLACEHOLDER;
    use crate::models::indexers::{IndexerForm, get_by_id, insert};
    use crate::test_support::{build_test_app_state, in_memory_pool};

    async fn seeded() -> (sqlx::SqlitePool, AppState, i64) {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let id = insert(
            &db,
            IndexerForm {
                name: "ix",
                kind: "torznab",
                url: "https://prowlarr.local/1/api",
                api_key: "ix-secret-456",
                priority: 25,
                enabled: true,
                is_private_tracker: false,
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
        .unwrap();
        (db, state, id)
    }

    fn upsert(id: i64, url: &str, api_key: &str) -> IndexerUpsertForm {
        IndexerUpsertForm {
            id: Some(id),
            name: "ix".into(),
            kind: "torznab".into(),
            url: url.into(),
            api_key: api_key.into(),
            priority: Some("25".into()),
            enabled: Some("on".into()),
            is_private_tracker: None,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: Some("1".into()),
            request_timeout_secs: None,
            download_client_id: None,
            rss_enabled: None,
            categories: None,
        }
    }

    #[tokio::test]
    async fn the_edit_form_never_carries_the_saved_key() {
        let (_db, state, id) = seeded().await;
        let resp = settings_indexers_edit_form(State(state), Path(id)).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let page = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!page.contains("ix-secret-456"), "{page}");
        assert!(page.contains(KEEP_PLACEHOLDER));
    }

    #[tokio::test]
    async fn blank_keeps_the_key_only_for_the_same_host() {
        let (db, state, id) = seeded().await;
        settings_indexers_upsert(
            State(state.clone()),
            HxRequest(false),
            Form(upsert(id, "https://prowlarr.local/2/api", "")),
        )
        .await;
        assert_eq!(
            get_by_id(&db, id).await.unwrap().unwrap().api_key,
            "ix-secret-456"
        );
        settings_indexers_upsert(
            State(state.clone()),
            HxRequest(false),
            Form(upsert(id, "https://evil.example/1/api", "")),
        )
        .await;
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(
            (row.url.as_str(), row.api_key.as_str()),
            ("https://prowlarr.local/2/api", "ix-secret-456")
        );

        let resp = settings_indexers_test_stateless(
            State(state),
            Form(IndexerStatelessTestForm {
                kind: "torznab".into(),
                url: "https://evil.example/1/api".into(),
                api_key: String::new(),
                id: Some(id),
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
    async fn a_failed_lookup_never_blanks_the_saved_key() {
        // A failed lookup must not read as "no saved row" and wipe it.
        let (db, state, id) = seeded().await;
        // A column only the lookup reads: its SELECT fails, the save's
        // UPDATE would not.
        sqlx::query("ALTER TABLE indexers RENAME COLUMN caps_refreshed_at TO caps_refreshed_gone")
            .execute(&db)
            .await
            .unwrap();
        let saved = settings_indexers_upsert(
            State(state.clone()),
            HxRequest(false),
            Form(upsert(id, "https://prowlarr.local/1/api", "")),
        )
        .await;
        let location = saved
            .headers()
            .get(axum::http::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(
            location.contains("read%20the%20saved%20indexer"),
            "{location}"
        );
        let resp = settings_indexers_test_stateless(
            State(state),
            Form(IndexerStatelessTestForm {
                kind: "torznab".into(),
                url: "https://prowlarr.local/1/api".into(),
                api_key: String::new(),
                id: Some(id),
            }),
        )
        .await;
        let trigger = resp
            .headers()
            .get("HX-Trigger")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(trigger.contains("read the saved indexer"), "{trigger}");
        let key: String = sqlx::query_scalar("SELECT api_key FROM indexers WHERE id = ?")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(key, "ix-secret-456");
    }
}

#[cfg(test)]
mod kind_copy_tests {
    //! The API key hint and URL placeholder have one home, the helpers at
    //! the top of this file; each Kind option carries its pair for the
    //! script.
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    #[tokio::test]
    async fn the_add_form_puts_each_kinds_copy_on_its_option() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let resp =
            settings_indexers_add_form(State(state), Query(AddFormQuery { template: None })).await;
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let html = String::from_utf8(bytes.to_vec()).unwrap();

        for option in kind_options() {
            let start = html
                .find(&format!("<option value=\"{}\"", option.value))
                .unwrap_or_else(|| panic!("no option for {}", option.value));
            let tag = &html[start..html[start..].find('>').unwrap() + start];
            assert!(
                tag.contains(&format!(
                    "data-url-placeholder=\"{}\"",
                    option.url_placeholder
                )),
                "{tag}"
            );
            assert!(tag.contains("data-api-key-hint=\""), "{tag}");
            assert_eq!(
                tag.contains(" selected"),
                option.value == KIND_TORZNAB,
                "{tag}"
            );
        }
        // The hint is on the option escaped, and is the handler's own:
        // a few words only each type's has.
        assert!(NEWZNAB_API_KEY_HINT.contains("when this is its address"));
        assert!(html.contains("when this is its address"));
        assert!(TORZNAB_API_KEY_HINT.contains("on Jackett"));
        assert!(html.contains("on Jackett"));

        // A torrent's own settings are in the form for either type, and
        // hidden only while the type is newznab; a blank form opens on
        // torznab.
        assert_eq!(html.matches("data-indexer-torrent-only").count(), 4);
        assert_eq!(html.matches("data-indexer-torrent-only hidden").count(), 0);
    }
}
