use askama::Template;
use axum::{
    Form, Json,
    extract::{Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Redirect, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;
use std::sync::LazyLock;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, custom_formats as cf_model, group_source_map};
use crate::services::naming::{self as naming_service, TemplateKind};
use crate::services::{
    custom_formats as cf_service,
    jellyfin::{JellyfinClient, MediaServerKind},
    logger,
    source::Source,
    theme,
};

pub mod autobrr_key;
pub mod custom_formats;
pub mod direct_rss_feeds;
pub mod download_clients;
pub mod indexers;
pub mod naming;
pub mod setup_library;
use custom_formats::ImportReviewView;

/// Shortest Sonarr / Radarr shim API key a save accepts.
pub(crate) const MIN_SHIM_KEY_CHARS: usize = 20;

/// Process-wide serializer for `config` row read-modify-write across
/// every Settings save handler — the per-tab subforms
/// (`settings_general_submit`, `settings_quality_submit`,
/// `settings_integrations_submit`) and the legacy bulk
/// `settings_submit`. Each handler reads `existing_cfg`, builds a new
/// `Config` via struct-update, and writes it back. Without this lock,
/// two concurrent saves (the user has Settings open in two tabs and
/// hits Save in both) can interleave: A reads, B reads, A writes,
/// B writes — B's write is built on A's pre-modification snapshot,
/// silently losing A's changes.
///
/// Mutex (not transaction with `BEGIN IMMEDIATE`) because Ryokan is
/// single-process; a `tokio::sync::Mutex` matches the existing
/// `RSS_SYNC_LOCK` / `EXTERNAL_SYNC_LOCK` / `POST_PROC_LOCK` pattern
/// for serializing handler-level work that read-modify-writes shared
/// state. A multi-process deployment (which Ryokan doesn't support
/// today) would need DB-level locking instead.
pub(crate) static CONFIG_WRITE_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// View-model wrapper rendered on the Custom Formats tab. Surfaces
/// parse errors (so the user can spot broken CFs without tailing logs)
/// and carries the per-spec label list used by the card-grid UI to
/// render condition pills.
pub struct CustomFormatView {
    pub row: cf_model::CustomFormatRow,
    pub parse_error: Option<String>,
    /// Sonarr-style condition pills shown on the CF card. Extracted
    /// directly from the row's JSON `specifications[]` array (the
    /// compiled form drops the per-spec `name` field, which is exactly
    /// what the pill needs to render). Empty for parse-error rows; the
    /// template uses `.len()` for the count display too.
    pub spec_labels: Vec<SpecLabelView>,
}

pub struct SpecLabelView {
    pub name: String,
    pub implementation: String,
    pub negate: bool,
    pub required: bool,
}

/// Extract the per-spec labels used by CF card pills. Pulls
/// `name`/`implementation`/`negate`/`required` straight out of the
/// JSON — the compiled form at this layer already dropped the `name`
/// field, so re-parsing as a loose `Value` is the simplest path.
/// Returns an empty vec on any parse failure; the caller already
/// surfaces the parse error via `parse_error`.
fn extract_spec_labels(json: &str) -> Vec<SpecLabelView> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let specs = match value.get("specifications").and_then(|v| v.as_array()) {
        Some(arr) => arr,
        None => return Vec::new(),
    };
    specs
        .iter()
        .map(|s| {
            let name = s
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let implementation = s
                .get("implementation")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let negate = s.get("negate").and_then(|v| v.as_bool()).unwrap_or(false);
            let required = s.get("required").and_then(|v| v.as_bool()).unwrap_or(false);
            SpecLabelView {
                name,
                implementation,
                negate,
                required,
            }
        })
        .collect()
}

/// View-model wrapper rendered when the Custom Formats tab is in edit
/// mode. Holds the full row plus any `trash_description` extracted
/// from the row's JSON body. Plan §5.7.6 wants descriptions to persist
/// through round-trips and surface in the edit drawer so the user
/// keeps the Trash Guides context that originally shipped the CF.
pub struct CustomFormatEditView {
    pub row: cf_model::CustomFormatRow,
    pub trash_description: Option<String>,
    /// The row's JSON laid out over lines for the editor. An import and
    /// the built-in formats store it on one line, which is what the
    /// editor used to show.
    pub json_pretty: String,
}

/// `json` indented, keys in the order they were written (`serde_json`
/// is built with `preserve_order`). Text that does not parse is shown
/// as it is.
fn pretty_json(json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|value| serde_json::to_string_pretty(&value).ok())
        .unwrap_or_else(|| json.to_string())
}

/// The custom format editor's title: the format's name while one is
/// being edited, since the dialog has no name field to show it in.
pub fn cf_editor_title(edit: Option<&CustomFormatEditView>) -> String {
    match edit {
        Some(edit) => format!("Edit {}", edit.row.name),
        None => "Add custom format".to_string(),
    }
}

