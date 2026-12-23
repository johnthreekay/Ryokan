//! Auto-search handlers and pipeline, plus the grab-time auto-expand of a
//! batch into sibling series (spawned from the search loop).

use axum::{
    extract::{Path, Query, State},
    response::Json,
};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::AppState;
use crate::models::grabbed_torrents::ChosenBy;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, monitoring, series};
use crate::services::upgrade::{GrabbedReleases, GrabsSeen};
use crate::services::{
    anilist, auto_search, grab_narrowing, library_root, logger, media, nyaa, progress,
};

use super::super::reconcile::{
    maybe_hydrate_cumulative_offset, resolve_error_status, resolve_series_context_by,
};
use super::interactive::{nothing_found, search_failures};

/// Whether a search loop may go on: `false` once the series was removed
/// from the library mid-loop. `None` (a search with no library series)
/// always goes on.
pub(crate) async fn series_still_in_library(db: &SqlitePool, series_id: Option<i64>) -> bool {
    let Some(sid) = series_id else {
        return true;
    };
    series::get_by_id(db, sid).await.ok().flatten().is_some()
}

/// Episode numbers for a log line, sorted, runs folded: `1-3, 6`.
fn format_episode_list(episodes: &[i32]) -> String {
    let mut sorted = episodes.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        let mut end = start;
        while i + 1 < sorted.len() && sorted[i + 1] == end + 1 {
            i += 1;
            end = sorted[i];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
        i += 1;
    }
    parts.join(", ")
}

// The expansion itself lives in `services::auto_expand`, so
// post-processing can run it again when the grab-time wait times out.
use crate::services::auto_expand::{AutoExpandGrabContext, expand_from_files};
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};

/// Wait for the client's file list, then run
/// [`crate::services::auto_expand::expand_from_files`]. A failure here is
/// not load-bearing: post-processing runs the same expansion at import.
///
/// The 180 s wait (the interactive picker waits 10 s) is fine because
/// this runs in a spawned task; a slow-DHT magnet can take that long.
#[allow(clippy::too_many_arguments)]
pub(super) async fn auto_expand_library_from_pack(
    db: &SqlitePool,
    client: std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
    info_hash: &str,
    parent_detail: &anilist::AnimeDetail,
    parent_series_id: i64,
    parent_episode_numbers: &[i32],
    grab_id: i64,
    torrent_title: &str,
    grab_ctx: &AutoExpandGrabContext,
) -> usize {
    // A usenet job is routed at import only: SAB's list for a queued job
    // is what was posted (par2 first), and a route's file numbers would not
    // be those of the unpacked folder.
    if parent_detail.id <= 0 || info_hash.is_empty() || client.protocol() == "usenet" {
        return 0;
    }

    let files = match crate::services::download_client::wait_for_files(
        &*client,
        info_hash,
        std::time::Duration::from_secs(180),
    )
    .await
    {
        Ok(files) => files,
        Err(e) => {
            logger::info(
                db,
                LogCategory::Library,
                &format!(
                    "auto-expand: grab-time metadata wait failed for '{}', post-processing will retry at import time",
                    torrent_title
                ),
                &e,
            )
            .await;
            return 0;
        }
    };
    let filenames: Vec<String> = files.iter().map(|f| f.name.clone()).collect();

    expand_from_files(
        db,
        &filenames,
        parent_detail,
        parent_series_id,
        parent_episode_numbers,
        grab_id,
        torrent_title,
        grab_ctx,
    )
    .await
}

/// The search for another release of episodes of `row` whose download
/// failed: Mark failed, the failed-download re-search, the misgrab sweep.
///
/// Which release it takes is Ryokan's pick, also when a person asked for
/// another one and waits on it (`grabbed_torrents::is_automatic`): the
/// import replaces a file on disk with it only as an upgrade. So the
/// search is told what is on disk, or it downloads a release the import
/// then refuses and blocklists. An episode with no file still gets the
/// best release there is. One that another download holds is left to that
/// download.
pub async fn run_replacement_search(
    state: &AppState,
    row: &series::Series,
    targets: Vec<auto_search::SearchTarget>,
    asked: nyaa::Asked,
) -> Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();
    // Before the files and tags it is judged by (`GrabsSeen::read`).
    let grabs_seen = GrabsSeen::read(&state.db, Some(row.id)).await;
    let downloading = episode_tags::downloading_episodes(&state.db, row.id).await;
    let (under_way, targets): (Vec<_>, Vec<_>) = targets
        .into_iter()
        .partition(|target| downloading.contains(&own_episode(target)));
    let mut report = if targets.is_empty() {
        auto_search::AutoSearchReport {
            notes: Vec::new(),
            grabbed: Vec::new(),
            skipped: Vec::new(),
            quality_profile: cfg.quality_profile,
            cancelled: false,
        }
    } else {
        let files = crate::services::own_season::read_files(
            &state.db,
            row.id,
            i64::from(row.episodes.unwrap_or(0)),
            media::scan_series_folder(&cfg.media_root, &row.folder_name).await,
        )
        .await;
        let on_disk = UpgradeContext {
            // None for the targets: with one, the search judges only the
            // best release for the episode and never the next.
            classifications: std::collections::HashMap::new(),
            quality_tags: episode_tags::get_for_series(&state.db, row.id)
                .await
                .unwrap_or_default(),
            disk_files: files.present(),
            unclear: files.unclear_episodes(),
            allow_pt_upgrades: row.allow_pt_upgrades,
            allow_upgrades: row.allow_upgrades,
            grabs_seen: Some(grabs_seen),
            ryokans_pick: true,
        };
        run_auto_search_targets_with_upgrades(
            state,
            row.id,
            false,
            targets,
            false,
            Some(row.id),
            on_disk,
            asked,
        )
        .await?
    };
    report.skipped.extend(under_way.iter().map(|target| {
        format!(
            "{}: another download of it is already under way",
            auto_search::target_label(target)
        )
    }));
    Ok(report)
}

/// The episode number a target's file has on disk.
fn own_episode(target: &auto_search::SearchTarget) -> i32 {
    match target {
        auto_search::SearchTarget::Episode(n) => *n,
        auto_search::SearchTarget::Single => 1,
    }
}

/// What the upgrade half of a search needs to judge a found release
/// against the file on disk, built by the handler that scanned the
/// series folder; empty for a search with no upgrade targets.
#[derive(Default)]
pub(crate) struct UpgradeContext {
    /// The existing classification per upgrade-target episode.
    pub classifications:
        std::collections::HashMap<i32, crate::services::source::ClassificationResult>,
    pub quality_tags: std::collections::HashMap<i32, episode_tags::EpisodeQualityTag>,
    pub disk_files: Vec<media::EpisodeFile>,
    /// The episodes only a file of an unclear season holds
    /// (`own_season::SeriesFiles::unclear_episodes`).
    pub unclear: std::collections::HashSet<i32>,
    /// The series' "Upgrades from private trackers" box. Off, an
    /// upgrade target's find from an indexer marked as a private
    /// tracker is skipped, as the daily upgrade search skips it.
    pub allow_pt_upgrades: bool,
    /// The series' Upgrades switch. Off, a release that covers an
    /// episode on disk is passed over (`upgrade::judge_release_coverage`).
    pub allow_upgrades: bool,
    /// The grabs there were when the rest of this was read; `None` reads
    /// them as the search starts.
    pub grabs_seen: Option<GrabsSeen>,
    /// The release is Ryokan's pick although a person waits on the
    /// search ([`run_replacement_search`]).
    pub ryokans_pick: bool,
}

