//! The Wanted page: Sonarr's Wanted → Missing / Quality Cutoff Unmet across
//! the whole library, with "search selected" / "search all".
//!
//! **Missing** is every monitored episode of a monitored series that
//! has aired (the same aired bound the library cards use), is not on
//! disk or recorded as completed, and is not downloading. **Cutoff
//! unmet** is every file on disk below the quality cutoff for a series
//! that allows upgrades, the exact list the daily upgrade sweep would
//! target (`auto_search::build_upgrade_targets`). Both are computed on
//! request from the disk scan and the tag table; nothing is cached.
//!
//! The search runs the series' own auto-search over exactly the
//! episodes the tab's row lists for it (`SearchScope::WantedMissing` /
//! `WantedCutoff`), one series at a time in a detached task under
//! `WANTED_SEARCH_LOCK`, reporting through the sticky progress toast.
//! Sonarr groups the same way: a season search when several episodes of
//! one season are missing, an episode search otherwise; here the
//! per-series auto-search makes that choice.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use askama::Template;
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use axum_htmx::{HxBoosted, HxRequest};
use serde::Deserialize;

use crate::AppState;
use crate::handlers::library::reconcile::populate_series_cover_urls;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, local_metadata, monitoring, series};
use crate::services::own_season::SeriesFiles;
use crate::services::source::{self, Resolution};
use crate::services::{
    auto_search, logger, media, monitoring as monitoring_service, naming, own_season, progress,
    upgrade,
};

/// Most series ids one search request may carry; a library is the
/// natural ceiling and the lookups run one per id.
const MAX_SEARCH_IDS: usize = 5_000;

/// Episode chips rendered per Wanted row before the rest collapses into
/// a "+N more" chip. Two rows of chips at desktop width; a series that
/// wants a hundred episodes is a batch case and the count beside the
/// buttons already says how many.
pub const SLOT_CHIPS_SHOWN: usize = 24;

/// One search at a time: a second "search all" while one runs is
/// refused with 409 rather than queued behind it.
pub static WANTED_SEARCH_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// One episode slot on the page.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WantedSlot {
    pub episode: i32,
    /// `E05`.
    pub label: String,
    /// The file's quality for a cutoff-unmet slot, empty for missing.
    pub quality: String,
}

/// One series on the page with the slots it wants.
#[derive(Clone, Debug, serde::Serialize)]
pub struct WantedRow {
    pub series_id: i64,
    pub anilist_id: i64,
    pub title: String,
    pub cover_url: String,
    pub slots: Vec<WantedSlot>,
}

impl WantedRow {
    pub fn count(&self) -> usize {
        self.slots.len()
    }
}

/// Missing rows from the library-wide inputs. Pure, so the rule is
/// testable without a database: a series is included when its monitor
/// mode is not `none`; an episode when it is monitored, has aired
/// (`aired` count, where a count of 0 is none; with no count the series'
/// episode total, and none for a series that has not started:
/// `local_metadata::aired_bound`), is not on disk (the series' own files, and one
/// whose season is unclear: `services::own_season`, as the searches this
/// list feeds read it), is not a completed tag row, and is
/// not a `grabbed` tag row (downloading). Titles follow
/// `title_language` like every other page.
///
/// `aired` is a count of aired episode rows, read as the highest aired
/// number: the two agree for the contiguous 1..N numbering AniList
/// hands out, which is what the library cards assume too.
pub fn build_missing_rows(
    library: &[series::Series],
    disk: &HashMap<i64, SeriesFiles>,
    tag_rows: &[(i64, i32, String)],
    aired: &HashMap<i64, i64>,
    monitored: &HashMap<i64, HashSet<i32>>,
    title_language: &str,
) -> Vec<WantedRow> {
    let mut completed: HashMap<i64, HashSet<i32>> = HashMap::new();
    let mut grabbed: HashMap<i64, HashSet<i32>> = HashMap::new();
    for (sid, ep, state) in tag_rows {
        if state == "grabbed" {
            grabbed.entry(*sid).or_default().insert(*ep);
        } else {
            completed.entry(*sid).or_default().insert(*ep);
        }
    }
    let mut rows = Vec::new();
    for s in library {
        if s.monitor_mode == "none" {
            continue;
        }
        // No monitor rows at all means monitoring never computed for
        // the series (no episode count yet); nothing to want.
        let Some(monitored_eps) = monitored.get(&s.id) else {
            continue;
        };
        let total = i64::from(s.episodes.unwrap_or(0));
        let bound = local_metadata::aired_bound(&s.status, total, aired.get(&s.id).copied());
        if bound <= 0 {
            continue;
        }
        let mut have: HashSet<i32> = disk
            .get(&s.id)
            .map(SeriesFiles::present_episodes)
            .unwrap_or_default();
        if let Some(eps) = completed.get(&s.id) {
            have.extend(eps);
        }
        let downloading = grabbed.get(&s.id);
        let mut wanted: Vec<i32> = monitored_eps
            .iter()
            .copied()
            .filter(|ep| *ep >= 1 && i64::from(*ep) <= bound)
            .filter(|ep| !have.contains(ep))
            .filter(|ep| !downloading.is_some_and(|d| d.contains(ep)))
            .collect();
        if wanted.is_empty() {
            continue;
        }
        wanted.sort_unstable();
        rows.push(WantedRow {
            series_id: s.id,
            anilist_id: s.anilist_id,
            title: naming::SeriesNames::from_series(s).preferred_title(title_language),
            cover_url: s.cover_url.clone(),
            slots: wanted
                .into_iter()
                .map(|ep| WantedSlot {
                    episode: ep,
                    label: format!("E{ep:02}"),
                    quality: String::new(),
                })
                .collect(),
        });
    }
    rows.sort_by_key(|r| r.title.to_lowercase());
    rows
}