/// Parse a stored CF's JSON body and return the `trash_description`
/// string if it's present, non-empty, and a string. Silently returns
/// `None` on parse error — the row itself still renders via the raw
/// `edit.json` textarea, so the description is a nice-to-have, not a
/// blocker.
fn extract_trash_description(json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let desc = value.get("trash_description")?.as_str()?.trim();
    if desc.is_empty() {
        None
    } else {
        Some(desc.to_string())
    }
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsTemplate {
    page: String,
    tab: String,
    config: config::Config,
    /// Settings → General → File naming (#124).
    naming: NamingPanel,
    /// Settings → General → Display → Theme.
    theme_picker: theme::Picker,
    groups: Vec<group_source_map::GroupSourceEntry>,
    suggestions: Vec<group_source_map::GroupSuggestion>,
    custom_formats: Vec<CustomFormatView>,
    custom_format_edit: Option<CustomFormatEditView>,
    /// Pre-rendered string for the minimum-score input (Quality &
    /// Releases). Empty when the floor is the `i32::MIN` "no floor"
    /// sentinel. Computed here so the Askama template doesn't need to
    /// compare against an integer path.
    custom_format_min_score_display: String,
    /// The Search page order's rows (Quality & Releases), the saved
    /// one marked.
    search_sorts: Vec<crate::handlers::search::SortChoice>,
    /// What went wrong beside a save that went through (a media root
    /// Ryokan cannot reach, a media server that did not answer). A
    /// save's confirmation is a toast and nothing on the page; this
    /// stays on the page until the next save. General and Connections
    /// set it, after `build_settings_template`.
    warning: Option<String>,
    /// Populated when the import flow hit a name collision. The CF tab
    /// renders a review block with per-collision radio buttons so the
    /// user can pick overwrite/rename/skip for each conflicting CF.
    /// See plan §6.2.
    custom_format_import_review: Option<ImportReviewView>,
    message: Option<String>,
    error: Option<String>,
    version: &'static str,
    /// Issue #62 — currently-linked AL or MAL account, if any.
    /// `None` renders the paired Link buttons; `Some(view)` renders
    /// the linked-state card with username, preferences checkboxes,
    /// and Unlink button. The view deliberately excludes tokens —
    /// plaintext tokens exist only in memory during outbound API
    /// calls, never in a rendered page.
    external_account: Option<ExternalAccountView>,
    /// Series kept off the watch-list sync (Settings → Integrations
    /// lists them with an "Allow again" button).
    sync_exclusions: Vec<crate::models::sync_exclusions::SyncExclusion>,
    /// Mirrors `config.title_language` so `base.html`'s pre-paint FOUC
    /// guard can bake the user's preference into the rendered page.
    /// Without this, opening Settings (or any other page) from a fresh
    /// browser snaps titles back to English even when the saved
    /// preference is Romaji or Native.
    title_language: String,
    /// Issue #28 — torznab/newznab indexer rows for the
    /// Settings → Indexers tab placeholder. a follow-up replaces the
    /// placeholder with add/edit/delete forms and uses the same
    /// list. Empty on a fresh install since no indexers exist
    /// until the user adds one.
    indexers: Vec<crate::models::indexers::Indexer>,
    /// Curated picker grid for the Settings → Indexers tab.
    /// Always populated from the static catalog so the grid
    /// renders identically regardless of DB state. Each card
    /// opens the shared add modal pre-filled with the seed's
    /// defaults via `openIndexerAddModal(slug, name)` (see
    /// static/js/settings.js).
    indexer_catalog: &'static [crate::services::indexer_catalog::SeededIndexer],
    /// Multi-client refactor — every configured download client
    /// for the Download Clients tab list. Sorted default-first then
    /// case-insensitive by name (see `models::download_clients::list_all`).
    download_clients: Vec<crate::models::download_clients::DownloadClientRow>,
    /// Per-protocol "no client of this protocol exists yet" flags.
    /// Consumed by the inline-included `add_form_body.html` so the
    /// pre-rendered Add modal pre-checks the Default checkbox per
    /// protocol on a fresh install. Computed from `download_clients`
    /// at render time. The section partial
    /// (`DownloadClientsListPartial`) carries the same fields for
    /// the HTMX-served partial path.
    first_torrent_client: bool,
    first_usenet_client: bool,
    /// Same shape + role as `DownloadClientsListPartial.cached_status`
    /// — the included `download_clients/list.html` partial reads
    /// this map by row id to render the probed pill server-side
    /// instead of the hx-trigger="load" placeholder. Both render
    /// paths (full page + section partial) populate from the same
    /// process-wide cache so they stay in sync.
    cached_status: std::collections::HashMap<i64, crate::DcStatusEntry>,
    /// Multi-RSS — user-supplied direct RSS feeds (e.g.
    /// SubsPlease per-quality feeds) rendered on the Indexers tab
    /// alongside the torznab/newznab indexer rows. Empty until the
    /// user adds one via the bottom-of-tab form.
    direct_rss_feeds: Vec<crate::models::direct_rss_feeds::DirectRssFeed>,
    /// Issue #114 — every existing scoped API key, newest-first. The
    /// Settings → API Keys tab renders the list server-side; the
    /// JSON CRUD endpoints under `/api/api-keys/*` handle subsequent
    /// mutations + the create-key one-time-plaintext flow.
    api_keys: Vec<crate::models::api_key::ApiKey>,
}

/// Safe-to-render projection of `ExternalAccount`. Holds everything
/// the Settings → External Accounts card needs and drops the
/// plaintext token strings.
pub(crate) struct ExternalAccountView {
    pub provider: String,
    pub provider_label: &'static str,
    pub username: String,
    /// Raw `score_format` enum string (e.g. `POINT_10_DECIMAL`).
    /// Kept distinct from `score_format_label` (the humanized form
    /// the template renders) so a future debug surface can inspect
    /// the canonical AL value without re-parsing the label.
    #[allow(dead_code)]
    pub score_format: String,
    pub import_watching: bool,
    pub import_planning: bool,
    pub import_paused: bool,
    pub import_dropped: bool,
    pub import_completed: bool,
    pub skip_already_watched: bool,
    /// #62 — count of MAL→AL mapping failures from the most
    /// recent sync. Surfaces as a "N couldn't be mapped" info banner
    /// only when > 0 AND the linked provider is MAL (AL never
    /// produces deferred entries; the column always reads 0 there).
    pub last_sync_deferred_count: i64,
    /// #62 — sticky auth-rejection flag. Drives the
    /// "Re-link required" red banner on the External Accounts card.
    /// Cleared by the next successful sync.
    pub last_sync_auth_failed: bool,
    /// #62 (redesign) — relative-time label for the most
    /// recent successful sync. "Never" when `list_last_synced_at`
    /// is NULL; otherwise the largest reasonable unit ("4 minutes
    /// ago", "2 hours ago", "3 days ago"). Computed server-side
    /// once per render so the template doesn't carry the time math.
    pub last_sync_label: String,
    /// Raw unix timestamp for the label's `data-ts` attribute, which
    /// base.js keeps ticking like every other "time ago" in the app.
    /// `None` when no sync has succeeded yet, and the template then
    /// renders "Never" with no such element.
    pub last_sync_unix_ts: Option<i64>,
}

impl ExternalAccountView {
    pub(crate) fn from_model(a: crate::models::external_accounts::ExternalAccount) -> Self {
        let provider_label = match a.provider.as_str() {
            crate::models::external_accounts::PROVIDER_ANILIST => "AniList",
            crate::models::external_accounts::PROVIDER_MAL => "MyAnimeList",
            _ => "External",
        };
        let last_sync_label = humanize_relative_time(a.list_last_synced_at);
        Self {
            provider: a.provider,
            provider_label,
            username: a.username,
            score_format: a.score_format,
            import_watching: a.import_watching,
            import_planning: a.import_planning,
            import_paused: a.import_paused,
            import_dropped: a.import_dropped,
            import_completed: a.import_completed,
            skip_already_watched: a.skip_already_watched,
            last_sync_deferred_count: a.last_sync_deferred_count,
            last_sync_auth_failed: a.last_sync_auth_failed,
            last_sync_label,
            last_sync_unix_ts: a.list_last_synced_at,
        }
    }
}

/// "4 minutes ago" / "2 hours ago" / "3 days ago" / "Never" from a
/// Unix-epoch timestamp. The largest-reasonable-unit policy is the
/// same one Sonarr/*arr use on their dashboards: pick the unit that
/// gives a single-digit-or-low-double-digit number and drop fine
/// granularity (the sync runs every N minutes; second-precision is
/// noise).
fn humanize_relative_time(unix_ts: Option<i64>) -> String {
    let Some(ts) = unix_ts else {
        return "Never".to_string();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let delta = (now - ts).max(0);
    if delta < 60 {
        "Just now".to_string()
    } else if delta < 60 * 60 {
        let m = delta / 60;
        format!("{m} minute{} ago", if m == 1 { "" } else { "s" })
    } else if delta < 60 * 60 * 24 {
        let h = delta / 3600;
        format!("{h} hour{} ago", if h == 1 { "" } else { "s" })
    } else {
        let d = delta / 86400;
        format!("{d} day{} ago", if d == 1 { "" } else { "s" })
    }
}

fn min_score_display(score: i32) -> String {
    if score == i32::MIN {
        String::new()
    } else {
        score.to_string()
    }
}

/// The Search page order's rows for Quality & Releases, the saved one
/// marked. The column (`config.search_default_sort`) is outside
/// `Config`, so it is read here and not off the config row.
async fn search_sort_choices(db: &sqlx::SqlitePool) -> Vec<crate::handlers::search::SortChoice> {
    use crate::handlers::search::SearchSort;
    let saved = SearchSort::from_slug(&config::get_search_default_sort(db).await)
        .unwrap_or(SearchSort::Score);
    SearchSort::choices(saved)
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    tab: Option<String>,
    /// When the Custom Formats tab is active and `edit_id` is set, the
    /// upsert form prefills from the existing row so the user can fix
    /// the JSON in place rather than deleting and re-pasting.
    edit_id: Option<i64>,
    /// Optional flash message / error surfaced after a POST-redirect.
    /// Kept minimal — detailed validation errors skip the redirect path
    /// and re-render inline so the form state is preserved.
    msg: Option<String>,
    err: Option<String>,
}

#[derive(Deserialize)]
pub struct SettingsForm {
    tab: Option<String>,
    /// #63 — which download client is active. Accepted
    /// values: "qbittorrent" | "deluge". Settings save branches on
    /// this to construct the concrete trait impl.
    #[serde(default)]
    active_client: String,
    qbit_url: String,
    qbit_user: String,
    qbit_category: String,
    qbit_download_path: String,
    #[serde(default)]
    deluge_url: String,
    #[serde(default)]
    deluge_label: String,
    #[serde(default)]
    deluge_download_path: String,
    #[serde(default)]
    transmission_url: String,
    #[serde(default)]
    transmission_user: String,
    #[serde(default)]
    transmission_label: String,
    #[serde(default)]
    transmission_download_path: String,
    #[serde(default)]
    rtorrent_url: String,
    #[serde(default)]
    rtorrent_user: String,
    #[serde(default)]
    rtorrent_label: String,
    #[serde(default)]
    rtorrent_download_path: String,
    jellyfin_url: String,
    jellyfin_api_key: String,
    /// Absent from a tab that doesn't post it; the save keeps what is stored.
    #[serde(default)]
    media_server_kind: Option<String>,
    preferred_groups: String,
    blocked_groups: String,
    preferred_source: String,
    preferred_resolution: String,
    cutoff_source: String,
    cutoff_resolution: String,
    finished_series_quality: String,
    media_root: String,
    title_language: String,
    rss_interval_minutes: i32,
    post_processing_enabled: Option<String>,
    post_processing_mode: String,
    /// v1.3.0 — opt-in: trigger auto-search when a series's
    /// monitoring mode changes. Default off. Settings → General.
    search_on_monitoring_change: Option<String>,
    /// 1.7 — opt-out for the manual-search-page auto-add path.
    /// Settings → General.
    #[serde(default)]
    manual_search_auto_add: Option<String>,
    #[serde(default)]
    misgrab_auto_remove: Option<String>,
    #[serde(default)]
    auto_redownload_failed: Option<String>,
    #[serde(default)]
    import_extra_files: Option<String>,
    #[serde(default)]
    extra_file_extensions: String,
    /// Recycle bin (#123). Settings → General.
    #[serde(default)]
    recycle_bin_path: String,
    #[serde(default = "default_recycle_bin_age_days")]
    recycle_bin_age_days: i64,
    /// Import robustness (#205): hours a finished download may sit with
    /// nothing importable before it is marked failed; 0 = never.
    #[serde(default = "default_import_stall_hours")]
    import_stall_hours: i64,
    prefer_subs: String,
    sonarr_enabled: Option<String>,
    sonarr_api_key: Option<String>,
    radarr_enabled: Option<String>,
    radarr_api_key: Option<String>,
    upgrade_search_enabled: Option<String>,
    seadex_enabled: Option<String>,
    default_custom_query_tokens: Option<String>,
    /// Issue #83 — interactive file-picker trigger policy. `batches_only`
    /// (default) opens the modal for multi-file torrents; `never`
    /// preserves 1.3.0 one-click behavior. Lives on the General tab
    /// (Grabbing) since the frontend cleanup; other tabs' saves fall
    /// back to the existing config value (or default).
    #[serde(default)]
    grab_preview_mode: Option<String>,
    /// General tab, Grabbing. Both used to sit on System → Debug.
    #[serde(default)]
    auto_grab_on_add: Option<String>,
    /// Issue #62 — watch-list sync cadence in minutes. Clamped
    /// to 15..=10080 (15 minutes .. 7 days) on save per decision #5.
    /// `None` means "field absent from this form submission" and
    /// falls through to the existing value, same pattern as
    /// `grab_preview_mode`.
    #[serde(default)]
    external_sync_interval_minutes: Option<i32>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct JellyfinTestForm {
    pub jellyfin_url: String,
    pub jellyfin_api_key: String,
    /// `jellyfin` (the default), `emby` or `plex`.
    #[serde(default)]
    pub media_server_kind: String,
}

/// HTMX swap-target partial for connection-test buttons (Phase 1.5
/// grab-bag, issue #129). Used as the `hx-target` content for
/// `/api/jellyfin/test`, `/api/jellyfin/refresh`, and the per-row
/// `/api/download-clients/test` endpoint. Renders a green message
/// on success and a red one on failure; previously the JS just wrote
/// plain text into the same element, so the only visible change is
/// color.
/// Issue #129 completion — Integrations tab subform. Final
/// piece of the per-tab split. Largest field set of the three:
/// includes the legacy single-slot download-client columns (qbit_*,
/// deluge_*, transmission_*, rtorrent_*) carried through as hidden
/// inputs in `integrations.html` for one-release rollback compat.
/// They're persisted verbatim from form input — the new
/// `download_clients` table is the runtime source of truth, but the
/// columns stay round-trippable through Save so a stale tab doesn't
/// blank them.
#[derive(Deserialize)]
pub struct IntegrationsForm {
    // Every String field carries `#[serde(default)]` so a hand-
    // crafted POST that omits any of them deserializes as empty
    // string rather than 422-ing. The legacy single-slot
    // `qbit_*` columns are populated via the hidden inputs in
    // `integrations.html` from the existing config row, so a
    // browser submit always carries them — but the defaults
    // are belt-and-braces against a `curl` user or any future
    // template that drops a hidden input. Same shape every
    // other Option<String> field already uses.
    #[serde(default)]
    active_client: String,
    #[serde(default)]
    qbit_url: String,
    #[serde(default)]
    qbit_user: String,
    #[serde(default)]
    qbit_category: String,
    #[serde(default)]
    qbit_download_path: String,
    #[serde(default)]
    deluge_url: String,
    #[serde(default)]
    deluge_label: String,
    #[serde(default)]
    deluge_download_path: String,
    #[serde(default)]
    transmission_url: String,
    #[serde(default)]
    transmission_user: String,
    #[serde(default)]
    transmission_label: String,
    #[serde(default)]
    transmission_download_path: String,
    #[serde(default)]
    rtorrent_url: String,
    #[serde(default)]
    rtorrent_user: String,
    #[serde(default)]
    rtorrent_label: String,
    #[serde(default)]
    rtorrent_download_path: String,
    #[serde(default)]
    jellyfin_url: String,
    #[serde(default)]
    jellyfin_api_key: String,
    /// Absent from a page rendered before #315; the save keeps what is
    /// stored rather than falling back to Jellyfin.
    #[serde(default)]
    media_server_kind: Option<String>,
    /// The Media Server card's files switch. `write_nfo_files_shown` is
    /// a hidden field the page renders beside the box: an unticked box
    /// posts nothing, so without it a form from a page drawn before the
    /// switch existed would turn it off.
    #[serde(default)]
    write_nfo_files: Option<String>,
    #[serde(default)]
    write_nfo_files_shown: Option<String>,
    /// Checkboxes + their paired API keys — unchecked / unset
    /// omits the field; `#[serde(default)]` maps the absence to
    /// `None`.
    #[serde(default)]
    sonarr_enabled: Option<String>,
    #[serde(default)]
    sonarr_api_key: Option<String>,
    #[serde(default)]
    radarr_enabled: Option<String>,
    #[serde(default)]
    radarr_api_key: Option<String>,
    /// #62 — watch-list sync cadence in minutes. `None` means
    /// the field was absent from this submission (e.g. no account
    /// linked, so the input wasn't rendered) and the existing
    /// value is preserved.
    #[serde(default)]
    external_sync_interval_minutes: Option<i32>,
    /// The linked account's import options (`external_accounts`, not
    /// the config row). `ext_prefs` is a hidden field the page renders
    /// with them: an unticked box posts nothing, so without it a form
    /// from a page with no account linked would read as "every option
    /// off". They used to save one by one as they were ticked.
    #[serde(default)]
    ext_prefs: Option<String>,
    #[serde(default)]
    ext_import_watching: Option<String>,
    #[serde(default)]
    ext_import_planning: Option<String>,
    #[serde(default)]
    ext_import_paused: Option<String>,
    #[serde(default)]
    ext_import_dropped: Option<String>,
    #[serde(default)]
    ext_import_completed: Option<String>,
    #[serde(default)]
    ext_skip_already_watched: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/settings/integrations_form.html")]
pub(crate) struct IntegrationsFormPartial {
    pub config: config::Config,
    pub message: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
    pub external_account: Option<ExternalAccountView>,
    pub sync_exclusions: Vec<crate::models::sync_exclusions::SyncExclusion>,
}

/// Issue #129 completion — Quality tab subform. Companion to
/// `GeneralForm`; same per-tab-isolation rationale.
#[derive(Deserialize)]
pub struct QualityForm {
    preferred_groups: String,
    blocked_groups: String,
    /// #330 — "Only grab from preferred groups" checkbox; unchecked
    /// omits the field.
    #[serde(default)]
    strict_preferred_groups: Option<String>,
    preferred_source: String,
    preferred_resolution: String,
    cutoff_source: String,
    cutoff_resolution: String,
    finished_series_quality: String,
    prefer_subs: String,
    /// Sonarr's "Propers and Repacks" select; see
    /// `source::ProperPolicy`.
    #[serde(default)]
    proper_policy: String,
    /// "Upgrade until Custom Format score" and its minimum increment.
    /// Blank keeps the stored value; a non-integer is a form error.
    #[serde(default)]
    custom_format_cutoff_score: String,
    #[serde(default)]
    custom_format_upgrade_increment: String,
    /// "Minimum Custom Format Score", the floor automatic search
    /// applies. Blank is "no minimum" (`i32::MIN`), unlike the two
    /// above; a form without the field keeps the stored value. It had
    /// a form and a Save of its own on the Custom Formats section.
    #[serde(default)]
    custom_format_minimum_score: Option<String>,
    /// Checkboxes — unchecked omits the field; `#[serde(default)]`
    /// makes serde_urlencoded map the absence to `None`.
    #[serde(default)]
    upgrade_search_enabled: Option<String>,
    #[serde(default)]
    seadex_enabled: Option<String>,
    #[serde(default)]
    default_custom_query_tokens: Option<String>,
    /// The Search page's order when its address names none: a
    /// `SearchSort` slug. Absent or unknown keeps the saved one. It was
    /// on the Nyaa card.
    #[serde(default)]
    search_default_sort: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/settings/quality_form.html")]
pub struct QualityFormPartial {
    pub config: config::Config,
    pub custom_format_min_score_display: String,
    pub search_sorts: Vec<crate::handlers::search::SortChoice>,
    pub message: Option<String>,
    pub error: Option<String>,
}

/// Issue #129 completion — General tab subform. Replaces the
/// bulk-form path through `settings_submit` for the General tab so a
/// Save click only POSTs General fields (not the previously-bundled
/// integrations + quality fields too). HTMX path swaps the form
/// region in place; non-HTMX path falls back to the full
/// SettingsTemplate render so progressive enhancement holds.
#[derive(Deserialize)]
pub struct GeneralForm {
    media_root: String,
    title_language: String,
    /// The RSS master switch (every source: Nyaa, indexers, direct
    /// feeds). Checkbox: unchecked omits the field from the POST
    /// entirely; `#[serde(default)]` makes serde_urlencoded map the
    /// absence to `None` rather than failing deserialization. Same
    /// shape every other Option<String> on the per-tab forms uses.
    /// The Nyaa feed's own toggle lives on the Nyaa card
    /// (`/settings/indexers/nyaa`).
    #[serde(default)]
    rss_master_enabled: Option<String>,
    rss_interval_minutes: i32,
    #[serde(default)]
    post_processing_enabled: Option<String>,
    post_processing_mode: String,
    /// 1.3.0 — opt-in: trigger auto-search when a series's monitoring
    /// mode changes. Default off.
    #[serde(default)]
    search_on_monitoring_change: Option<String>,
    /// 1.7 — opt-out for the manual-search-page auto-add path.
    /// Default ON; flipped off here keeps the legacy 1.0–1.6 silent
    /// no-op when a grabbed release isn't in the library yet.
    #[serde(default)]
    manual_search_auto_add: Option<String>,
    #[serde(default)]
    misgrab_auto_remove: Option<String>,
    #[serde(default)]
    auto_redownload_failed: Option<String>,
    #[serde(default)]
    import_extra_files: Option<String>,
    #[serde(default)]
    extra_file_extensions: String,
    /// Grabbing section: the interactive file picker (#83) and the two
    /// switches that used to live on System → Debug.
    #[serde(default)]
    grab_preview_mode: Option<String>,
    #[serde(default)]
    auto_grab_on_add: Option<String>,
    /// Recycle bin (#123). Empty disables recycle.
    #[serde(default)]
    recycle_bin_path: String,
    /// Purge horizon in days; 0 = never auto-purge.
    #[serde(default = "default_recycle_bin_age_days")]
    recycle_bin_age_days: i64,
    /// Import robustness (#205): hours a finished download may sit with
    /// nothing importable before it is marked failed; 0 = never.
    #[serde(default = "default_import_stall_hours")]
    import_stall_hours: i64,
    /// Naming templates (#124). Empty falls back to the default so a
    /// form that omits them (or a cleared field) never stores a blank.
    #[serde(default)]
    series_folder_format: String,
    #[serde(default)]
    season_folder_format: String,
    #[serde(default)]
    episode_file_format: String,
    /// Scheduled backups (#126).
    #[serde(default)]
    backup_schedule: String,
    #[serde(default)]
    backup_directory: String,
    #[serde(default = "default_backup_retention_count")]
    backup_retention_count: i64,
    #[serde(default)]
    backup_include_artwork: Option<String>,
    /// The theme's id (`services::theme`). Not a field of `Config`:
    /// absent keeps the one in force.
    #[serde(default)]
    theme: Option<String>,
}

fn default_backup_retention_count() -> i64 {
    7
}

/// Empty or whitespace → the kind's default template; otherwise trimmed.
fn naming_or_default(raw: &str, kind: TemplateKind) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        kind.default_template().to_string()
    } else {
        trimmed.to_string()
    }
}

fn default_recycle_bin_age_days() -> i64 {
    14
}

fn default_import_stall_hours() -> i64 {
    24
}

#[derive(Template)]
#[template(path = "partials/settings/general_form.html")]
pub struct GeneralFormPartial {
    pub config: config::Config,
    /// Settings → General → File naming (#124).
    pub naming: NamingPanel,
    /// Settings → General → Display → Theme.
    pub theme_picker: theme::Picker,
    pub message: Option<String>,
    pub warning: Option<String>,
    pub error: Option<String>,
    pub version: &'static str,
}

#[derive(Template)]
#[template(path = "partials/settings/connection_test_result.html")]
pub struct ConnectionTestResultPartial {
    pub ok: bool,
    pub message: String,
}

impl ConnectionTestResultPartial {
    /// Render to a 200 OK Html response. Intentionally always 200
    /// (success and failure both render), since HTMX's default error-
    /// response policy in 2.x is "don't swap into the target" — and we
    /// *do* want the failure message to land in the target. Returning
    /// 502 on failure would silently fall through and leave the spinner
    /// visible.
    pub fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// Resolve the `grab_preview_mode` value to persist on save.
///
/// The picker dropdown lives on the General tab (Grabbing section),
/// so General saves (and the rare no-tab POST) honor the form value,
/// while saves from other tabs (Quality, Integrations, etc.) pass
/// through the existing config value so they can't accidentally reset
/// the picker. Unknown form values coerce to `batches_only` — the safe
/// default that matches a fresh install.
pub(crate) fn resolve_grab_preview_mode(
    form_value: Option<&str>,
    tab: Option<&str>,
    existing: Option<&str>,
) -> String {
    if tab == Some("general") || tab.is_none() {
        match form_value.unwrap_or("") {
            "never" => "never".to_string(),
            _ => "batches_only".to_string(),
        }
    } else {
        existing.unwrap_or("batches_only").to_string()
    }
}

/// Issue #62 — watch-list sync cadence default + bounds.
pub(crate) const EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN: i32 = 30;
pub(crate) const EXTERNAL_SYNC_INTERVAL_FLOOR_MIN: i32 = 15;
pub(crate) const EXTERNAL_SYNC_INTERVAL_CEILING_MIN: i32 = 10080; // 7 days

/// Resolve the watch-list sync interval to persist on save. Same
/// cross-tab preservation pattern as `resolve_grab_preview_mode`:
/// the slider lives on the Integrations tab, so Integrations saves
/// (and no-tab POSTs) honor the form value, while saves from other
/// tabs pass through the existing value. Out-of-range values coerce
/// to the 30-minute default rather than the nearest bound — a value
/// outside `15..=10080` is more likely a hand-crafted POST or a
/// stale form than a deliberate edge.
///
/// Missing-form-value behavior: the integrations template always
/// emits the field, so the missing case shouldn't arise from the UI.
/// When it does (a future bug or a scripted POST that omits it), we
/// preserve the existing persisted value rather than resetting to the
/// default — losing a configured 7-day cadence to a UI bug would be a
/// user-visible regression.
pub(crate) fn resolve_external_sync_interval_minutes(
    form_value: Option<i32>,
    tab: Option<&str>,
    existing: Option<i32>,
) -> i32 {
    if tab == Some("integrations") || tab.is_none() {
        match form_value {
            Some(v)
                if (EXTERNAL_SYNC_INTERVAL_FLOOR_MIN..=EXTERNAL_SYNC_INTERVAL_CEILING_MIN)
                    .contains(&v) =>
            {
                v
            }
            // Out-of-range form value: still resets to default — the
            // out-of-range submission is a hand-crafted/malicious POST
            // signal, not a "user accidentally cleared the field"
            // case. Preserving an out-of-range existing value would
            // also be wrong (it can't be persisted via normal flow).
            Some(_) => EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN,
            // Field absent from the POST: keep the persisted value.
            // First-time save (existing = None) falls back to default.
            None => existing.unwrap_or(EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN),
        }
    } else {
        existing.unwrap_or(EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN)
    }
}

/// The section a Settings address shows. With none named, or one that
/// does not exist, it is General: the media root, post-processing and
/// file naming are the first things an install needs, and Settings
/// used to open on Connections with General last in the list.
fn normalize_settings_tab(tab: Option<String>) -> String {
    match tab.as_deref() {
        Some("integrations") => "integrations".to_string(),
        Some("quality") => "quality".to_string(),
        Some("custom_formats") => "custom_formats".to_string(),
        Some("groups") => "groups".to_string(),
        Some("general") => "general".to_string(),
        // Issue #28 — torznab/newznab indexer registry. Tab
        // surface scaffolded; CRUD form lands alongside
        // the TorznabIndexer impl that needs caps probing on save.
        Some("indexers") => "indexers".to_string(),
        // Phase 7 follow-up — the multi-client picker was promoted
        // out of the Connections tab into its own page so the cards
        // grid + add slot has the full width and isn't wedged below
        // the bulk Save Settings button (HTML5 forbids nested forms,
        // so the picker has always lived outside the bulk form).
        Some("downloads") => "downloads".to_string(),
        // Issue #114 — scoped API keys. Tab surfaces the create/list/
        // delete UI; the actual CRUD goes through the JSON endpoints
        // at `/api/api-keys/*` since the create flow needs JS to show
        // the plaintext exactly once.
        Some("api_keys") => "api_keys".to_string(),
        _ => "general".to_string(),
    }
}

/// A section's name as the sidebar lists it, for the page toolbar and
/// the browser tab's title. `tab` is a normalized section.
pub fn section_name(tab: &str) -> &'static str {
    match tab {
        "integrations" => "Connections",
        "downloads" => "Download Clients",
        "indexers" => "Indexers",
        "quality" => "Quality & Releases",
        "custom_formats" => "Custom Formats",
        "groups" => "Release Groups",
        "api_keys" => "API Keys",
        _ => "General",
    }
}

/// Load every CF row and annotate each one with its parsed spec count
/// (or the parse error string, if compilation fails). Used by the
/// Custom Formats tab to surface broken rows in the list view so the
/// user can find and fix them without trawling logs.
async fn load_custom_formats_view(db: &sqlx::SqlitePool) -> Vec<CustomFormatView> {
    let rows = cf_model::list_with_scores(db).await.unwrap_or_default();
    rows.into_iter()
        .map(|row| {
            let spec_labels = extract_spec_labels(&row.json);
            match cf_service::compile_from_json(&row.json, row.score as i32, row.id) {
                Ok(_) => CustomFormatView {
                    parse_error: None,
                    spec_labels,
                    row,
                },
                Err(e) => CustomFormatView {
                    parse_error: Some(e),
                    spec_labels,
                    row,
                },
            }
        })
        .collect()
}

async fn load_groups(db: &sqlx::SqlitePool) -> Vec<group_source_map::GroupSourceEntry> {
    group_source_map::list_all(db).await.unwrap_or_default()
}

/// Load group-map suggestions inferred from the user's manual overrides.
/// Threshold of 2 matches `compute_suggestions`' docstring rationale: a
/// single override is noise, two matching overrides is the smallest
/// pattern worth surfacing.
async fn load_suggestions(db: &sqlx::SqlitePool) -> Vec<group_source_map::GroupSuggestion> {
    group_source_map::compute_suggestions(db, 2)
        .await
        .unwrap_or_default()
}

/// Sanitize a user-entered download-client scoping label: trim
/// surrounding whitespace, strip any control characters (newlines,
/// tabs, NUL, etc.) that could otherwise survive through to the
/// client's own command parsers (rtorrent's `d.custom1.set="..."`
/// inline command string is the most vulnerable — a literal newline
/// in the label would terminate the command early and let the rest
/// be re-parsed as a separate command). Falls back to `"ryokan"` if
/// the sanitized value is empty.
fn sanitize_label(raw: &str) -> String {
    let filtered: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = filtered.trim();
    if trimmed.is_empty() {
        "ryokan".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Validate a form-submitted source string by round-tripping through
/// `Source::from_str`. Returns the canonical lowercase form on success, or
/// the supplied default when the value is unrecognized.
fn validate_source(value: &str, default: &str) -> String {
    use crate::services::source::Source;
    let parsed = Source::from_str(value);
    if parsed == Source::Unknown {
        default.to_string()
    } else {
        // Store the canonical lowercase form (e.g. "bluray", "web") so reads
        // via Source::from_str always succeed.
        parsed.as_str().to_ascii_lowercase()
    }
}

/// The stored form of the subtitle extension list: lowercase, no
/// dots, deduplicated; blank falls back to the default list.
fn normalize_extra_file_extensions(value: &str) -> String {
    let list = crate::services::post_processing::extras::parse_extensions(value);
    if list.is_empty() {
        crate::services::post_processing::extras::DEFAULT_EXTRA_FILE_EXTENSIONS.to_string()
    } else {
        list.join(",")
    }
}

/// Blank keeps `current`; anything else has to parse as an integer.
fn parse_optional_int(value: &str, current: i32) -> Result<i32, ()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(current);
    }
    trimmed.parse::<i32>().map_err(|_| ())
}

/// Validate a form-submitted cutoff-source string. Like `validate_source`
/// but also passes through the BluRay sub-tier markers "bluray_remux" and
/// "bluray_bdmv" so settings can store BD Remux / BD RAW as distinct
/// cutoffs. Reads go through `source::parse_cutoff_source`.
fn validate_cutoff_source(value: &str, default: &str) -> String {
    if value == "bluray_remux" || value == "bluray_bdmv" {
        return value.to_string();
    }
    validate_source(value, default)
}

/// Validate a form-submitted resolution string by round-tripping through
/// `Resolution::from_str`. Returns the bare numeric form ("1080", "720", …)
/// on success, or the supplied default when unrecognized.
fn validate_resolution(value: &str, default: &str) -> String {
    use crate::services::source::Resolution;
    let parsed = Resolution::from_str(value);
    if parsed == Resolution::Unknown {
        default.to_string()
    } else {
        // Strip the trailing 'p' for DB consistency ("1080" not "1080p").
        parsed.as_str().trim_end_matches('p').to_string()
    }
}

/// Build a fully-populated `SettingsTemplate` with the same loading
/// logic the main settings page uses. Extracted so the CF import
/// handler can re-render the settings page in place on a name
/// collision without duplicating every DB query the normal page
/// renderer runs. Callers override the `tab`, `edit_id`, `msg`, `err`,
/// and optional import-review fields to tailor the resulting page.
#[allow(clippy::too_many_arguments)]
async fn build_settings_template(
    state: &AppState,
    tab: Option<String>,
    edit_id: Option<i64>,
    msg: Option<String>,
    err: Option<String>,
    import_review: Option<ImportReviewView>,
    cfg_override: Option<config::Config>,
) -> SettingsTemplate {
    // Fan out the five independent lookups — config row, release-group
    // table, suggestion panel, custom-format list, linked external
    // account — in parallel. The old code issued them sequentially so
    // the wall time was the sum of N round trips even though none
    // depends on the others.
    //
    // `cfg_override` skips the config fetch when the caller already
    // has a freshly-mutated `Config` in hand (the per-tab subform
    // handlers pass the just-saved cfg through so the rerendered
    // form reflects the mutation even if the caller got an
    // intervening write — and on the save-error path so the user's
    // unsaved input survives the failure render). The remaining 7
    // lookups still parallelize either way.
    let cfg_load = async {
        if cfg_override.is_some() {
            None
        } else {
            config::get_config(&state.db).await.ok().flatten()
        }
    };
    let (
        cfg_loaded,
        groups,
        suggestions,
        custom_formats,
        external_account_res,
        indexers_res,
        download_clients_res,
        direct_rss_feeds_res,
        api_keys_res,
    ) = tokio::join!(
        cfg_load,
        load_groups(&state.db),
        load_suggestions(&state.db),
        load_custom_formats_view(&state.db),
        crate::models::external_accounts::get_current(&state.db),
        crate::models::indexers::list_all(&state.db),
        crate::models::download_clients::list_all(&state.db),
        crate::models::direct_rss_feeds::list_all(&state.db),
        crate::models::api_key::list(&state.db),
    );
    let cfg = cfg_override.or(cfg_loaded).unwrap_or_default();
    // A decrypt failure (tampered blob, key rotation without migration)
    // surfaces here as `Err` — treat as "nothing linked" for render
    // and rely on System → Logs to show the real error. The UI path
    // should never 500 just because the crypto layer hit a snag.
    let external_account = external_account_res
        .ok()
        .flatten()
        .map(ExternalAccountView::from_model);

    // Prefill the CF edit form only when the query param points at a row
    // that actually exists — stale edit links just fall through to the
    // "Add new" form, which is the safer default.
    let custom_format_edit = match edit_id {
        Some(id) => cf_model::get_by_id(&state.db, id)
            .await
            .ok()
            .flatten()
            .map(|row| {
                let trash_description = extract_trash_description(&row.json);
                let json_pretty = pretty_json(&row.json);
                CustomFormatEditView {
                    row,
                    trash_description,
                    json_pretty,
                }
            }),
        None => None,
    };

    let custom_format_min_score_display = min_score_display(cfg.custom_format_minimum_score);
    let title_language = cfg.title_language.clone();
    let download_clients = download_clients_res.unwrap_or_default();
    use crate::models::download_clients::protocol_for_kind;
    let first_torrent_client = !download_clients
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("torrent"));
    let first_usenet_client = !download_clients
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("usenet"));
    let direct_rss_feeds = direct_rss_feeds_res.unwrap_or_default();
    let api_keys = api_keys_res.unwrap_or_default();
    let cached_status = download_clients::snapshot_fresh_dc_status(&state.dc_status_cache);
    SettingsTemplate {
        page: "settings".to_string(),
        tab: normalize_settings_tab(tab),
        naming: naming_panel(&cfg),
        config: cfg,
        theme_picker: theme::picker().await,
        groups,
        suggestions,
        custom_formats,
        custom_format_edit,
        custom_format_min_score_display,
        search_sorts: search_sort_choices(&state.db).await,
        warning: None,
        custom_format_import_review: import_review,
        message: msg,
        error: err,
        version: env!("CARGO_PKG_VERSION"),
        external_account,
        sync_exclusions: crate::models::sync_exclusions::list(&state.db)
            .await
            .unwrap_or_default(),
        title_language,
        indexers: indexers_res.unwrap_or_default(),
        indexer_catalog: crate::services::indexer_catalog::SEEDED,
        download_clients,
        first_torrent_client,
        first_usenet_client,
        direct_rss_feeds,
        cached_status,
        api_keys,
    }
}

pub async fn settings_page(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    headers: axum::http::HeaderMap,
    Query(params): Query<SettingsQuery>,
) -> Response {
    // An address that names a section Settings does not have
    // (`?tab=api`) goes on to the address of the section it would
    // show. It used to show General under the wrong address, which a
    // bookmark or a shared link then kept.
    if let Some(asked) = params.tab.as_deref() {
        let shown = normalize_settings_tab(Some(asked.to_string()));
        if shown != asked {
            return crate::handlers::responses::htmx_aware_redirect(
                is_htmx,
                &format!("/settings?tab={shown}"),
            );
        }
    }
    // Only Ryokan's own redirects may put text in the banner.
    let (msg, err) = if crate::handlers::auth::flash_allowed(&headers) {
        (params.msg, params.err)
    } else {
        (None, None)
    };
    let template =
        build_settings_template(&state, params.tab, params.edit_id, msg, err, None, None).await;
    Html(template.render().unwrap_or_default()).into_response()
}

/// The Sonarr / Radarr keys are whatever the user types; a short one
/// ("seerr") could be guessed. Checked by every handler that writes
/// them: the Integrations tab and the legacy bulk `POST /settings`.
///
/// Only a new or changed key is checked. A short key saved before the
/// minimum existed is what Seerr holds, and refusing it made every save
/// of the tab fail until the user rotated it, Jellyfin edits included.
/// The tab warns about it instead (`shim_key_is_short`).
fn shim_key_error(
    sonarr: Option<&str>,
    radarr: Option<&str>,
    stored: Option<&config::Config>,
) -> Option<String> {
    let kept = |pick: fn(&config::Config) -> &str| stored.map(|c| pick(c).trim()).unwrap_or("");
    [
        ("Sonarr", sonarr, kept(|c| c.sonarr_api_key.as_str())),
        ("Radarr", radarr, kept(|c| c.radarr_api_key.as_str())),
    ]
    .into_iter()
    .find_map(|(label, key, kept)| {
        let key = key.unwrap_or("").trim();
        (!key.is_empty() && key != kept && shim_key_is_short(key)).then(|| {
            format!(
                "The {label} API key must be at least {MIN_SHIM_KEY_CHARS} characters. Use Generate for a random one."
            )
        })
    })
}

/// A stored shim key under the minimum, which the Integrations tab
/// warns about.
pub(crate) fn shim_key_is_short(key: &str) -> bool {
    let key = key.trim();
    !key.is_empty() && key.chars().count() < MIN_SHIM_KEY_CHARS
}

pub async fn settings_submit(
    State(state): State<AppState>,
    Form(form): Form<SettingsForm>,
) -> Html<String> {
    // Hold `CONFIG_WRITE_LOCK` — the legacy bulk handler does the
    // same read-modify-write the per-tab subforms do (read existing
    // cfg, build a merged Config via the per-field tab-aware
    // preserve logic, save), so it's exposed to the same race.
    // Even though the UI no longer routes here, an external script
    // posting to `/settings` would race with a concurrent per-tab
    // save without this lock.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    // Load the existing config row once and derive every non-form
    // field from it. The previous code fetched it twice back-to-back
    // (once for force_mal_fallback, once for the rest), which was
    // harmless functionally but paid an extra SQLite round trip on
    // every settings save. `existing_cfg` feeds `force_mal_fallback`,
    // `force_kitsu_fallback`, the legacy quality tier columns, and
    // `auto_grab_on_add` / `allow_non_english` below.
    let existing_cfg = config::get_config(&state.db).await.ok().flatten();
    // This handler writes the shim keys too (Integrations or no tab).
    if matches!(form.tab.as_deref(), Some("integrations") | None)
        && let Some(err) = shim_key_error(
            form.sonarr_api_key.as_deref(),
            form.radarr_api_key.as_deref(),
            existing_cfg.as_ref(),
        )
    {
        let template =
            build_settings_template(&state, form.tab.clone(), None, None, Some(err), None, None)
                .await;
        return Html(template.render().unwrap_or_default());
    }

    // The Jellyfin key is write-only here too (`handlers::secret_field`).
    let bulk_jellyfin_key = match crate::handlers::secret_field::resolve(
        form.jellyfin_api_key.trim(),
        existing_cfg
            .as_ref()
            .map(|c| (c.jellyfin_api_key.as_str(), c.jellyfin_url.as_str())),
        form.jellyfin_url.trim(),
    ) {
        Ok(key) => key,
        Err(e) => {
            let template = build_settings_template(
                &state,
                form.tab.clone(),
                None,
                None,
                Some(format!("Media server: {e}")),
                None,
                None,
            )
            .await;
            return Html(template.render().unwrap_or_default());
        }
    };

    let current_force_mal_fallback = existing_cfg
        .as_ref()
        .map(|cfg| cfg.force_mal_fallback)
        .unwrap_or(false);
    let current_force_kitsu_fallback = existing_cfg
        .as_ref()
        .map(|cfg| cfg.force_kitsu_fallback)
        .unwrap_or(false);

    let cfg = config::Config {
        // Misgrab guardrails: only the General tab owns this checkbox;
        // any other tab's save preserves the stored value.
        misgrab_auto_remove: if form.tab.as_deref() == Some("general") {
            form.misgrab_auto_remove.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.misgrab_auto_remove)
                .unwrap_or(true)
        },
        auto_redownload_failed: if form.tab.as_deref() == Some("general") {
            form.auto_redownload_failed.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.auto_redownload_failed)
                .unwrap_or(true)
        },
        import_extra_files: if form.tab.as_deref() == Some("general") {
            form.import_extra_files.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.import_extra_files)
                .unwrap_or(false)
        },
        extra_file_extensions: if form.tab.as_deref() == Some("general") {
            normalize_extra_file_extensions(&form.extra_file_extensions)
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.extra_file_extensions.clone())
                .unwrap_or_else(|| config::Config::default().extra_file_extensions)
        },
        active_client: match form.active_client.trim() {
            "deluge" => "deluge".to_string(),
            "transmission" => "transmission".to_string(),
            "rtorrent" => "rtorrent".to_string(),
            // Any other value (including empty from pre-Phase-2 form
            // submissions) collapses to qbittorrent — preserves the
            // Phase 1 default and avoids accidentally switching users
            // onto a client they haven't configured.
            _ => "qbittorrent".to_string(),
        },
        qbit_url: form.qbit_url.trim().to_string(),
        qbit_user: form.qbit_user.trim().to_string(),
        qbit_pass: existing_cfg
            .as_ref()
            .map(|c| c.qbit_pass.clone())
            .unwrap_or_default(),
        qbit_category: form.qbit_category.trim().to_string(),
        qbit_download_path: form
            .qbit_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        deluge_url: form.deluge_url.trim().trim_end_matches('/').to_string(),
        deluge_password: existing_cfg
            .as_ref()
            .map(|c| c.deluge_password.clone())
            .unwrap_or_default(),
        deluge_label: sanitize_label(&form.deluge_label),
        deluge_download_path: form
            .deluge_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        transmission_url: form
            .transmission_url
            .trim()
            .trim_end_matches('/')
            .to_string(),
        transmission_user: form.transmission_user.trim().to_string(),
        transmission_password: existing_cfg
            .as_ref()
            .map(|c| c.transmission_password.clone())
            .unwrap_or_default(),
        transmission_label: sanitize_label(&form.transmission_label),
        transmission_download_path: form
            .transmission_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        rtorrent_url: form.rtorrent_url.trim().trim_end_matches('/').to_string(),
        rtorrent_user: form.rtorrent_user.trim().to_string(),
        rtorrent_password: existing_cfg
            .as_ref()
            .map(|c| c.rtorrent_password.clone())
            .unwrap_or_default(),
        rtorrent_label: sanitize_label(&form.rtorrent_label),
        rtorrent_download_path: form
            .rtorrent_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        jellyfin_url: form.jellyfin_url.trim().trim_end_matches('/').to_string(),
        jellyfin_api_key: bulk_jellyfin_key,
        media_server_kind: match form.media_server_kind.as_deref() {
            Some(kind) => MediaServerKind::parse(kind).as_str().to_string(),
            None => existing_cfg
                .as_ref()
                .map(|c| c.media_server_kind.clone())
                .unwrap_or_else(|| MediaServerKind::default().as_str().to_string()),
        },
        // Owned by the Connections subform alone; the legacy bulk form
        // never posts it, so every save through here keeps it.
        write_nfo_files: existing_cfg
            .as_ref()
            .map(|c| c.write_nfo_files)
            .unwrap_or(true),
        // Quality-tab fields (preferred_groups, blocked_groups,
        // preferred_*/cutoff_*, finished_series_quality, prefer_subs)
        // are now owned by the dedicated `/settings/quality` subform
        // handler. Same gating shape as the General fields below:
        // preserve from `existing_cfg` when this isn't a tab=quality
        // POST so an Integrations save through the legacy bulk form
        // doesn't blank out Quality knobs.
        preferred_groups: if form.tab.as_deref() == Some("quality") {
            form.preferred_groups.trim().to_string()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.preferred_groups.clone())
                .unwrap_or_default()
        },
        blocked_groups: if form.tab.as_deref() == Some("quality") {
            form.blocked_groups.trim().to_string()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.blocked_groups.clone())
                .unwrap_or_default()
        },
        // #330 — Owned by the Quality subform alone; the legacy bulk
        // form never posts it, so every save through here keeps it.
        strict_preferred_groups: existing_cfg
            .as_ref()
            .map(|c| c.strict_preferred_groups)
            .unwrap_or(false),
        preferred_source: if form.tab.as_deref() == Some("quality") {
            validate_source(&form.preferred_source, "web")
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.preferred_source.clone())
                .unwrap_or_else(|| "web".to_string())
        },
        preferred_resolution: if form.tab.as_deref() == Some("quality") {
            validate_resolution(&form.preferred_resolution, "1080")
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.preferred_resolution.clone())
                .unwrap_or_else(|| "1080".to_string())
        },
        cutoff_source: if form.tab.as_deref() == Some("quality") {
            validate_cutoff_source(&form.cutoff_source, "bluray")
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.cutoff_source.clone())
                .unwrap_or_else(|| "bluray".to_string())
        },
        cutoff_resolution: if form.tab.as_deref() == Some("quality") {
            validate_resolution(&form.cutoff_resolution, "1080")
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.cutoff_resolution.clone())
                .unwrap_or_else(|| "1080".to_string())
        },
        // Legacy combined tier columns — kept one release for rollback.
        // No longer user-editable; carried forward from the existing row.
        quality_profile: existing_cfg
            .as_ref()
            .map(|c| c.quality_profile.clone())
            .unwrap_or_else(|| "web_1080".to_string()),
        quality_cutoff: existing_cfg
            .as_ref()
            .map(|c| c.quality_cutoff.clone())
            .unwrap_or_else(|| "bd_1080".to_string()),
        finished_series_quality: if form.tab.as_deref() == Some("quality") {
            match form.finished_series_quality.as_str() {
                "same" | "prefer_bd" | "bd_only" => form.finished_series_quality,
                _ => "prefer_bd".to_string(),
            }
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.finished_series_quality.clone())
                .unwrap_or_else(|| "prefer_bd".to_string())
        },
        // General-tab fields (media_root, title_language, rss_*, post_processing_*,
        // search_on_monitoring_change, disable_nyaa_rss) are now owned by the
        // dedicated `/settings/general` subform handler (issue #129
        // completion). The legacy bulk form covers integrations + quality
        // only, so the General fields aren't even in the POST body when
        // reaching this handler — `Form<SettingsForm>` deserializes them
        // as empty defaults via `#[serde(default)]`. Preserving them
        // from `existing_cfg` here when `tab != "general"` keeps the
        // legacy-bookmark / external-script case working: a POST with
        // tab=general still flows through the old per-field logic, but
        // a POST from the new integrations/quality forms doesn't blank
        // out General-tab values.
        media_root: if form.tab.as_deref() == Some("general") {
            form.media_root.trim().trim_end_matches('/').to_string()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.media_root.clone())
                .unwrap_or_default()
        },
        title_language: if form.tab.as_deref() == Some("general") {
            match form.title_language.as_str() {
                "romaji" | "english" | "native" => form.title_language,
                _ => "english".to_string(),
            }
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.title_language.clone())
                .unwrap_or_else(|| "english".to_string())
        },
        force_mal_fallback: current_force_mal_fallback,
        // Nyaa-card fields (rss_enabled, disable_nyaa_rss, allow_non_english,
        // skip_native_script_queries, default_restrict_to_uploader,
        // nyaa_enabled, nyaa_download_client_id) are owned by
        // `/settings/indexers/nyaa`; every tab save preserves them.
        rss_enabled: existing_cfg
            .as_ref()
            .map(|c| c.rss_enabled)
            .unwrap_or(false),
        rss_interval_minutes: if form.tab.as_deref() == Some("general") {
            form.rss_interval_minutes.clamp(1, 60)
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.rss_interval_minutes)
                .unwrap_or(15)
        },
        // multi-rss commit E — preserve the existing master flag
        // through the Settings save. The toggle UI for this flag
        // is deferred to 1.5.1; until then it can be flipped
        // directly via SQL on the `config.rss_master_enabled`
        // column. The save-on-the-main-form path here just keeps
        // the existing value intact rather than clobbering it.
        rss_master_enabled: existing_cfg
            .as_ref()
            .map(|cfg| cfg.rss_master_enabled)
            .unwrap_or(true),
        disable_nyaa_rss: existing_cfg
            .as_ref()
            .map(|c| c.disable_nyaa_rss)
            .unwrap_or(false),
        nyaa_enabled: existing_cfg
            .as_ref()
            .map(|c| c.nyaa_enabled)
            .unwrap_or(true),
        force_kitsu_fallback: current_force_kitsu_fallback,
        post_processing_enabled: if form.tab.as_deref() == Some("general") {
            form.post_processing_enabled.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.post_processing_enabled)
                .unwrap_or(false)
        },
        post_processing_mode: if form.tab.as_deref() == Some("general") {
            match form.post_processing_mode.as_str() {
                "move" | "copy" | "hardlink" => form.post_processing_mode,
                _ => "hardlink".to_string(),
            }
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.post_processing_mode.clone())
                .unwrap_or_else(|| "hardlink".to_string())
        },
        auto_grab_on_add: if form.tab.as_deref() == Some("general") {
            form.auto_grab_on_add.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.auto_grab_on_add)
                .unwrap_or(true)
        },
        search_on_monitoring_change: if form.tab.as_deref() == Some("general") {
            form.search_on_monitoring_change.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.search_on_monitoring_change)
                .unwrap_or(false)
        },
        prefer_subs: if form.tab.as_deref() == Some("quality") {
            form.prefer_subs == "1"
        } else {
            existing_cfg.as_ref().map(|c| c.prefer_subs).unwrap_or(true)
        },
        allow_non_english: existing_cfg
            .as_ref()
            .map(|c| c.allow_non_english)
            .unwrap_or(false),
        skip_native_script_queries: existing_cfg
            .as_ref()
            .map(|c| c.skip_native_script_queries)
            .unwrap_or(false),
        sonarr_enabled: if form.tab.as_deref() == Some("integrations") || form.tab.is_none() {
            form.sonarr_enabled.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.sonarr_enabled)
                .unwrap_or(false)
        },
        sonarr_api_key: if form.tab.as_deref() == Some("integrations") || form.tab.is_none() {
            form.sonarr_api_key.unwrap_or_default().trim().to_string()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.sonarr_api_key.clone())
                .unwrap_or_default()
        },
        radarr_enabled: if form.tab.as_deref() == Some("integrations") || form.tab.is_none() {
            form.radarr_enabled.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.radarr_enabled)
                .unwrap_or(false)
        },
        radarr_api_key: if form.tab.as_deref() == Some("integrations") || form.tab.is_none() {
            form.radarr_api_key.unwrap_or_default().trim().to_string()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.radarr_api_key.clone())
                .unwrap_or_default()
        },
        // Issue #28 — autobrr API key. Carried forward from the
        // existing row; rotated only via the dedicated
        // /settings/autobrr/regenerate-key handler so a stray POST to
        // the integrations tab can't silently wipe a working webhook.
        autobrr_api_key: existing_cfg
            .as_ref()
            .map(|c| c.autobrr_api_key.clone())
            .unwrap_or_default(),
        upgrade_search_enabled: if form.tab.as_deref() == Some("quality") || form.tab.is_none() {
            form.upgrade_search_enabled.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.upgrade_search_enabled)
                .unwrap_or(false)
        },
        // Owned by the dedicated Quality subform handler; carried
        // forward here like the other Quality knobs.
        proper_policy: existing_cfg
            .as_ref()
            .map(|c| c.proper_policy.clone())
            .unwrap_or_else(|| "prefer_and_upgrade".to_string()),
        custom_format_cutoff_score: existing_cfg
            .as_ref()
            .map(|c| c.custom_format_cutoff_score)
            .unwrap_or(0),
        custom_format_upgrade_increment: existing_cfg
            .as_ref()
            .map(|c| c.custom_format_upgrade_increment)
            .unwrap_or(1),
        // Carried forward from the existing row: the Quality &
        // Releases form saves it, not this one.
        custom_format_minimum_score: existing_cfg
            .as_ref()
            .map(|c| c.custom_format_minimum_score)
            .unwrap_or(i32::MIN),
        seadex_enabled: if form.tab.as_deref() == Some("quality") || form.tab.is_none() {
            form.seadex_enabled.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.seadex_enabled)
                .unwrap_or(false)
        },
        // #23 — Search defaults live on the Quality tab alongside the
        // other search-scoped knobs. Preserve on other-tab saves.
        default_custom_query_tokens: if form.tab.as_deref() == Some("quality") || form.tab.is_none()
        {
            form.default_custom_query_tokens
                .unwrap_or_default()
                .trim()
                .to_string()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.default_custom_query_tokens.clone())
                .unwrap_or_default()
        },
        default_restrict_to_uploader: existing_cfg
            .as_ref()
            .map(|c| c.default_restrict_to_uploader.clone())
            .unwrap_or_default(),
        // #83 — Interactive file-picker lives on the General tab
        // (Grabbing). Preserve on other-tab saves. Unknown values
        // coerce to `batches_only`.
        grab_preview_mode: resolve_grab_preview_mode(
            form.grab_preview_mode.as_deref(),
            form.tab.as_deref(),
            existing_cfg.as_ref().map(|c| c.grab_preview_mode.as_str()),
        ),
        // #62 — watch-list sync interval. Same Integrations-tab
        // ownership pattern as grab_preview_mode. Range clamped to
        // 15..=10080 (15 min .. 7 days) per decision #5; out-of-range
        // values coerce to the default 30 rather than erroring so a
        // hand-crafted POST can't break the supervised task.
        external_sync_interval_minutes: resolve_external_sync_interval_minutes(
            form.external_sync_interval_minutes,
            form.tab.as_deref(),
            existing_cfg
                .as_ref()
                .map(|c| c.external_sync_interval_minutes),
        ),
        // The Nyaa pin is owned by the dedicated `/settings/indexers/nyaa-pin`
        // endpoint, not the bulk save form. Preserve whatever the existing
        // row holds so a Settings save on any tab doesn't clobber it.
        nyaa_download_client_id: existing_cfg
            .as_ref()
            .and_then(|c| c.nyaa_download_client_id),
        // Manual-search auto-add toggle is owned by the General tab.
        // Same submit→bool pattern as `search_on_monitoring_change`:
        // when the General tab POSTs, an unchecked box is absent from
        // the form (HTML form semantics for checkboxes); for any
        // other tab, preserve the existing value so a Quality-tab
        // save doesn't accidentally flip it off.
        manual_search_auto_add: if form.tab.as_deref() == Some("general") {
            form.manual_search_auto_add.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.manual_search_auto_add)
                .unwrap_or(true)
        },
        // Naming templates (#124) are owned by the General subform;
        // the legacy bulk POST preserves whatever is stored.
        series_folder_format: existing_cfg
            .as_ref()
            .map(|c| c.series_folder_format.clone())
            .unwrap_or_else(|| config::Config::default().series_folder_format),
        season_folder_format: existing_cfg
            .as_ref()
            .map(|c| c.season_folder_format.clone())
            .unwrap_or_else(|| config::Config::default().season_folder_format),
        episode_file_format: existing_cfg
            .as_ref()
            .map(|c| c.episode_file_format.clone())
            .unwrap_or_else(|| config::Config::default().episode_file_format),
        // Scheduled backups (#126): General subform only.
        backup_schedule: existing_cfg
            .as_ref()
            .map(|c| c.backup_schedule.clone())
            .unwrap_or_else(|| "disabled".to_string()),
        backup_directory: existing_cfg
            .as_ref()
            .map(|c| c.backup_directory.clone())
            .unwrap_or_default(),
        backup_retention_count: existing_cfg
            .as_ref()
            .map(|c| c.backup_retention_count)
            .unwrap_or(7),
        backup_include_artwork: existing_cfg
            .as_ref()
            .map(|c| c.backup_include_artwork)
            .unwrap_or(false),
        recycle_bin_path: if form.tab.as_deref() == Some("general") {
            form.recycle_bin_path
                .trim()
                .trim_end_matches('/')
                .to_string()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.recycle_bin_path.clone())
                .unwrap_or_default()
        },
        recycle_bin_age_days: if form.tab.as_deref() == Some("general") {
            form.recycle_bin_age_days.clamp(0, 3650)
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.recycle_bin_age_days)
                .unwrap_or(14)
        },
        import_stall_hours: if form.tab.as_deref() == Some("general") {
            form.import_stall_hours.clamp(0, 720)
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.import_stall_hours)
                .unwrap_or(24)
        },
    };

    // The legacy bulk post reads a missing tab as Integrations, as it
    // always has (see the field resolvers above); only the page's own
    // default section moved to General.
    let active_tab = normalize_settings_tab(
        form.tab
            .clone()
            .or_else(|| Some("integrations".to_string())),
    );

    if let Err(e) = config::save_config(&state.db, &cfg).await {
        logger::error(
            &state.db,
            LogCategory::System,
            "Failed to save settings",
            &e.to_string(),
        )
        .await;
        let groups = load_groups(&state.db).await;
        let suggestions = load_suggestions(&state.db).await;
        let custom_formats = load_custom_formats_view(&state.db).await;
        let external_account = crate::models::external_accounts::get_current(&state.db)
            .await
            .ok()
            .flatten()
            .map(ExternalAccountView::from_model);
        let custom_format_min_score_display = min_score_display(cfg.custom_format_minimum_score);
        let title_language = cfg.title_language.clone();
        let indexers = crate::models::indexers::list_all(&state.db)
            .await
            .unwrap_or_default();
        let download_clients = crate::models::download_clients::list_all(&state.db)
            .await
            .unwrap_or_default();
        use crate::models::download_clients::protocol_for_kind;
        let first_torrent_client = !download_clients
            .iter()
            .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("torrent"));
        let first_usenet_client = !download_clients
            .iter()
            .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("usenet"));
        let direct_rss_feeds = crate::models::direct_rss_feeds::list_all(&state.db)
            .await
            .unwrap_or_default();
        let api_keys = crate::models::api_key::list(&state.db)
            .await
            .unwrap_or_default();
        let cached_status = download_clients::snapshot_fresh_dc_status(&state.dc_status_cache);
        let template = SettingsTemplate {
            page: "settings".to_string(),
            tab: active_tab,
            naming: naming_panel(&cfg),
            config: cfg,
            theme_picker: theme::picker().await,
            groups,
            suggestions,
            custom_formats,
            custom_format_edit: None,
            custom_format_min_score_display,
            search_sorts: search_sort_choices(&state.db).await,
            warning: None,
            custom_format_import_review: None,
            message: None,
            error: Some(format!("Failed to save: {}", e)),
            version: env!("CARGO_PKG_VERSION"),
            external_account,
            sync_exclusions: crate::models::sync_exclusions::list(&state.db)
                .await
                .unwrap_or_default(),
            title_language,
            indexers,
            indexer_catalog: crate::services::indexer_catalog::SEEDED,
            download_clients,
            first_torrent_client,
            first_usenet_client,
            direct_rss_feeds,
            cached_status,
            api_keys,
        };
        return Html(template.render().unwrap_or_default());
    }
    // Drop the write lock now that the read-modify-write is done —
    // the legacy bulk handler also has a Jellyfin connection-test
    // side effect (Integrations branch below) that's the slow path.
    drop(_guard);

    logger::info(&state.db, LogCategory::System, "Settings saved", "").await;
    let mut notices: Vec<String> = vec!["Settings saved.".to_string()];

    // Multi-client routing — client switching now happens through
    // the dedicated `/settings/download-clients/*` CRUD endpoints,
    // not through the bulk Settings save. Pending-grab cancellation
    // on row delete / disable lives in those handlers instead.
    // The legacy single-slot switch detection that used to live
    // here is gone — `cfg.active_client` is no longer the source
    // of truth, and the bulk POST doesn't change download-client
    // routing as a side effect.
    let _ = &existing_cfg; // legacy compat: still read elsewhere

    if active_tab == "integrations" {
        // Multi-client routing: download-client edits go through
        // dedicated `/settings/download-clients/*` CRUD endpoints
        // (which call `rebuild_clients_cache` themselves). The
        // legacy single-slot test-on-save logic is gone — the
        // bulk settings POST no longer touches client state. We
        // keep the legacy `qbit_url` etc. form fields wired so a
        // user with a stale browser tab doesn't blank them out
        // on save, but they don't drive runtime behavior.

        let mut failures = Vec::new();
        connect_media_server(&state, &cfg, &mut notices, &mut failures).await;
        notices.append(&mut failures);

        if !cfg.media_root.is_empty() && !std::path::Path::new(&cfg.media_root).is_dir() {
            notices.push(format!(
                "Warning: media root '{}' is not accessible.",
                cfg.media_root
            ));
        }
    }

    let groups = load_groups(&state.db).await;
    let suggestions = load_suggestions(&state.db).await;
    let custom_formats = load_custom_formats_view(&state.db).await;
    let external_account = crate::models::external_accounts::get_current(&state.db)
        .await
        .ok()
        .flatten()
        .map(ExternalAccountView::from_model);
    let custom_format_min_score_display = min_score_display(cfg.custom_format_minimum_score);
    let title_language = cfg.title_language.clone();
    let indexers = crate::models::indexers::list_all(&state.db)
        .await
        .unwrap_or_default();
    let download_clients = crate::models::download_clients::list_all(&state.db)
        .await
        .unwrap_or_default();
    use crate::models::download_clients::protocol_for_kind;
    let first_torrent_client = !download_clients
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("torrent"));
    let first_usenet_client = !download_clients
        .iter()
        .any(|r| r.is_default && protocol_for_kind(&r.kind) == Some("usenet"));
    let direct_rss_feeds = crate::models::direct_rss_feeds::list_all(&state.db)
        .await
        .unwrap_or_default();
    let api_keys = crate::models::api_key::list(&state.db)
        .await
        .unwrap_or_default();
    let cached_status = download_clients::snapshot_fresh_dc_status(&state.dc_status_cache);
    let template = SettingsTemplate {
        page: "settings".to_string(),
        tab: active_tab,
        naming: naming_panel(&cfg),
        config: cfg,
        theme_picker: theme::picker().await,
        groups,
        suggestions,
        custom_formats,
        custom_format_edit: None,
        custom_format_min_score_display,
        search_sorts: search_sort_choices(&state.db).await,
        warning: None,
        custom_format_import_review: None,
        // Joined with " " — not "<br>" — because the template now
        // auto-escapes `message`. Each notice is a complete sentence
        // ending in ".", so a space-joined run reads acceptably as a
        // single paragraph. Multi-notice POSTs are rare (only when
        // the user changes integration settings).
        message: Some(notices.join(" ")),
        error: None,
        version: env!("CARGO_PKG_VERSION"),
        external_account,
        sync_exclusions: crate::models::sync_exclusions::list(&state.db)
            .await
            .unwrap_or_default(),
        title_language,
        indexers,
        indexer_catalog: crate::services::indexer_catalog::SEEDED,
        download_clients,
        first_torrent_client,
        first_usenet_client,
        direct_rss_feeds,
        cached_status,
        api_keys,
    };
    Html(template.render().unwrap_or_default())
}

