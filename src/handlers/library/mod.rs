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

/// Per-card summary for the library grid's bar, which holds the
/// episode count ("7 / 8") on a color that follows Sonarr's key, so
/// the cards read the way a Sonarr user expects:
///
/// - `continuing`: every aired episode is here and the series is
///   still airing (blue). Also a series with nothing aired yet.
/// - `ended`: every episode is here and the series has finished
///   (green).
/// - `missing`: an aired episode that is monitored is missing (red).
///   The Wanted page lists the same episodes.
/// - `missing-unmonitored`: aired episodes are missing and none of
///   them is monitored (orange).
/// - `downloading`: at least one episode is in flight (purple).
///
/// The bar's tooltip (`label`) spells the state out, and the key at
/// the foot of the page (`#library-key` in `index.html`) names each
/// color in the same words.
#[derive(Debug, Clone, Default)]
pub struct CardProgress {
    /// One of the five states above; the bar's CSS class suffix.
    pub state: String,
    /// Distinct episodes on disk or with a completed grab tag.
    pub downloaded: i64,
    /// Episodes aired so far: `local_metadata::aired_bound` (every
    /// episode of an ended series; otherwise the cached air dates and
    /// the airing schedule, or the total when neither says anything).
    pub aired: i64,
    /// Fill percentage, `downloaded / aired` clamped to 0..=100.
    pub pct: i64,
    /// An aired, monitored episode is not here. What the Filter menu's
    /// "Missing episodes" keeps, whatever color the bar is (a series
    /// with a download in flight is purple and can still be missing
    /// others).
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
    /// Dim text at the row's right edge: the direction a sort is in, or
    /// how many series a list holds.
    pub hint: String,
}

#[derive(Template)]
#[template(path = "index.html")]
struct IndexTemplate {
    page: String,
    /// One entry per rendered card: the series plus its bar summary.
    /// Tupled (rather than a wrapper struct) so the card template's
    /// dense `s.*` field references stay untouched.
    cards: Vec<(series::Series, CardProgress)>,
    title_language: String,
    /// The Sort menu: one row per key. The active key's row links to
    /// the opposite direction, so picking it again flips the order.
    sort_links: Vec<MenuLink>,
    /// The linked account's score format while the grid is sorted by
    /// "My score", empty under any other sort. A card then shows the
    /// score it is ordered by (`Series::user_score_display`) on a line
    /// under its title; a grid ordered by a value no card showed read
    /// as a random order. Under the other sorts the cards stay bare.
    card_score_format: String,
    /// The Filter menu's first group: All, then Sonarr's basic set.
    filter_links: Vec<MenuLink>,
    /// The Filter menu's second group: the synced custom lists (#62).
    /// Empty until a list has synced, and the group is left out.
    list_links: Vec<MenuLink>,
    /// Text from `?search=` (the top bar box's Enter). The Filter menu
    /// shows it with a link that drops it, since no box on this page
    /// holds it any more.
    search_query: String,
    /// The library with the search dropped and everything else kept.
    search_clear_href: String,
    /// Active `?list=` value, for the empty state's wording.
    custom_list_filter: String,
    /// The active status filter's label, or empty for All.
    filter_label: String,
    /// A filter, list or search is narrowing the grid: the Filter
    /// button shows it, and an empty grid offers to clear them.
    filtered: bool,
    /// The library with every filter dropped and the sort kept.
    clear_href: String,
    /// Recycle bin configured (#123): switches the bulk-delete modal's
    /// "cannot be undone" copy to "moves to the recycle bin".
    recycle_enabled: bool,
    /// Entries in the bin (cached a minute), shown as a count on the
    /// sidebar's Recycle Bin entry while this page is open, so a
    /// delete leaves a sign of where the files went. Zero shows
    /// nothing.
    recycle_count: u64,
    /// The bulk monitor dialog's rows (`monitor_picker_choices`).
    monitor_choices: Vec<crate::models::monitoring::MonitorChoice>,
    /// The sort and status filter in force, for the top bar search
    /// form's hidden inputs: a search from the library keeps them.
    sort_value: String,
    status_filter: String,
}