/// Cutoff-unmet rows: the upgrade sweep's targets, per series that
/// allows upgrades, with the file's current quality on each slot. An
/// episode that has an upgrade downloading (its tag row is `grabbed`,
/// or a grab under way holds it: `downloading`,
/// `episode_tags::downloading_by_series`) leaves the list, as a missing
/// episode does. Pure: the tag rows come in (`tags_by_series`), so the
/// page loads them once for the library and the search menu once for
/// its series.
fn build_cutoff_rows(
    cfg: &config::Config,
    library: &[series::Series],
    disk: &HashMap<i64, SeriesFiles>,
    tags_by_series: &HashMap<i64, HashMap<i32, episode_tags::EpisodeQualityTag>>,
    downloading: &HashMap<i64, HashSet<i32>>,
) -> Vec<WantedRow> {
    let (cutoff_source, cutoff_is_remux, cutoff_is_bdmv) =
        source::parse_cutoff_source(&cfg.cutoff_source);
    let cutoff_resolution = Resolution::from_str(&cfg.cutoff_resolution);
    let empty = HashMap::new();
    let mut rows = Vec::new();
    for s in library {
        if !s.allow_upgrades {
            continue;
        }
        // The upgrade search's targets: the series' own files.
        let Some(files) = disk.get(&s.id).map(|f| &f.own).filter(|f| !f.is_empty()) else {
            continue;
        };
        let tags = tags_by_series.get(&s.id).unwrap_or(&empty);
        let on_its_way = downloading.get(&s.id);
        let on_disk: Vec<i32> = files
            .iter()
            .flat_map(|f| f.episodes())
            .filter(|ep| !on_its_way.is_some_and(|d| d.contains(ep)))
            .collect();
        let targets = auto_search::build_upgrade_targets(
            files,
            &on_disk,
            cutoff_source,
            cutoff_resolution,
            cutoff_is_remux,
            cutoff_is_bdmv,
            tags,
        );
        let slots: Vec<WantedSlot> = targets
            .into_iter()
            .filter_map(|(t, existing)| match t {
                auto_search::SearchTarget::Episode(ep) => Some(WantedSlot {
                    episode: ep,
                    label: format!("E{ep:02}"),
                    quality: existing.label(),
                }),
                auto_search::SearchTarget::Single => None,
            })
            .collect();
        if slots.is_empty() {
            continue;
        }
        rows.push(WantedRow {
            series_id: s.id,
            anilist_id: s.anilist_id,
            title: naming::SeriesNames::from_series(s).preferred_title(&cfg.title_language),
            cover_url: s.cover_url.clone(),
            slots,
        });
    }
    rows.sort_by_key(|r| r.title.to_lowercase());
    rows
}

#[derive(Deserialize, Default)]
pub struct WantedQuery {
    pub tab: Option<String>,
}

/// `missing` unless the query says `cutoff`.
fn tab_name(tab: Option<&str>) -> String {
    match tab {
        Some("cutoff") => "cutoff".to_string(),
        _ => "missing".to_string(),
    }
}

/// The episodes a download is under way for, as `grabbed` rows for
/// [`build_missing_rows`], which reads what is downloading off the tag
/// rows.
fn downloading_as_tag_rows(
    downloading: &HashMap<i64, HashSet<i32>>,
) -> impl Iterator<Item = (i64, i32, String)> + '_ {
    downloading.iter().flat_map(|(series_id, episodes)| {
        episodes
            .iter()
            .map(move |ep| (*series_id, *ep, "grabbed".to_string()))
    })
}

/// The folders the Missing tab has to scan: those of series that still
/// want an episode by the database's account (monitor mode, monitored
/// rows, aired bound, completed and grabbed tags). Files on disk only
/// take episodes away, so a series with nothing missing here gets no
/// row whatever its folder holds.
fn missing_scan_folders(
    folders: Vec<(i64, String)>,
    library: &[series::Series],
    tag_rows: &[(i64, i32, String)],
    aired: &HashMap<i64, i64>,
    monitored: &HashMap<i64, HashSet<i32>>,
) -> Vec<(i64, String)> {
    let wanting: HashSet<i64> =
        build_missing_rows(library, &HashMap::new(), tag_rows, aired, monitored, "")
            .into_iter()
            .map(|r| r.series_id)
            .collect();
    folders
        .into_iter()
        .filter(|(id, _)| wanting.contains(id))
        .collect()
}

/// Scan `folders` and read each by its series' own season.
async fn read_folders(
    state: &AppState,
    cfg: &config::Config,
    library: &[series::Series],
    folders: Vec<(i64, String)>,
) -> HashMap<i64, SeriesFiles> {
    let totals: HashMap<i64, i64> = library
        .iter()
        .map(|s| (s.id, i64::from(s.episodes.unwrap_or(0))))
        .collect();
    let scans = media::scan_series_folders_batch(&cfg.media_root, folders).await;
    own_season::read_batch(&state.db, scans, |id| totals.get(&id).copied().unwrap_or(0)).await
}

/// The rows for one tab over the given series (the whole library for
/// the page, one series for the search menu): scan their folders, then
/// apply the tab's rule. The Missing tab applies the database's filters
/// first and scans only the series that can still want an episode.
async fn rows_for(
    state: &AppState,
    cfg: &config::Config,
    library: &[series::Series],
    tab: &str,
) -> Vec<WantedRow> {
    let folders: Vec<(i64, String)> = library
        .iter()
        .filter(|s| !s.folder_name.is_empty())
        .map(|s| (s.id, s.folder_name.clone()))
        .collect();
    // What is on its way, by the grabs under way as well as the tag
    // rows: an episode one of them holds is neither missing nor due an
    // upgrade, whatever its one tag row says.
    let downloading = episode_tags::downloading_by_series(&state.db, None)
        .await
        .unwrap_or_default();
    if tab == "cutoff" {
        let disk = read_folders(state, cfg, library, folders).await;
        let tags = episode_tags::get_for_all_series(&state.db)
            .await
            .unwrap_or_default();
        build_cutoff_rows(cfg, library, &disk, &tags, &downloading)
    } else {
        let (aired, tag_rows, monitored) = tokio::join!(
            local_metadata::aired_episode_counts(&state.db),
            episode_tags::active_states_all_series(&state.db),
            monitoring::get_monitored_all_series(&state.db),
        );
        let (aired, mut tag_rows, monitored) = (
            aired.unwrap_or_default(),
            tag_rows.unwrap_or_default(),
            monitored.unwrap_or_default(),
        );
        tag_rows.extend(downloading_as_tag_rows(&downloading));
        let gained = monitoring_service::ensure_rows_for_aired(&state.db, library, &aired).await;
        let monitored = if gained == 0 {
            monitored
        } else {
            monitoring::get_monitored_all_series(&state.db)
                .await
                .unwrap_or(monitored)
        };
        let folders = missing_scan_folders(folders, library, &tag_rows, &aired, &monitored);
        let disk = read_folders(state, cfg, library, folders).await;
        build_missing_rows(
            library,
            &disk,
            &tag_rows,
            &aired,
            &monitored,
            &cfg.title_language,
        )
    }
}