/// Issue #129 completion — General tab dedicated POST handler.
/// Owns only General-tab fields (`media_root`, `title_language`, RSS
/// flags, post-processing flags, monitoring-change auto-search opt-in).
/// Reads existing config to preserve every other tab's fields,
/// validates + sanitizes the General fields, persists, and returns
/// either the General-tab subform partial (HTMX) or the full settings
/// page (non-HTMX). Mirrors the per-tab split pattern that the bulk
/// `settings_submit` handler used to do internally via `form.tab` checks.
pub async fn settings_general_submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<GeneralForm>,
) -> Response {
    // Hold `CONFIG_WRITE_LOCK` for the full read-modify-write so a
    // concurrent save through any other Settings handler can't
    // interleave between our `get_config` and `save_config` and lose
    // our struct-update merge. The lock spans get_config → save_config
    // (any post-save side effects can run after we drop it).
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let existing_cfg = match config::get_config(&state.db).await {
        Ok(Some(cfg)) => cfg,
        // No config row yet (first-run): bail with a friendly error
        // so the operator runs through /setup first instead of getting
        // a save-into-nothing silent no-op.
        _ => {
            let err = "No config row found — run /setup first.".to_string();
            return general_response(&state, None, None, Some(err), is_htmx).await;
        }
    };

    // Build the merged config: General-tab fields from form, every
    // other field copied from existing.
    let form_recycle_bin_path_raw = form.recycle_bin_path.clone();
    let cfg = config::Config {
        media_root: form.media_root.trim().trim_end_matches('/').to_string(),
        title_language: match form.title_language.as_str() {
            "romaji" | "english" | "native" => form.title_language,
            _ => "english".to_string(),
        },
        rss_master_enabled: form.rss_master_enabled.is_some(),
        rss_interval_minutes: form.rss_interval_minutes.clamp(1, 60),
        post_processing_enabled: form.post_processing_enabled.is_some(),
        post_processing_mode: match form.post_processing_mode.as_str() {
            "move" | "copy" | "hardlink" => form.post_processing_mode,
            _ => "hardlink".to_string(),
        },
        search_on_monitoring_change: form.search_on_monitoring_change.is_some(),
        manual_search_auto_add: form.manual_search_auto_add.is_some(),
        misgrab_auto_remove: form.misgrab_auto_remove.is_some(),
        auto_redownload_failed: form.auto_redownload_failed.is_some(),
        import_extra_files: form.import_extra_files.is_some(),
        extra_file_extensions: normalize_extra_file_extensions(&form.extra_file_extensions),
        grab_preview_mode: resolve_grab_preview_mode(
            form.grab_preview_mode.as_deref(),
            Some("general"),
            Some(existing_cfg.grab_preview_mode.as_str()),
        ),
        auto_grab_on_add: form.auto_grab_on_add.is_some(),
        recycle_bin_path: form
            .recycle_bin_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        recycle_bin_age_days: form.recycle_bin_age_days.clamp(0, 3650),
        import_stall_hours: form.import_stall_hours.clamp(0, 720),
        series_folder_format: naming_or_default(
            &form.series_folder_format,
            TemplateKind::SeriesFolder,
        ),
        season_folder_format: naming_or_default(
            &form.season_folder_format,
            TemplateKind::SeasonFolder,
        ),
        episode_file_format: naming_or_default(
            &form.episode_file_format,
            TemplateKind::EpisodeFile,
        ),
        backup_schedule: match form.backup_schedule.as_str() {
            "daily" | "weekly" => form.backup_schedule.clone(),
            _ => "disabled".to_string(),
        },
        backup_directory: form
            .backup_directory
            .trim()
            .trim_end_matches('/')
            .to_string(),
        backup_retention_count: form.backup_retention_count.clamp(1, 365),
        backup_include_artwork: form.backup_include_artwork.is_some(),
        // Everything else: preserved verbatim.
        ..existing_cfg
    };

    // Naming templates (#124): the server-side check is the load-bearing
    // half; the page's live preview calls the same function. A rejected
    // template re-renders the form with the user's input and saves
    // nothing.
    let naming_error = [
        (
            TemplateKind::SeriesFolder,
            cfg.series_folder_format.as_str(),
        ),
        (
            TemplateKind::SeasonFolder,
            cfg.season_folder_format.as_str(),
        ),
        (TemplateKind::EpisodeFile, cfg.episode_file_format.as_str()),
    ]
    .into_iter()
    .find_map(|(kind, template)| naming_service::validate(kind, template).err());
    if let Some(e) = naming_error {
        drop(_guard);
        return general_response(&state, Some(cfg), None, Some(e), is_htmx).await;
    }

    if let Err(e) = config::save_config(&state.db, &cfg).await {
        logger::error(
            &state.db,
            LogCategory::System,
            "Failed to save General settings",
            &e.to_string(),
        )
        .await;
        return general_response(
            &state,
            Some(cfg),
            None,
            Some(format!("Failed to save: {}", e)),
            is_htmx,
        )
        .await;
    }
    // Drop the write lock now that the read-modify-write is done.
    // Post-save work (logger, notices, response render) doesn't
    // need it, and a concurrent saver shouldn't be blocked by it.
    drop(_guard);

    logger::info(
        &state.db,
        LogCategory::System,
        "Settings saved (General)",
        "",
    )
    .await;

    // `notices` is the confirmation, shown as a toast and gone;
    // `warnings` is what went wrong beside the save, which stays on the
    // page. They were one message in one banner.
    let mut notices = vec!["Settings saved.".to_string()];
    let mut warnings: Vec<String> = Vec::new();
    // The theme, when the form names another than the one in force. A
    // name that is no theme (its file was taken out of the folder
    // between the page and the save) is said and the old one stays.
    if let Some(id) = form.theme.as_deref().map(str::trim)
        && !id.is_empty()
        && id != theme::current().id
        && let Err(e) = theme::choose(&state.db, id).await
    {
        warnings.push(e);
    }
    if !cfg.media_root.is_empty() && !std::path::Path::new(&cfg.media_root).is_dir() {
        warnings.push(format!(
            "The media root '{}' is not accessible.",
            cfg.media_root
        ));
    }
    let raw_recycle_path = form_recycle_bin_path_raw.trim();
    if !raw_recycle_path.is_empty() && cfg.recycle_bin_path.is_empty() {
        warnings.push(format!(
            "The recycle bin path '{}' is not allowed. The recycle bin is left off.",
            raw_recycle_path
        ));
    }
    if !cfg.recycle_bin_path.is_empty() {
        crate::services::recycle::invalidate_probe_cache();
        match crate::services::recycle::probe_writable(&cfg.recycle_bin_path).await {
            Ok(()) => {
                let bin = std::path::Path::new(&cfg.recycle_bin_path);
                let root = std::path::Path::new(&cfg.media_root);
                match crate::services::recycle::same_filesystem(bin, root) {
                    Some(true) => notices.push(
                        "Recycle bin is on the same filesystem as the media root (instant move)."
                            .to_string(),
                    ),
                    Some(false) => notices.push(
                        "Recycle bin is on a different filesystem than the media root. Moves copy then delete, and use extra disk space while in progress."
                            .to_string(),
                    ),
                    None => {}
                }
            }
            Err(e) => warnings.push(format!(
                "The recycle bin '{}' is not writable. Deletes will be refused until this is fixed ({}).",
                cfg.recycle_bin_path, e
            )),
        }
        // Keep the banner flag in step with the fresh probe.
        crate::services::recycle::check_unwritable(&cfg.recycle_bin_path).await;
    }
    if cfg.backup_schedule != "disabled" {
        let dir =
            crate::services::backup::BackupPaths::from_env().backup_dir(&cfg.backup_directory);
        let probe = dir.clone();
        let writable = tokio::task::spawn_blocking(move || -> Result<(), String> {
            std::fs::create_dir_all(&probe).map_err(|e| e.to_string())?;
            let marker = probe.join(".ryokan-write-probe");
            std::fs::write(&marker, b"").map_err(|e| e.to_string())?;
            let _ = std::fs::remove_file(&marker);
            Ok(())
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match writable {
            Ok(()) => notices.push(format!(
                "Scheduled backups will be written to {}.",
                dir.display()
            )),
            Err(e) => warnings.push(format!(
                "The backup folder '{}' is not writable ({}). Scheduled backups will fail until this is fixed.",
                dir.display(),
                e
            )),
        }
    }

    general_saved_response(
        &state,
        cfg,
        notices.join(" "),
        (!warnings.is_empty()).then(|| warnings.join(" ")),
        is_htmx,
    )
    .await
}

/// Settings → General → File naming (#124): the three template fields
/// with their server-rendered sample previews, the combined sample
/// path, and the token reference.
pub struct NamingPanel {
    pub fields: Vec<NamingField>,
    pub tokens: Vec<NamingToken>,
    /// `<series folder>/<season folder>/<file>` for the sample; empty
    /// while any of the three templates is invalid.
    pub path_preview: String,
    pub path_warning: Option<String>,
}

pub struct NamingField {
    pub input_name: &'static str,
    pub label: &'static str,
    pub value: String,
    pub default: &'static str,
    pub preview: String,
    pub error: Option<String>,
    pub hint: &'static str,
}

pub struct NamingToken {
    pub token: &'static str,
    pub what: &'static str,
}

/// Field metadata shared by the page render and the live-preview
/// endpoint: (kind, input name, label, hint).
pub(crate) const NAMING_FIELDS: [(TemplateKind, &str, &str, &str); 3] = [
    (
        TemplateKind::SeriesFolder,
        "series_folder_format",
        "Series folder",
        "Used when a series is added. Existing folders keep their names.",
    ),
    (
        TemplateKind::SeasonFolder,
        "season_folder_format",
        "Season folder",
        "Changing it puts new episodes of existing series in a new folder.",
    ),
    (
        TemplateKind::EpisodeFile,
        "episode_file_format",
        "Episode file",
        "Must include {episode.number} and end with {ext}. Existing files keep their names.",
    ),
];

pub fn naming_panel(cfg: &config::Config) -> NamingPanel {
    let stored = [
        cfg.series_folder_format.as_str(),
        cfg.season_folder_format.as_str(),
        cfg.episode_file_format.as_str(),
    ];
    let mut fields = Vec::with_capacity(3);
    let mut parts = Vec::with_capacity(3);
    for ((kind, input_name, label, hint), raw) in NAMING_FIELDS.into_iter().zip(stored) {
        let value = naming_or_default(raw, kind);
        let (preview, error) = match naming_service::preview(kind, &value) {
            Ok(r) => (r.name, None),
            Err(e) => (String::new(), Some(e)),
        };
        parts.push(preview.clone());
        fields.push(NamingField {
            input_name,
            label,
            value,
            default: kind.default_template(),
            preview,
            error,
            hint,
        });
    }
    let (path_preview, path_warning) = naming_path_preview(&cfg.media_root, &parts);
    NamingPanel {
        fields,
        tokens: naming_service::TOKEN_REFERENCE
            .iter()
            .map(|(token, what)| NamingToken { token, what })
            .collect(),
        path_preview,
        path_warning,
    }
}

/// The sample's full relative path plus the Windows 260-character
/// warning when the media root and the three components exceed it.
/// Linux paths run to 4096, so this is advice, not a rejection.
pub(crate) fn naming_path_preview(media_root: &str, parts: &[String]) -> (String, Option<String>) {
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return (String::new(), None);
    }
    let rel = parts.join("/");
    let root = media_root.trim().trim_end_matches('/');
    // Characters, not bytes: the limit is about what Windows counts.
    let full_len = if root.is_empty() {
        rel.chars().count()
    } else {
        root.chars().count() + 1 + rel.chars().count()
    };
    let warning = (full_len > naming_service::WINDOWS_MAX_PATH).then(|| {
        format!(
            "This sample path is {full_len} characters. Windows limits paths to {} characters unless long paths are enabled. Linux is not affected.",
            naming_service::WINDOWS_MAX_PATH
        )
    });
    (rel, warning)
}

/// Render the General response in either HTMX (subform partial) or
/// non-HTMX (full SettingsTemplate) shape. Factored out so the
/// success + DB-error paths in `settings_general_submit` share the
/// same render logic without duplicating the field-load +
/// template-build code.
async fn general_response(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    error: Option<String>,
    is_htmx: bool,
) -> Response {
    general_render(state, cfg, message, None, error, is_htmx).await
}

/// The answer to a save that went through: its confirmation, and what
/// went wrong beside it, if anything.
async fn general_saved_response(
    state: &AppState,
    cfg: config::Config,
    message: String,
    warning: Option<String>,
    is_htmx: bool,
) -> Response {
    general_render(state, Some(cfg), Some(message), warning, None, is_htmx).await
}

async fn general_render(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    warning: Option<String>,
    error: Option<String>,
    is_htmx: bool,
) -> Response {
    let cfg = match cfg {
        Some(c) => c,
        None => match config::get_config(&state.db).await {
            Ok(Some(c)) => c,
            _ => config::Config::default(),
        },
    };

    if is_htmx {
        return Html(
            GeneralFormPartial {
                naming: naming_panel(&cfg),
                config: cfg,
                theme_picker: theme::picker().await,
                message,
                warning,
                error,
                version: env!("CARGO_PKG_VERSION"),
            }
            .render()
            .unwrap_or_default(),
        )
        .into_response();
    }

    // Non-HTMX: render the full settings page through the shared
    // `build_settings_template` helper. Passes the post-save cfg
    // through `cfg_override` so the form rerenders with the user's
    // mutations rather than re-fetching what's in the DB (which on
    // a save-error path would lose their unsaved input). The other
    // 7 fan-out queries parallelize via `tokio::join!`.
    let mut template = build_settings_template(
        state,
        Some("general".to_string()),
        None,
        message,
        error,
        None,
        Some(cfg),
    )
    .await;
    template.warning = warning;
    Html(template.render().unwrap_or_default()).into_response()
}

/// Issue #129 completion — Quality tab dedicated POST handler.
/// Mirrors `settings_general_submit`. Owns only Quality-tab fields;
/// preserves every other tab's fields via struct-update on existing
/// config.
pub async fn settings_quality_submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<QualityForm>,
) -> Response {
    // Hold `CONFIG_WRITE_LOCK` — see `settings_general_submit` for the
    // read-modify-write race rationale.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let existing_cfg = match config::get_config(&state.db).await {
        Ok(Some(cfg)) => cfg,
        _ => {
            let err = "No config row found — run /setup first.".to_string();
            return quality_response(&state, None, None, Some(err), is_htmx).await;
        }
    };

    // Each number is read on its own. A bad one refuses the save and
    // hands back the rest of what was typed (the field itself shows its
    // stored value): the refusal used to re-render the saved settings,
    // which dropped every other change on the page.
    let mut refused: Vec<&'static str> = Vec::new();
    let custom_format_cutoff_score = match parse_optional_int(
        &form.custom_format_cutoff_score,
        existing_cfg.custom_format_cutoff_score,
    ) {
        Ok(v) => v,
        Err(_) => {
            refused.push("Upgrade until Custom Format score must be a whole number.");
            existing_cfg.custom_format_cutoff_score
        }
    };
    let custom_format_upgrade_increment = match parse_optional_int(
        &form.custom_format_upgrade_increment,
        existing_cfg.custom_format_upgrade_increment,
    ) {
        Ok(v) if v >= 1 => v,
        _ => {
            refused
                .push("Minimum Custom Format score increment must be a whole number of 1 or more.");
            existing_cfg.custom_format_upgrade_increment
        }
    };
    // Blank is "no minimum" here, where blank keeps the stored value
    // for the two above. A form without the field (a page left open
    // across an upgrade) keeps it.
    let custom_format_minimum_score = match form
        .custom_format_minimum_score
        .as_deref()
        .map(str::trim)
    {
        None => existing_cfg.custom_format_minimum_score,
        Some("") => i32::MIN,
        Some(typed) => match typed.parse::<i32>() {
            Ok(v) => v,
            Err(_) => {
                refused.push(
                    "Minimum Custom Format score must be a whole number. Leave it blank for no minimum.",
                );
                existing_cfg.custom_format_minimum_score
            }
        },
    };
    let cfg = config::Config {
        preferred_groups: form.preferred_groups.trim().to_string(),
        blocked_groups: form.blocked_groups.trim().to_string(),
        strict_preferred_groups: form.strict_preferred_groups.is_some(),
        preferred_source: validate_source(&form.preferred_source, "web"),
        preferred_resolution: validate_resolution(&form.preferred_resolution, "1080"),
        cutoff_source: validate_cutoff_source(&form.cutoff_source, "bluray"),
        cutoff_resolution: validate_resolution(&form.cutoff_resolution, "1080"),
        proper_policy: if form.proper_policy.trim().is_empty() {
            existing_cfg.proper_policy.clone()
        } else {
            crate::services::source::ProperPolicy::from_str(&form.proper_policy)
                .as_str()
                .to_string()
        },
        custom_format_cutoff_score,
        custom_format_upgrade_increment,
        custom_format_minimum_score,
        finished_series_quality: match form.finished_series_quality.as_str() {
            "same" | "prefer_bd" | "bd_only" => form.finished_series_quality,
            _ => "prefer_bd".to_string(),
        },
        prefer_subs: form.prefer_subs == "1",
        upgrade_search_enabled: form.upgrade_search_enabled.is_some(),
        seadex_enabled: form.seadex_enabled.is_some(),
        default_custom_query_tokens: form
            .default_custom_query_tokens
            .unwrap_or_default()
            .trim()
            .to_string(),
        ..existing_cfg
    };
    // The order that was picked, for an answer that is not a save: the
    // rows are otherwise marked from the stored column, so a refused
    // save put the select back to the saved order and the pick was
    // lost without a word.
    let typed_sort = form
        .search_default_sort
        .as_deref()
        .and_then(crate::handlers::search::SearchSort::from_slug);
    if let Some(first) = refused.first() {
        return quality_answer(
            &state,
            Some(cfg),
            None,
            Some(first.to_string()),
            is_htmx,
            typed_sort,
        )
        .await;
    }

    let mut saved = config::save_config(&state.db, &cfg)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    // The Search page's order has its own column and writer
    // (`config::set_search_default_sort`). Only a slug the page knows
    // is stored, so the column never holds what the page cannot read.
    if saved.is_ok()
        && let Some(sort) = form
            .search_default_sort
            .as_deref()
            .and_then(crate::handlers::search::SearchSort::from_slug)
    {
        saved = config::set_search_default_sort(&state.db, sort.slug())
            .await
            .map_err(|e| e.to_string());
    }
    if let Err(e) = saved {
        logger::error(
            &state.db,
            LogCategory::System,
            "Failed to save Quality settings",
            &e,
        )
        .await;
        return quality_answer(
            &state,
            Some(cfg),
            None,
            Some(format!("Failed to save: {}", e)),
            is_htmx,
            typed_sort,
        )
        .await;
    }
    // See `settings_general_submit` for the lock-drop rationale.
    drop(_guard);

    logger::info(
        &state.db,
        LogCategory::System,
        "Settings saved (Quality)",
        "",
    )
    .await;

    quality_response(
        &state,
        Some(cfg),
        Some("Settings saved.".to_string()),
        None,
        is_htmx,
    )
    .await
}

