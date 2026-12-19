//! Auto-search pipeline + auto-expand sibling-pack detection.
//!
//! These two flows are intertwined: `auto_expand_library_from_pack`
//! (called when a batch grab succeeds) routes per-file downloads to
//! sibling series, and on the way it kicks off a follow-up
//! `run_auto_search_targets_with_upgrades` for any sibling whose
//! cumulative-prior-episodes offset just got hydrated. The reverse
//! direction also exists: the auto-search inner loop calls
//! `auto_expand_library_from_pack` in a `tokio::spawn` after a
//! batch grab lands. Splitting them across two files would require
//! crossing the module boundary on every call edge, so they live
//! together.
//!
//! This module also owns the public auto-search HTTP handlers
//! (`auto_search_series`, `auto_search_episode`) and the per-handler
//! progress-event helpers (`display_title_for_progress`,
//! `emit_auto_search_terminal`).

use axum::{
    extract::{Path, Query, State},
    response::Json,
};
use serde::Deserialize;
use sqlx::SqlitePool;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, monitoring, series};
use crate::services::upgrade::GrabsSeen;
use crate::services::{anilist, auto_search, logger, media, nyaa, progress};

use super::super::reconcile::{
    maybe_hydrate_cumulative_offset, resolve_error_status, resolve_series_context_by,
};
use super::interactive::{nothing_found, search_failures};

/// Issue #102 — gate the per-target loop in
/// `run_auto_search_targets_with_upgrades` (and the parallel
/// per-series loop in `services::upgrade::run_once`) on whether the
/// caller's `series_id` still refers to a row in the `series` table.
/// Returns `true` when the loop should continue; `false` when the
/// caller should break and terminate the cascade.
///
/// `None` means the caller didn't bind the search to a tracked
/// series (typical for the search-before-add flow), so there's
/// nothing to cancel — return `true` and let the loop run.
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

// AutoExpandGrabContext + the core expansion logic live in
// `services::auto_expand` so `services::post_processing` can call the
// same routine as a fallback when the grab-time metadata wait here
// timed out. Re-export locally so call sites in this file stay terse.
use crate::services::auto_expand::{AutoExpandGrabContext, expand_from_files};
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};

/// Grab-time outer orchestrator: wait for qBit metadata, then delegate
/// to [`services::auto_expand::expand_from_files`]. Failure here
/// (timeout, qBit error) is no longer load-bearing — post-processing
/// retries the same expansion at import time via
/// [`services::auto_expand::expand_from_files`], so a slow tracker that
/// can't deliver metadata in 3 minutes will still get sibling detection
/// once the torrent completes.
///
/// 180s ceiling (vs the 10s used by the interactive selective-narrowing
/// path) because this runs inside a `tokio::spawn` — blocking a few
/// minutes in the background is fine, the HTTP handler already
/// returned. A slow-DHT magnet or a public tracker under load can take
/// that long to fetch metadata.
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
    if parent_detail.id <= 0 || info_hash.is_empty() {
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

/// `asked`: whether a person waits on the search, which sends it to
/// Nyaa during a cooldown already running when a target's search
/// begins (`nyaa::Asked`; a person's `since` is set there).
pub async fn run_auto_search_targets(
    state: &AppState,
    request_id: i64,
    targets: Vec<auto_search::SearchTarget>,
    allow_batch: bool,
    series_id: Option<i64>,
    asked: nyaa::Asked,
) -> Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    run_auto_search_targets_with_upgrades(
        state,
        request_id,
        false,
        targets,
        allow_batch,
        series_id,
        UpgradeContext::default(),
        asked,
    )
    .await
}