/// Query of the auto-search endpoints. `progress_id` binds the search to
/// a progress job for the page's toast.
#[derive(Deserialize, Default)]
pub struct AutoSearchQuery {
    pub progress_id: Option<String>,
    /// Build the upgrade targets from every episode on disk rather
    /// than the monitored ones: under the default `future` mode an
    /// on-disk episode is never monitored.
    #[serde(default)]
    pub include_disk_upgrades: bool,
    /// `?by=anilist`: the path id is an AniList id (the page of a series
    /// not in the library). Without it the id is read as an internal id
    /// first.
    #[serde(default)]
    pub by: Option<String>,
}

impl AutoSearchQuery {
    fn by_anilist(&self) -> bool {
        self.by.as_deref() == Some("anilist")
    }
}

/// Title for progress toasts: English, else romaji.
pub(super) fn display_title_for_progress(detail: &anilist::AnimeDetail) -> &str {
    if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    }
}

/// The report's notes above the given lines. They go on the terminal
/// toast, the one event that stays on screen after the search ends.
fn with_notes(report: &auto_search::AutoSearchReport, lines: Vec<String>) -> String {
    report
        .notes
        .iter()
        .cloned()
        .chain(lines)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Emit the terminal progress event. Called inside the spawned task, where
/// the progress task-local is in scope.
async fn emit_auto_search_terminal(
    result: &Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)>,
) {
    match result {
        Ok(report) => {
            // The cancel path emitted its own terminal event; another
            // would overwrite it.
            if report.cancelled {
                return;
            }
            let grabbed = report.grabbed.len();
            if grabbed > 0 {
                // Titles for up to 3 grabs, else just the count.
                let body = if grabbed <= 3 {
                    Some(
                        report
                            .grabbed
                            .iter()
                            .map(|h| format!("{}: {}", h.target_label, h.release_title))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                } else {
                    Some(format!("{} releases queued for download", grabbed))
                };
                progress::emit(
                    "done",
                    "success",
                    format!(
                        "Grabbed {} release{}",
                        grabbed,
                        if grabbed == 1 { "" } else { "s" }
                    ),
                    body,
                    true,
                )
                .await;
            } else if !report.skipped.is_empty() {
                progress::emit(
                    "done",
                    "warn",
                    "No releases grabbed",
                    Some(with_notes(report, report.skipped.clone())),
                    true,
                )
                .await;
            } else {
                progress::emit(
                    "done",
                    "warn",
                    "Nothing to search",
                    Some(with_notes(
                        report,
                        vec!["No targets matched the requested scope".to_string()],
                    )),
                    true,
                )
                .await;
            }
        }
        Err((_, msg)) => {
            progress::emit(
                "error",
                "error",
                "Auto search failed",
                Some(msg.clone()),
                true,
            )
            .await;
        }
    }
}

/// Add the series a search is about to take a release for when it is not
/// in the library (the row, then the add's hydration), so the grab is
/// recorded and imported. The caller checks `config.manual_search_auto_add`.
/// `None` when the row could not be written; the grab then goes out
/// untracked.
async fn add_searched_series(
    state: &AppState,
    detail: &anilist::AnimeDetail,
) -> Option<series::Series> {
    let title_pref = crate::services::library_link::title_language(&state.db).await;
    let picked = crate::services::library_link::pick_title(
        &title_pref,
        &detail.title_english,
        &detail.title_romaji,
        &detail.title_native,
    );
    let title = if picked.is_empty() {
        detail.title_romaji.as_str()
    } else {
        picked
    };
    let core = series::SeriesCore {
        anilist_id: detail.id,
        mal_id: detail.id_mal,
        title,
        title_romaji: &detail.title_romaji,
        title_english: &detail.title_english,
        title_native: &detail.title_native,
        cover_url: &detail.cover_url,
        format: &detail.format,
        status: &detail.status,
        episodes: detail.episodes,
        season_year: detail.season_year,
        end_year: detail.end_year,
    };
    let added = match crate::services::library_add::upsert_row(state, core).await {
        Ok(added) => added,
        Err(e) => {
            logger::warn(
                &state.db,
                LogCategory::Library,
                "Search of a series outside the library: the series could not be added",
                &e,
            )
            .await;
            return None;
        }
    };
    let row = series::get_by_id(&state.db, added.id)
        .await
        .ok()
        .flatten()?;
    let row = maybe_hydrate_cumulative_offset(&state.db, Some(row), detail).await?;
    crate::services::library_add::start_hydration(state, &row);
    Some(row)
}

/// What is left of a target's search after its client refused a release.
struct LeftToTry {
    ranked: Vec<nyaa::SearchResult>,
    fuzzy_only: auto_search::GateDiagnostics,
    search_started: std::time::Instant,
    /// Why the first release was passed over.
    passed_over: Option<String>,
    refusals: usize,
}

/// `by_anilist` says `request_id` is an AniList id (`?by=anilist`, see
/// [`AutoSearchQuery::by`]); otherwise it is read internal-first.
///
/// `asked`: whether a person waits on the search, which sends it to
/// Nyaa during a cooldown already running when a target's search
/// begins (`nyaa::Asked`; a person's `since` is set there).
#[allow(clippy::too_many_arguments)]
async fn run_auto_search_targets_with_upgrades(
    state: &AppState,
    request_id: i64,
    by_anilist: bool,
    targets: Vec<auto_search::SearchTarget>,
    allow_batch: bool,
    series_id: Option<i64>,
    mut upgrades: UpgradeContext,
    asked: nyaa::Asked,
) -> Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();
    // Fail fast when nothing a search finds could be sent anywhere (the
    // Nyaa card's client and each indexer's; not just the torrent
    // default, which a SABnzbd-only setup lacks). The client is resolved
    // per release below: one function-wide default client would send
    // NZBs to qBittorrent, which takes the URL but yields no hash.
    crate::services::upgrade::grab_routes(state, &cfg)
        .await
        .map_err(|why| (axum::http::StatusCode::BAD_REQUEST, why))?;
    // What another path grabs from here on is not grabbed again. A
    // person's search of one episode takes what it finds all the same.
    let automatic = asked == nyaa::Asked::Automatically || upgrades.ryokans_pick;
    let mut grabs_seen = match (asked, upgrades.grabs_seen.take()) {
        (nyaa::Asked::ByPerson { .. }, _) => None,
        (nyaa::Asked::Automatically, Some(seen)) => Some(seen),
        (nyaa::Asked::Automatically, None) => Some(GrabsSeen::read(&state.db, series_id).await),
    };
    let upgrade_policy = crate::services::source::UpgradePolicy::from_config(&cfg);
    // What an automatic grab is chosen under, for its row
    // (`AheadGrab::write_chosen_under`).
    let chosen_under = if automatic && series_id.is_some() {
        crate::services::source::UpgradeSettings::read(&state.db, &upgrade_policy)
            .await
            .for_series(upgrades.allow_upgrades, upgrades.quality_tags.values())
    } else {
        None
    };
    // Private trackers' ids, for a series that takes no upgrades from
    // them. A missing episode's first grab is not an upgrade and is not
    // asked about, unless the release also covers an episode on disk.
    let private_trackers = if upgrades.disk_files.is_empty() || upgrades.allow_pt_upgrades {
        std::collections::HashSet::new()
    } else {
        crate::services::indexers::private_tracker_ids(&state.indexers).await
    };
    let releases = match series_id {
        Some(sid) if !upgrades.disk_files.is_empty() => GrabbedReleases::read(&state.db, sid).await,
        _ => GrabbedReleases::default(),
    };

    let (_, _, detail) = resolve_series_context_by(&state.db, request_id, by_anilist)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let title = if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    };
    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        &format!("Auto search started for {}", title),
        &format!("{} target(s), allow_batch={}", targets.len(), allow_batch),
    )
    .await;
    // Nyaa finds nothing for an adult title. Say why in the log, and on
    // the terminal progress event: a mid-search toast would be
    // overwritten by the next "Searching" line.
    let mut notes: Vec<String> = Vec::new();
    if detail.is_adult {
        let indexer_count = state.indexers.read().await.len();
        let no_indexer = crate::handlers::library::adult_needs_indexer(true, indexer_count);
        logger::warn(
            &state.db,
            LogCategory::AutoSearch,
            &format!("{} is marked adult", title),
            if no_indexer {
                "No indexer is configured, and Nyaa keeps adult releases on sukebei, which Ryokan does not search, so this search finds nothing."
            } else {
                "Nyaa keeps adult releases on sukebei, which Ryokan does not search. The configured indexers are asked for the adult category as well as anime."
            },
        )
        .await;
        if no_indexer {
            notes.push(
                "This title is marked adult and no indexer is configured. Nyaa keeps adult releases on sukebei, which Ryokan does not search."
                    .to_string(),
            );
        }
    }
    // Nyaa switched off and no indexer: say so the same way.
    if !cfg.nyaa_enabled {
        let indexer_count = state.indexers.read().await.len();
        if crate::handlers::library::search_has_no_source(cfg.nyaa_enabled, indexer_count) {
            logger::warn(
                &state.db,
                LogCategory::AutoSearch,
                &format!("No search source for {}", title),
                "Nyaa search is turned off on the Indexers tab and no indexer is configured, so this search finds nothing.",
            )
            .await;
            notes.push(
                "Nyaa search is turned off and no indexer is configured, so this search finds nothing."
                    .to_string(),
            );
        }
    }
    progress::emit(
        "search",
        "info",
        format!("Searching {}", title),
        Some(format!(
            "{} target{}",
            targets.len(),
            if targets.len() == 1 { "" } else { "s" }
        )),
        false,
    )
    .await;

    let cfs = state.custom_formats.read().await.clone();

    // Set once `add_searched_series` adds a series outside the library.
    let mut series_id = series_id;
    let mut grabbed = Vec::new();
    let mut skipped = Vec::new();
    let total_targets = targets.len();
    // Episodes a queued pack covers: a later target the pack holds is
    // skipped, any other target is still searched.
    let mut covered_by_pack: std::collections::HashSet<i32> = std::collections::HashSet::new();
    let mut pack_covered_skips = 0usize;
    // The releases this search has sent to a client (info hash, else
    // title). One is never sent twice, whatever its episode list says.
    let mut queued_releases: std::collections::HashSet<String> = std::collections::HashSet::new();
    // The answers this request's targets (one series) share.
    let memo = (total_targets > 1).then(auto_search::SearchMemo::default);
    let mut later_part = auto_search::LaterPartPacks::default();
    // The releases a client refused, with its answer. Not sent again by
    // this search.
    let mut refused_releases: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    // A target whose release was refused goes back to the front with the
    // rest of what its search found.
    let mut queue: std::collections::VecDeque<_> = targets
        .into_iter()
        .enumerate()
        .map(|(idx, target)| (idx, target, None::<LeftToTry>))
        .collect();
    while let Some((idx, target, left)) = queue.pop_front() {
        // A series removed mid-loop stops the search.
        if !series_still_in_library(&state.db, series_id).await {
            logger::info(
                &state.db,
                LogCategory::AutoSearch,
                &format!(
                    "Auto search canceled for {}: series removed from library",
                    title
                ),
                &format!(
                    "{} of {} target(s) processed before cancel",
                    idx, total_targets
                ),
            )
            .await;
            progress::emit(
                "done",
                "warn",
                "Auto-search canceled",
                Some("Series was removed from the library".to_string()),
                true,
            )
            .await;
            return Ok(auto_search::AutoSearchReport {
                notes: notes.clone(),
                grabbed,
                skipped,
                quality_profile: cfg.quality_profile,
                cancelled: true,
            });
        }
        let is_upgrade = matches!(&target, auto_search::SearchTarget::Episode(n) if upgrades.classifications.contains_key(n));
        // An upgrade target is judged under its episode number, but
        // searched in the entry's shape: a film's or one-episode special's
        // releases carry no number and never pass an "episode 1" gate.
        let search_target = match &target {
            auto_search::SearchTarget::Episode(n) if is_upgrade => {
                auto_search::SearchTarget::for_episode(&detail, *n)
            }
            other => other.clone(),
        };
        let label = auto_search::target_label(&search_target);
        if let auto_search::SearchTarget::Episode(n) = &target
            && covered_by_pack.contains(n)
        {
            logger::debug(
                &state.db,
                LogCategory::AutoSearch,
                &format!("{}: covered by a queued release; not searched", label),
                "",
            )
            .await;
            pack_covered_skips += 1;
            continue;
        }
        if left.is_none() {
            progress::emit(
                "search",
                "info",
                if total_targets > 1 {
                    format!("[{}/{}] {}", idx + 1, total_targets, label)
                } else {
                    format!("Searching: {}", label)
                },
                None,
                false,
            )
            .await;
        }
        let search_started = left
            .as_ref()
            .map_or_else(std::time::Instant::now, |left| left.search_started);
        // A person's search passes only a Nyaa cooldown already running
        // now; the failure read below covers any throttle after that.
        let asked = match asked {
            nyaa::Asked::ByPerson { .. } => nyaa::Asked::ByPerson {
                since: search_started,
            },
            nyaa::Asked::Automatically => nyaa::Asked::Automatically,
        };
        let LeftToTry {
            ranked,
            fuzzy_only,
            mut passed_over,
            refusals,
            ..
        } = match left {
            Some(left) => left,
            None => {
                let (ranked, fuzzy_only) = auto_search::find_ranked_for_target_with_diag(
                    &state.db,
                    &detail,
                    &cfg,
                    &search_target,
                    allow_batch,
                    is_upgrade,
                    &cfs,
                    &state.indexers,
                    memo.as_ref(),
                    asked,
                )
                .await;
                LeftToTry {
                    ranked,
                    fuzzy_only,
                    search_started,
                    passed_over: None,
                    refusals: 0,
                }
            }
        };
        // The best release that may be grabbed for everything it covers:
        // the import replaces every episode on the grab's list, so a pack
        // is judged against each on-disk episode it holds. A refused
        // release gives way to the next one.
        let grab_for = match &search_target {
            auto_search::SearchTarget::Episode(n) => GrabFor::Episode(*n),
            auto_search::SearchTarget::Single => GrabFor::Single,
        };
        let grab_series = match series_id {
            Some(sid) => Some(
                GrabSeries::load(&state.db, sid)
                    .await
                    .with_episode_count(detail.episodes),
            ),
            None => None,
        };
        // The target's own episode is judged below, as an upgrade target.
        let judged = match &target {
            auto_search::SearchTarget::Episode(n) if is_upgrade => Some(*n),
            _ => None,
        };
        // Read for each target: what this search has sent is in it.
        let downloading = match (judged, series_id) {
            (Some(_), Some(sid)) => episode_tags::downloading_episodes(&state.db, sid).await,
            _ => std::collections::HashSet::new(),
        };
        let mut best_pick = None;
        let mut ranked = ranked.into_iter();
        for result in ranked.by_ref() {
            if let (auto_search::SearchTarget::Episode(n), Some(grab_series)) =
                (&search_target, &grab_series)
                && grab_series.names_other_episodes(&result.title, *n)
            {
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("{label}: passed over a release numbered for other episodes"),
                    &result.title,
                )
                .await;
                passed_over.get_or_insert("the release found is for other episodes".to_string());
                continue;
            }
            let release_key = if result.info_hash.is_empty() {
                result.title.to_lowercase()
            } else {
                result.info_hash.to_lowercase()
            };
            if queued_releases.contains(&release_key) {
                passed_over
                    .get_or_insert("its release is already queued for another episode".to_string());
                break;
            }
            if let Some(answer) = refused_releases.get(&release_key) {
                passed_over.get_or_insert_with(|| answer.clone());
                continue;
            }
            // Per-release routing: the client downloading it already, else
            // the indexer's client pin, or the Nyaa card's client. A release
            // with no client to go to is passed over. The id is stamped on
            // the grab row for later deletes.
            let route = state
                .client_for_grab(
                    &result.info_hash,
                    result.indexer_id,
                    cfg.nyaa_download_client_id,
                )
                .await;
            let (qbit, dispatch_client_id) = match route {
                Ok(route) => route,
                Err(why) => {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!("{label}: passed over a release: {why}"),
                        &result.title,
                    )
                    .await;
                    passed_over.get_or_insert(why);
                    continue;
                }
            };
            let incoming_classification = crate::services::source::classify_release(
                &state.db,
                &result.title,
                Some(&result.resolution),
                Some(crate::services::source::NyaaContext {
                    info_hash: &result.info_hash,
                    view_url: &result.link,
                    is_batch: result.is_batch,
                }),
                Some(crate::services::source::SeriesContext {
                    status: &detail.status,
                    season_year: detail.season_year,
                    end_year: detail.end_year,
                }),
            )
            .await;
            // Only a file on disk is judged against, so only then is the
            // page worth a request.
            let incoming_classification = if upgrades.disk_files.is_empty() {
                incoming_classification
            } else {
                crate::services::source::ask_page_of_guessed_bluray(
                    &state.db,
                    incoming_classification,
                    &result.info_hash,
                    &result.link,
                )
                .await
            };
            // No upgrade of the target's file for a reason of its own, or
            // past the resolution ceiling, it says nothing about the releases
            // behind it. Over a file past the ceiling, only a release known to
            // reach the cutoff is taken, wherever that one ranks.
            if let Some(ep_num) = judged
                && let Some(existing) = upgrades.classifications.get(&ep_num)
                && let Err(rejection) = crate::services::upgrade::judge_release_for_episode(
                    &upgrade_policy,
                    &cfs,
                    existing,
                    upgrades.quality_tags.get(&ep_num),
                    upgrades.disk_files.iter().find(|f| f.holds(ep_num)),
                    &incoming_classification,
                    &result,
                    &releases,
                )
                && (rejection.tries_the_next()
                    || upgrade_policy.past_ceiling(&incoming_classification)
                    || upgrade_policy.past_ceiling(existing))
            {
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("{label}: passed over a release: {rejection}"),
                    &result.title,
                )
                .await;
                passed_over.get_or_insert(rejection.message());
                continue;
            }
            // Series-relative, every episode a batch or a
            // multi-episode release covers.
            let ep_nums = match &grab_series {
                Some(grab_series) => {
                    grab_episode_list(&result.title, grab_series, grab_for, result.is_batch)
                }
                None => Vec::new(),
            };
            let coverage = crate::services::upgrade::CoverageContext {
                policy: &upgrade_policy,
                cfs: &cfs,
                quality_tags: &upgrades.quality_tags,
                disk_files: &upgrades.disk_files,
                releases: &releases,
                unclear: &upgrades.unclear,
                downloading: &downloading,
                series_allows_upgrades: upgrades.allow_upgrades,
                private_tracker_blocked: result
                    .indexer_id
                    .is_some_and(|id| private_trackers.contains(&id)),
            };
            match crate::services::upgrade::judge_release_coverage(
                &coverage,
                &ep_nums,
                judged,
                &incoming_classification,
                &result,
            ) {
                Ok(()) => {
                    // Last: it may have to read the release's link.
                    if let Err(refusal) = later_part
                        .check(&state.db, &detail, &result, &state.indexers)
                        .await
                    {
                        logger::debug(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!(
                                "{label}: passed over a pack that may be another part of the season"
                            ),
                            &format!(
                                "{} ({})",
                                result.title,
                                refusal.map_or("too many packs to read", |why| why.reason())
                            ),
                        )
                        .await;
                        passed_over.get_or_insert(
                            "the pack found may be another part of the season".to_string(),
                        );
                        continue;
                    }
                    best_pick = Some((
                        result,
                        incoming_classification,
                        ep_nums,
                        release_key,
                        qbit,
                        dispatch_client_id,
                    ));
                    break;
                }
                Err(refusal) => {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!("{label}: passed over a release that {refusal}"),
                        &result.title,
                    )
                    .await;
                    passed_over.get_or_insert(if refusal.episode == own_episode(&search_target) {
                        refusal.rejection.to_string()
                    } else {
                        format!("skipped a release that {refusal}")
                    });
                }
            }
        }
        match best_pick {
            Some((
                result,
                incoming_classification,
                mut ep_nums,
                release_key,
                qbit,
                dispatch_client_id,
            )) => {
                if let (Some(seen), Some(sid)) = (&grabs_seen, series_id)
                    && let Some(other) = seen.taken_since(&state.db, sid, &ep_nums).await
                {
                    logger::debug(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!(
                            "{label}: skipped; another search or RSS grabbed it in the meantime"
                        ),
                        &other,
                    )
                    .await;
                    skipped.push(format!(
                        "{label}: another search or RSS grabbed it in the meantime"
                    ));
                    continue;
                }
                // An upgrade target takes the release only if it is an
                // upgrade by the sweep's and RSS's rule
                // (`upgrade::judge_release_for_episode`), never by bare rank.
                if let auto_search::SearchTarget::Episode(ep_num) = &target
                    && let Some(existing) = upgrades.classifications.get(ep_num)
                {
                    if result
                        .indexer_id
                        .is_some_and(|id| private_trackers.contains(&id))
                    {
                        let rejection = crate::services::source::UpgradeRejection::PrivateTracker;
                        logger::debug(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!("{}: skipped upgrade: {}", label, rejection),
                            &result.title,
                        )
                        .await;
                        skipped.push(format!("{}: {}", label, rejection));
                        continue;
                    }
                    match crate::services::upgrade::judge_release_for_episode(
                        &upgrade_policy,
                        &cfs,
                        existing,
                        upgrades.quality_tags.get(ep_num),
                        upgrades.disk_files.iter().find(|f| f.holds(*ep_num)),
                        &incoming_classification,
                        &result,
                        &releases,
                    ) {
                        Ok(kind) => {
                            logger::info(
                                &state.db,
                                LogCategory::AutoSearch,
                                &format!(
                                    "{}: upgrading ({}) from {} to {}",
                                    label,
                                    kind.as_str(),
                                    existing.label(),
                                    incoming_classification.label()
                                ),
                                &result.title,
                            )
                            .await;
                        }
                        Err(rejection) => {
                            logger::debug(
                                &state.db,
                                LogCategory::AutoSearch,
                                &format!("{}: skipped upgrade: {}", label, rejection),
                                &result.title,
                            )
                            .await;
                            skipped.push(format!("{}: {}", label, rejection));
                            continue;
                        }
                    }
                }
                // A selective add prefers the `.torrent` URL: the client
                // reads the file list from it without waiting on DHT.
                let wants_selective =
                    grab_narrowing::narrows_to_series(&*qbit, &result.info_hash, &detail);
                let url = if wants_selective && !result.torrent.is_empty() {
                    result.torrent.clone()
                } else if !result.magnet.is_empty() {
                    result.magnet.clone()
                } else {
                    result.torrent.clone()
                };
                if url.is_empty() {
                    logger::warn(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!("{}: no magnet/torrent URL", label),
                        &result.title,
                    )
                    .await;
                    skipped.push(format!("{}: no magnet/torrent URL", label));
                    continue;
                }
                // Only for `?by=anilist`: a bare id with no row is a removed
                // series' library id read as an AniList id, some other anime.
                if series_id.is_none()
                    && by_anilist
                    && cfg.manual_search_auto_add
                    && let Some(added) = add_searched_series(state, &detail).await
                {
                    ep_nums = grab_episode_list(
                        &result.title,
                        &GrabSeries::of(&state.db, &added)
                            .await
                            .with_episode_count(detail.episodes),
                        grab_for,
                        result.is_batch,
                    );
                    series_id = Some(added.id);
                }
                let mut queued_episodes: Vec<i32> = Vec::new();
                // Why the client took the release but no grab of this
                // series stands behind it.
                let mut unrecorded: Option<String> = None;
                crate::handlers::grab::end_own_grab_if_lost(
                    &state.db,
                    &*qbit,
                    dispatch_client_id,
                    series_id,
                    &result.info_hash,
                )
                .await;
                // The row first, then the client (`AheadGrab`): a
                // process that dies between the two leaves a grab that
                // is found again, not a download nobody knows about.
                let mut ahead = match series_id {
                    Some(sid) => {
                        crate::models::grabbed_torrents::AheadGrab::write_chosen_under(
                            &state.db,
                            crate::models::grabbed_torrents::GrabAhead {
                                hash: &result.info_hash,
                                torrent_name: &result.title,
                                series_id: sid,
                                is_batch: result.is_batch,
                                download_client_id: Some(dispatch_client_id),
                                source_url: &url,
                                // Ryokan's own pick: the import replaces
                                // a file with it only as an upgrade.
                                automatic,
                                indexer_id: result.indexer_id,
                                usenet_post: result.usenet.as_ref(),
                            },
                            chosen_under.clone(),
                        )
                        .await
                    }
                    None => crate::models::grabbed_torrents::AheadGrab::none(&state.db),
                };
                if !automatic {
                    ahead = ahead.found_by_search().await;
                }
                // The series may have been removed during this target's
                // search; then nothing is sent.
                if ahead.series_gone() {
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        &format!(
                            "Auto search canceled for {}: series removed from library",
                            title
                        ),
                        &format!("'{}' was not sent to the download client", result.title),
                    )
                    .await;
                    progress::emit(
                        "done",
                        "warn",
                        "Auto-search canceled",
                        Some("Series was removed from the library".to_string()),
                        true,
                    )
                    .await;
                    return Ok(auto_search::AutoSearchReport {
                        notes: notes.clone(),
                        grabbed,
                        skipped,
                        quality_profile: cfg.quality_profile,
                        cancelled: true,
                    });
                }
                // Whose download the release already is, asked before the
                // client (a row written ahead is this search's own).
                // Another series': passed over, since a selective add would
                // skip that series' files. This series' own: added plainly,
                // so what the first grab chose stays wanted.
                let held_by = if ahead.id().is_none() {
                    crate::models::grabbed_torrents::pending_series_for_hash(
                        &state.db,
                        &result.info_hash,
                    )
                    .await
                } else {
                    None
                };
                if held_by.is_some_and(|holder| Some(holder) != series_id) {
                    queued_releases.insert(release_key);
                    skipped.push(format!(
                        "{label}: the release found is already downloading for another series"
                    ));
                    continue;
                }
                let wants_selective = wants_selective && held_by.is_none();
                let added = grab_narrowing::add(
                    &state.db,
                    &*qbit,
                    &ahead,
                    &url,
                    &result.info_hash,
                    &result.title,
                    wants_selective.then_some(&detail),
                )
                .await;
                match added {
                    Ok(added) => {
                        let effective_hash = added.hash.clone();
                        logger::info(
                            &state.db,
                            LogCategory::Grab,
                            &format!("Grabbed: {}", result.title),
                            &format!(
                                "target={}, group={}, score={}, tier={}, batch={}{}{}",
                                label,
                                result.group,
                                result.score,
                                incoming_classification.label(),
                                result.is_batch,
                                added.log_suffix(),
                                crate::services::auto_search::MatchProvenance::log_suffix(
                                    result.match_provenance.as_ref()
                                )
                            ),
                        )
                        .await;
                        progress::emit(
                            "grab",
                            "success",
                            format!("Grabbed: {}", label),
                            Some(format!(
                                "{} [{}]",
                                result.title,
                                incoming_classification.label()
                            )),
                            false,
                        )
                        .await;
                        // Record for post-processing and episode quality tags.
                        if let Some(sid) = series_id {
                            queued_episodes = ep_nums.clone();
                            // `None` on a DB error or the anomaly path
                            // documented on the model. The torrent is in
                            // the client already: skip the stamps and let
                            // the next reconcile pick it up.
                            let (grab_id, not_saved) = match ahead
                                .sent(
                                    &effective_hash,
                                    &result.title,
                                    sid,
                                    &ep_nums,
                                    result.is_batch,
                                )
                                .await
                            {
                                Ok(id) => (id, None),
                                Err(e) => (None, Some(e)),
                            };
                            if let Some(seen) = &mut grabs_seen {
                                seen.add_own(grab_id);
                            }
                            added
                                .recorded(&state.db, &qbit, grab_id, &result.title, &detail)
                                .await;
                            // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                            if let Some(gid) = grab_id {
                                let _ = crate::models::grabbed_torrents::set_source_url(
                                    &state.db, gid, &url,
                                )
                                .await;
                            }
                            if let Some(gid) = grab_id {
                                crate::services::download_client::stamp_seed_rules(
                                    &state.db,
                                    &*qbit,
                                    gid,
                                    &effective_hash,
                                    result.indexer_id,
                                )
                                .await;
                                // So a later delete goes to the client
                                // that took the add.
                                let _ = crate::models::grabbed_torrents::set_download_client(
                                    &state.db,
                                    gid,
                                    Some(dispatch_client_id),
                                )
                                .await;
                                let indexer = crate::services::notifications::resolve_indexer_name(
                                    state,
                                    result.indexer_id,
                                )
                                .await;
                                crate::services::notifications::emit_grabbed(
                                    state,
                                    sid,
                                    ep_nums.first().copied().unwrap_or(0),
                                    &result.title,
                                    indexer,
                                    Some(result.score),
                                    Some(qbit.sonarr_impl_name().to_string()),
                                )
                                .await;
                            }
                            // Tag rows only with a grab of this series
                            // behind them (this one, or the pending grab
                            // it joined); otherwise they stay grabbed for
                            // good.
                            if grab_id.is_none() {
                                let joined = crate::models::grabbed_torrents::join_pending_grab(
                                    &state.db,
                                    &effective_hash,
                                    sid,
                                    &ep_nums,
                                    if automatic {
                                        ChosenBy::Ryokan
                                    } else {
                                        ChosenBy::Search
                                    },
                                )
                                .await;
                                unrecorded = match (joined, not_saved) {
                                    (Ok(Some(_)), _) => None,
                                    (Ok(None), None) => Some(
                                        "the release found is already downloading for another series"
                                            .to_string(),
                                    ),
                                    (Err(e), _) | (Ok(None), Some(e)) => Some(format!(
                                        "the release found is downloading, but Ryokan could not \
                                         save the grab. Search again. ({e})"
                                    )),
                                };
                            }
                            for ep_num in ep_nums.iter().filter(|_| unrecorded.is_none()) {
                                let _ = episode_tags::record_grab_with_match(
                                    &state.db,
                                    sid,
                                    *ep_num,
                                    &incoming_classification,
                                    &result.title,
                                    &result.group,
                                    result.size_bytes,
                                    result.is_batch,
                                    result.match_provenance.as_ref(),
                                )
                                .await;
                            }
                            // Auto-expand a batch to sibling series found
                            // in its file list. Not for one narrowed now
                            // or later: the siblings' files are skipped
                            // and would leave library rows with no files.
                            // One that turns out whole is expanded at the
                            // import.
                            if result.is_batch
                                && added.is_whole()
                                && let Some(grab_id) = grab_id
                            {
                                // Spawned: the metadata wait can take
                                // minutes, and a failure only costs the
                                // routing, which falls back to this series.
                                let db_task = state.db.clone();
                                let qbit_task = qbit.clone();
                                let info_hash_task = effective_hash.clone();
                                let detail_task = detail.clone();
                                let ep_nums_task = ep_nums.clone();
                                let title_task = result.title.clone();
                                let grab_ctx_task = AutoExpandGrabContext {
                                    classification: incoming_classification.clone(),
                                    release_group: result.group.clone(),
                                    size_bytes: result.size_bytes,
                                };
                                tokio::spawn(async move {
                                    auto_expand_library_from_pack(
                                        &db_task,
                                        qbit_task,
                                        &info_hash_task,
                                        &detail_task,
                                        sid,
                                        &ep_nums_task,
                                        grab_id,
                                        &title_task,
                                        &grab_ctx_task,
                                    )
                                    .await;
                                });
                            }
                        } else {
                            added
                                .recorded(&state.db, &qbit, None, &result.title, &detail)
                                .await;
                        }
                    }
                    Err(e) => {
                        ahead.refused().await;
                        logger::error(
                            &state.db,
                            LogCategory::DownloadClient,
                            &format!("Failed to add torrent for {}", label),
                            &e,
                        )
                        .await;
                        // An unreachable client ends the search (every add
                        // would wait out the same timeout). A refusal says
                        // nothing about the next release.
                        if crate::services::upgrade::client_unreachable(&e) {
                            return Err((axum::http::StatusCode::BAD_GATEWAY, e));
                        }
                        refused_releases.insert(release_key, e.clone());
                        let reason = passed_over.unwrap_or(e);
                        if refusals + 1 < crate::services::upgrade::MAX_REFUSALS_PER_TARGET {
                            let left = LeftToTry {
                                ranked: ranked.collect(),
                                fuzzy_only,
                                search_started,
                                passed_over: Some(reason),
                                refusals: refusals + 1,
                            };
                            queue.push_front((idx, target, Some(left)));
                        } else {
                            skipped.push(format!("{label}: {reason}"));
                        }
                        continue;
                    }
                }
                let queued_batch = result.is_batch;
                queued_releases.insert(release_key);
                if let Some(why) = unrecorded {
                    skipped.push(format!("{label}: {why}"));
                    continue;
                }
                grabbed.push(auto_search::AutoSearchHit {
                    target_label: label.clone(),
                    release_title: result.title,
                    release_group: result.group,
                    quality_tier: incoming_classification.label(),
                    url,
                    score: result.score,
                });
                if queued_batch && allow_batch {
                    if queued_episodes.is_empty() {
                        // No episode list (no series row): the pack is
                        // taken to cover the season.
                        logger::info(
                            &state.db,
                            LogCategory::AutoSearch,
                            "Season pack queued; stopping episode search",
                            "",
                        )
                        .await;
                        skipped.push(
                            "Season pack queued; skipped additional episode searches".to_string(),
                        );
                        break;
                    }
                    logger::info(
                        &state.db,
                        LogCategory::AutoSearch,
                        "Season pack queued; skipping the episodes it covers",
                        &format!("episodes {}", format_episode_list(&queued_episodes)),
                    )
                    .await;
                    covered_by_pack.extend(queued_episodes);
                } else if queued_episodes.len() > 1 {
                    // One file holding several episodes (`- 01-02`)
                    // covers them like a pack.
                    covered_by_pack.extend(queued_episodes);
                }
            }
            None => {
                // Releases were found, and none could be taken.
                if let Some(reason) = passed_over {
                    skipped.push(format!("{label}: {reason}"));
                    continue;
                }
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("{}: no matching release found", label),
                    "",
                )
                .await;
                // Nothing found while Nyaa was failing is not "no
                // release": the collectors drop failed queries, so say so.
                let nyaa_failure =
                    crate::services::nyaa::search_failure_since_for(search_started, asked);
                if let Some(error) = &nyaa_failure
                    && logger::first_in_window(
                        "auto-search-nyaa-failed",
                        std::time::Duration::from_secs(60),
                    )
                {
                    logger::warn(
                        &state.db,
                        LogCategory::Nyaa,
                        "Nyaa could not be searched; the search may have missed releases",
                        error,
                    )
                    .await;
                }
                match fuzzy_only.describe("release") {
                    None => {
                        let failures = search_failures(state, &cfg, search_started, asked).await;
                        skipped.push(format!(
                            "{label}: {}",
                            nothing_found("no matching release found", &failures)
                        ));
                    }
                    Some(message) => {
                        skipped.push(format!("{}: {}", label, message));
                        logger::info(
                            &state.db,
                            LogCategory::AutoSearch,
                            &format!(
                                "Skipped {} release(s) that did not name the series exactly, fit another entry better or as well, came from a group the group filter leaves out, or are dubs for {}",
                                fuzzy_only.len(),
                                label
                            ),
                            &fuzzy_only.log_detail(),
                        )
                        .await;
                    }
                }
            }
        }
    }

    if pack_covered_skips > 0 {
        skipped.push(format!(
            "Skipped {} episode search{} that a queued release already covers",
            pack_covered_skips,
            if pack_covered_skips == 1 { "" } else { "es" }
        ));
    }

    logger::info(
        &state.db,
        LogCategory::AutoSearch,
        &format!(
            "Auto search complete: {} grabbed, {} skipped",
            grabbed.len(),
            skipped.len()
        ),
        &format!("profile={}", cfg.quality_profile),
    )
    .await;

    Ok(auto_search::AutoSearchReport {
        notes,
        grabbed,
        skipped,
        quality_profile: cfg.quality_profile,
        cancelled: false,
    })
}