/// Render the Quality response in either HTMX (subform partial) or
/// non-HTMX (full SettingsTemplate) shape. Mirrors `general_response`.
async fn quality_response(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    error: Option<String>,
    is_htmx: bool,
) -> Response {
    quality_answer(state, cfg, message, error, is_htmx, None).await
}

/// `quality_response` for an answer that has to show what was typed
/// and not what is stored: `typed_sort` is the Search page order the
/// form posted, which lives outside `Config` and so does not ride in
/// `cfg`.
async fn quality_answer(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    error: Option<String>,
    is_htmx: bool,
    typed_sort: Option<crate::handlers::search::SearchSort>,
) -> Response {
    let cfg = match cfg {
        Some(c) => c,
        None => match config::get_config(&state.db).await {
            Ok(Some(c)) => c,
            _ => config::Config::default(),
        },
    };

    if is_htmx {
        return Html(
            QualityFormPartial {
                custom_format_min_score_display: min_score_display(cfg.custom_format_minimum_score),
                search_sorts: match typed_sort {
                    Some(sort) => crate::handlers::search::SearchSort::choices(sort),
                    None => search_sort_choices(&state.db).await,
                },
                config: cfg,
                message,
                error,
            }
            .render()
            .unwrap_or_default(),
        )
        .into_response();
    }

    // Non-HTMX: shared template path. See `general_response` for the
    // `cfg_override` rationale.
    let template = build_settings_template(
        state,
        Some("quality".to_string()),
        None,
        message,
        error,
        None,
        Some(cfg),
    )
    .await;
    Html(template.render().unwrap_or_default()).into_response()
}