/// `rows_for` for one series, from per-series queries: the search menu
/// opens per modal and must not scan the whole library each time.
async fn rows_for_series(
    state: &AppState,
    cfg: &config::Config,
    series: &series::Series,
    tab: &str,
) -> Vec<WantedRow> {
    let library = std::slice::from_ref(series);
    let folders: Vec<(i64, String)> = if series.folder_name.is_empty() {
        Vec::new()
    } else {
        vec![(series.id, series.folder_name.clone())]
    };
    let disk = read_folders(state, cfg, library, folders).await;
    let tags = episode_tags::get_for_series(&state.db, series.id)
        .await
        .unwrap_or_default();
    let downloading = HashMap::from([(
        series.id,
        episode_tags::downloading_episodes(&state.db, series.id).await,
    )]);
    if tab == "cutoff" {
        let tags_by_series = HashMap::from([(series.id, tags)]);
        build_cutoff_rows(cfg, library, &disk, &tags_by_series, &downloading)
    } else {
        // An episode that has just aired gets its row first, as on the
        // page (`rows_for`).
        let _ = monitoring_service::ensure_series_monitoring_rows(&state.db, series).await;
        let (aired, monitored_eps) = tokio::join!(
            local_metadata::aired_episode_count(&state.db, series.id),
            monitoring::get_monitored_episode_numbers(&state.db, series.id),
        );
        // In the map only when something counts for the series, as in
        // the library-wide one.
        let aired: HashMap<i64, i64> = aired
            .ok()
            .flatten()
            .map(|counted| (series.id, counted))
            .into_iter()
            .collect();
        let mut tag_rows: Vec<(i64, i32, String)> = tags
            .values()
            .filter(|t| t.state == "completed" || t.state == "grabbed")
            .map(|t| (series.id, t.episode_number, t.state.clone()))
            .collect();
        tag_rows.extend(downloading_as_tag_rows(&downloading));
        let monitored_eps = monitored_eps.unwrap_or_default();
        let monitored: HashMap<i64, HashSet<i32>> = if monitored_eps.is_empty() {
            HashMap::new()
        } else {
            HashMap::from([(series.id, monitored_eps.into_iter().collect())])
        };
        build_missing_rows(
            library,
            &disk,
            &tag_rows,
            &aired,
            &monitored,
            &cfg.title_language,
        )
    }
}

#[derive(Deserialize)]
pub struct SearchMenuQuery {
    pub series_id: i64,
    pub tab: Option<String>,
}

#[derive(Template)]
#[template(path = "partials/wanted/isearch_menu.html")]
struct WantedSearchMenu {
    episodes: Vec<i32>,
    episodes_csv: String,
    /// `Episodes 3-11` / `Episodes 3, 5, 7` / `All 9 wanted episodes`.
    range_label: String,
    /// `episodes` when more than one is wanted, else `episode`.
    default_choice: &'static str,
    default_label: String,
}

