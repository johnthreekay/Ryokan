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
    anibridge::SeasonNumbers,
    custom_formats as cf_service,
    jellyfin::{JellyfinClient, MediaServerKind},
    library_root, logger,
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

/// Serializes every Settings save's read-modify-write of the `config` row.
/// Each save reads the row, builds a new `Config` by struct update and
/// writes it back, so two saves at once (Settings open in two tabs) would
/// let the second overwrite the first's changes. A process mutex suffices
/// because Ryokan runs as one process.
pub(crate) static CONFIG_WRITE_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// A custom format row as the Custom Formats tab shows it: its parse error,
/// if any, and the condition pills.
pub struct CustomFormatView {
    pub row: cf_model::CustomFormatRow,
    pub parse_error: Option<String>,
    /// Read from the row's JSON, since the compiled form drops each
    /// spec's `name`. Empty for rows that fail to parse.
    pub spec_labels: Vec<SpecLabelView>,
}

pub struct SpecLabelView {
    pub name: String,
    pub implementation: String,
    pub negate: bool,
    pub required: bool,
}

/// The condition pills of a stored format, read from its JSON as a loose
/// `Value` (the compiled form has no `name`). Empty on a parse failure,
/// which `parse_error` already reports.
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

/// A custom format row in the editor, with the `trash_description` from
/// its JSON so the TRaSH Guides context survives an edit.
pub struct CustomFormatEditView {
    pub row: cf_model::CustomFormatRow,
    pub trash_description: Option<String>,
    /// The row's JSON over several lines. Imports and the built-in formats
    /// store it on one line.
    pub json_pretty: String,
}

/// `json` indented, keys in their written order (`serde_json` is built
/// with `preserve_order`). Text that doesn't parse is returned as is.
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

/// The JSON body's non-empty `trash_description`, if any. `None` on a parse
/// error: the raw JSON still renders in the editor.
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
    /// Settings → General → File naming.
    naming: NamingPanel,
    /// Settings → General → Display → Theme.
    theme_picker: theme::Picker,
    groups: Vec<group_source_map::GroupSourceEntry>,
    suggestions: Vec<group_source_map::GroupSuggestion>,
    custom_formats: Vec<CustomFormatView>,
    custom_format_edit: Option<CustomFormatEditView>,
    /// The minimum-score input's value: empty for the `i32::MIN` "no
    /// minimum" sentinel.
    custom_format_min_score_display: String,
    /// The Search page order's rows (Quality & Releases), the saved
    /// one marked.
    search_sorts: Vec<crate::handlers::search::SortChoice>,
    /// Whose season numbers Seerr sends (Connections).
    sonarr_season_numbers: SeasonNumbers,
    /// A problem beside a save that went through (a media root Ryokan
    /// can't reach, a media server that didn't answer). Save confirmations
    /// are toasts, so this is the only on-page trace and stays until the
    /// next save. Set by General and Connections after
    /// `build_settings_template`.
    warning: Option<String>,
    /// General only.
    media_root_notice: MediaRootNotice,
    /// Set when a custom format import hit name collisions: the tab shows
    /// an overwrite / rename / skip choice for each.
    custom_format_import_review: Option<ImportReviewView>,
    message: Option<String>,
    error: Option<String>,
    version: &'static str,
    /// The linked AniList or MAL account, if any. Holds no tokens: those
    /// exist only in memory during outbound calls, never in a page.
    external_account: Option<ExternalAccountView>,
    /// Series kept off the watch-list sync (Settings → Integrations
    /// lists them with an "Allow again" button).
    sync_exclusions: Vec<crate::models::sync_exclusions::SyncExclusion>,
    /// `config.title_language`, for `base.html`'s pre-paint script, so a
    /// fresh browser shows titles in the saved language.
    title_language: String,
    /// Torznab / newznab indexer rows for the Indexers tab.
    indexers: Vec<crate::models::indexers::Indexer>,
    /// The Indexers tab's picker grid, from the static catalog. Each card
    /// opens the add modal pre-filled (`openIndexerAddModal` in
    /// `static/js/settings.js`).
    indexer_catalog: &'static [crate::services::indexer_catalog::SeededIndexer],
    /// Every download client, default first, then by name
    /// (`models::download_clients::list_all`).
    download_clients: Vec<crate::models::download_clients::DownloadClientRow>,
    /// True when no client of that protocol exists yet, so the Add modal
    /// pre-checks Default. `DownloadClientsListPartial` carries the same
    /// fields for the HTMX partial.
    first_torrent_client: bool,
    first_usenet_client: bool,
    /// Probed status by client id from the shared cache, so the list
    /// renders each pill server-side, as `DownloadClientsListPartial`
    /// does.
    cached_status: std::collections::HashMap<i64, crate::DcStatusEntry>,
    /// Direct RSS feeds (e.g. SubsPlease), listed on the Indexers tab.
    direct_rss_feeds: Vec<crate::models::direct_rss_feeds::DirectRssFeed>,
    /// Scoped API keys, newest first. Later changes go through the JSON
    /// endpoints under `/api/api-keys/*`.
    api_keys: Vec<crate::models::api_key::ApiKey>,
}