/// Issue #129 completion — Integrations tab dedicated POST
/// handler. Owns Jellyfin URL+key, Sonarr/Radarr API enable+key,
/// grab_preview_mode, external_sync_interval_minutes, and the legacy
/// single-slot download-client columns (preserved verbatim through
/// the hidden inputs in `integrations.html` so a stale tab can't
/// blank them).
///
/// Side effect: when both jellyfin_url and jellyfin_api_key are set,
/// runs a connection test and surfaces the result in the save toast +
/// updates `state.jellyfin`. Matches the legacy bulk handler's
/// `if active_tab == "integrations"` block.
pub async fn settings_integrations_submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<IntegrationsForm>,
) -> Response {
    // Hold `CONFIG_WRITE_LOCK` — see `settings_general_submit` for the
    // read-modify-write race rationale. We drop the lock explicitly
    // after `save_config` completes (below) so the Jellyfin
    // connection-test side effect — which can hang for the full
    // connect-timeout when the URL points at an unreachable host —
    // doesn't block other Settings saves on its network round trip.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let existing_cfg = match config::get_config(&state.db).await {
        Ok(Some(cfg)) => cfg,
        _ => {
            let err = "No config row found — run /setup first.".to_string();
            return integrations_response(&state, None, None, Some(err), is_htmx).await;
        }
    };
    // A refusal is decided here and answered once the form's values are
    // in `cfg` below, so the answer holds what was typed. It used to
    // re-render the saved settings, dropping every other change on the
    // page along with the one that was refused.
    let mut refused = shim_key_error(
        form.sonarr_api_key.as_deref(),
        form.radarr_api_key.as_deref(),
        Some(&existing_cfg),
    );

    // The legacy single-slot client passwords are no longer posted
    // (nothing reads them since the `download_clients` table); keep
    // whatever is stored. The Jellyfin key is write-only.
    let jellyfin_api_key = match crate::handlers::secret_field::resolve(
        form.jellyfin_api_key.trim(),
        Some((
            existing_cfg.jellyfin_api_key.as_str(),
            existing_cfg.jellyfin_url.as_str(),
        )),
        form.jellyfin_url.trim(),
    ) {
        Ok(key) => key,
        Err(e) => {
            if refused.is_none() {
                refused = Some(format!("Media server: {e}"));
            }
            existing_cfg.jellyfin_api_key.clone()
        }
    };
    let cfg = config::Config {
        active_client: match form.active_client.trim() {
            "deluge" => "deluge".to_string(),
            "transmission" => "transmission".to_string(),
            "rtorrent" => "rtorrent".to_string(),
            _ => "qbittorrent".to_string(),
        },
        qbit_url: form.qbit_url.trim().to_string(),
        qbit_user: form.qbit_user.trim().to_string(),
        qbit_pass: existing_cfg.qbit_pass.clone(),
        qbit_category: form.qbit_category.trim().to_string(),
        qbit_download_path: form
            .qbit_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        deluge_url: form.deluge_url.trim().trim_end_matches('/').to_string(),
        deluge_password: existing_cfg.deluge_password.clone(),
        deluge_label: sanitize_label(&form.deluge_label),
        deluge_download_path: form
            .deluge_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        transmission_url: form
            .transmission_url
            .trim()
            .trim_end_matches('/')
            .to_string(),
        transmission_user: form.transmission_user.trim().to_string(),
        transmission_password: existing_cfg.transmission_password.clone(),
        transmission_label: sanitize_label(&form.transmission_label),
        transmission_download_path: form
            .transmission_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        rtorrent_url: form.rtorrent_url.trim().trim_end_matches('/').to_string(),
        rtorrent_user: form.rtorrent_user.trim().to_string(),
        rtorrent_password: existing_cfg.rtorrent_password.clone(),
        rtorrent_label: sanitize_label(&form.rtorrent_label),
        rtorrent_download_path: form
            .rtorrent_download_path
            .trim()
            .trim_end_matches('/')
            .to_string(),
        jellyfin_url: form.jellyfin_url.trim().trim_end_matches('/').to_string(),
        jellyfin_api_key,
        media_server_kind: match form.media_server_kind.as_deref() {
            Some(kind) => MediaServerKind::parse(kind).as_str().to_string(),
            None => existing_cfg.media_server_kind.clone(),
        },
        write_nfo_files: match form.write_nfo_files_shown {
            Some(_) => form.write_nfo_files.is_some(),
            None => existing_cfg.write_nfo_files,
        },
        sonarr_enabled: form.sonarr_enabled.is_some(),
        sonarr_api_key: form.sonarr_api_key.unwrap_or_default().trim().to_string(),
        radarr_enabled: form.radarr_enabled.is_some(),
        radarr_api_key: form.radarr_api_key.unwrap_or_default().trim().to_string(),
        // The picker moved to General → Grabbing; an Integrations save
        // never touches it.
        grab_preview_mode: existing_cfg.grab_preview_mode.clone(),
        external_sync_interval_minutes: resolve_external_sync_interval_minutes(
            form.external_sync_interval_minutes,
            Some("integrations"),
            Some(existing_cfg.external_sync_interval_minutes),
        ),
        ..existing_cfg
    };
    // The linked account's options as the form has them, for an answer
    // that is not a save: they are another table's, so `cfg` does not
    // carry them, and a refused save used to draw the boxes from the
    // database, undoing what was ticked without a word.
    let typed_prefs =
        form.ext_prefs
            .is_some()
            .then(|| crate::models::external_accounts::ImportPreferences {
                import_watching: form.ext_import_watching.is_some(),
                import_planning: form.ext_import_planning.is_some(),
                import_paused: form.ext_import_paused.is_some(),
                import_dropped: form.ext_import_dropped.is_some(),
                import_completed: form.ext_import_completed.is_some(),
                skip_already_watched: form.ext_skip_already_watched.is_some(),
            });
    if let Some(err) = refused {
        return integrations_render(
            &state,
            Some(cfg),
            None,
            None,
            Some(err),
            is_htmx,
            typed_prefs,
        )
        .await;
    }

    let mut saved = config::save_config(&state.db, &cfg)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    // The linked account's options, when the page showed them. Another
    // table and another writer (`external_accounts::update_preferences`).
    if let (true, Some(prefs)) = (saved.is_ok(), typed_prefs) {
        saved = match crate::models::external_accounts::get_current(&state.db).await {
            Ok(Some(account)) => {
                crate::models::external_accounts::update_preferences(&state.db, account.id, prefs)
                    .await
            }
            // Unlinked since the page was drawn: nothing to write to.
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
    }
    if let Err(e) = saved {
        logger::error(
            &state.db,
            LogCategory::System,
            "Failed to save Integrations settings",
            &e,
        )
        .await;
        // The settings row may have been written before the options
        // failed (two tables, two writers): the media server client
        // has to follow what the database now holds either way.
        let mut unused_notices = Vec::new();
        let mut unused_warnings = Vec::new();
        connect_media_server(&state, &cfg, &mut unused_notices, &mut unused_warnings).await;
        return integrations_render(
            &state,
            Some(cfg),
            None,
            None,
            Some(format!("Failed to save: {}", e)),
            is_htmx,
            typed_prefs,
        )
        .await;
    }
    // Drop before the Jellyfin connection-test side effect: that
    // network probe is the slow path of this handler and there's no
    // reason to make a concurrent saver on a different tab wait
    // through it.
    drop(_guard);

    logger::info(
        &state.db,
        LogCategory::System,
        "Settings saved (Integrations)",
        "",
    )
    .await;

    let mut notices = vec!["Settings saved.".to_string()];
    let mut warnings: Vec<String> = Vec::new();

    // Side effect: the media server is tried on save, so the user hears
    // at once whether what they entered reaches a server: connected is
    // part of the confirmation toast, a failure is a warning that stays
    // on the page. Updates `state.jellyfin` so every other request that
    // reads it sees the live (or cleared) client.
    connect_media_server(&state, &cfg, &mut notices, &mut warnings).await;

    integrations_render(
        &state,
        Some(cfg),
        Some(notices.join(" ")),
        (!warnings.is_empty()).then(|| warnings.join(" ")),
        None,
        is_htmx,
        None,
    )
    .await
}