/// The on-disk episodes an auto-search may look for upgrades of: none when
/// the series' Upgrades switch is off, `existing_eps` when
/// `include_disk_upgrades`, else the monitored ones.
fn upgrade_candidate_episodes<'a>(
    tracked: Option<&series::Series>,
    include_disk_upgrades: bool,
    existing_eps: &'a [i32],
    monitored_eps: &'a [i32],
) -> &'a [i32] {
    if tracked.is_some_and(|s| !s.allow_upgrades) {
        &[]
    } else if include_disk_upgrades {
        existing_eps
    } else {
        monitored_eps
    }
}

#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/auto-search",
    tag = "Library",
    summary = "Auto-search all episodes",
    description = "Automatically search and grab the best release for every monitored episode of a series.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
    ),
    responses(
        (status = 200, description = "Auto-search report", body = auto_search::AutoSearchReport),
        (status = 404, description = "The series is no longer in the library"),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn auto_search_series(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
    Query(q): Query<AutoSearchQuery>,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    search_series(state, request_id, q, SearchScope::Monitored).await
}

/// What a series search looks for.
pub(crate) enum SearchScope {
    /// Every monitored episode that is missing, has aired and is not
    /// already downloading, plus the upgrade targets.
    Monitored,
    /// The Wanted page's Missing row for the series: these episodes and
    /// nothing else (the page has already applied its own rule).
    WantedMissing(Vec<i32>),
    /// The Wanted page's cutoff row: an upgrade of each of these on-disk
    /// episodes and nothing else.
    WantedCutoff(Vec<i32>),
}

/// How many of a library series' episodes a search may look for: the
/// aired bound, with the detail's count standing in when the row has
/// none. Unbounded with no count and no airing data; 0 for a series that
/// has aired nothing.
async fn aired_bound_for_search(
    db: &SqlitePool,
    tracked: &series::Series,
    detail: &anilist::AnimeDetail,
) -> i64 {
    use crate::models::local_metadata::{self, Aired};
    let total = i64::from(
        tracked
            .episodes
            .unwrap_or(0)
            .max(detail.effective_episode_count()),
    );
    let counted = local_metadata::aired_episode_count(db, tracked.id)
        .await
        .unwrap_or(None);
    match local_metadata::aired_state(&tracked.status, total, counted) {
        Aired::Through(aired) => aired,
        Aired::Unknown if total <= 0 => i64::MAX,
        Aired::Unknown => total,
    }
}

/// [`auto_search_series`] for a given [`SearchScope`].
pub(crate) async fn search_series(
    state: AppState,
    request_id: i64,
    q: AutoSearchQuery,
    scope: SearchScope,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    let progress_handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };
    if let Some(h) = &progress_handle {
        h.emit("start", "info", "Preparing auto-search…", None, false)
            .await;
    }
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let by_anilist = q.by_anilist();
    let (tracked_row, provider_id, detail) =
        resolve_series_context_by(&state.db, request_id, by_anilist)
            .await
            .map_err(|e| (resolve_error_status(&e), e))?;

    let tracked = if let Some(row) = tracked_row {
        Some(row)
    } else {
        // AniList id first: a MAL id can name several AniList entries,
        // and only a MAL-fallback row of it is this series.
        let by_anilist = series::get_by_anilist_id(&state.db, provider_id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        match (by_anilist, detail.id_mal) {
            (Some(row), _) => Some(row),
            (None, Some(mid)) => {
                crate::services::library_add::mal_row_for_entry(&state.db, provider_id, mid)
                    .await
                    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            }
            (None, None) => None,
        }
    };
    let tracked = maybe_hydrate_cumulative_offset(&state.db, tracked, &detail).await;
    let grabs_seen = GrabsSeen::read(&state.db, tracked.as_ref().map(|s| s.id)).await;
    let folder_name = tracked
        .as_ref()
        .map(|s| s.folder_name.clone())
        .unwrap_or_default();
    let library_root::HeldFiles { files, unseen } = library_root::held_files(
        &state.db,
        &cfg,
        tracked.as_ref().map_or(0, |s| s.id),
        &folder_name,
        i64::from(tracked.as_ref().and_then(|s| s.episodes).unwrap_or(0)),
    )
    .await;
    let existing_eps: Vec<i32> = files.present_episodes().into_iter().collect();

    let monitored_eps = if let Some(ref tracked_series) = tracked {
        // An episode aired since the rows were last written gets its row
        // first: under Missing Episodes it has none until then (a Seerr
        // request made as the episode aired found nothing monitored).
        let _ =
            crate::services::monitoring::ensure_series_monitoring_rows(&state.db, tracked_series)
                .await;
        monitoring::get_grabbable_episode_numbers(&state.db, tracked_series.id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    } else {
        Vec::new()
    };

    let quality_tags = if let Some(ref t) = tracked {
        episode_tags::get_for_series(&state.db, t.id)
            .await
            .unwrap_or_default()
    } else {
        std::collections::HashMap::new()
    };
    let known_total = match &tracked {
        Some(row) => {
            crate::services::monitoring::known_episode_count(&state.db, row, Some(&detail)).await
        }
        None => 0,
    };
    // Already on its way: a `grabbed` tag row, or held by a grab under
    // way whatever its tag row says (a `v2` beside its `v1`).
    let downloading: std::collections::HashSet<i32> = match &tracked {
        Some(row) => {
            let mut eps = episode_tags::downloading_episodes(&state.db, row.id).await;
            eps.extend(
                quality_tags
                    .values()
                    .filter(|t| t.state == "grabbed")
                    .map(|t| t.episode_number),
            );
            eps
        }
        None => std::collections::HashSet::new(),
    };
    let mut targets = match (&scope, &tracked) {
        (SearchScope::WantedMissing(episodes), _) => {
            auto_search::build_monitored_targets(&detail, &[], episodes, known_total)
        }
        (SearchScope::WantedCutoff(_), _) => Vec::new(),
        (SearchScope::Monitored, Some(tracked_series)) => {
            // Aired and not already on its way.
            let bound = aired_bound_for_search(&state.db, tracked_series, &detail).await;
            let wanted = auto_search::searchable_episodes(&monitored_eps, bound, &downloading);
            auto_search::build_monitored_targets(&detail, &existing_eps, &wanted, known_total)
        }
        // An entry that has not started has aired nothing to look for.
        (SearchScope::Monitored, None)
            if crate::models::local_metadata::not_started(&detail.status) =>
        {
            Vec::new()
        }
        (SearchScope::Monitored, None) => {
            auto_search::build_missing_targets(&detail, &existing_eps)
        }
    };

    // Also include upgrade targets: episodes on disk below the quality cutoff.
    let upgrade_candidates = match &scope {
        SearchScope::Monitored => upgrade_candidate_episodes(
            tracked.as_ref(),
            q.include_disk_upgrades,
            &existing_eps,
            &monitored_eps,
        ),
        SearchScope::WantedMissing(_) => &[],
        SearchScope::WantedCutoff(episodes) => {
            upgrade_candidate_episodes(tracked.as_ref(), true, episodes, &[])
        }
    };
    // An upgrade that is downloading is not searched for again.
    let upgrade_candidates: Vec<i32> = upgrade_candidates
        .iter()
        .copied()
        .filter(|ep| !downloading.contains(ep))
        .collect();
    let upgrade_targets = auto_search::build_upgrade_targets(
        &files.own,
        &upgrade_candidates,
        &crate::services::source::UpgradePolicy::from_config(&cfg),
        &quality_tags,
    );
    // Merge upgrade targets (avoid duplicates with missing targets).
    let existing_target_eps: std::collections::HashSet<i32> = targets
        .iter()
        .filter_map(|t| match t {
            auto_search::SearchTarget::Episode(n) => Some(*n),
            _ => None,
        })
        .collect();
    for (target, _) in &upgrade_targets {
        if let auto_search::SearchTarget::Episode(n) = target
            && !existing_target_eps.contains(n)
        {
            targets.push(target.clone());
        }
    }

    let target_summary = if targets.len() <= 5 {
        targets
            .iter()
            .map(auto_search::target_label)
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        format!("{} targets", targets.len())
    };
    let upgrade_count = upgrade_targets.len();
    let title_for_log = if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    };
    logger::debug(
        &state.db,
        LogCategory::AutoSearch,
        &format!("Missing targets for {}: {}", title_for_log, target_summary),
        &format!(
            "on_disk={}, monitored={}, upgradeable={}, total={:?}",
            existing_eps.len(),
            monitored_eps.len(),
            upgrade_count,
            detail.episodes
        ),
    )
    .await;
    let series_id_for_grab = tracked.as_ref().map(|s| s.id);
    let upgrades = UpgradeContext {
        classifications: upgrade_targets
            .into_iter()
            .filter_map(|(t, classification)| match t {
                auto_search::SearchTarget::Episode(n) => Some((n, classification)),
                _ => None,
            })
            .collect(),
        quality_tags,
        disk_files: files.present(),
        unclear: files.unclear_episodes(),
        allow_pt_upgrades: tracked.as_ref().is_some_and(|s| s.allow_pt_upgrades),
        allow_upgrades: tracked.as_ref().is_none_or(|s| s.allow_upgrades),
        grabs_seen: Some(grabs_seen),
        ryokans_pick: false,
    };
    // Spawned so the grab completes even if the browser disconnects; the
    // progress scope lets deep callees `progress::emit` into the toast.
    let state_clone = state.clone();
    let progress_for_task = progress_handle.clone();
    let handle = tokio::spawn(progress::run_with_progress(progress_for_task, async move {
        let mut result = run_auto_search_targets_with_upgrades(
            &state_clone,
            request_id,
            by_anilist,
            targets,
            true,
            series_id_for_grab,
            upgrades,
            // Series-wide: it waits out a Nyaa cooldown.
            nyaa::Asked::Automatically,
        )
        .await;
        if let (Ok(report), Some(unseen)) = (&mut result, unseen) {
            report.notes.push(unseen);
        }
        emit_auto_search_terminal(&result).await;
        result
    }));
    let report = handle.await.map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Search task failed: {}", e),
        )
    })??;
    Ok(Json(report))
}