/// Issue #219 — an adult title (AniList `isAdult`) can only be found
/// through a configured torznab / newznab indexer: Nyaa lists adult
/// releases on sukebei, which Ryokan does not search. The series page
/// banner and the auto-search toast both key off this so the two
/// warnings can't drift apart.
pub(crate) fn adult_needs_indexer(is_adult: bool, indexer_count: usize) -> bool {
    is_adult && indexer_count == 0
}

/// True when an automatic search has nowhere to look: the built-in
/// Nyaa search is switched off on its Indexers-tab card and no indexer
/// is configured. The auto-search toast and log say so instead of
/// reporting an empty result as if the release did not exist.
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
    /// Count of episodes whose file is present under `media_root`.
    /// Used by the delete-confirmation copy ("N episode files will
    /// be deleted from disk") — stays literal even when downloaded
    /// but non-imported torrents exist in the download client's folder.
    on_disk_count: i32,
    /// Count of episodes considered "downloaded" for the season badge.
    /// Matches `Episode.downloaded` — on-disk plus state=completed —
    /// so the `12 / 12` badge updates when post-proc-off torrents
    /// finish, without misrepresenting the delete confirmation above.
    downloaded_count: i32,
    size_display: String,
    title_language: String,
    relation_groups: Vec<RelationGroup>,
    /// Link to anilist.co for this series when a real (positive) AL ID
    /// is known. Empty for Jikan-fallback series with a synthetic
    /// negative id (those have no real AniList entry to link to).
    anilist_url: String,
    /// Link to myanimelist.net for this series when a MAL id is known.
    /// Populated from `detail.id_mal` regardless of source — AL returns
    /// it directly, and the Jikan fallback path populates the same
    /// field on the detail struct. The synthetic-negative sentinel
    /// stored on `series.anilist_id` is never read here.
    mal_url: String,
    /// Last refresh timestamp from `provider_metadata_cache.cached_at`.
    /// Empty when we've never cached metadata (shouldn't normally
    /// happen for a series reaching this page — be defensive).
    metadata_refreshed_at: String,
    /// Issue #106 — true when `metadata_refreshed_at` is older than
    /// `metadata_cache::METADATA_STALE_WARNING_DAYS` (a week). Drives
    /// the "Metadata may be out of date" warning banner on the page.
    /// The 12-hour `is_fresh` window that schedules refreshes is
    /// deliberately not the threshold: a row is past it between any
    /// two sweeps, which put the banner on nearly every page view. A
    /// week with no successful refresh is the shape of the upstream
    /// provider chain (AniList → Jikan → Kitsu) being down. The read
    /// path serves the cached row regardless of staleness; this flag
    /// just makes the situation visible to the user.
    metadata_is_stale: bool,
    /// Issue #219 — true when AniList marks the title adult and no
    /// indexer is configured. Drives the warning banner: Nyaa lists
    /// adult releases on sukebei, which Ryokan does not search, so the
    /// series is unsearchable until an adult-capable indexer exists.
    adult_without_indexers: bool,
    /// Recycle bin configured (#123): the remove-series modal and the
    /// per-episode delete confirm say "moves to the recycle bin"
    /// instead of "cannot be undone."
    recycle_enabled: bool,
    /// Raw `monitor_mode` (`all` / `future` / `missing` / `existing` /
    /// `future_seasons` / `none`). Distinct from
    /// `monitor_mode_select_value` which encodes the dropdown's display
    /// state (the latter says `"sync"` when the series is following
    /// AL/MAL with no manual override).
    #[allow(dead_code)]
    monitor_mode: String,
    /// #62 — `true` when the user has manually pinned monitor_mode
    /// through the dropdown (sync's merge step skips the row). Drives
    /// a small "pinned" hint next to the dropdown.
    monitor_mode_manual_override: bool,
    /// #62 — `true` when an external account is linked AND this
    /// series carries a `synced_from_external_account_id`: the series
    /// came from the watch-list sync. Gates the menu's "pinned" note
    /// and the remove dialog's exclusion box. The "Sync from AL/MAL"
    /// row itself is offered whenever an account is linked.
    can_sync_from_external_account: bool,
    /// "AniList" or "MyAnimeList" — used in the dropdown option label
    /// so the user sees provider-specific copy. Empty when no account
    /// is linked.
    sync_provider_label: String,
    /// #62 — value the dropdown should treat as "selected" so
    /// only one option highlights. Equals `"sync"` when an account is
    /// linked and no manual mode is pinned (the series follows the
    /// list); otherwise equals `monitor_mode`.
    monitor_mode_select_value: String,
    /// The Episode monitoring menu's rows
    /// (`models::monitoring::picker_choices`).
    monitor_choices: Vec<crate::models::monitoring::MonitorChoice>,
    /// True when some series in the library is set to Future Seasons.
    /// The remove dialog then offers its exclusion box for any series,
    /// since a removed sequel would otherwise be added back.
    future_seasons_in_use: bool,
    /// #62 — pre-rendered "You: X" badge for the detail page,
    /// formatted per the linked account's `score_format`. `None`
    /// when no account is linked, the user hasn't rated this
    /// series, or the score is the unrated sentinel. The variant
    /// (Text vs. Smiley) drives whether the template renders a
    /// string or an inline SVG outline face.
    user_score_display: Option<crate::services::user_score::FormattedUserScore>,
    /// #62 — AL custom-list names this series belongs to.
    /// Sorted alphabetically by the model layer. Empty when no
    /// memberships are recorded (no account linked, or sync hasn't
    /// found this series in any custom list); the template hides
    /// the badge row in that case.
    custom_list_memberships: Vec<String>,
    monitored_count: i32,
    all_monitored: bool,
    /// Phase 4: series-level upgrade opt-in. Rendered as a checkbox on the
    /// series detail page; toggled via POST /api/library/allow-upgrades.
    allow_upgrades: bool,
    /// Issue #28 — per-series PT upgrade opt-in. Default off. The
    /// upgrade sweep skips a candidate when its source indexer is private
    /// and this is false. Toggled via POST /api/library/allow-pt-upgrades.
    /// Rendered inside an "Advanced" collapsible since most users won't
    /// flip it.
    allow_pt_upgrades: bool,
    /// #23 — Per-series custom Nyaa query tokens. Empty string means
    /// "use the global default in config." Rendered in the Advanced
    /// search panel on the series detail page.
    custom_query_tokens: String,
    /// #23 — Per-series Nyaa uploader restriction. Empty string means
    /// "use the global default in config."
    restrict_to_uploader: String,
    /// Alternate titles the user added for this series, one per line.
    alternate_titles: String,
    /// #330 — The series' own release group filter, comma separated.
    /// Empty means "use the global filter".
    only_groups: String,
    /// #303 — The stored episode numbering choice (empty for automatic,
    /// `anilist`, `absolute`) and the line explaining what it reads.
    episode_numbering: String,
    /// Read by `partials/series/numbering_hint.html` (`hint`; `oob` is
    /// false on the page itself).
    hint: String,
    oob: bool,
    /// #23 — Global defaults, surfaced as placeholder hints so the user
    /// can see what the per-series field will inherit when left blank.
    default_custom_query_tokens: String,
    default_restrict_to_uploader: String,
    /// #330 — The global allowed groups a blank `only_groups` falls back
    /// to (the strict Preferred Group list); empty when any group is
    /// allowed.
    default_only_groups: String,
    /// Whether post-processing (file move + rename + NFO) is enabled in
    /// config. Rendered into the page as a JS global so the episode-row
    /// poller knows whether to show "Importing…" between a 100%-download
    /// and the completion checkmark, or to skip straight to the
    /// checkmark when post-proc is off (#14).
    post_processing_enabled: bool,
    /// `grab_preview_mode` from config (`batches_only` or `never`).
    /// Surfaced to the series page's interactive-search JS so batch
    /// grabs can route through the file picker per #83, with the same
    /// opt-out semantics as the main search page.
    grab_preview_mode: String,
}