/// Render the Integrations response in either HTMX (subform partial)
/// or non-HTMX (full SettingsTemplate) shape. Mirrors
/// `general_response` / `quality_response` but also threads the
/// external_account through (the partial uses it for the linked-
/// account legend badges + the prefs section).
async fn integrations_response(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    error: Option<String>,
    is_htmx: bool,
) -> Response {
    integrations_render(state, cfg, message, None, error, is_htmx, None).await
}

/// `integrations_response` with the warning a save that went through
/// can carry (see `SettingsTemplate::warning`), and, for an answer
/// that is not a save, the linked account's import options as the form
/// posted them (`typed_prefs`), drawn in place of the stored ones.
async fn integrations_render(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    warning: Option<String>,
    error: Option<String>,
    is_htmx: bool,
    typed_prefs: Option<crate::models::external_accounts::ImportPreferences>,
) -> Response {
    let cfg = match cfg {
        Some(c) => c,
        None => match config::get_config(&state.db).await {
            Ok(Some(c)) => c,
            _ => config::Config::default(),
        },
    };

    if is_htmx {
        // The partial needs the linked-account view for its legend
        // badge + prefs section. Fetch on the HTMX path only — the
        // non-HTMX path goes through `build_settings_template` which
        // does this in parallel with the rest of the fan-out.
        let mut external_account = crate::models::external_accounts::get_current(&state.db)
            .await
            .ok()
            .flatten()
            .map(ExternalAccountView::from_model);
        if let (Some(view), Some(typed)) = (external_account.as_mut(), typed_prefs) {
            view.import_watching = typed.import_watching;
            view.import_planning = typed.import_planning;
            view.import_paused = typed.import_paused;
            view.import_dropped = typed.import_dropped;
            view.import_completed = typed.import_completed;
            view.skip_already_watched = typed.skip_already_watched;
        }
        return Html(
            IntegrationsFormPartial {
                config: cfg,
                message,
                warning,
                error,
                external_account,
                sync_exclusions: crate::models::sync_exclusions::list(&state.db)
                    .await
                    .unwrap_or_default(),
            }
            .render()
            .unwrap_or_default(),
        )
        .into_response();
    }

    // Non-HTMX: shared template path. See `general_response` for the
    // `cfg_override` rationale.
    let mut template = build_settings_template(
        state,
        Some("integrations".to_string()),
        None,
        message,
        error,
        None,
        Some(cfg),
    )
    .await;
    template.warning = warning;
    Html(template.render().unwrap_or_default()).into_response()
}