#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/auto-search/{episode_number}",
    tag = "Library",
    summary = "Auto-search single episode",
    description = "Automatically search and grab the best release for a specific episode.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number"),
    ),
    responses(
        (status = 200, description = "Auto-search report", body = auto_search::AutoSearchReport),
        (status = 400, description = "Invalid episode for media type"),
        (status = 404, description = "The series is no longer in the library"),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn auto_search_episode(
    State(state): State<AppState>,
    Path((request_id, episode_number)): Path<(i64, i32)>,
    Query(q): Query<AutoSearchQuery>,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    let progress_handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };
    if let Some(h) = &progress_handle {
        h.emit(
            "start",
            "info",
            format!("Searching episode {}…", episode_number),
            None,
            false,
        )
        .await;
    }
    let by_anilist = q.by_anilist();
    let (tracked_row, _, detail) = resolve_series_context_by(&state.db, request_id, by_anilist)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    // A season the shims added may have no offset yet, and its
    // absolute-numbered releases would match nothing.
    let tracked_row = maybe_hydrate_cumulative_offset(&state.db, tracked_row, &detail).await;

    let series_id_for_grab: Option<i64> = tracked_row.as_ref().map(|s| s.id);

    if let Some(_tracked) = tracked_row {
        // Monitoring status does not block manual episode searches.
    } else if matches!(
        auto_search::SearchTarget::for_episode(&detail, episode_number),
        auto_search::SearchTarget::Single
    ) && episode_number != 1
    {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Single-entry media can only search episode 1".to_string(),
        ));
    }

    logger::debug(
        &state.db,
        LogCategory::AutoSearch,
        &format!(
            "Episode search: series_ref={}, episode={}",
            request_id, episode_number
        ),
        "allow_batch=false",
    )
    .await;
    // Single for single-entry media: their release titles carry no
    // episode number.
    let target = auto_search::SearchTarget::for_episode(&detail, episode_number);

    // Spawned, as in `search_series`.
    let state_clone = state.clone();
    let progress_for_task = progress_handle.clone();
    let handle = tokio::spawn(progress::run_with_progress(progress_for_task, async move {
        let result = run_auto_search_targets_with_upgrades(
            &state_clone,
            request_id,
            by_anilist,
            vec![target],
            false,
            series_id_for_grab,
            UpgradeContext::default(),
            // A person waits on it: it goes out during a Nyaa cooldown.
            nyaa::Asked::by_person(),
        )
        .await;
        emit_auto_search_terminal(&result).await;
        result
    }));
    let report = handle.await.map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Search task failed: {}", e),
        )
    })??;
    Ok(Json(report))
}