/// `Episode 5` for one, `Episodes 3-11` for a run, `Episodes 3, 5, 7`
/// for a few, else `All 9 wanted episodes`.
fn wanted_range_label(episodes: &[i32]) -> String {
    match episodes {
        [] => String::new(),
        [one] => format!("Episode {one}"),
        [first, .., last] if (last - first) as usize == episodes.len() - 1 => {
            format!("Episodes {first}-{last}")
        }
        few if few.len() <= 4 => format!(
            "Episodes {}",
            few.iter()
                .map(|e| e.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        many => format!("All {} wanted episodes", many.len()),
    }
}

/// `GET /wanted/search-menu?series_id=&tab=`: the interactive search
/// modal's "Search for" dropdown for one series, rendered here rather
/// than built from `<option>`s so it wears Ryokan's own control recipe
/// and scrolls inside itself on a phone. Batch releases first, then the
/// whole wanted set as one episode-set search, then each episode. The
/// default pick is the set (the one episode when only one is wanted),
/// so batches show up only when asked for.
pub async fn search_menu(
    State(state): State<AppState>,
    Query(q): Query<SearchMenuQuery>,
) -> Result<Html<String>, (StatusCode, String)> {
    let tab = tab_name(q.tab.as_deref());
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let series = series::get_by_id(&state.db, q.series_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))?;
    let rows = rows_for_series(&state, &cfg, &series, &tab).await;
    let Some(row) = rows.into_iter().next() else {
        return Err((
            StatusCode::NOT_FOUND,
            "Nothing is wanted for this series on this page.".to_string(),
        ));
    };
    let episodes: Vec<i32> = row.slots.iter().map(|s| s.episode).collect();
    let range_label = wanted_range_label(&episodes);
    let default_choice = if episodes.len() > 1 {
        "episodes"
    } else {
        "episode"
    };
    let tmpl = WantedSearchMenu {
        episodes_csv: episodes
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join(","),
        episodes,
        default_label: range_label.clone(),
        range_label,
        default_choice,
    };
    tmpl.render()
        .map(Html)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[derive(Template)]
#[template(path = "wanted.html")]
struct WantedPageTemplate {
    page: String,
    title_language: String,
    tab: String,
    rows: Vec<WantedRow>,
    library_is_empty: bool,
    /// `config.grab_preview_mode`, for the interactive search modal's
    /// batch grabs: `never` skips the file picker, as on the series page.
    grab_preview_mode: String,
}

#[derive(Template)]
#[template(path = "partials/wanted/list.html")]
struct WantedListPartial {
    tab: String,
    rows: Vec<WantedRow>,
    library_is_empty: bool,
}

/// `GET /wanted?tab=missing|cutoff`. An HTMX (non-boost) request gets
/// the list partial for the tab swap; anything else the full page.
pub async fn page(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    HxBoosted(is_boosted): HxBoosted,
    Query(q): Query<WantedQuery>,
) -> Html<String> {
    let tab = tab_name(q.tab.as_deref());
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let library = series::get_all(&state.db).await.unwrap_or_default();
    let library_is_empty = library.is_empty();
    let mut rows = rows_for(&state, &cfg, &library, &tab).await;
    // The cached copy of each cover where there is one, as the library
    // shows it, rather than AniList's image host.
    populate_series_cover_urls(
        &state.db,
        &mut rows,
        |r| r.series_id,
        |r, url| r.cover_url = url,
    )
    .await;
    if is_htmx && !is_boosted {
        let partial = WantedListPartial {
            tab,
            rows,
            library_is_empty,
        };
        return Html(partial.render().unwrap_or_default());
    }
    let tmpl = WantedPageTemplate {
        page: "wanted".to_string(),
        title_language: cfg.title_language.clone(),
        tab,
        rows,
        library_is_empty,
        grab_preview_mode: cfg.grab_preview_mode.clone(),
    };
    Html(tmpl.render().unwrap_or_default())
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct WantedSearchRequest {
    /// Library series ids (`series.id`), searched in the order given.
    pub series_ids: Vec<i64>,
    /// `missing` (default) or `cutoff`: which tab's row of each series
    /// is searched.
    #[serde(default)]
    pub tab: Option<String>,
}

/// `POST /api/wanted/search?progress_id=<id>`: run each series' own
/// auto-search for the episodes the tab lists for it, one series at a
/// time, in a detached task. Returns as soon as the task is queued;
/// progress arrives on the sticky toast.
#[utoipa::path(
    post,
    path = "/api/wanted/search",
    tag = "Library",
    summary = "Search for the wanted episodes of the given series",
    description = "Runs each series' auto-search one after another in the background. Pass ?progress_id= to follow it on /api/progress/{id}. 409 when a wanted search is already running.",
    request_body = WantedSearchRequest,
    responses(
        (status = 202, description = "Search queued", body = serde_json::Value),
        (status = 409, description = "A wanted search is already running", body = serde_json::Value),
    ),
)]
pub async fn search(
    State(state): State<AppState>,
    Query(q): Query<crate::handlers::library::search::AutoSearchQuery>,
    Json(req): Json<WantedSearchRequest>,
) -> Response {
    if req.series_ids.len() > MAX_SEARCH_IDS {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "ok": false,
                "message": format!("At most {MAX_SEARCH_IDS} series per search.")
            })),
        )
            .into_response();
    }
    // The lock first, so a refused request registers no progress job;
    // then the job, before any lookup, so the toast's stream finds it
    // (the page opens the stream as it sends the request).
    let Ok(guard) = WANTED_SEARCH_LOCK.try_lock() else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "ok": false,
                "message": "A wanted search is already running. Wait for it to finish."
            })),
        )
            .into_response();
    };
    let handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };
    let tab = tab_name(req.tab.as_deref());
    let mut seen: HashSet<i64> = HashSet::new();
    let mut targets: Vec<(i64, String)> = Vec::new();
    for id in req.series_ids {
        if !seen.insert(id) {
            continue;
        }
        // The library id: `auto_search_series` reads an id as an
        // internal one first, so the AniList id passed here searched
        // (and grabbed for) whichever series had that internal id.
        if let Ok(Some(row)) = series::get_by_id(&state.db, id).await {
            targets.push((row.id, row.title));
        }
    }
    if targets.is_empty() {
        if let Some(h) = &handle {
            h.emit("done", "error", "No series to search", None, true)
                .await;
        }
        drop(guard);
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "message": "No series to search."})),
        )
            .into_response();
    }
    let queued = targets.len();
    let state_for_task = state.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let state = state_for_task;
        let total = targets.len();
        let handle_for_loop = handle.clone();
        let state_for_loop = state.clone();
        // The loop runs in its own task so a panic inside one series'
        // search still ends with a terminal event: a toast with no
        // end would spin forever and its job would never be swept.
        let loop_task = tokio::spawn(async move {
            let state = state_for_loop;
            let handle = handle_for_loop;
            let mut grabbed = 0usize;
            let mut errors = 0usize;
            let mut searched = 0usize;
            // The clients a grab can go to, asked before the first
            // series, and those not yet found down again when a series
            // fails because a client could not be reached. With none
            // reachable every later series would spend its searches
            // and fail the same way. A client found down is not asked
            // again: a refused qBittorrent login counts toward its ban.
            let cfg = config::get_config(&state.db)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            let routes = upgrade::grab_routes(&state, &cfg).await;
            // The check can wait up to 15 s on a client that does not
            // answer: say so rather than leave the toast blank.
            if let Some(h) = &handle
                && !routes.is_empty()
            {
                h.emit(
                    "search",
                    "info",
                    "Checking the download client",
                    None,
                    false,
                )
                .await;
            }
            let mut down = upgrade::unreachable_routes(&state, &routes).await;
            let mut stopped = upgrade::no_route_reachable(&routes, &down);
            if stopped {
                let why = down.values().cloned().collect::<Vec<_>>().join("; ");
                logger::warn(
                    &state.db,
                    LogCategory::DownloadClient,
                    "Wanted search: the download client could not be reached",
                    &why,
                )
                .await;
            }
            for (i, (series_id, title)) in targets.into_iter().enumerate() {
                if stopped {
                    break;
                }
                searched += 1;
                if let Some(h) = &handle {
                    h.emit(
                        "search",
                        "info",
                        format!("Searching {title}"),
                        Some(format!("{} of {total}", i + 1)),
                        false,
                    )
                    .await;
                }
                // What the tab lists for the series now, and nothing
                // else: the row is computed again here, since a
                // download may have started or an episode landed since
                // the page was drawn. The series search has a rule of
                // its own (monitored and not on disk, plus upgrades),
                // and run as it was it searched episodes the row left
                // out: one already downloading, the unaired ones, and
                // the other tab's.
                let Ok(Some(row)) = series::get_by_id(&state.db, series_id).await else {
                    continue;
                };
                let Some(wanted) = rows_for_series(&state, &cfg, &row, &tab)
                    .await
                    .into_iter()
                    .next()
                else {
                    continue;
                };
                let episodes: Vec<i32> = wanted.slots.iter().map(|s| s.episode).collect();
                let scope = if tab == "cutoff" {
                    crate::handlers::library::search::SearchScope::WantedCutoff(episodes)
                } else {
                    crate::handlers::library::search::SearchScope::WantedMissing(episodes)
                };
                // Not wrapped in `progress::scope` on purpose: the
                // series search's own `progress::emit` calls (its
                // terminal "done" included) are no-ops here, so only
                // this task writes to the toast.
                let result = crate::handlers::library::search::search_series(
                    state.clone(),
                    series_id,
                    crate::handlers::library::search::AutoSearchQuery::default(),
                    scope,
                )
                .await;
                match result {
                    Ok(report) => grabbed += report.0.grabbed.len(),
                    Err((_, e)) => {
                        errors += 1;
                        logger::warn(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!("Wanted search: '{title}' failed"),
                            &e,
                        )
                        .await;
                        if upgrade::client_unreachable(&e) {
                            let rest: HashSet<i64> = routes
                                .iter()
                                .filter(|id| !down.contains_key(id))
                                .copied()
                                .collect();
                            down.extend(upgrade::unreachable_routes(&state, &rest).await);
                            stopped = upgrade::no_route_reachable(&routes, &down);
                        }
                    }
                }
            }
            (grabbed, errors, searched, stopped)
        });
        let (summary, kind) = match loop_task.await {
            Ok((grabbed, errors, searched, stopped)) => {
                search_all_summary(total, searched, grabbed, errors, stopped)
            }
            Err(join_error) => (
                format!("Wanted search stopped early: {join_error}"),
                "error",
            ),
        };
        if kind == "error" {
            logger::error(&state.db, LogCategory::AutoSearch, &summary, "").await;
        } else {
            logger::info(&state.db, LogCategory::AutoSearch, &summary, "").await;
        }
        if let Some(h) = &handle {
            h.emit("done", kind, summary, None, true).await;
        }
    });
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"ok": true, "queued": queued})),
    )
        .into_response()
}

