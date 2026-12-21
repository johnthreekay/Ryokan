use askama::Template;
use serde::{Deserialize, Serialize};

use crate::models::series;
use crate::services::anilist;

pub mod bulk;
pub mod cleanup;
mod counts;
pub mod crud;
pub mod episodes;
pub mod misgrabs;
pub mod pages;
pub mod reconcile;
pub mod recycle;
pub mod search;
pub mod shell;

/// Per-card summary for the library grid's bar: the episode count
/// ("7 / 8") on a color that follows Sonarr's key.
///
/// - `continuing`: every aired episode is here and the series is still
///   airing, or nothing has aired yet (blue).
/// - `ended`: every episode is here and the series has finished (green).
/// - `missing`: a monitored aired episode is missing (red), as on Wanted.
/// - `missing-unmonitored`: aired episodes are missing, none monitored
///   (orange).
/// - `downloading`: at least one episode is in flight (purple).
///
/// The key at the foot of the page (`#library-key` in `index.html`) names
/// each color in the same words as `label`.
#[derive(Debug, Clone, Default)]
pub struct CardProgress {
    /// One of the five states above; the bar's CSS class suffix.
    pub state: String,
    /// Distinct episodes on disk or with a completed grab tag.
    pub downloaded: i64,
    /// Episodes aired so far (`local_metadata::aired_bound`).
    pub aired: i64,
    /// Fill percentage, `downloaded / aired` clamped to 0..=100.
    pub pct: i64,
    /// An aired, monitored episode is not here. The Filter menu's
    /// "Missing episodes" keeps it whatever color the bar is.
    pub missing: bool,
    /// Tooltip text for the bar: the state in words, with the counts.
    pub label: String,
}