/// The Settings card's view of an `ExternalAccount`, without the tokens.
pub(crate) struct ExternalAccountView {
    pub provider: String,
    pub provider_label: &'static str,
    pub username: String,
    /// Raw AniList `score_format` (e.g. `POINT_10_DECIMAL`);
    /// `score_format_label` is what the page shows.
    #[allow(dead_code)]
    pub score_format: String,
    pub import_watching: bool,
    pub import_planning: bool,
    pub import_paused: bool,
    pub import_dropped: bool,
    pub import_completed: bool,
    pub skip_already_watched: bool,
    /// MAL entries the last sync couldn't map to AniList. Shown only when
    /// above 0 for a MAL account (AniList never defers).
    pub last_sync_deferred_count: i64,
    /// Set when the provider rejected the credentials: the card shows
    /// "Re-link required". Cleared by the next successful sync.
    pub last_sync_auth_failed: bool,
    /// "4 minutes ago" style label for the last successful sync, or
    /// "Never".
    pub last_sync_label: String,
    /// The label's `data-ts`, which base.js keeps ticking. `None` before
    /// the first successful sync.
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

/// "Just now", "4 minutes ago", "2 hours ago", "3 days ago", or "Never"
/// for `None`: the largest whole unit, as Sonarr shows it.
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

/// The Search page order's rows, the saved one marked. The column
/// (`config.search_default_sort`) is outside `Config`, so it is read here.
async fn search_sort_choices(db: &sqlx::SqlitePool) -> Vec<crate::handlers::search::SortChoice> {
    use crate::handlers::search::SearchSort;
    let saved = SearchSort::from_slug(&config::get_search_default_sort(db).await)
        .unwrap_or(SearchSort::Score);
    SearchSort::choices(saved)
}

#[derive(Deserialize)]
pub struct SettingsQuery {
    tab: Option<String>,
    /// On the Custom Formats tab, the row the editor opens prefilled.
    edit_id: Option<i64>,
    /// Flash message after a POST-redirect. Validation errors re-render
    /// inline instead, keeping the form state.
    msg: Option<String>,
    err: Option<String>,
}

#[derive(Deserialize)]
pub struct SettingsForm {
    tab: Option<String>,
    /// `qbittorrent` (also any unknown value), `deluge`, `transmission`
    /// or `rtorrent`.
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
    /// Opt-in: auto-search when a series' monitoring mode changes.
    search_on_monitoring_change: Option<String>,
    /// Opt-out for the manual Search page's auto-add.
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
    /// Recycle bin.
    #[serde(default)]
    recycle_bin_path: String,
    #[serde(default = "default_recycle_bin_age_days")]
    recycle_bin_age_days: i64,
    /// Hours a finished download may sit with nothing importable before
    /// it is marked failed; 0 = never.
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
    /// When the interactive file picker opens: `batches_only` (default,
    /// multi-file torrents) or `never` (one-click grabs). General tab,
    /// Grabbing; other tabs' saves keep the stored value.
    #[serde(default)]
    grab_preview_mode: Option<String>,
    /// General tab, Grabbing.
    #[serde(default)]
    auto_grab_on_add: Option<String>,
    /// Watch-list sync interval in minutes, clamped to 15..=10080 on save.
    /// `None` (field absent) keeps the stored value.
    #[serde(default, deserialize_with = "posted_interval")]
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

/// The Connections tab's form. The legacy single-slot download-client
/// columns (`qbit_*`, `deluge_*`, `transmission_*`, `rtorrent_*`) ride
/// along as hidden inputs and are saved verbatim so a save doesn't blank
/// them; the `download_clients` table is what the app runs on.
#[derive(Deserialize)]
pub struct IntegrationsForm {
    // Every String defaults to empty so a POST missing a field (a hand
    // written request, a template without a hidden input) still parses
    // instead of answering 422.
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
    /// Absent from an older page; the save keeps the stored kind rather
    /// than falling back to Jellyfin.
    #[serde(default)]
    media_server_kind: Option<String>,
    /// The Media Server card's files switch. `write_nfo_files_shown` is a
    /// hidden field beside it: an unticked box posts nothing, so without
    /// it a form from an older page would turn the switch off.
    #[serde(default)]
    write_nfo_files: Option<String>,
    #[serde(default)]
    write_nfo_files_shown: Option<String>,
    /// Checkboxes and their API keys: absent maps to `None`.
    #[serde(default)]
    sonarr_enabled: Option<String>,
    #[serde(default)]
    sonarr_api_key: Option<String>,
    /// Whose season numbers Seerr sends (`anibridge::SeasonNumbers`). Not
    /// a field of `Config`: absent keeps the stored one.
    #[serde(default)]
    sonarr_season_numbers: Option<String>,
    #[serde(default)]
    radarr_enabled: Option<String>,
    #[serde(default)]
    radarr_api_key: Option<String>,
    /// Watch-list sync interval in minutes. `None` (no account linked,
    /// so no input rendered) keeps the stored value.
    #[serde(default, deserialize_with = "posted_interval")]
    external_sync_interval_minutes: Option<i32>,
    /// The linked account's import options (`external_accounts`, not the
    /// config row). `ext_prefs` is a hidden field rendered with them: an
    /// unticked box posts nothing, so without it a form from a page with
    /// no account linked would read as every option off.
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
    pub sonarr_season_numbers: SeasonNumbers,
}

/// What an Integrations form holds outside `Config`, as posted. A refused
/// save shows it in place of what is stored.
#[derive(Default)]
struct TypedIntegrations {
    prefs: Option<crate::models::external_accounts::ImportPreferences>,
    season_numbers: Option<SeasonNumbers>,
}

/// The Quality & Releases tab's form.
#[derive(Deserialize)]
pub struct QualityForm {
    preferred_groups: String,
    blocked_groups: String,
    /// "Only grab from preferred groups".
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
    /// "Minimum Custom Format Score", the floor automatic search applies.
    /// Blank means no minimum (`i32::MIN`), unlike the two above; an absent
    /// field keeps the stored value.
    #[serde(default)]
    custom_format_minimum_score: Option<String>,
    /// Checkboxes: absent maps to `None`.
    #[serde(default)]
    upgrade_search_enabled: Option<String>,
    #[serde(default)]
    seadex_enabled: Option<String>,
    #[serde(default)]
    default_custom_query_tokens: Option<String>,
    /// The Search page's order when its address names none, as a
    /// `SearchSort` slug. Absent or unknown keeps the saved one.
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

/// The General tab's form. Its save posts only General fields; an HTMX
/// request gets the form region back, others the full page.
#[derive(Deserialize)]
pub struct GeneralForm {
    media_root: String,
    title_language: String,
    /// The RSS master switch (Nyaa, indexers and direct feeds). The Nyaa
    /// feed's own toggle is on the Nyaa card (`/settings/indexers/nyaa`).
    #[serde(default)]
    rss_master_enabled: Option<String>,
    rss_interval_minutes: i32,
    #[serde(default)]
    post_processing_enabled: Option<String>,
    post_processing_mode: String,
    /// Opt-in: auto-search when a series' monitoring mode changes.
    #[serde(default)]
    search_on_monitoring_change: Option<String>,
    /// Opt-out for the manual Search page's auto-add. Off, a grab of a
    /// release not in the library adds nothing.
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
    /// The Grabbing section.
    #[serde(default)]
    grab_preview_mode: Option<String>,
    #[serde(default)]
    auto_grab_on_add: Option<String>,
    /// Recycle bin. Empty disables it.
    #[serde(default)]
    recycle_bin_path: String,
    /// Purge horizon in days; 0 = never auto-purge.
    #[serde(default = "default_recycle_bin_age_days")]
    recycle_bin_age_days: i64,
    /// Hours a finished download may sit with nothing importable before
    /// it is marked failed; 0 = never.
    #[serde(default = "default_import_stall_hours")]
    import_stall_hours: i64,
    /// Naming templates. Empty falls back to the default, so a blank is
    /// never stored.
    #[serde(default)]
    series_folder_format: String,
    #[serde(default)]
    season_folder_format: String,
    #[serde(default)]
    episode_file_format: String,
    /// Scheduled backups.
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

/// The question about a media root that looks like an unmounted share's
/// folder (`library_root::doubted`).
#[derive(Default)]
pub struct MediaRootNotice {
    pub doubted: Option<config::LibraryRoot>,
    /// Shown beside a save that went through, so it is a toast too.
    pub saved: bool,
    /// The answer to its button.
    pub message: Option<String>,
    pub error: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/settings/media_root_notice.html")]
struct MediaRootNoticePartial {
    media_root_notice: MediaRootNotice,
}

#[derive(Template)]
#[template(path = "partials/settings/general_form.html")]
pub struct GeneralFormPartial {
    pub config: config::Config,
    /// Settings → General → File naming.
    pub naming: NamingPanel,
    /// Settings → General → Display → Theme.
    pub theme_picker: theme::Picker,
    pub message: Option<String>,
    pub warning: Option<String>,
    pub media_root_notice: MediaRootNotice,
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
    /// Always 200, failure included: htmx doesn't swap an error response
    /// into its target, so a 502 would leave the spinner showing and the
    /// message unseen.
    pub fn into_html_ok(self) -> Response {
        Html(self.render().unwrap_or_default()).into_response()
    }
}

/// The `grab_preview_mode` to save. The picker is on the General tab, so
/// General saves (and no-tab POSTs) take the form value and other tabs keep
/// the stored one. Unknown values become `batches_only`.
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

/// Watch-list sync interval default and bounds, in minutes.
pub(crate) const EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN: i32 = 30;
pub(crate) const EXTERNAL_SYNC_INTERVAL_FLOOR_MIN: i32 = 15;
pub(crate) const EXTERNAL_SYNC_INTERVAL_CEILING_MIN: i32 = 10080; // 7 days

/// The interval field as posted. One left blank, or holding no whole
/// number, is 0: out of range, so [`resolve_external_sync_interval_minutes`]
/// resets it. An error here would refuse the whole form with a bare 422.
fn posted_interval<'de, D: serde::Deserializer<'de>>(field: D) -> Result<Option<i32>, D::Error> {
    let typed = String::deserialize(field)?;
    Ok(Some(typed.trim().parse().unwrap_or(0)))
}

/// The watch-list sync interval to save. Integrations saves (and no-tab
/// POSTs) take the form value, other tabs keep the stored one, as with
/// `resolve_grab_preview_mode`. A value outside `15..=10080` becomes the
/// 30-minute default rather than the nearest bound: it comes from a hand
/// written or stale form, not a deliberate edge. An absent field keeps the
/// stored value, so a UI bug can't reset a configured interval.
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
            // Out of range: reset to the default. An out-of-range stored
            // value can't be kept either, since no normal save writes one.
            Some(_) => EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN,
            // Field absent: keep the stored value (default on first save).
            None => existing.unwrap_or(EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN),
        }
    } else {
        existing.unwrap_or(EXTERNAL_SYNC_INTERVAL_DEFAULT_MIN)
    }
}

/// The section a Settings address shows: General when none is named or
/// the name is unknown, since the media root, post-processing and file
/// naming are what a new install needs first.
fn normalize_settings_tab(tab: Option<String>) -> String {
    match tab.as_deref() {
        Some("integrations") => "integrations".to_string(),
        Some("quality") => "quality".to_string(),
        Some("custom_formats") => "custom_formats".to_string(),
        Some("groups") => "groups".to_string(),
        Some("general") => "general".to_string(),
        Some("indexers") => "indexers".to_string(),
        Some("downloads") => "downloads".to_string(),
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

/// Every custom format row with its spec count, or its compile error so
/// the tab shows broken rows.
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

/// Group-map suggestions from the user's manual overrides. Two matching
/// overrides is the smallest pattern worth showing; one is noise.
async fn load_suggestions(db: &sqlx::SqlitePool) -> Vec<group_source_map::GroupSuggestion> {
    group_source_map::compute_suggestions(db, 2)
        .await
        .unwrap_or_default()
}

/// Trim a download-client label and strip control characters, falling back
/// to `"ryokan"` when nothing is left. A newline would end rtorrent's
/// inline `d.custom1.set="..."` command early and run the rest as another
/// command.
fn sanitize_label(raw: &str) -> String {
    let filtered: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = filtered.trim();
    if trimmed.is_empty() {
        "ryokan".to_string()
    } else {
        trimmed.to_string()
    }
}

/// The canonical lowercase form of a submitted source, or `default` when
/// `Source::from_str` doesn't recognize it.
fn validate_source(value: &str, default: &str) -> String {
    use crate::services::source::Source;
    let parsed = Source::from_str(value);
    if parsed == Source::Unknown {
        default.to_string()
    } else {
        // Lowercase so later `Source::from_str` reads always succeed.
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

/// `validate_source` that also accepts the BluRay sub-tiers `bluray_remux`
/// and `bluray_bdmv` (read by `source::parse_cutoff_source`).
fn validate_cutoff_source(value: &str, default: &str) -> String {
    if value == "bluray_remux" || value == "bluray_bdmv" {
        return value.to_string();
    }
    validate_source(value, default)
}

/// The bare number of a submitted resolution ("1080", "720"), or `default`
/// when `Resolution::from_str` doesn't recognize it.
fn validate_resolution(value: &str, default: &str) -> String {
    use crate::services::source::Resolution;
    let parsed = Resolution::from_str(value);
    if parsed == Resolution::Unknown {
        default.to_string()
    } else {
        // Stored without the 'p' ("1080", not "1080p").
        parsed.as_str().trim_end_matches('p').to_string()
    }
}

/// The full Settings page, loaded as the GET handler loads it. Save and
/// import handlers call it to re-render in place, choosing the tab,
/// messages and import review.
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
    // The lookups are independent, so they run at once. `cfg_override`
    // skips the config fetch when the caller holds a just-saved `Config`
    // (or, on a save error, the user's unsaved input to show again).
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
    // A decrypt failure (tampered blob, rotated key) renders as nothing
    // linked; the error is in System → Logs. The page must not 500.
    let external_account = external_account_res
        .ok()
        .flatten()
        .map(ExternalAccountView::from_model);

    // A stale edit link to a missing row falls through to the Add form.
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
    let tab = normalize_settings_tab(tab);
    let doubted = if tab == "general" {
        library_root::doubted(&state.db, &cfg).await
    } else {
        None
    };
    SettingsTemplate {
        page: "settings".to_string(),
        tab,
        naming: naming_panel(&cfg),
        config: cfg,
        theme_picker: theme::picker().await,
        groups,
        suggestions,
        custom_formats,
        custom_format_edit,
        custom_format_min_score_display,
        search_sorts: search_sort_choices(&state.db).await,
        sonarr_season_numbers: config::get_sonarr_season_numbers(&state.db).await,
        warning: None,
        media_root_notice: MediaRootNotice {
            doubted,
            saved: msg.is_some(),
            ..Default::default()
        },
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
    // An unknown section (`?tab=api`) redirects to the address of the
    // section shown, so a bookmark doesn't keep the wrong address.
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

/// Shim keys are user-typed, and a short one ("seerr") could be guessed.
/// Checked by every handler that writes them (the Integrations tab and the
/// legacy bulk `POST /settings`), but only for a new or changed key: a
/// short key saved before the minimum existed is what Seerr holds, and
/// refusing it would fail every save of the tab. The tab warns about it
/// instead (`shim_key_is_short`).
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

/// A stored shim key under the minimum, which the Integrations tab warns
/// about.
pub(crate) fn shim_key_is_short(key: &str) -> bool {
    let key = key.trim();
    !key.is_empty() && key.chars().count() < MIN_SHIM_KEY_CHARS
}

pub async fn settings_submit(
    State(state): State<AppState>,
    Form(form): Form<SettingsForm>,
) -> Html<String> {
    // The legacy bulk handler does the same read-modify-write as the tab
    // forms. The UI no longer posts here, but a script still can.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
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
        // Only the General tab owns this checkbox.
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
            // Anything else (an empty value included) is qBittorrent,
            // so a stray value never switches to an unconfigured client.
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
        // Owned by the Connections form; the bulk form never posts it.
        write_nfo_files: existing_cfg
            .as_ref()
            .map(|c| c.write_nfo_files)
            .unwrap_or(true),
        // Quality fields belong to `/settings/quality`. Keep the stored
        // values unless this is a tab=quality POST, so a bulk Integrations
        // save doesn't blank them.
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
        // Owned by the Quality form; the bulk form never posts it.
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
        // Legacy combined tier columns: no longer editable, carried over.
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
        // General fields belong to `/settings/general`. A POST from another
        // tab deserializes them as empty defaults, so keep the stored
        // values unless this is a tab=general POST.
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
        // The RSS master switch is the General tab's; keep it.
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
        // Rotated only by `/settings/autobrr/regenerate-key`, so a stray
        // POST can't break a working webhook.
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
        // Owned by the Quality form.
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
        // Owned by the Quality form.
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
        // Search defaults belong to the Quality tab.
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
        grab_preview_mode: resolve_grab_preview_mode(
            form.grab_preview_mode.as_deref(),
            form.tab.as_deref(),
            existing_cfg.as_ref().map(|c| c.grab_preview_mode.as_str()),
        ),
        external_sync_interval_minutes: resolve_external_sync_interval_minutes(
            form.external_sync_interval_minutes,
            form.tab.as_deref(),
            existing_cfg
                .as_ref()
                .map(|c| c.external_sync_interval_minutes),
        ),
        // Owned by `/settings/indexers/nyaa-pin`.
        nyaa_download_client_id: existing_cfg
            .as_ref()
            .and_then(|c| c.nyaa_download_client_id),
        // Owned by the General tab, where an unticked box is absent.
        manual_search_auto_add: if form.tab.as_deref() == Some("general") {
            form.manual_search_auto_add.is_some()
        } else {
            existing_cfg
                .as_ref()
                .map(|c| c.manual_search_auto_add)
                .unwrap_or(true)
        },
        // Naming templates belong to the General form.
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
        // Scheduled backups belong to the General form.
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

    // The bulk post reads a missing tab as Integrations; only the page's
    // own default section is General.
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
            sonarr_season_numbers: config::get_sonarr_season_numbers(&state.db).await,
            warning: None,
            media_root_notice: MediaRootNotice::default(),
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
    // Release the lock before the slow media-server test below.
    drop(_guard);

    logger::info(&state.db, LogCategory::System, "Settings saved", "").await;
    let mut notices: Vec<String> = vec!["Settings saved.".to_string()];

    // Download clients are edited only through
    // `/settings/download-clients/*`; this save doesn't touch them.
    let _ = &existing_cfg; // legacy compat: still read elsewhere

    if active_tab == "integrations" {
        // The legacy `qbit_url`-style fields are saved so a stale tab
        // doesn't blank them, but nothing runs on them.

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
        sonarr_season_numbers: config::get_sonarr_season_numbers(&state.db).await,
        warning: None,
        media_root_notice: MediaRootNotice::default(),
        custom_format_import_review: None,
        // Joined with a space, not `<br>`: the template escapes `message`,
        // and each notice is a full sentence.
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

/// `POST /settings/general`: saves only the General fields, keeping every
/// other tab's from the stored row, and returns the form partial (HTMX) or
/// the full page.
pub async fn settings_general_submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<GeneralForm>,
) -> Response {
    // Held from `get_config` to `save_config` so another save can't land
    // in between and be overwritten.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let existing_cfg = match config::get_config(&state.db).await {
        Ok(Some(cfg)) => cfg,
        // No config row yet: send the user to /setup rather than save
        // into nothing.
        _ => {
            let err = "No config row found — run /setup first.".to_string();
            return general_response(&state, None, None, Some(err), is_htmx).await;
        }
    };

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
        ..existing_cfg
    };

    // The server check is the one that counts; the live preview calls the
    // same function. A rejected template re-renders the input and saves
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
    drop(_guard);

    logger::info(
        &state.db,
        LogCategory::System,
        "Settings saved (General)",
        "",
    )
    .await;

    // `notices` is the toast; `warnings` are problems beside the save and
    // stay on the page.
    let mut notices = vec!["Settings saved.".to_string()];
    let mut warnings: Vec<String> = Vec::new();
    // A theme name that no longer exists (its file was removed after the
    // page loaded) is reported and the current theme stays.
    if let Some(id) = form.theme.as_deref().map(str::trim)
        && !id.is_empty()
        && id != theme::current().id
        && let Err(e) = theme::choose(&state.db, id).await
    {
        warnings.push(e);
    }
    // One that is there and looks unmounted has its own notice.
    if !cfg.media_root.is_empty()
        && !library_root::media_root_is_there(&state.db, &cfg).await
        && library_root::doubted(&state.db, &cfg).await.is_none()
    {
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
        match crate::services::recycle::probe_writable(&cfg.recycle_bin_path, &cfg.media_root).await
        {
            Ok(()) => {
                let bin = std::path::Path::new(&cfg.recycle_bin_path);
                let root = std::path::Path::new(&cfg.media_root);
                match crate::services::recycle::same_filesystem(bin, root) {
                    Some(true) => notices.push(
                        "Recycle bin is on the same filesystem as the media root (instant move)."
                            .to_string(),
                    ),
                    Some(false) => notices.push(
                        "Recycle bin is on a different filesystem or Docker mount than the media root. Moves copy then delete, and use extra disk space while in progress."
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
        crate::services::recycle::check_unwritable(&cfg.recycle_bin_path, &cfg.media_root).await;
    }
    if cfg.backup_schedule != "disabled" {
        let dir =
            crate::services::backup::BackupPaths::from_env().backup_dir(&cfg.backup_directory);
        let probe = dir.clone();
        let media_root = cfg.media_root.clone();
        let writable = tokio::task::spawn_blocking(move || -> Result<(), String> {
            crate::services::backup::make_backup_dir(&probe, &media_root)?;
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

/// Settings → General → File naming: the three templates with their sample
/// previews, the combined sample path and the token reference.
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
    let (path_preview, path_warning) =
        naming_path_preview(&cfg.media_root, &parts, &cfg.episode_file_format);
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

/// The sample's full relative path, plus what to know about the templates:
/// a path past Windows' 260 characters with the media root (Linux allows
/// 4096), and an episode template that can't name every series' files.
/// Neither stops a save.
pub(crate) fn naming_path_preview(
    media_root: &str,
    parts: &[String],
    episode_template: &str,
) -> (String, Option<String>) {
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
    let too_long = (full_len > naming_service::WINDOWS_MAX_PATH).then(|| {
        format!(
            "This sample path is {full_len} characters. Windows limits paths to {} characters unless long paths are enabled. Linux is not affected.",
            naming_service::WINDOWS_MAX_PATH
        )
    });
    let misread = naming_service::misread_title(episode_template).map(|title| {
        format!(
            "This episode file template doesn't work for every series with a number in its name. Files of {title}, for example, get the default name instead, because Ryokan couldn't tell which episode they are."
        )
    });
    let warnings: Vec<String> = [too_long, misread].into_iter().flatten().collect();
    (rel, (!warnings.is_empty()).then(|| warnings.join(" ")))
}

/// The General save's response: the form partial for HTMX, the full page
/// otherwise.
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
        let doubted = library_root::doubted(&state.db, &cfg).await;
        return Html(
            GeneralFormPartial {
                media_root_notice: MediaRootNotice {
                    doubted,
                    saved: message.is_some(),
                    ..Default::default()
                },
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

    // Non-HTMX: the full page, from the saved `cfg` (`cfg_override`) so it
    // shows the user's input rather than a fresh read.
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

/// The folder the notice showed.
#[derive(Deserialize)]
pub struct MediaRootAcceptForm {
    path: String,
    inode: i64,
    entries: i64,
}

/// `POST /settings/general/media-root/accept`: the button of the notice
/// about a media root that looks unmounted. The htmx answer is the notice
/// alone, so what is typed in the form below it stays.
pub async fn settings_media_root_accept(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<MediaRootAcceptForm>,
) -> Response {
    let shown = config::LibraryRoot {
        path: form.path,
        inode: form.inode,
        entries: form.entries,
    };
    let guard = CONFIG_WRITE_LOCK.lock().await;
    let cfg = config::get_config(&state.db).await;
    let cfg = cfg.ok().flatten().unwrap_or_default();
    let answer = library_root::accept(&state.db, &cfg, &shown).await;
    drop(guard);
    let (message, error) = match answer {
        Ok(()) => (Some("This folder is the library now.".to_string()), None),
        Err(e) => (None, Some(e)),
    };
    if !is_htmx {
        return general_response(&state, Some(cfg), message, error, false).await;
    }
    let partial = MediaRootNoticePartial {
        media_root_notice: MediaRootNotice {
            doubted: library_root::doubted(&state.db, &cfg).await,
            message,
            error,
            ..Default::default()
        },
    };
    Html(partial.render().unwrap_or_default()).into_response()
}

/// `POST /settings/quality`: saves only the Quality & Releases fields, as
/// `settings_general_submit` does for General.
pub async fn settings_quality_submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<QualityForm>,
) -> Response {
    // See `CONFIG_WRITE_LOCK`.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let existing_cfg = match config::get_config(&state.db).await {
        Ok(Some(cfg)) => cfg,
        _ => {
            let err = "No config row found — run /setup first.".to_string();
            return quality_response(&state, None, None, Some(err), is_htmx).await;
        }
    };

    // Each number is read on its own. A bad one refuses the save and hands
    // back everything else that was typed, not the stored settings.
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
    // Blank means no minimum here, where blank keeps the stored value for
    // the two above. An absent field (a page from before an upgrade) keeps
    // it.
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
    // The posted order, for a refused save: the rows are otherwise marked
    // from the stored column, which would silently drop the pick.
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
    // The Search page order has its own column and writer
    // (`config::set_search_default_sort`). Only a slug the page knows is
    // stored.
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

/// The Quality save's response, as `general_response`.
async fn quality_response(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    error: Option<String>,
    is_htmx: bool,
) -> Response {
    quality_answer(state, cfg, message, error, is_htmx, None).await
}

/// `quality_response` showing what was typed rather than what is stored.
/// `typed_sort` is the posted Search page order, which isn't in `Config`.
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

    // Non-HTMX: the full page, as in `general_response`.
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

/// `POST /settings/integrations` (Connections): the media server, the
/// Sonarr / Radarr shims and the legacy single-slot download-client
/// columns. Tries the media server after saving and reports the result.
pub async fn settings_integrations_submit(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<IntegrationsForm>,
) -> Response {
    // See `CONFIG_WRITE_LOCK`. Released after `save_config`, before the
    // media server test, which can wait out a full connect timeout.
    let _guard = CONFIG_WRITE_LOCK.lock().await;
    let existing_cfg = match config::get_config(&state.db).await {
        Ok(Some(cfg)) => cfg,
        _ => {
            let err = "No config row found — run /setup first.".to_string();
            return integrations_response(&state, None, None, Some(err), is_htmx).await;
        }
    };
    // A refusal is answered once the form's values are in `cfg` below, so
    // the answer shows everything that was typed.
    let mut refused = shim_key_error(
        form.sonarr_api_key.as_deref(),
        form.radarr_api_key.as_deref(),
        Some(&existing_cfg),
    );

    // The legacy client passwords are no longer posted; keep what is
    // stored. The Jellyfin key is write-only.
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
        // Owned by General → Grabbing.
        grab_preview_mode: existing_cfg.grab_preview_mode.clone(),
        external_sync_interval_minutes: resolve_external_sync_interval_minutes(
            form.external_sync_interval_minutes,
            Some("integrations"),
            Some(existing_cfg.external_sync_interval_minutes),
        ),
        ..existing_cfg
    };
    // The account options as posted, for a refused save: they live in
    // another table, so `cfg` doesn't carry them, and drawing them from
    // the database would undo what was ticked.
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
    let season_numbers = form
        .sonarr_season_numbers
        .as_deref()
        .and_then(SeasonNumbers::from_slug);
    let typed = TypedIntegrations {
        prefs: typed_prefs,
        season_numbers,
    };
    if let Some(err) = refused {
        return integrations_render(&state, Some(cfg), None, None, Some(err), is_htmx, typed).await;
    }

    let mut saved = config::save_config(&state.db, &cfg)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string());
    // The account options, when the page showed them (another table and
    // writer: `external_accounts::update_preferences`).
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
    if let (true, Some(numbers)) = (saved.is_ok(), season_numbers) {
        saved = config::set_sonarr_season_numbers(&state.db, numbers)
            .await
            .map_err(|e| e.to_string());
    }
    if let Err(e) = saved {
        logger::error(
            &state.db,
            LogCategory::System,
            "Failed to save Integrations settings",
            &e,
        )
        .await;
        // The config row may be saved even though the options failed, so
        // the media server client still follows the database.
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
            typed,
        )
        .await;
    }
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

    // Try the media server now: connected goes in the toast, a failure is
    // a warning that stays on the page. Updates `state.jellyfin`.
    connect_media_server(&state, &cfg, &mut notices, &mut warnings).await;

    integrations_render(
        &state,
        Some(cfg),
        Some(notices.join(" ")),
        (!warnings.is_empty()).then(|| warnings.join(" ")),
        None,
        is_htmx,
        TypedIntegrations::default(),
    )
    .await
}

/// The Integrations save's response, as `general_response`, with the
/// linked account the partial shows.
async fn integrations_response(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    error: Option<String>,
    is_htmx: bool,
) -> Response {
    let typed = TypedIntegrations::default();
    integrations_render(state, cfg, message, None, error, is_htmx, typed).await
}

/// `integrations_response` with the save's warning, if any
/// (`SettingsTemplate::warning`), and for a refused save what was posted
/// outside `Config` (`typed`) in place of the stored values.
async fn integrations_render(
    state: &AppState,
    cfg: Option<config::Config>,
    message: Option<String>,
    warning: Option<String>,
    error: Option<String>,
    is_htmx: bool,
    typed: TypedIntegrations,
) -> Response {
    let cfg = match cfg {
        Some(c) => c,
        None => match config::get_config(&state.db).await {
            Ok(Some(c)) => c,
            _ => config::Config::default(),
        },
    };

    let sonarr_season_numbers = match typed.season_numbers {
        Some(numbers) => numbers,
        None => config::get_sonarr_season_numbers(&state.db).await,
    };

    if is_htmx {
        // The partial shows the linked account. The full page loads it
        // in `build_settings_template` instead.
        let mut external_account = crate::models::external_accounts::get_current(&state.db)
            .await
            .ok()
            .flatten()
            .map(ExternalAccountView::from_model);
        if let (Some(view), Some(typed)) = (external_account.as_mut(), typed.prefs) {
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
                sonarr_season_numbers,
            }
            .render()
            .unwrap_or_default(),
        )
        .into_response();
    }

    // Non-HTMX: the full page, as in `general_response`.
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
    template.sonarr_season_numbers = sonarr_season_numbers;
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

/// Upsert a user-edited `group_source_map` row and return to the groups
/// tab, which reports the outcome.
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

/// Delete a `group_source_map` row. A seeded row comes back on the next
/// start (`seed_defaults`), so deleting one only resets it until then.
pub async fn settings_groups_delete(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<GroupDeleteForm>,
) -> Response {
    let name = form.group_name.trim();
    if name.is_empty() {
        return if is_htmx {
            // The form should always send a name: 400 shows the bug.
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
            // Empty 200: the form's `hx-target="closest tr"` removes the
            // row.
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

/// After a save that can change the media server connection: test it,
/// report the result, then install the saved connection as the live
/// client whether or not the test passed (as boot does). Dropping the
/// client on a failed test would skip every post-import refresh after a
/// save made while the server restarted. Only a cleared address or key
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

/// Install the media server client the saved settings name, read from the
/// database after the test rather than taken from the save: the test runs
/// outside `CONFIG_WRITE_LOCK` and can take ten seconds, so a slow older
/// save could otherwise overwrite a newer one's client. A failed read
/// leaves the client as it is.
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
                // `type` on Err too, so the page can put the Disconnected
                // badge in the right fieldset.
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
    // Only the field is swapped, with a toast: swapping the whole
    // Connections region would draw over unsaved edits.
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