impl SeriesTemplate {
    /// The synopsis is surely longer than its four lines, so the page
    /// draws the More button shown (`synopsis_long`).
    fn synopsis_long(&self) -> bool {
        synopsis_long(&self.detail.description)
    }
}

/// Whether a synopsis (sanitized HTML) cannot fit in the four lines the
/// stylesheet cuts it to: 600 characters of text (a 700px column at
/// 14px holds about 400), or five line or paragraph breaks. Tags are not
/// counted, an entity is one character and a run of white space is one,
/// as the browser draws them. `series.js` measures the text and shows
/// the More button when there is more; drawn shown where that is
/// certain, the button no longer appears after the episode table is
/// laid out, which moved the table and drew its 1,180 rows on One
/// Piece's page twice. A wrong guess is corrected by that measure.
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
    /// Sonarr-parity split (#14): true when the episode's download is
    /// complete regardless of whether it's been imported into
    /// media_root. Specifically: `on_disk OR tag.state == "completed"`.
    /// Drives the series-page checkmark. Without this, turning
    /// post-processing off leaves the row stuck showing "missing" even
    /// after qBit finishes, because `on_disk` only reflects media_root
    /// presence. Mirrors Sonarr's Activity "downloaded" indicator, which
    /// is independent of the library-side `HasFile`.
    pub downloaded: bool,
    pub quality: String,
    pub quality_state: String, // "disk", "grabbed", "failed", or ""
    pub size_display: String,
    /// Raw byte count for the on-disk file; 0 when the episode isn't
    /// in the library root yet. Exposed alongside `size_display` so
    /// JS callers can recompute aggregates (e.g. the season-size
    /// span) live without re-fetching the page — `format_size` and
    /// the JS `formatBytes` helper agree on the rendering.
    pub size_bytes: i64,
    pub filename: String,
    pub can_auto_search: bool,
    pub monitored: bool,
    /// True when the episode has no file AND hasn't aired yet: its
    /// air date parses to a future date, or the air date is unknown
    /// while the series is still airing/upcoming (anything but
    /// FINISHED / FINISHED_AIRING / CANCELLED). Splits the no-file
    /// display state in two: "Missing" (red, actionable — the episode
    /// aired and we don't have it) vs "Unaired" (neutral — nothing is
    /// wrong, there's just nothing to grab yet). Mirrors Sonarr's
    /// Missing-vs-Unaired episode split.
    pub unaired: bool,
    /// Phase 4 classification columns — exposed to the template so the
    /// manual override picker can pre-select the current values. The
    /// override dropdown's composite key (e.g. "bluray_remux", "web",
    /// "webrip") is derived from this quartet in the template JS.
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
    /// Per-search provider override. `"al"` forces AniList (with the
    /// usual MAL fallback if AL is unreachable), `"mal"` skips AniList
    /// and goes straight to Jikan/MAL. Anything else (or omitted) falls
    /// back to the global `force_mal_fallback` flag in `config`. This
    /// is the human-facing toggle for the Add Series modal; it does NOT
    /// affect the Sonarr/Radarr shim lookup endpoints, which always do
    /// AL-first with MAL only on AL failure.
    #[serde(default)]
    pub source: Option<String>,
    /// The title language the HTMX partial's cards are written in:
    /// `english`, `romaji` or `native`. Absent, or anything else, is the
    /// saved `title_language`, which Add New always relies on (it sent
    /// the browser's own copy, empty unless Settings had been touched
    /// in that browser, and an empty one gave English cards under a
    /// Romaji dialog). Ignored on the JSON path.
    #[serde(default)]
    pub lang: Option<String>,
}