/// [`run_auto_search_targets`] for Mark failed. The person asked for
/// another release and waits on it, so it goes out during a Nyaa
/// cooldown, but which one is Ryokan's pick: the import may replace the
/// file on disk with it only as an upgrade
/// (`grabbed_torrents::is_automatic`).
pub async fn run_replacement_search(
    state: &AppState,
    request_id: i64,
    target: auto_search::SearchTarget,
    series_id: i64,
) -> Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)> {
    run_auto_search_targets_with_upgrades(
        state,
        request_id,
        false,
        vec![target],
        false,
        Some(series_id),
        UpgradeContext {
            ryokans_pick: true,
            ..Default::default()
        },
        nyaa::Asked::by_person(),
    )
    .await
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

/// Optional `?progress_id=<opaque>` query string the frontend appends to
/// auto-search trigger calls. The handler binds it to a fresh job in the
/// progress registry and the worker task emits stage events into it for
/// the sticky toast on the page.
#[derive(Deserialize, Default)]
pub struct AutoSearchQuery {
    pub progress_id: Option<String>,
    /// Build the upgrade targets from every episode on disk rather
    /// than the monitored ones: under the default `future` mode an
    /// on-disk episode is never monitored. The Wanted page's cutoff
    /// search passed this and now names its row's episodes instead
    /// (`SearchScope::WantedCutoff`).
    #[serde(default)]
    pub include_disk_upgrades: bool,
    /// `?by=anilist`: the path id is an AniList id (the page of a series
    /// not in the library), never an internal one. See
    /// `SeriesIdKind`; without it the id is read as an internal id
    /// first, and an untracked series' search ran for whichever library
    /// series had that internal id.
    #[serde(default)]
    pub by: Option<String>,
}

impl AutoSearchQuery {
    fn by_anilist(&self) -> bool {
        self.by.as_deref() == Some("anilist")
    }
}

/// Pick a user-facing title for progress toasts. Prefers the English
/// title, falling back to romaji — the same fallback the logger
/// already uses elsewhere in this handler.
pub(super) fn display_title_for_progress(detail: &anilist::AnimeDetail) -> &str {
    if !detail.title_english.is_empty() {
        &detail.title_english
    } else {
        &detail.title_romaji
    }
}

/// Emit a terminal progress event summarizing the outcome of an
/// auto-search task. Called from inside the spawned task so the
/// `progress::EMITTER` task-local is in scope.
/// Issue #219 — the report's advisory notes go above the per-target
/// lines on the terminal toast, which is the one event that stays on
/// screen after the search ends.
fn with_notes(report: &auto_search::AutoSearchReport, lines: Vec<String>) -> String {
    report
        .notes
        .iter()
        .cloned()
        .chain(lines)
        .collect::<Vec<_>>()
        .join("\n")
}

async fn emit_auto_search_terminal(
    result: &Result<auto_search::AutoSearchReport, (axum::http::StatusCode, String)>,
) {
    match result {
        Ok(report) => {
            // PR #104 review: the cascade-stop path (issue #102 fix)
            // emits its own terminal "Auto-search canceled" toast
            // before returning the partial report. Without this
            // short-circuit, the wrapper would emit ANOTHER terminal
            // event (`Nothing to search` / `Grabbed N`) that
            // immediately overwrites the cancel message in the UI.
            if report.cancelled {
                return;
            }
            let grabbed = report.grabbed.len();
            if grabbed > 0 {
                // Show titles for ≤3 grabs, otherwise just the count —
                // a 50-episode batch shouldn't paste a 50-line toast.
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

/// Add the series a search is about to take a release for, when it is
/// not in the library: the row, then the hydration an add starts
/// (`library_add`). The series page of an entry outside the library has
/// a search button, and its picks went to the download client with no
/// series, no grab row and no tags behind them: they finished there and
/// were never imported, and the page went on showing every episode
/// Missing. The Search page's grab adds the series the same way, under
/// the same setting (`config.manual_search_auto_add`), which the caller
/// reads: off, the release is sent untracked, as that setting says.
/// `None` when the row could not be written; the grab then goes out
/// untracked, as it did.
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

/// How many of one target's releases a client may refuse before the
/// search goes on to the next target. Past a few it is the client, not
/// the releases, and each add can take a while to be answered.
const MAX_REFUSALS_PER_TARGET: usize = 3;

/// `by_anilist` says `request_id` is an AniList id (`?by=anilist`, see
/// [`AutoSearchQuery::by`]); otherwise it is read internal-first.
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
    // Up-front configuration check — fail fast when nothing a search
    // finds could be sent anywhere (`upgrade::grab_routes`: the Nyaa
    // card's client and each indexer's). It asked for a torrent default,
    // which refused every search of a setup with SABnzbd alone. The
    // per-release dispatch below resolves the *correct* client (torrent
    // vs usenet) based on `result.indexer_id` so an NZB grab from a
    // SAB-pinned indexer dispatches to SAB, not to qBit. A
    // function-scope binding to `default_download_client()` here would
    // hard-route every grab through the torrent default and silently
    // mis-route NZBs into qBit's `add_torrent` (which reports success
    // on the URL fetch but never produces an infohash → grab row lands
    // with `hash=""` → reconcile loop marks it removed after 30s).
    if crate::services::upgrade::grab_routes(state, &cfg)
        .await
        .is_empty()
    {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Download client not configured".to_string(),
        ));
    }
    // What another path grabs from here on is not grabbed again. A
    // person's search of one episode takes what it finds all the same.
    let automatic = asked == nyaa::Asked::Automatically || upgrades.ryokans_pick;
    let mut grabs_seen = match (asked, upgrades.grabs_seen.take()) {
        (nyaa::Asked::ByPerson { .. }, _) => None,
        (nyaa::Asked::Automatically, Some(seen)) => Some(seen),
        (nyaa::Asked::Automatically, None) => Some(GrabsSeen::read(&state.db, series_id).await),
    };
    let upgrade_policy = crate::services::source::UpgradePolicy::from_config(&cfg);
    // The private trackers' ids, for the upgrade targets of a series
    // that does not take upgrades from them. The daily upgrade search
    // was the only path that asked: this one (the series page's search
    // and the Wanted page's, which reach the same on-disk episodes)
    // replaced a file from a private tracker whatever the series said.
    // A missing episode's first grab is not an upgrade and is not
    // asked about, unless the release also covers an episode on disk.
    let private_trackers = if upgrades.disk_files.is_empty() || upgrades.allow_pt_upgrades {
        std::collections::HashSet::new()
    } else {
        crate::services::indexers::private_tracker_ids(&state.indexers).await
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
    // Issue #219 — every Nyaa query for an adult title comes back
    // empty, and Phase 1.5's loosened aliases were what let an
    // unrelated release through. Say why in the log, and carry the
    // note on the terminal progress event: the sticky progress toast
    // shows one event at a time, so a mid-search warning would be
    // overwritten by the next "Searching" line before anyone saw it.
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
    // The built-in Nyaa card is switched off and nothing else is
    // configured: say so, the same way, rather than reporting an
    // empty pool as if the release did not exist.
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

    // Clone the compiled-CF Arc out from under the read lock so the
    // scoring loop below runs without holding it.
    let cfs = state.custom_formats.read().await.clone();

    // A series that is not in the library (its page's toolbar search)
    // gets its row when this search takes a release for it
    // ([`add_searched_series`]), and is a library series from then on.
    let mut series_id = series_id;
    let mut grabbed = Vec::new();
    let mut skipped = Vec::new();
    let total_targets = targets.len();
    // Issue #300: the episodes a queued pack covers. A later target the
    // pack holds is skipped; any other target is still searched, so a
    // pack found for an episode's upgrade no longer ends the search
    // before an episode that is missing outright.
    let mut covered_by_pack: std::collections::HashSet<i32> = std::collections::HashSet::new();
    let mut pack_covered_skips = 0usize;
    // The releases this search has sent to a client (info hash, else
    // title). One is never sent twice, whatever its episode list says.
    let mut queued_releases: std::collections::HashSet<String> = std::collections::HashSet::new();
    // The BD probe's answers, shared by this request's targets (one series).
    let memo = auto_search::SearchMemo::default();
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
        // Issue #102 — auto-search of a "monitor all" series queues a
        // per-episode loop. If the user removes the series mid-loop
        // (typical stress-test discovery: notice the wrong show was
        // added, delete it from the library), the loop used to keep
        // grabbing episodes anyway because the targets vec was already
        // materialized. Re-check existence at the top of each iteration
        // so a removal stops the cascade promptly. Only applies when
        // the caller bound a series_id; the search-before-add flow
        // (series_id == None) is unaffected.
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
        // An upgrade target names the episode whose file it would
        // replace, and the file is judged under that number below. The
        // search takes the shape the entry's releases have: a film's or
        // a one-episode special's carry no episode number, and searched
        // as "episode 1" none of them ever passed the gate.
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
        // A person's search begins here: it passes only a Nyaa cooldown
        // already running now, and the failure read below covers
        // whatever throttle refuses it after that.
        let asked = match asked {
            nyaa::Asked::ByPerson { .. } => nyaa::Asked::ByPerson {
                since: search_started,
            },
            nyaa::Asked::Automatically => nyaa::Asked::Automatically,
        };
        let LeftToTry {
            ranked,
            fuzzy_only,
            // The reason the first release was passed over, reported when
            // none is taken.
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
                    Some(&memo),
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
        // The best release that may be grabbed for everything it covers.
        // The import replaces the file of every episode on the grab's
        // list, so a pack found for one episode is judged against each
        // on-disk episode it holds, as RSS judges a batch
        // (`upgrade::judge_release_coverage`). A release that fails
        // gives way to the next one, so a refused pack does not hide
        // the single-episode release ranked behind it.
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
        let mut best_pick = None;
        let mut ranked = ranked.into_iter();
        for result in ranked.by_ref() {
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
            // Per-release client routing: the indexer the release came
            // from carries a `download_client_id` pin in multi-client
            // setups, and a Nyaa result goes to the Nyaa card's client
            // (`client_for_release_with_id`), so a torznab indexer
            // pinned to qBit dispatches to qBit and a newznab indexer
            // pinned to SAB dispatches to SAB. A release with no client
            // to go to (a torrent where only SABnzbd is set up) is
            // passed over for the next one. Returns the resolved client
            // + the persisted dispatch id so the grab row can stamp
            // `download_client_id` for delete-routing later.
            let Some((qbit, dispatch_client_id)) = state
                .client_for_release_with_id(result.indexer_id, cfg.nyaa_download_client_id)
                .await
            else {
                logger::debug(
                    &state.db,
                    LogCategory::AutoSearch,
                    &format!("{}: no download client for this release's source", label),
                    &result.title,
                )
                .await;
                passed_over.get_or_insert("no download client for its source".to_string());
                continue;
            };
            // Classify up front so both upgrade-verification and log labels
            // read the same result.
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
                unclear: &upgrades.unclear,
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
                        &format!(
                            "{}: passed over a release that would replace episode {}: {}",
                            label, refusal.episode, refusal.rejection
                        ),
                        &result.title,
                    )
                    .await;
                    passed_over.get_or_insert(format!(
                        "skipped a release that would also replace episode {} ({})",
                        refusal.episode, refusal.rejection
                    ));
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
                // For upgrade targets, verify the found release is
                // actually an upgrade over what's on disk: the same
                // decision as the daily sweep and RSS
                // (`source::judge_upgrade` through
                // `upgrade::judge_release_for_episode`: quality against
                // the cutoff, a revision from the same group, a better
                // Custom Format score). A bare rank comparison here let
                // the Wanted page's cutoff search take a BDMV pack for
                // a Remux file the sweep refuses.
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
                // For selective downloads, prefer the `.torrent` URL
                // over the magnet: qBit can parse metadata straight
                // from the file instead of waiting on DHT/trackers.
                let wants_selective = !result.info_hash.is_empty()
                    && auto_search::has_selective_discriminator(&detail);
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
                // Selective-file path for multi-part / multi-season
                // packs. `pick_wanted_file_indices` narrows by part
                // number (Kizumonogatari II in a Monogatari megapack)
                // or positive subtitle match (Stardust Crusaders in a
                // JoJo S1–S5 pack). The gate only runs this branch
                // when the detail has an actual discriminator to try,
                // so single-entry series fall through to the plain
                // add. Franchise roots without their own subtitle
                // (JoJo S1) also fall through — they're handled by
                // the multi-series auto-expand path below, which
                // downloads the full pack and routes each sibling's
                // files to its own library entry. On filter error,
                // fall back to a full add rather than dropping the
                // grab entirely.
                // `effective_hash` is the id Ryokan persists on
                // `grabbed_torrents.hash` — same rationale as the interactive
                // grab handler in handlers/library/search/grab.rs. BT clients
                // echo the precomputed info_hash via `add_torrent_returning_id`'s
                // default impl; SAB returns its `nzo_id`, which is the only
                // id SAB lets you key queue/history ops by. Without this
                // capture, SAB-routed grabs land with `hash=""` and the
                // post-processing reconcile loop marks them removed after
                // 30s when `list_scoped` can't match them.
                // Only for a request that names an AniList entry as one
                // (`?by=anilist`, the page of a series outside the
                // library). A bare id with no row behind it is a library
                // id whose series was removed, which the resolver reads
                // as an AniList id: that is some other anime, and it is
                // not added.
                if series_id.is_none()
                    && by_anilist
                    && cfg.manual_search_auto_add
                    && let Some(added) = add_searched_series(state, &detail).await
                {
                    ep_nums = grab_episode_list(
                        &result.title,
                        &GrabSeries::from_row(&added).with_episode_count(detail.episodes),
                        grab_for,
                        result.is_batch,
                    );
                    series_id = Some(added.id);
                }
                // The episodes this grab was recorded for (filled
                // below once the grab row is written).
                let mut queued_episodes: Vec<i32> = Vec::new();
                // Set when the client took the release and no grab
                // stands behind it for this series (below).
                let mut unrecorded = false;
                // The row first, then the client (`AheadGrab`): a
                // process that dies between the two leaves a grab that
                // is found again, not a download nobody knows about.
                let ahead = match series_id {
                    Some(sid) => {
                        crate::models::grabbed_torrents::AheadGrab::write(
                            &state.db,
                            crate::models::grabbed_torrents::GrabAhead {
                                hash: &result.info_hash,
                                torrent_name: &result.title,
                                series_id: sid,
                                is_batch: result.is_batch,
                                download_client_id: Some(dispatch_client_id),
                                source_url: &url,
                                // A search nobody picked an episode for
                                // is Ryokan's own pick, and the import
                                // replaces a file with it only as an
                                // upgrade. One episode's own search
                                // button stays a person's; Mark failed's
                                // replacement is Ryokan's.
                                automatic,
                            },
                        )
                        .await
                    }
                    None => crate::models::grabbed_torrents::AheadGrab::none(&state.db),
                };
                // The check at the top of the loop (#102) runs before
                // this target's search, which takes seconds. A series
                // removed in that time has nothing to record the grab
                // against, and the release, once sent, sat in the
                // client with no row.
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
                // Whose download the release already is, before the
                // client is asked (`pending_series_for_hash`; a row
                // written ahead is this search's own). Another series':
                // passed over here. It used to be found out after the
                // add, and a selective add had by then set every file of
                // that series' pack that this one does not want to skip.
                // This series' own: the add narrows nothing, so what the
                // first grab chose stays wanted.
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
                let selective_outcome: Result<(Option<Vec<usize>>, String), String> =
                    if wants_selective {
                        let detail_clone = detail.clone();
                        let info_hash_clone = result.info_hash.clone();
                        let mut pick = move |files: &[String]| {
                            auto_search::pick_wanted_file_indices(files, &detail_clone)
                        };
                        match qbit
                            .add_torrent_with_file_filter(&url, &info_hash_clone, &mut pick)
                            .await
                        {
                            // Selective branch echoes the precomputed
                            // info_hash since `add_torrent_with_file_filter`
                            // doesn't return an id. SAB grabs don't fire
                            // this branch in practice (require info_hash
                            // non-empty, which NZBs lack).
                            Ok(crate::services::download_client::SelectiveOutcome::Filtered(
                                kept,
                            )) => Ok((Some(kept), result.info_hash.clone())),
                            Ok(
                                crate::services::download_client::SelectiveOutcome::FullDownload,
                            ) => Ok((None, result.info_hash.clone())),
                            Err(e) => {
                                logger::warn(
                                    &state.db,
                                    LogCategory::Grab,
                                    &format!(
                                        "{}: selective download failed, falling back to full grab",
                                        label
                                    ),
                                    &e,
                                )
                                .await;
                                qbit.add_torrent_returning_id(&url, &result.info_hash)
                                    .await
                                    .map(|(_, hash)| (None, hash))
                            }
                        }
                    } else {
                        qbit.add_torrent_returning_id(&url, &result.info_hash)
                            .await
                            .map(|(_, hash)| (None, hash))
                    };
                match selective_outcome {
                    Ok((kept, effective_hash)) => {
                        let selective_suffix = match (&kept, wants_selective) {
                            (Some(ids), _) => format!(", selective={}", ids.len()),
                            (None, true) => ", selective=full(timeout)".to_string(),
                            (None, false) => String::new(),
                        };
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
                                selective_suffix,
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
                            // Every episode a batch or a multi-episode
                            // release covers gets a grab tag.
                            queued_episodes = ep_nums.clone();
                            // `record_grab` returns `None` on the
                            // empty-hash + FK-violation anomaly path
                            // documented on the model, or on a DB
                            // error. The torrent is already in the
                            // client at this point, so don't unwind —
                            // skip the seed-rule + attribution stamp
                            // and let the next reconcile pick it up.
                            let grab_id = ahead
                                .sent(
                                    &effective_hash,
                                    &result.title,
                                    sid,
                                    &ep_nums,
                                    result.is_batch,
                                )
                                .await
                                .ok()
                                .flatten();
                            if let Some(seen) = &mut grabs_seen {
                                seen.add_own(grab_id);
                            }
                            // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
                            if let Some(gid) = grab_id {
                                let _ = crate::models::grabbed_torrents::set_source_url(
                                    &state.db, gid, &url,
                                )
                                .await;
                            }
                            // Issue #28 — apply per-indexer
                            // seed rules + stamp attribution.
                            // Nyaa grabs (indexer_id None) take the
                            // existing path (no seed-rule call,
                            // respect_seed_rules stays 0).
                            if let Some(gid) = grab_id {
                                crate::services::download_client::stamp_seed_rules(
                                    &state.db,
                                    &*qbit,
                                    gid,
                                    &effective_hash,
                                    result.indexer_id,
                                )
                                .await;
                                // Stamp the resolved download_client_id
                                // on the grab row so the per-grab
                                // routing in `delete_episode_file` /
                                // `cancel_pending_episode` (via
                                // `state.resolve_grab_client`) sends
                                // the eventual delete to the SAME
                                // client that received the add.
                                // Mirrors the manual grab handler in
                                // `handlers/library/search/grab.rs`.
                                let _ = crate::models::grabbed_torrents::set_download_client(
                                    &state.db,
                                    gid,
                                    Some(dispatch_client_id),
                                )
                                .await;
                                // Issue #118 — fire `Grabbed`. The
                                // auto_search path has full context:
                                // matched indexer (Nyaa-direct = None),
                                // total CF score from the scoring pass,
                                // dispatch client kind. This is the
                                // most-instrumented call site on the
                                // event taxonomy.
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
                            // Tag rows only with a grab behind them:
                            // this one's own row, or the pending grab
                            // of this series the release already is. A
                            // release downloading for another series
                            // marked these episodes grabbed for good.
                            let recorded = grab_id.is_some()
                                || crate::models::grabbed_torrents::join_pending_grab(
                                    &state.db,
                                    &effective_hash,
                                    sid,
                                    &ep_nums,
                                    !automatic,
                                )
                                .await
                                .is_some();
                            unrecorded = !recorded;
                            for ep_num in ep_nums.iter().filter(|_| recorded) {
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
                            // Phase 2 sibling auto-expand: when the
                            // grab is a batch covering a franchise
                            // (e.g. JoJo S1-S5), detect sibling
                            // entries in the file list and add them
                            // to the library so post-processing can
                            // route each file to the correct series.
                            // Only runs on fresh grabs (existing
                            // grab_id skips the route-write path).
                            //
                            // Skip auto-expand when selective narrowing
                            // successfully applied — the user is
                            // explicitly targeting one sibling inside a
                            // megapack (e.g. Stardust Crusaders in a
                            // JoJo pack), so the other siblings' files
                            // are marked priority=0 in qBit and will
                            // never land. Creating ghost library rows
                            // for them would leave dangling entries
                            // with no imported files. The
                            // `kept.is_none()` fallback path
                            // (selective filter timed out → full
                            // download) still auto-expands because the
                            // whole pack is actually downloading.
                            let selective_narrowed = wants_selective && kept.is_some();
                            if result.is_batch
                                && !selective_narrowed
                                && let Some(grab_id) = grab_id
                            {
                                // Fire-and-forget so the HTTP handler
                                // doesn't block up to ~60s waiting on
                                // the client to discover metadata (see
                                // the `wait_for_files` call inside
                                // `auto_expand_library_from_pack`).
                                // Failures here only affect post-
                                // processing routing, which already
                                // falls back to the parent series.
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
                        // With the client out of reach every add after
                        // this one would wait out the same timeout. A
                        // client that answered refused this release (one
                        // qBittorrent holds under another app's category,
                        // say), which says nothing about the next one or
                        // about the other episodes.
                        if crate::services::upgrade::client_unreachable(&e) {
                            return Err((axum::http::StatusCode::BAD_GATEWAY, e));
                        }
                        refused_releases.insert(release_key, e.clone());
                        let reason = passed_over.unwrap_or(e);
                        if refusals + 1 < MAX_REFUSALS_PER_TARGET {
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
                if unrecorded {
                    skipped.push(format!(
                        "{label}: the release found is already downloading for another series"
                    ));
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
                        // No episode list to go by (no series row to
                        // record the grab against): the pack is taken
                        // to cover the season, as before.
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
                    // One file holding several episodes (`- 01-02`,
                    // #246) covers them like a pack. Only a batch was
                    // counted, so the next target found the same file
                    // and it was sent to the client again.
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
                // release": say which, here and in the log. The
                // collectors drop failed queries, and an outage or a
                // rate limit used to read exactly like an empty Nyaa.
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
                                "Skipped {} release(s) that did not name the series exactly, fit another entry better or as well, or came from a group the group filter leaves out for {}",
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

/// The on-disk episodes an auto-search may look for upgrades of: none
/// when the series' Upgrades switch is off (the daily sweep and RSS
/// honor the same switch), the given `existing_eps` when the caller
/// asks for them whatever is monitored (`include_disk_upgrades`: every
/// file on disk, or the Wanted page's cutoff row), else the monitored
/// ones.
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
    /// nothing else. The page has already applied its own rule (the
    /// library card's have-set, the aired bound, the tag states), and
    /// its search used to run the whole series search instead, which
    /// went by a different one.
    WantedMissing(Vec<i32>),
    /// The Wanted page's cutoff row: an upgrade of each of these on-disk
    /// episodes and nothing else.
    WantedCutoff(Vec<i32>),
}

/// How many of a library series' episodes a search may look for: the
/// Wanted page's bound (`local_metadata::aired_bound`), with the
/// detail's count standing in when the row has none. With no count and
/// nothing to say how far the series has aired there is nothing to go
/// by, and the search is not bounded. A series that has not started, or
/// whose first episode is still ahead, has aired none and is not
/// searched.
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
        // AniList id first: a MAL id can name several AniList entries
        // (#292), and only a MAL-fallback row of it is this series.
        let by_anilist = series::get_by_anilist_id(&state.db, provider_id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        match (by_anilist, detail.id_mal) {
            (Some(row), _) => Some(row),
            (None, Some(mid)) => series::get_by_mal_id_for_entry(&state.db, provider_id, mid)
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
            (None, None) => None,
        }
    };
    let tracked = maybe_hydrate_cumulative_offset(&state.db, tracked, &detail).await;
    let grabs_seen = GrabsSeen::read(&state.db, tracked.as_ref().map(|s| s.id)).await;
    let folder_name = tracked
        .as_ref()
        .map(|s| s.folder_name.clone())
        .unwrap_or_default();
    let files = crate::services::own_season::read_files(
        &state.db,
        tracked.as_ref().map_or(0, |s| s.id),
        i64::from(tracked.as_ref().and_then(|s| s.episodes).unwrap_or(0)),
        media::scan_series_folder(&cfg.media_root, &folder_name).await,
    )
    .await;
    let existing_eps: Vec<i32> = files.present_episodes().into_iter().collect();

    let monitored_eps = if let Some(ref tracked_series) = tracked {
        // An episode that has aired since the series' rows were last
        // looked at gets its row first, as on the Wanted page. Under
        // Missing Episodes it has none until it airs, and a search that
        // ran before any page or RSS pass (a Seerr request made as the
        // episode aired) found nothing monitored.
        let _ =
            crate::services::monitoring::ensure_series_monitoring_rows(&state.db, tracked_series)
                .await;
        monitoring::get_monitored_episode_numbers(&state.db, tracked_series.id)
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
    // Already on its way: a `grabbed` tag row, or an episode a grab
    // under way holds whatever its tag row says
    // (`episode_tags::downloading_episodes`). The one row names one
    // release, so with two downloads of an episode (a `v2` beside its
    // `v1`) the end of the one it named left the other unseen, and a
    // third release was taken.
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
            // Aired, and not already on its way, as the upgrade targets
            // and the Wanted page read it.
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
    let (cutoff_source, cutoff_is_remux, cutoff_is_bdmv) =
        crate::services::source::parse_cutoff_source(&cfg.cutoff_source);
    let cutoff_resolution = crate::services::source::Resolution::from_str(&cfg.cutoff_resolution);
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
        cutoff_source,
        cutoff_resolution,
        cutoff_is_remux,
        cutoff_is_bdmv,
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
    // What the search task needs to judge an upgrade: the existing
    // classification per target, plus the tag rows and disk files the
    // policy gate reads the revision, group, and score from.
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
    // Spawn as an independent task so the grab completes even if the client
    // disconnects. The spawned future is wrapped in `progress::scope` when a
    // progress handle was registered, so deep callees inside the search
    // pipeline can `progress::emit` into the toast without threading the
    // handle through every signature.
    let state_clone = state.clone();
    let progress_for_task = progress_handle.clone();
    let handle = tokio::spawn(progress::run_with_progress(progress_for_task, async move {
        let result = run_auto_search_targets_with_upgrades(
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

    // As the series search does: a season the shims' fan-out added has no
    // offset yet, and its absolute-numbered releases match nothing.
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
    // Collapse to Single for single-entry media so movie/OVA/special
    // release titles (which don't carry episode numbers) aren't filtered
    // out by the Episode(n) matching rules.
    let target = auto_search::SearchTarget::for_episode(&detail, episode_number);

    // Spawn as an independent task so the grab completes even if the client
    // disconnects. The spawn is wrapped in `progress::run_with_progress`
    // when a progress handle was registered above so deep callees can emit
    // into the user's sticky toast without threading the handle down.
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
            // One episode's button: a person waits on it, so it goes
            // out during a Nyaa cooldown.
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