/// The wanted search's last toast and its kind. `stopped`: the search
/// ended before `total` because no download client could be reached.
/// A stop at the last series skipped nothing and reads as a full run.
fn search_all_summary(
    total: usize,
    searched: usize,
    grabbed: usize,
    errors: usize,
    stopped: bool,
) -> (String, &'static str) {
    let stopped = stopped && searched < total;
    let mut summary = format!(
        "Searched {}{total} series, grabbed {grabbed} release{}{}",
        if stopped {
            format!("{searched} of ")
        } else {
            String::new()
        },
        if grabbed == 1 { "" } else { "s" },
        if errors > 0 {
            format!(", {errors} failed")
        } else {
            String::new()
        }
    );
    if stopped {
        summary.push_str(". The search stopped because the download client could not be reached.");
    }
    let kind = if stopped {
        if grabbed > 0 { "warn" } else { "error" }
    } else if errors == total {
        "error"
    } else if errors == 0 {
        "success"
    } else {
        "warn"
    };
    (summary, kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(id: i64, monitor_mode: &str, episodes: Option<i32>, status: &str) -> series::Series {
        series::Series {
            is_adult: false,
            id,
            anilist_id: id * 10,
            mal_id: None,
            title: format!("Show {id}"),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: status.to_string(),
            episodes,
            season_year: None,
            end_year: None,
            folder_name: format!("Show {id}"),
            monitor_mode: monitor_mode.to_string(),
            allow_upgrades: true,
            allow_pt_upgrades: false,
            custom_query_tokens: String::new(),
            restrict_to_uploader: String::new(),
            alternate_titles: String::new(),
            only_groups: String::new(),
            cumulative_prior_episodes: 0,
            cumulative_offset_source: String::new(),
            cumulative_offset_season: None,
            episode_numbering: String::new(),
            monitor_mode_manual_override: false,
            user_score: None,
            added_at: String::new(),
        }
    }

    fn file(ep: i32, last: i32, season: Option<i32>) -> media::EpisodeFile {
        media::EpisodeFile {
            filename: format!("Show - S01E{ep:02}.mkv"),
            episode_number: ep,
            episode_last: last,
            season_number: season,
            quality: String::new(),
            size_bytes: 1,
            size_display: String::new(),
            modified_secs: None,
            is_special: false,
        }
    }

    /// A first season's files, of a known count.
    fn read(files: Vec<media::EpisodeFile>) -> SeriesFiles {
        own_season::OwnSeason::first().read(files, 12)
    }

    /// An ended series has aired all of its episodes, whichever of
    /// them the cached list has dates for (`local_metadata::aired_bound`).
    /// With 14 of 28 dated, episodes 15 to 28 were never listed here
    /// while the series page called them missing.
    #[test]
    fn an_ended_series_wants_its_undated_episodes_too() {
        let library = vec![
            show(1, "all", Some(28), "FINISHED"),
            show(2, "all", Some(28), "RELEASING"),
        ];
        let first_half = || (1..=14).map(|ep| file(ep, ep, Some(1))).collect::<Vec<_>>();
        let disk = HashMap::from([(1, read(first_half())), (2, read(first_half()))]);
        let aired = HashMap::from([(1, 14), (2, 14)]);
        let all = || (1..=28).collect::<HashSet<i32>>();
        let monitored = HashMap::from([(1, all()), (2, all())]);
        let rows = build_missing_rows(&library, &disk, &[], &aired, &monitored, "romaji");
        let by_id: HashMap<i64, Vec<i32>> = rows
            .iter()
            .map(|r| (r.series_id, r.slots.iter().map(|s| s.episode).collect()))
            .collect();
        assert_eq!(by_id.get(&1), Some(&(15..=28).collect::<Vec<i32>>()));
        assert!(
            !by_id.contains_key(&2),
            "a series still airing goes by what has aired: {by_id:?}"
        );
    }

    #[test]
    fn missing_rows_follow_the_library_card_rule() {
        let library = vec![
            show(1, "all", Some(12), "RELEASING"),
            show(2, "none", Some(12), "FINISHED"),
            show(3, "all", Some(12), "NOT_YET_RELEASED"),
            show(4, "future", None, "RELEASING"),
        ];
        let mut disk = HashMap::new();
        // Series 1: E01-E02 on disk (E02 half of a range), E03 as a
        // season-2 file that does not count.
        disk.insert(1, read(vec![file(1, 2, Some(1)), file(3, 3, Some(2))]));
        // Series 4: no files.
        let tag_rows = vec![
            (1, 4, "completed".to_string()),
            (1, 5, "grabbed".to_string()),
            (4, 1, "grabbed".to_string()),
        ];
        let mut aired = HashMap::new();
        aired.insert(1, 7); // 7 of 12 have aired
        aired.insert(4, 3);
        let mut monitored = HashMap::new();
        monitored.insert(1, (1..=12).collect::<HashSet<i32>>());
        monitored.insert(2, (1..=12).collect::<HashSet<i32>>());
        monitored.insert(3, (1..=12).collect::<HashSet<i32>>());
        monitored.insert(4, [2, 3, 9].into_iter().collect::<HashSet<i32>>());
        let rows = build_missing_rows(&library, &disk, &tag_rows, &aired, &monitored, "romaji");
        let by_id: HashMap<i64, Vec<i32>> = rows
            .iter()
            .map(|r| (r.series_id, r.slots.iter().map(|s| s.episode).collect()))
            .collect();
        // 1-2 on disk, 4 completed, 5 downloading, 8+ not aired: 3, 6, 7.
        assert_eq!(by_id.get(&1), Some(&vec![3, 6, 7]));
        assert!(!by_id.contains_key(&2), "monitor mode none");
        assert!(!by_id.contains_key(&3), "not yet released");
        // Aired bound 3 with no episode total: 2 and 3 wanted, 9 not
        // aired, 1 not monitored.
        assert_eq!(by_id.get(&4), Some(&vec![2, 3]));
        assert_eq!(rows[0].slots[0].label, "E03");
        assert_eq!(rows[0].count(), 3);
    }

    /// The Missing tab scans only series that still want an episode by
    /// the database's account; the rows come out as from a full scan.
    #[test]
    fn missing_tab_scans_only_series_the_database_leaves_wanting() {
        let library = vec![
            show(1, "all", Some(3), "FINISHED"),
            show(2, "all", Some(3), "FINISHED"),
            show(3, "none", Some(3), "FINISHED"),
            show(4, "all", Some(3), "NOT_YET_RELEASED"),
            show(5, "all", Some(3), "FINISHED"),
        ];
        // Series 1: every episode completed or downloading by its tags.
        let tag_rows = vec![
            (1, 1, "completed".to_string()),
            (1, 2, "completed".to_string()),
            (1, 3, "grabbed".to_string()),
            (2, 1, "completed".to_string()),
        ];
        let aired = HashMap::new();
        let all = || (1..=3).collect::<HashSet<i32>>();
        // Series 5 has no monitor rows.
        let monitored = HashMap::from([(1, all()), (2, all()), (3, all()), (4, all())]);
        let folders: Vec<(i64, String)> = library
            .iter()
            .map(|s| (s.id, s.folder_name.clone()))
            .collect();
        let scanned = missing_scan_folders(folders, &library, &tag_rows, &aired, &monitored);
        assert_eq!(scanned, vec![(2, "Show 2".to_string())]);

        // A file in a folder that is not scanned could not have changed
        // its series' rows: the result matches a scan of every folder.
        let full_disk: HashMap<i64, SeriesFiles> = (1..=5)
            .map(|id| (id, read(vec![file(2, 2, Some(1))])))
            .collect();
        let scanned_disk: HashMap<i64, SeriesFiles> = full_disk
            .iter()
            .filter(|(id, _)| scanned.iter().any(|(s, _)| s == *id))
            .map(|(id, f)| (*id, f.clone()))
            .collect();
        let rows = |disk| {
            build_missing_rows(&library, disk, &tag_rows, &aired, &monitored, "romaji")
                .into_iter()
                .map(|r| (r.series_id, r.slots.iter().map(|s| s.episode).collect()))
                .collect::<Vec<(i64, Vec<i32>)>>()
        };
        assert_eq!(rows(&scanned_disk), rows(&full_disk));
        assert_eq!(rows(&scanned_disk), vec![(2, vec![3])]);
    }

    #[tokio::test]
    async fn page_renders_both_tabs_and_the_partial() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        // Empty library: the empty state names the library.
        let html = page(
            State(state.clone()),
            HxRequest(false),
            HxBoosted(false),
            Query(WantedQuery::default()),
        )
        .await
        .0;
        assert!(html.contains("id=\"wanted-page\""), "full page rendered");
        assert!(html.contains("Quality Cutoff Unmet"), "{html}");
        assert!(
            html.contains("id=\"wanted-isearch-modal\""),
            "the interactive search modal ships with the page"
        );
        assert!(
            html.contains("id=\"grab-picker-modal\""),
            "a batch grab from the modal needs the file picker"
        );
        assert!(html.contains("any series in your library yet"), "{html}");
        // A monitored series with no files: every aired episode is
        // missing on the Missing tab, nothing on the cutoff tab.
        let id = seed_series(&db, 1, "Show").await;
        sqlx::query("UPDATE series SET monitor_mode = 'all', episodes = 3 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        for ep in 1..=3 {
            sqlx::query(
                "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, ?, 1)",
            )
            .bind(id)
            .bind(ep)
            .execute(&db)
            .await
            .unwrap();
        }
        let partial = page(
            State(state.clone()),
            HxRequest(true),
            HxBoosted(false),
            Query(WantedQuery {
                tab: Some("missing".to_string()),
            }),
        )
        .await
        .0;
        assert!(!partial.contains("id=\"wanted-page\""), "partial only");
        assert!(
            partial.contains("E01") && partial.contains("E03"),
            "{partial}"
        );
        assert!(partial.contains("3 missing"), "{partial}");
        // Both search buttons per row: the auto-search by series id,
        // the interactive one by AniList id with the episodes it lists.
        assert!(
            partial.contains("data-wanted-search-one=\"1\""),
            "{partial}"
        );
        assert!(partial.contains("data-wanted-isearch=\"1\""), "{partial}");
        // They are icon buttons, named by their tooltips.
        assert!(
            partial.contains("title=\"Auto search\"")
                && partial.contains("title=\"Interactive search\""),
            "{partial}"
        );
        let cutoff = page(
            State(state),
            HxRequest(true),
            HxBoosted(false),
            Query(WantedQuery {
                tab: Some("cutoff".to_string()),
            }),
        )
        .await
        .0;
        assert!(cutoff.contains("Nothing is below the cutoff"), "{cutoff}");
    }

    /// An episode that has aired since the last RSS sync or page view has
    /// no monitor row, and with RSS off it stayed off this page until
    /// somebody opened the series.
    #[tokio::test]
    async fn a_newly_aired_episode_is_listed_before_anything_gave_it_a_row() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let id = seed_series(&db, 1, "Show").await;
        sqlx::query(
            "UPDATE series SET monitor_mode = 'missing', episodes = 12, status = 'RELEASING' \
             WHERE id = ?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        // Episodes 1 and 2 were decided when they aired; 3 aired an hour
        // ago.
        for (ep, offset) in [
            (1, -1_300_000_i64),
            (2, -700_000),
            (3, -3_600),
            (4, 600_000),
        ] {
            sqlx::query(
                "INSERT INTO episode_airings (series_id, episode, airing_at) \
                 VALUES (?, ?, unixepoch() + ?)",
            )
            .bind(id)
            .bind(ep)
            .bind(offset)
            .execute(&db)
            .await
            .unwrap();
        }
        for ep in [1, 2] {
            monitoring::set_episode_monitored(&db, id, ep, false)
                .await
                .unwrap();
        }
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let menu = rows_for_series(&state, &config::Config::default(), &row, "missing").await;
        let listed: Vec<i32> = menu
            .iter()
            .flat_map(|r| r.slots.iter().map(|s| s.episode))
            .collect();
        assert_eq!(listed, [3], "the search menu and the row's search");

        sqlx::query("DELETE FROM episode_monitor_state WHERE episode_number = 3")
            .execute(&db)
            .await
            .unwrap();
        let html = page(
            State(state),
            HxRequest(true),
            HxBoosted(false),
            Query(WantedQuery::default()),
        )
        .await
        .0;
        assert!(html.contains("E03") && html.contains("1 missing"), "{html}");
        assert!(!html.contains("E04"), "{html}");
    }

    /// A cover in the art cache is served from it, on the page and on
    /// the tab swap; a series with no cached cover keeps its source URL.
    #[tokio::test]
    async fn covers_come_from_the_art_cache_when_it_has_them() {
        use crate::models::artwork_cache;
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let cached = seed_series(&db, 1, "Cached").await;
        let uncached = seed_series(&db, 2, "Uncached").await;
        for id in [cached, uncached] {
            sqlx::query(
                "UPDATE series SET monitor_mode = 'all', episodes = 1, cover_url = ? WHERE id = ?",
            )
            .bind(format!("https://s4.anilist.co/cover-{id}.png"))
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, 1, 1)",
            )
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        }
        artwork_cache::upsert_blob(&db, "h", "/data/x.jpg", "image/jpeg", 1)
            .await
            .unwrap();
        artwork_cache::upsert_ref(
            &db,
            artwork_cache::RefUpsert {
                cache_key: &format!("series-{cached}-cover"),
                parent_kind: "series",
                parent_id: Some(cached),
                image_kind: "cover",
                source_url: &format!("https://s4.anilist.co/cover-{cached}.png"),
                blob_hash: "h",
                last_write: 7,
                etag: "",
                last_modified: "",
                unasked_secs: 0,
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        for is_htmx in [false, true] {
            let html = page(
                State(state.clone()),
                HxRequest(is_htmx),
                HxBoosted(false),
                Query(WantedQuery::default()),
            )
            .await
            .0;
            assert!(
                html.contains(&format!("src=\"/media/art/series-{cached}-cover?v=7\"")),
                "htmx {is_htmx}: {html}"
            );
            assert!(
                html.contains(&format!(
                    "src=\"https://s4.anilist.co/cover-{uncached}.png\""
                )),
                "htmx {is_htmx}: {html}"
            );
            assert!(
                !html.contains(&format!("cover-{cached}.png")),
                "htmx {is_htmx}: {html}"
            );
        }
    }

    #[tokio::test]
    async fn search_menu_lists_batch_first_then_the_set_then_each_episode() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Show").await;
        sqlx::query("UPDATE series SET monitor_mode = 'all', episodes = 3 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        for ep in 1..=3 {
            sqlx::query(
                "INSERT INTO episode_monitor_state (series_id, episode_number, monitored) VALUES (?, ?, 1)",
            )
            .bind(id)
            .bind(ep)
            .execute(&db)
            .await
            .unwrap();
        }
        let state = build_test_app_state(db.clone(), None);
        let html = search_menu(
            State(state.clone()),
            Query(SearchMenuQuery {
                series_id: id,
                tab: None,
            }),
        )
        .await
        .expect("menu renders")
        .0;
        // The trigger repeats the default label above the list, so
        // order the items by their attributes rather than their text.
        let batch = html
            .find("data-isearch-choice=\"batch\"")
            .expect("batch entry");
        let set = html
            .find("data-isearch-choice=\"episodes\"")
            .expect("set entry");
        let single = html.find("data-episode=\"3\"").expect("single entry");
        assert!(html.contains("Episodes 1-3"), "{html}");
        assert!(
            batch < set && set < single,
            "batch, then the set, then episodes\n{html}"
        );
        assert!(html.contains("data-episodes=\"1,2,3\""), "{html}");
        assert!(
            html.contains("data-isearch-choice=\"episodes\"") && html.contains("data-default"),
            "the set is the default pick\n{html}"
        );
        for ep in 1..=3 {
            assert!(html.contains(&format!("data-episode=\"{ep}\"")), "{html}");
        }
        // An unknown series is a 404, as is one with nothing wanted.
        let missing = search_menu(
            State(state.clone()),
            Query(SearchMenuQuery {
                series_id: 999,
                tab: None,
            }),
        )
        .await;
        assert_eq!(missing.err().map(|e| e.0), Some(StatusCode::NOT_FOUND));
        let nothing = search_menu(
            State(state),
            Query(SearchMenuQuery {
                series_id: id,
                tab: Some("cutoff".to_string()),
            }),
        )
        .await;
        assert_eq!(nothing.err().map(|e| e.0), Some(StatusCode::NOT_FOUND));
    }

    /// A merged `Season 02/... S02E05` beside `S01E05` listed the episode
    /// twice on the cutoff tab.
    #[test]
    fn the_cutoff_tab_lists_the_series_own_files() {
        let low = |season| media::EpisodeFile {
            filename: format!("Show - S{season:02}E05 (720p) [WEB].mkv"),
            quality: "720p".into(),
            ..file(5, 5, Some(season))
        };
        let cfg = config::Config {
            cutoff_source: "bluray".into(),
            cutoff_resolution: "1080".into(),
            ..Default::default()
        };
        let rows = build_cutoff_rows(
            &cfg,
            &[show(1, "all", Some(12), "FINISHED")],
            &HashMap::from([(1, read(vec![low(1), low(2)]))]),
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count(), 1, "{rows:?}");
    }

    /// An upgrade that is downloading takes its episode off the cutoff
    /// tab whatever the episode's tag row says: the row can be the
    /// file's own again (the `v2` it named was removed) while the `v1`
    /// is still on its way.
    #[test]
    fn the_cutoff_tab_leaves_out_an_episode_a_download_holds() {
        let low = media::EpisodeFile {
            filename: "Show - S01E05 (720p) [WEB].mkv".into(),
            quality: "720p".into(),
            ..file(5, 5, Some(1))
        };
        let cfg = config::Config {
            cutoff_source: "bluray".into(),
            cutoff_resolution: "1080".into(),
            ..Default::default()
        };
        let rows = |downloading: &HashMap<i64, HashSet<i32>>| {
            build_cutoff_rows(
                &cfg,
                &[show(1, "all", Some(12), "FINISHED")],
                &HashMap::from([(1, read(vec![low.clone()]))]),
                &HashMap::new(),
                downloading,
            )
            .len()
        };
        assert_eq!(rows(&HashMap::new()), 1);
        assert_eq!(rows(&HashMap::from([(1, HashSet::from([5]))])), 0);
    }

    /// Episode 2 has no tag row and no file, and a download of it is
    /// under way (the row was the `v2`'s, which was removed in its
    /// client; the `v1` is still downloading). It is not missing: listed
    /// here, Search all took a third release of it.
    #[tokio::test]
    async fn an_episode_a_download_still_holds_is_not_listed_as_missing() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let id = seed_series(&db, 1, "Show").await;
        sqlx::query(
            "UPDATE series SET monitor_mode = 'all', episodes = 3, status = 'FINISHED' \
             WHERE id = ?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        for ep in 1..=3 {
            monitoring::set_episode_monitored(&db, id, ep, true)
                .await
                .unwrap();
        }
        crate::models::grabbed_torrents::record_grab(&db, "v1", "[G] Show - 02", id, &[2], false)
            .await
            .unwrap()
            .unwrap();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let cfg = config::Config::default();
        let episodes = |rows: Vec<WantedRow>| -> Vec<i32> {
            rows.iter()
                .flat_map(|r| r.slots.iter().map(|s| s.episode))
                .collect()
        };

        let one = rows_for_series(&state, &cfg, &row, "missing").await;
        assert_eq!(
            episodes(one),
            [1, 3],
            "the search menu and the row's search"
        );
        let page = rows_for(&state, &cfg, std::slice::from_ref(&row), "missing").await;
        assert_eq!(episodes(page), [1, 3], "the page");
    }

    #[test]
    fn wanted_range_label_shapes() {
        assert_eq!(wanted_range_label(&[5]), "Episode 5");
        assert_eq!(wanted_range_label(&[3, 4, 5]), "Episodes 3-5");
        assert_eq!(wanted_range_label(&[3, 5, 7]), "Episodes 3, 5, 7");
        assert_eq!(
            wanted_range_label(&[1, 3, 5, 7, 9]),
            "All 5 wanted episodes"
        );
    }

    #[tokio::test]
    async fn search_with_no_known_series_is_a_bad_request() {
        use crate::test_support::{build_test_app_state, in_memory_pool};
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let resp = search(
            State(state),
            Query(crate::handlers::library::search::AutoSearchQuery::default()),
            Json(WantedSearchRequest {
                series_ids: vec![999],
                tab: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn search_is_refused_while_one_is_running() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Show").await;
        let state = build_test_app_state(db, None);
        let held = WANTED_SEARCH_LOCK.lock().await;
        let resp = search(
            State(state),
            Query(crate::handlers::library::search::AutoSearchQuery::default()),
            Json(WantedSearchRequest {
                series_ids: vec![id],
                tab: Some("cutoff".to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        drop(held);
    }

    #[test]
    fn a_search_that_stopped_says_how_far_it_got_and_why() {
        assert_eq!(
            search_all_summary(3, 3, 1, 0, false),
            (
                "Searched 3 series, grabbed 1 release".to_string(),
                "success"
            )
        );
        assert_eq!(search_all_summary(3, 3, 0, 3, false).1, "error");
        assert_eq!(
            search_all_summary(5, 2, 0, 1, true),
            (
                "Searched 2 of 5 series, grabbed 0 releases, 1 failed. \
                 The search stopped because the download client could not be reached."
                    .to_string(),
                "error"
            )
        );
        assert_eq!(
            search_all_summary(5, 0, 0, 0, true).0,
            "Searched 0 of 5 series, grabbed 0 releases. \
             The search stopped because the download client could not be reached."
        );
        assert_eq!(search_all_summary(5, 3, 2, 1, true).1, "warn");
        // The last series was the one that found the client down.
        assert_eq!(
            search_all_summary(5, 5, 0, 1, true),
            (
                "Searched 5 series, grabbed 0 releases, 1 failed".to_string(),
                "warn"
            )
        );
    }

    #[test]
    fn missing_rows_sort_by_title() {
        let mut b = show(1, "all", Some(2), "FINISHED");
        b.title = "beta".to_string();
        let mut a = show(2, "all", Some(2), "FINISHED");
        a.title = "Alpha".to_string();
        let monitored: HashMap<i64, HashSet<i32>> =
            [(1, [1].into()), (2, [1].into())].into_iter().collect();
        let rows = build_missing_rows(
            &[b, a],
            &HashMap::new(),
            &[],
            &HashMap::new(),
            &monitored,
            "romaji",
        );
        let titles: Vec<&str> = rows.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(titles, vec!["Alpha", "beta"]);
    }
}