/// The rows of a monitor picker for the account that is linked now:
/// the sync row names the provider, or is disabled with none linked.
/// For the pages that have no account at hand (the library, Add New);
/// the series page builds its own from the account it already read.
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
    /// The MyAnimeList id to look for. Beside `anilist_id` it also
    /// finds the series when the library holds it under MyAnimeList
    /// alone.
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
    /// The AniList id. With the details it may be the Add New page's
    /// id for a MyAnimeList result (`-mal_id`); alone it is an AniList
    /// id.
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
    /// What the Add New dialog's monitor picker chose: a mode slug or
    /// `sync` (`models::monitoring::picker_choices`). Left out (the
    /// series page's own Add button, API callers), a new series gets
    /// `series::default_monitor_mode`.
    #[serde(default)]
    monitor_mode: Option<String>,
}

impl AddSeriesForm {
    /// Which of the two bodies this is. The details are all or none: a
    /// body with some of them used to be refused for the missing field,
    /// and stored as sent it would leave a series with a blank title
    /// or format and a folder named from it.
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
            // The search result card carries no end date. The metadata
            // fetch that follows an add fills it in
            // (`refresh_core_metadata`).
            end_year: None,
        }))
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct RemoveSeriesForm {
    id: i64,
    /// When true (the default for the "Remove from Library" button), the
    /// handler also tells qBittorrent to drop every torrent associated
    /// with the series and removes the series media folder from disk.
    /// Settable to false from API consumers (e.g. the Sonarr compat shim)
    /// that want to delete *only* the database tracking row.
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

/// Issue #28 — per-series PT upgrade opt-in form. Same shape
/// as [`SetAllowUpgradesForm`] but toggles the second-axis flag
/// (`series.allow_pt_upgrades`) that gates whether the upgrade
/// sweep is allowed to grab a private-tracker release for this
/// series. Default off; user opts in per series.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetAllowPtUpgradesForm {
    series_id: i64,
    allow: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SetSearchOverridesForm {
    series_id: i64,
    /// Empty string clears the override and makes the series use the global
    /// `config.default_custom_query_tokens` default.
    #[serde(default)]
    custom_query_tokens: String,
    /// Nyaa uploader to restrict to (`?u=<name>`). Empty string clears.
    #[serde(default)]
    restrict_to_uploader: String,
    /// Alternate titles, one per line. Empty string clears.
    #[serde(default)]
    alternate_titles: String,
    /// #330 — Only grab from these groups, comma separated. Empty string
    /// clears, and the series uses the global group filter. Absent leaves
    /// the stored list as it is: a post from a page or script that does
    /// not know the field must not open the series to every group.
    #[serde(default)]
    only_groups: Option<String>,
    /// #303 — Episode numbering: empty for automatic, `anilist`, or
    /// `absolute` (`numbering::NumberingSetting`). Absent leaves the
    /// stored choice as it is; an unknown value saves as automatic.
    #[serde(default)]
    episode_numbering: Option<String>,
    /// The Edit dialog's two upgrade boxes, saved with the rest of the
    /// form. An unticked box posts nothing, so `upgrades` (any value)
    /// says the boxes were in the form: without it both flags are left
    /// as they are, as for any caller that does not know them.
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
    /// Sonarr-parity: BD-Raw / BDMV release flag, distinct from `is_remux`.
    /// Mutually exclusive at the label level — when both are set, BDMV wins.
    #[serde(default)]
    is_bdmv: bool,
    /// Sonarr-parity: WEB-DL vs WEBRip variant when `source == "Web"`.
    /// Empty string for legacy bare-WEB rows or non-Web sources.
    #[serde(default)]
    web_kind: String,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct ReclassifyEpisodeForm {
    pub series_id: i64,
    pub episode_number: i32,
}

/// Batch-apply manual overrides — used by the bulk-actions UI on
/// `/library/review` so a user can tag a selection of rows with the
/// same (or per-row) override in one transaction instead of N
/// round trips.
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