/// One row of the library toolbar's Sort or Filter menu: a link to the
/// library with that choice applied and every other choice kept.
#[derive(Debug, Clone, PartialEq)]
pub struct MenuLink {
    pub label: String,
    pub href: String,
    /// The choice in force now.
    pub active: bool,
    /// Dim text at the row's right edge: a sort's direction, or a count.
    pub hint: String,
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate {
    page: String,
    /// The series plus its bar summary, one per card. A tuple so the
    /// card template's `s.*` references stay as they are.
    cards: Vec<(series::Series, CardProgress)>,
    title_language: String,
    /// The Sort menu. The active key's row links to the opposite
    /// direction, so picking it again flips the order.
    sort_links: Vec<MenuLink>,
    /// The linked account's score format while sorted by "My score",
    /// else empty. Each card then shows the score it is ordered by,
    /// since a grid ordered by a hidden value reads as random.
    card_score_format: String,
    /// The Filter menu's first group: All, then Sonarr's basic set.
    filter_links: Vec<MenuLink>,
    /// The Filter menu's second group: the synced custom lists. Empty
    /// (and the group left out) until a list has synced.
    list_links: Vec<MenuLink>,
    /// Text from `?search=`. The Filter menu shows it with a link that
    /// drops it, since no box on this page holds it.
    search_query: String,
    /// The library with the search dropped and everything else kept.
    search_clear_href: String,
    /// Active `?list=` value, for the empty state's wording.
    custom_list_filter: String,
    /// The active status filter's label, or empty for All.
    filter_label: String,
    /// A filter, list or search narrows the grid: the Filter button
    /// shows it, and an empty grid offers to clear them.
    filtered: bool,
    /// The library with every filter dropped and the sort kept.
    clear_href: String,
    /// Recycle bin configured: the bulk-delete modal says "moves to the
    /// recycle bin" instead of "cannot be undone".
    recycle_enabled: bool,
    /// Entries in the bin (cached a minute), shown on the sidebar's
    /// Recycle Bin entry so a delete shows where the files went. Zero
    /// shows nothing.
    recycle_count: u64,
    /// The bulk monitor dialog's rows (`monitor_picker_choices`).
    monitor_choices: Vec<crate::models::monitoring::MonitorChoice>,
    /// The sort and status filter in force, kept by the top bar search
    /// form's hidden inputs.
    sort_value: String,
    status_filter: String,
}

/// An adult title (AniList `isAdult`) can only be found through a
/// torznab / newznab indexer: Nyaa lists adult releases on sukebei, which
/// Ryokan does not search. The series page banner and the auto-search
/// toast both use this so the two warnings agree.
pub(crate) fn adult_needs_indexer(is_adult: bool, indexer_count: usize) -> bool {
    is_adult && indexer_count == 0
}

/// An automatic search has nowhere to look: built-in Nyaa is off and no
/// indexer is configured. The auto-search toast and log say so instead of
/// reporting an empty result.
pub(crate) fn search_has_no_source(nyaa_enabled: bool, indexer_count: usize) -> bool {
    !nyaa_enabled && indexer_count == 0
}

#[derive(Template)]
#[template(path = "series.html")]
struct SeriesTemplate {
    page: String,
    route_id: i64,
    detail: anilist::AnimeDetail,
    is_tracked: bool,
    db_id: Option<i64>,
    folder_name: String,
    media_root: String,
    episodes: Vec<Episode>,
    ep_total: i32,
    /// Episodes whose file is under `media_root`, for the delete
    /// confirmation ("N episode files will be deleted from disk").
    on_disk_count: i32,
    /// Episodes counted as downloaded for the season badge: on disk or
    /// `completed` (`Episode.downloaded`), so the badge moves when a
    /// download finishes with post-processing off.
    downloaded_count: i32,
    size_display: String,
    title_language: String,
    relation_groups: Vec<RelationGroup>,
    /// anilist.co link, empty for a MAL-fallback series (negative id).
    anilist_url: String,
    /// myanimelist.net link when `detail.id_mal` is known, which both
    /// the AniList and the MAL path fill.
    mal_url: String,
    /// `provider_metadata_cache.cached_at`, empty if never cached.
    metadata_refreshed_at: String,
    /// `metadata_refreshed_at` is older than
    /// `metadata_cache::METADATA_STALE_WARNING_DAYS` (a week): shows the
    /// "Metadata may be out of date" banner. Deliberately not the 12-hour
    /// `is_fresh` window, which every row passes between two sweeps. A week
    /// with no refresh means the provider chain is down.
    metadata_is_stale: bool,
    /// AniList marks the title adult and no indexer is configured
    /// (`adult_needs_indexer`): shows the warning banner.
    adult_without_indexers: bool,
    /// Recycle bin configured: the remove-series modal and the episode
    /// delete confirm say "moves to the recycle bin".
    recycle_enabled: bool,
    /// Raw `monitor_mode`. `monitor_mode_select_value` is the menu's
    /// selection, which says `"sync"` for a series following AL/MAL.
    #[allow(dead_code)]
    monitor_mode: String,
    /// The user pinned `monitor_mode` (the sync's merge skips the row).
    monitor_mode_manual_override: bool,
    /// An account is linked and the series came from the watch-list sync
    /// (`synced_from_external_account_id`). Gates the menu's "pinned" note
    /// and the remove dialog's exclusion box. The "Sync from AL/MAL" row
    /// is offered whenever an account is linked.
    can_sync_from_external_account: bool,
    /// "AniList" or "MyAnimeList" for the menu's wording; empty when no
    /// account is linked.
    sync_provider_label: String,
    /// The menu's selected value: `"sync"` when an account is linked and
    /// no mode is pinned, otherwise `monitor_mode`.
    monitor_mode_select_value: String,
    /// The Episode monitoring menu's rows.
    monitor_choices: Vec<crate::models::monitoring::MonitorChoice>,
    /// Some library series is set to Future Seasons. The remove dialog
    /// then offers its exclusion box, since a removed sequel would be
    /// added back.
    future_seasons_in_use: bool,
    /// "You: X" badge in the linked account's `score_format`. `None` when
    /// no account is linked or the series is unrated. Text or Smiley (an
    /// inline SVG face).
    user_score_display: Option<crate::services::user_score::FormattedUserScore>,
    /// AL custom lists this series is on, sorted. Empty hides the row.
    custom_list_memberships: Vec<String>,
    monitored_count: i32,
    all_monitored: bool,
    /// Series-level upgrade opt-in (POST /api/library/allow-upgrades).
    allow_upgrades: bool,
    /// Lets the upgrade sweep take a private-tracker release for this
    /// series. Default off (POST /api/library/allow-pt-upgrades).
    allow_pt_upgrades: bool,
    /// Per-series Nyaa query tokens. Empty uses the global default.
    custom_query_tokens: String,
    /// Per-series Nyaa uploader restriction. Empty uses the global
    /// default.
    restrict_to_uploader: String,
    /// Alternate titles the user added for this series, one per line.
    alternate_titles: String,
    /// The series' own release group filter, comma separated. Empty uses
    /// the global filter.
    only_groups: String,
    /// The stored episode numbering choice (empty for automatic,
    /// `anilist`, `absolute`) and the line explaining what it reads.
    episode_numbering: String,
    /// Read by `partials/series/numbering_hint.html` (`hint`; `oob` is
    /// false on the page itself).
    hint: String,
    oob: bool,
    /// Global defaults, shown as placeholders for the per-series fields.
    default_custom_query_tokens: String,
    default_restrict_to_uploader: String,
    /// The global allowed groups a blank `only_groups` falls back to (the
    /// strict Preferred Group list); empty when any group is allowed.
    default_only_groups: String,
    /// Post-processing enabled. The episode-row poller shows "Importing…"
    /// between a finished download and the checkmark only when it is.
    post_processing_enabled: bool,
    /// `grab_preview_mode` (`batches_only` or `never`): whether the
    /// interactive search sends batch grabs through the file picker.
    grab_preview_mode: String,
}

impl SeriesTemplate {
    /// The synopsis surely overflows its four lines, so the page draws
    /// the More button shown.
    fn synopsis_long(&self) -> bool {
        synopsis_long(&self.detail.description)
    }
}

/// Whether a synopsis (sanitized HTML) surely overflows the four lines the
/// stylesheet cuts it to: 600 characters of text (a 700px column at 14px
/// holds about 400), or five line or paragraph breaks. Counted as the
/// browser draws it: tags are nothing, an entity or a run of white space
/// is one character. `series.js` measures and corrects a wrong guess, but
/// a button that appears after the episode table is laid out moves the
/// table and redraws it (1,180 rows on One Piece), so guess where certain.
fn synopsis_long(html: &str) -> bool {
    let mut chars = 0;
    let mut breaks = 0;
    let mut after_space = false;
    let mut rest = html;
    while let Some(c) = rest.chars().next() {
        let space = c.is_whitespace();
        match c {
            _ if space => {
                chars += usize::from(!after_space);
                rest = &rest[c.len_utf8()..];
            }
            '<' => {
                let name_len = rest[1..]
                    .bytes()
                    .take_while(u8::is_ascii_alphanumeric)
                    .count();
                let name = &rest[1..1 + name_len];
                if name.eq_ignore_ascii_case("br") || name.eq_ignore_ascii_case("p") {
                    breaks += 1;
                }
                rest = rest.find('>').map_or("", |end| &rest[end + 1..]);
            }
            '&' => {
                chars += 1;
                let end = rest.bytes().take(12).position(|b| b == b';');
                rest = &rest[end.unwrap_or(0) + 1..];
            }
            _ => {
                chars += 1;
                rest = &rest[c.len_utf8()..];
            }
        }
        // A tag between two spaces leaves them one.
        after_space = if c == '<' { after_space } else { space };
        if chars >= 600 || breaks >= 5 {
            return true;
        }
    }
    false
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorTemplate {
    page: String,
    title: String,
    message: String,
    detail: String,
    title_language: String,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct Episode {
    pub number: i32,
    pub title: String,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub aired: String,
    pub on_disk: bool,
    /// The download is complete, imported or not: `on_disk` or a
    /// `completed` tag. Drives the checkmark, so a series with
    /// post-processing off doesn't read as missing (Sonarr's Activity
    /// "downloaded", apart from `HasFile`).
    pub downloaded: bool,
    pub quality: String,
    pub quality_state: String, // "disk", "grabbed", "failed", or ""
    pub size_display: String,
    /// Bytes of the on-disk file, 0 when none. Lets JS recompute the
    /// season size; `format_size` and JS `formatBytes` render alike.
    pub size_bytes: i64,
    pub filename: String,
    pub can_auto_search: bool,
    pub monitored: bool,
    /// No file and not aired yet: a future air date, or none while the
    /// series is still airing or upcoming. Splits "Missing" (red) from
    /// "Unaired" (neutral), as Sonarr does.
    pub unaired: bool,
    /// Classification, for the manual override picker to pre-select the
    /// current values (its composite key is built in the template JS).
    pub class_source: String,
    pub class_resolution: String,
    pub class_is_remux: bool,
    pub class_is_bdmv: bool,
    pub class_web_kind: String,
    pub manual_override: bool,
    pub needs_review: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelationGroup {
    pub relation_type: String,
    pub label: String,
    pub entries: Vec<RelationCard>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelationCard {
    /// The library series id when `tracked`, else the AniList id.
    pub id: i64,
    /// In the library: the link carries the internal id; otherwise it
    /// carries the AniList id and says so with `?by=anilist`.
    pub tracked: bool,
    pub title: String,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub cover_url: String,
    pub format: String,
    pub status: String,
    pub episodes: Option<i32>,
}

/// `?by=anilist` on `/series/{id}` and `/api/series/{id}`: the id is an
/// AniList id (a link to a series that may not be in the library),
/// never an internal one. See `reconcile::resolve_series_request`.
#[derive(Deserialize, Default)]
pub struct SeriesIdKind {
    pub by: Option<String>,
}

impl SeriesIdKind {
    pub fn by_anilist(&self) -> bool {
        self.by.as_deref() == Some("anilist")
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct AnilistSearchQuery {
    pub q: String,
    /// Per-search provider: `"al"` is AniList with the usual MAL
    /// fallback, `"mal"` skips AniList. Anything else uses the global
    /// `force_mal_fallback`. Not used by the Sonarr/Radarr shim lookups,
    /// which are always AL-first.
    #[serde(default)]
    pub source: Option<String>,
    /// The title language of the HTMX partial's cards (`english`,
    /// `romaji`, `native`). Absent or anything else uses the saved
    /// `title_language`, which Add New relies on. Ignored on the JSON path.
    #[serde(default)]
    pub lang: Option<String>,
}

/// A monitor picker's rows for the account linked now: the sync row names
/// the provider, or is disabled with none linked. The series page builds
/// its own from the account it already read.
pub(crate) async fn monitor_picker_choices(
    db: &sqlx::SqlitePool,
) -> Vec<crate::models::monitoring::MonitorChoice> {
    use crate::models::external_accounts;
    let provider = external_accounts::get_current(db)
        .await
        .ok()
        .flatten()
        .map(|account| account.provider);
    let name = match provider.as_deref() {
        Some(external_accounts::PROVIDER_ANILIST) => Some("AniList"),
        Some(external_accounts::PROVIDER_MAL) => Some("MyAnimeList"),
        _ => None,
    };
    crate::models::monitoring::picker_choices(name)
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct LibraryContainsQuery {
    /// The AniList id to look for. At least one of the two ids.
    #[serde(default)]
    pub anilist_id: Option<i64>,
    /// The MyAnimeList id to look for. With `anilist_id`, also finds a
    /// series held under MyAnimeList alone.
    #[serde(default)]
    pub mal_id: Option<i64>,
}

/// Whether the library holds a series, as `GET /api/library/contains`
/// answers. Both outcomes are a 200: a 404 would read the same as a
/// Ryokan too old to have the route, and the caller would add again.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LibraryContains {
    pub in_library: bool,
    /// The series' library id, the one `/series/{id}` and
    /// `/api/series/{id}` take. Null when it isn't in the library.
    pub id: Option<i64>,
    /// The series' AniList id when it is in the library (null for one
    /// held under MyAnimeList alone), else the id that was asked about.
    pub anilist_id: Option<i64>,
    /// The series' MyAnimeList id when it is in the library and has
    /// one, else the id that was asked about.
    pub mal_id: Option<i64>,
    /// The title the library holds it under. Null when it isn't in
    /// the library.
    pub title: Option<String>,
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct LibraryListQuery {
    /// Only series with this text in one of their titles, in any case.
    #[serde(default)]
    pub search: Option<String>,
}

/// One series, as `GET /api/library` lists it.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct LibraryEntry {
    /// The series' library id, the one `/series/{id}` and
    /// `/api/series/{id}` take.
    pub id: i64,
    /// Null for a series held under MyAnimeList alone.
    pub anilist_id: Option<i64>,
    pub mal_id: Option<i64>,
    /// The title the library holds it under.
    pub title: String,
    /// The three titles AniList gives; empty when there is none.
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    /// `TV`, `MOVIE`, `OVA` and so on, as AniList names them.
    pub format: String,
    /// `RELEASING`, `FINISHED`, `NOT_YET_RELEASED` and so on.
    pub status: String,
    pub year: Option<i32>,
    /// Whether new episodes are looked for: false when `monitor_mode`
    /// is `none`.
    pub monitored: bool,
    pub monitor_mode: String,
    /// How many episodes the series has in all. Null when not known.
    pub episodes: Option<i32>,
    pub episodes_aired: i64,
    pub episodes_downloaded: i64,
    /// Aired episodes that are monitored and not downloaded.
    pub episodes_missing: usize,
    /// Whether a download for the series is under way.
    pub downloading: bool,
}

/// The two bodies `POST /api/library/add` takes.
pub(crate) enum AddBody<'a> {
    /// The series' details came along, as the Add New page sends them.
    Details(series::SeriesCore<'a>),
    /// Only an id: Ryokan looks the entry up (`library_add::look_up`).
    ById {
        anilist_id: Option<i64>,
        mal_id: Option<i64>,
    },
}

/// Either the series' details (the Add New page: `anilist_id` and the
/// seven text fields, all of them) or an id alone (`anilist_id`,
/// `mal_id`, or both), which Ryokan looks up itself.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct AddSeriesForm {
    /// The AniList id. With the details it may be `-mal_id` (a MyAnimeList
    /// result on Add New); alone it is an AniList id.
    #[serde(default)]
    anilist_id: Option<i64>,
    /// The MyAnimeList id. Alone, the series is added by it.
    #[serde(default)]
    mal_id: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    title_romaji: Option<String>,
    #[serde(default)]
    title_english: Option<String>,
    #[serde(default)]
    title_native: Option<String>,
    #[serde(default)]
    cover_url: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    episodes: Option<i32>,
    #[serde(default)]
    season_year: Option<i32>,
    /// The monitor picker's choice: a mode slug or `sync`. Absent (the
    /// series page's Add button, API callers), a new series gets
    /// `series::default_monitor_mode`.
    #[serde(default)]
    monitor_mode: Option<String>,
}

impl AddSeriesForm {
    /// Which of the two bodies this is. The details are all or none:
    /// stored partly, a series would get a blank title or format and a
    /// folder named from it.
    pub(crate) fn body(&self) -> Result<AddBody<'_>, String> {
        let details = [
            &self.title,
            &self.title_romaji,
            &self.title_english,
            &self.title_native,
            &self.cover_url,
            &self.format,
            &self.status,
        ];
        if details.iter().all(|field| field.is_none()) {
            return Ok(AddBody::ById {
                anilist_id: self.anilist_id,
                mal_id: self.mal_id,
            });
        }
        let (
            Some(anilist_id),
            Some(title),
            Some(title_romaji),
            Some(title_english),
            Some(title_native),
            Some(cover_url),
            Some(format),
            Some(status),
        ) = (
            self.anilist_id,
            &self.title,
            &self.title_romaji,
            &self.title_english,
            &self.title_native,
            &self.cover_url,
            &self.format,
            &self.status,
        )
        else {
            return Err(
                "Send anilist_id with title, title_romaji, title_english, title_native, cover_url, format and status, or leave all seven out and Ryokan looks the series up by anilist_id or mal_id."
                    .to_string(),
            );
        };
        Ok(AddBody::Details(series::SeriesCore {
            anilist_id,
            mal_id: self.mal_id,
            title,
            title_romaji,
            title_english,
            title_native,
            cover_url,
            format,
            status,
            episodes: self.episodes,
            season_year: self.season_year,
            // The search result carries no end date. The metadata fetch
            // after an add fills it in (`refresh_core_metadata`).
            end_year: None,
        }))
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct RemoveSeriesForm {
    id: i64,
    /// True (the default) also removes the series' downloads from the
    /// download client and its media folder from disk. False (e.g. the
    /// Sonarr shim) deletes only the database row.
    #[serde(default)]
    delete_files: Option<bool>,
    /// Keep the series off the AniList / MAL watch-list sync after the
    /// removal (Sonarr's "add list exclusion"). Default false.
    #[serde(default)]
    add_exclusion: Option<bool>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetFolderForm {
    series_id: i64,
    folder_name: String,
}

/// The series page's Refresh and scan button.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct RefreshSeriesForm {
    series_id: i64,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetMonitoringForm {
    series_id: i64,
    monitor_mode: String,
    auto_grab: Option<bool>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetEpisodeMonitoringForm {
    series_id: i64,
    episode_number: i32,
    monitored: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetAllowUpgradesForm {
    series_id: i64,
    allow: bool,
}

/// Toggles `series.allow_pt_upgrades`: whether the upgrade sweep may take
/// a private-tracker release for this series.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetAllowPtUpgradesForm {
    series_id: i64,
    allow: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetSearchOverridesForm {
    series_id: i64,
    /// Empty clears it, and the series uses
    /// `config.default_custom_query_tokens`.
    #[serde(default)]
    custom_query_tokens: String,
    /// Nyaa uploader to restrict to (`?u=<name>`). Empty string clears.
    #[serde(default)]
    restrict_to_uploader: String,
    /// Alternate titles, one per line. Empty string clears.
    #[serde(default)]
    alternate_titles: String,
    /// Only grab from these groups, comma separated. Empty clears it (the
    /// global filter applies). Absent leaves the stored list: a caller
    /// that doesn't know the field must not open the series to every group.
    #[serde(default)]
    only_groups: Option<String>,
    /// Episode numbering: empty (automatic), `anilist` or `absolute`.
    /// Absent leaves the stored choice; an unknown value saves as automatic.
    #[serde(default)]
    episode_numbering: Option<String>,
    /// Present when the Edit dialog's two upgrade boxes were in the form
    /// (an unticked box posts nothing). Absent leaves both flags as they are.
    #[serde(default)]
    upgrades: Option<String>,
    /// Ticked: replace an episode when a better release appears.
    #[serde(default)]
    allow_upgrades: Option<String>,
    /// Ticked: an upgrade may come from a private tracker.
    #[serde(default)]
    allow_pt_upgrades: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetManualOverrideForm {
    series_id: i64,
    episode_number: i32,
    /// Empty string clears the override and reverts to classifier output.
    source: String,
    resolution: String,
    #[serde(default)]
    is_remux: bool,
    /// BD-Raw / BDMV, distinct from `is_remux`. When both are set, BDMV
    /// wins the label.
    #[serde(default)]
    is_bdmv: bool,
    /// WEB-DL vs WEBRip when `source == "Web"`. Empty for bare-WEB rows or
    /// other sources.
    #[serde(default)]
    web_kind: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ReclassifyEpisodeForm {
    pub series_id: i64,
    pub episode_number: i32,
}

/// Manual overrides for a selection of rows on `/library/review`, applied
/// in one transaction.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct BulkManualOverrideForm {
    pub items: Vec<SetManualOverrideForm>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct MarkEpisodeFailedForm {
    history_id: i64,
    #[serde(default)]
    blocklist: bool,
}

#[cfg(test)]
mod adult_indexer_tests {
    use super::adult_needs_indexer;

    #[test]
    fn adult_needs_indexer_only_when_adult_and_none_configured() {
        assert!(adult_needs_indexer(true, 0));
        assert!(!adult_needs_indexer(true, 1));
        assert!(!adult_needs_indexer(false, 0));
        assert!(!adult_needs_indexer(false, 3));
    }

    #[test]
    fn search_has_no_source_only_when_nyaa_off_and_none_configured() {
        use super::search_has_no_source;
        assert!(search_has_no_source(false, 0));
        assert!(!search_has_no_source(false, 1));
        assert!(!search_has_no_source(true, 0));
        assert!(!search_has_no_source(true, 2));
    }
}

#[cfg(test)]
mod synopsis_tests {
    use super::synopsis_long;

    #[test]
    fn synopsis_long_counts_text_and_breaks_not_tags() {
        assert!(!synopsis_long(""));
        assert!(!synopsis_long(
            "<p>A short synopsis.<br><br>(Source: AniList)</p>"
        ));
        assert!(synopsis_long(&"a".repeat(700)));
        assert!(synopsis_long("<p>a<br>b<br>c<br>d<br>e</p>"));
        assert!(synopsis_long("<P>a<BR/>b<br />c<br>d<br>e</P>"));
        // Tags are not text: 590 characters in a pile of markup.
        let tagged = format!(
            "<p><b>{}</b><i class=\"x\">{}</i></p>",
            "a".repeat(295),
            "b".repeat(295)
        );
        assert!(tagged.len() > 600);
        assert!(!synopsis_long(&tagged));
        // An entity is one character, and closing tags or a <pre> or
        // <param> are not breaks.
        assert!(!synopsis_long(&"&quot;".repeat(590)));
        assert!(!synopsis_long(
            "<pre>a</pre><pre>b</pre><param><param></p></p></p></p></p>"
        ));
        // A run of white space is one space, across a tag too.
        assert!(!synopsis_long(&format!("a{}b", " \n".repeat(400))));
        assert!(!synopsis_long(&"x <i> </i> ".repeat(150)));
        assert!(synopsis_long(&"x y ".repeat(150)));
    }
}