// ─────────────────────────────────────────────────────────────────────────
// Release group source map CRUD
// ─────────────────────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct GroupUpsertForm {
    group_name: String,
    source: String,
    confidence: Option<f32>,
    notes: Option<String>,
}

#[derive(Deserialize)]
pub struct GroupDeleteForm {
    pub group_name: String,
}

/// Upsert a user-edited row in `group_source_map`. Silently no-ops on an
/// empty group name or unknown source. Redirects back to the groups tab
/// regardless so the user sees the updated list.
pub async fn settings_groups_upsert(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<GroupUpsertForm>,
) -> Response {
    let name = form.group_name.trim();
    if name.is_empty() {
        return crate::handlers::responses::htmx_aware_redirect(is_htmx, "/settings?tab=groups");
    }
    let source = Source::from_str(&form.source);
    if source == Source::Unknown {
        return crate::handlers::responses::htmx_aware_redirect(is_htmx, "/settings?tab=groups");
    }
    let confidence = form.confidence.unwrap_or(0.95).clamp(0.0, 1.0);
    let notes = form.notes.unwrap_or_default();
    let notes = notes.trim();

    // The page it lands on says what happened. A save used to come back
    // with no word either way, and a failed one was only in the log.
    let outcome = match group_source_map::upsert_user_edit(
        &state.db, name, source, confidence, notes,
    )
    .await
    {
        Ok(_) => {
            logger::info(
                &state.db,
                LogCategory::System,
                &format!("Group source updated: {}", name),
                source.as_str(),
            )
            .await;
            format!("msg={}", urlencoding::encode(&format!("Saved {name}.")))
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Group source upsert failed",
                &e.to_string(),
            )
            .await;
            format!(
                "err={}",
                urlencoding::encode(&format!("Could not save {name}: {e}"))
            )
        }
    };
    crate::handlers::responses::htmx_aware_redirect(
        is_htmx,
        &format!("/settings?tab=groups&{outcome}"),
    )
}