#[cfg(test)]
mod upgrade_candidate_tests {
    use super::*;

    fn tracked(allow_upgrades: bool) -> series::Series {
        series::Series {
            is_adult: false,
            id: 1,
            anilist_id: 101,
            mal_id: None,
            title: "Show".to_string(),
            title_romaji: String::new(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: "RELEASING".to_string(),
            episodes: Some(12),
            season_year: None,
            end_year: None,
            folder_name: "Show".to_string(),
            monitor_mode: "all".to_string(),
            allow_upgrades,
            allow_pt_upgrades: false,
            custom_query_tokens: String::new(),
            restrict_to_uploader: String::new(),
            alternate_titles: String::new(),
            only_groups: String::new(),
            cumulative_prior_episodes: 0,
            cumulative_offset_source: String::new(),
            cumulative_offset_season: None,
            cumulative_offset_season_prior: None,
            episode_numbering: String::new(),
            monitor_mode_manual_override: false,
            user_score: None,
            added_at: String::new(),
        }
    }

    #[test]
    fn the_series_upgrades_switch_leaves_no_upgrade_candidates() {
        let on_disk = [1, 2, 3];
        let monitored = [2, 3];
        let on = tracked(true);
        let off = tracked(false);
        assert_eq!(
            upgrade_candidate_episodes(Some(&on), false, &on_disk, &monitored),
            [2, 3]
        );
        assert_eq!(
            upgrade_candidate_episodes(Some(&on), true, &on_disk, &monitored),
            [1, 2, 3]
        );
        for include_disk in [false, true] {
            assert!(
                upgrade_candidate_episodes(Some(&off), include_disk, &on_disk, &monitored)
                    .is_empty()
            );
        }
    }
}