/// Delete a row from `group_source_map` by group name. Works on both seeded
/// and user-edited rows — seeded rows will be re-inserted on the next
/// startup via `seed_defaults`, so deletes of seeds are effectively a
/// one-session reset.
pub async fn settings_groups_delete(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<GroupDeleteForm>,
) -> Response {
    let name = form.group_name.trim();
    if name.is_empty() {
        return if is_htmx {
            // Empty name from HTMX is a programmer error (the form
            // should have a hidden input); 400 makes it visible in
            // devtools rather than silently no-op'ing the row removal.
            StatusCode::BAD_REQUEST.into_response()
        } else {
            Redirect::to("/settings?tab=groups").into_response()
        };
    }
    match group_source_map::delete(&state.db, name).await {
        Ok(_) => {
            logger::info(
                &state.db,
                LogCategory::System,
                &format!("Group source deleted: {}", name),
                "",
            )
            .await;
            // HTMX migration (issue #129) — empty 200 lets the row form's
            // `hx-target="closest tr" hx-swap="outerHTML"` remove the row.
            if is_htmx {
                StatusCode::OK.into_response()
            } else {
                Redirect::to("/settings?tab=groups").into_response()
            }
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Group source delete failed",
                &e.to_string(),
            )
            .await;
            if is_htmx {
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            } else {
                Redirect::to("/settings?tab=groups").into_response()
            }
        }
    }
}

/// Side effect of a save that can change the media server connection:
/// test it and say how that went in the save's answer, then make the
/// live client the saved connection.
///
/// **The live client is the saved connection whether the test passed or
/// not**, as at boot, which installs it untested. It used to be "the
/// tested one or none": any Connections save while the server was
/// restarting dropped the client, and every refresh after an import was
/// skipped until another save or a restart, with a warning that read as
/// a passing connection problem. Only a cleared address or key
/// disconnects.
async fn connect_media_server(
    state: &AppState,
    cfg: &config::Config,
    notices: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let Some(client) = JellyfinClient::from_config(cfg) else {
        install_saved_media_server(state).await;
        return;
    };
    let server = client.label();
    match client.test_connection().await {
        Ok(info) => {
            let label = if info.server_name.trim().is_empty() {
                format!("{server} ({})", info.version)
            } else {
                format!(
                    "{server} {} ({}) connected.",
                    info.server_name, info.version
                )
            };
            logger::info(
                &state.db,
                LogCategory::Jellyfin,
                &format!("{} connected", label),
                &cfg.jellyfin_url,
            )
            .await;
            notices.push(label);
        }
        Err(e) => {
            logger::error(&state.db, LogCategory::Jellyfin, "Connection failed", &e).await;
            // The client's messages are sentences already.
            warnings.push(format!(
                "{server} connection failed: {}.",
                e.trim_end_matches('.')
            ));
        }
    }
    install_saved_media_server(state).await;
}

/// Make the live media server client the one the saved settings name.
/// Read from the database after the test, not taken from the save that
/// asked: the test runs outside `CONFIG_WRITE_LOCK` and can take ten
/// seconds, and a save that finished its slow test last used to put its
/// own, older connection over a newer save's. A failed read leaves the
/// client as it is.
async fn install_saved_media_server(state: &AppState) {
    if let Ok(saved) = config::get_config(&state.db).await {
        *state.jellyfin.write().await = saved.as_ref().and_then(JellyfinClient::from_config);
    }
}

#[utoipa::path(
    post,
    path = "/api/jellyfin/test",
    tag = "System",
    summary = "Test the media server connection",
    description = "Test connectivity to a Jellyfin, Emby or Plex server (`media_server_kind`, Jellyfin when absent) with the provided URL and API key. \
                   Returns an HTML fragment (Phase 1.5 grab-bag, issue #129) — `hx-swap=innerHTML` \
                   on the result span renders the message inline. Always 200 so HTMX swaps in both \
                   success and failure cases (htmx 2.x default error policy skips the swap on 4xx/5xx).",
    request_body = JellyfinTestForm,
    responses(
        (status = 200, description = "Result rendered as an HTML fragment (success or failure)"),
    ),
)]
pub async fn jellyfin_test(
    State(state): State<AppState>,
    Form(form): Form<JellyfinTestForm>,
) -> Response {
    // The key field is write-only: blank stands for the saved key while
    // the URL keeps its host (`handlers::secret_field`).
    let saved = config::get_config(&state.db).await.ok().flatten();
    let api_key = match crate::handlers::secret_field::resolve(
        form.jellyfin_api_key.trim(),
        saved
            .as_ref()
            .map(|c| (c.jellyfin_api_key.as_str(), c.jellyfin_url.as_str())),
        form.jellyfin_url.trim(),
    ) {
        Ok(key) => key,
        Err(message) => return ConnectionTestResultPartial { ok: false, message }.into_html_ok(),
    };
    let client = JellyfinClient::new(
        MediaServerKind::parse(&form.media_server_kind),
        form.jellyfin_url.trim(),
        &api_key,
    );
    let server = client.label();

    let result = match client.test_connection().await {
        Ok(info) => ConnectionTestResultPartial {
            ok: true,
            message: if info.server_name.trim().is_empty() {
                format!("Connected to {server} {}", info.version)
            } else {
                format!(
                    "Connected to {server} {} ({})",
                    info.server_name, info.version
                )
            },
        },
        Err(err) => ConnectionTestResultPartial {
            ok: false,
            message: err,
        },
    };
    result.into_html_ok()
}

#[utoipa::path(
    get,
    path = "/api/health",
    tag = "System",
    summary = "Health check",
    description = "Returns connection status of the active download client and the media server (under the `jellyfin` key, whichever kind is configured).",
    responses(
        (status = 200, description = "Health status", body = serde_json::Value),
    ),
)]
pub async fn api_health(State(state): State<AppState>) -> Json<serde_json::Value> {
    let download_client_status = {
        let client = state.default_download_client().await;
        match client {
            Some(c) => {
                // Emit `type` on both Ok and Err so the template JS
                // can route the Disconnected badge to the right
                // fieldset when test() fails (daemon down, wrong
                // creds). Without this, a configured-but-failing
                // client renders no badge at all.
                let impl_name = c.sonarr_impl_name();
                match c.test().await {
                    Ok(version) => serde_json::json!({
                        "ok": true,
                        "message": format!("{} {}", impl_name, version),
                        "type": impl_name,
                    }),
                    Err(e) => serde_json::json!({
                        "ok": false,
                        "message": e,
                        "type": impl_name,
                    }),
                }
            }
            None => serde_json::json!({"ok": false, "message": "Not configured"}),
        }
    };

    let jellyfin_status = {
        let client = state.jellyfin.read().await.clone();
        match client {
            Some(c) => match c.test_connection().await {
                Ok(info) => {
                    let label = if info.server_name.trim().is_empty() {
                        format!("{} {}", c.label(), info.version)
                    } else {
                        format!("{} ({})", info.server_name, info.version)
                    };
                    serde_json::json!({"ok": true, "message": label})
                }
                Err(e) => serde_json::json!({"ok": false, "message": e}),
            },
            None => serde_json::json!({"ok": false, "message": "Not configured"}),
        }
    };

    Json(serde_json::json!({
        "download_client": download_client_status,
        "jellyfin": jellyfin_status,
    }))
}

#[utoipa::path(
    post,
    path = "/api/jellyfin/refresh",
    tag = "System",
    summary = "Refresh the media server's library",
    description = "Trigger a library scan in the connected media server to pick up newly added media. \
                   Returns an HTML fragment for HTMX swap into the test-result span; always 200 \
                   (see /api/jellyfin/test for the swap-on-error rationale).",
    responses(
        (status = 200, description = "Result rendered as an HTML fragment (success or failure)"),
    ),
)]
pub async fn jellyfin_refresh(State(state): State<AppState>) -> Response {
    let client = {
        let jellyfin = state.jellyfin.read().await;
        jellyfin.as_ref().cloned()
    };
    let result = match client {
        None => ConnectionTestResultPartial {
            ok: false,
            message: "No media server connected. Save a working connection first.".to_string(),
        },
        Some(c) => match c.refresh_library().await {
            Ok(()) => ConnectionTestResultPartial {
                ok: true,
                message: format!("{} library refresh queued", c.label()),
            },
            Err(err) => ConnectionTestResultPartial {
                ok: false,
                message: err,
            },
        },
    };
    result.into_html_ok()
}

#[cfg(test)]
mod tests;

/// `POST /settings/sync-exclusions/{id}/delete`: let the watch-list
/// sync add a removed series again.
#[utoipa::path(
    post,
    path = "/settings/sync-exclusions/{id}/delete",
    tag = "Settings",
    summary = "Delete a watch-list sync exclusion",
    description = "Removes the exclusion so the next AniList / MyAnimeList sync may add the series again. Renders the Integrations tab (the region partial for an HTMX request).",
    params(("id" = i64, Path, description = "Exclusion id")),
    responses((status = 200, description = "The Integrations tab, re-rendered")),
)]
pub async fn sync_exclusion_delete(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    axum::extract::Path(id): axum::extract::Path<i64>,
) -> Response {
    let (message, error) = match crate::models::sync_exclusions::delete(&state.db, id).await {
        Ok(true) => (
            Some("Exclusion removed. The next sync may add the series again.".to_string()),
            None,
        ),
        Ok(false) => (None, Some("That exclusion no longer exists.".to_string())),
        Err(e) => (None, Some(format!("Could not remove the exclusion: {e}"))),
    };
    if !is_htmx {
        return integrations_response(&state, None, message, error, is_htmx).await;
    }
    // The field alone, with what happened as a toast. Swapping the
    // whole Connections region here drew the saved settings over
    // whatever the page had unsaved.
    let linked = crate::models::external_accounts::get_current(&state.db)
        .await
        .ok()
        .flatten()
        .is_some();
    let sync_exclusions = crate::models::sync_exclusions::list(&state.db)
        .await
        .unwrap_or_default();
    let (exclusion_notice, exclusion_notice_kind) = match (message, error) {
        (_, Some(error)) => (error, "error"),
        (Some(message), None) => (message, "success"),
        (None, None) => (String::new(), ""),
    };
    Html(
        SyncExclusionsPartial {
            show_sync_exclusions: linked || !sync_exclusions.is_empty(),
            sync_exclusions,
            exclusion_notice,
            exclusion_notice_kind,
        }
        .render()
        .unwrap_or_default(),
    )
    .into_response()
}

/// The Connections form's "Sync exclusions" field by itself: what
/// "Allow again" swaps in.
#[derive(Template)]
#[template(path = "partials/settings/sync_exclusions.html")]
struct SyncExclusionsPartial {
    show_sync_exclusions: bool,
    sync_exclusions: Vec<crate::models::sync_exclusions::SyncExclusion>,
    exclusion_notice: String,
    exclusion_notice_kind: &'static str,
}
