//! Misgrab guardrails: verify a grab against the files the download
//! client reports, and remediate the ones that turn out to be a
//! different series.
//!
//! The verdict (`verdict.rs`) is pure and runs wherever a file list first
//! shows up. It is stamped once on the grab row
//! (`grabbed_torrents.verification`) and never flips on its own.
//! Remediation (delete from the client, blocklist, notify, re-search) runs
//! only from the supervised sweep, the one place that covers every grab
//! path and survives restarts.

pub mod verdict;

use std::time::Duration;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::models::{config, download_clients, episode_tags, metadata_cache, series};
use crate::services::anilist::AnimeDetail;
use crate::services::download_client::Unlisted;
use crate::services::post_processing::{client_cleanup, unlabeled};
use crate::services::{auto_search, logger, notifications};

pub use verdict::{Verdict, VerdictInput, assess};

pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// A grab younger than this is left to its grab-time spawn.
pub const MIN_AGE_SECS: i64 = 20;
/// How long the sweep keeps asking the client for a file list before
/// giving up on a grab as unverifiable.
pub const METADATA_GRACE: Duration = Duration::from_secs(15 * 60);
/// A held misgrab younger than this is not judged gone: the client can
/// take a moment to list a torrent it has just been given.
const HELD_MISGRAB_MIN_AGE: Duration = Duration::from_secs(60);

/// The aliases a verdict is judged against.
#[derive(Debug, Clone, Default)]
pub struct AliasSet {
    pub own: Vec<String>,
    pub siblings: Vec<String>,
    pub expected_season: i32,
    /// Title segments naming the franchise, not the series.
    pub franchise_names: Vec<String>,
    /// The series' franchise, when known (see `verdict::apply_identity`).
    pub franchise: Option<std::sync::Arc<crate::services::identify::Franchise>>,
}

impl AliasSet {
    pub fn with_franchise(
        mut self,
        franchise: std::sync::Arc<crate::services::identify::Franchise>,
    ) -> Self {
        self.franchise = Some(franchise);
        self
    }
}

/// Own titles plus synonyms, and every related entry's titles plus the
/// arc subtitles sibling detection recognized in these file names.
pub fn aliases_from_detail(detail: &AnimeDetail, filenames: &[String]) -> AliasSet {
    let mut own = auto_search::collect_aliases(detail);
    own.extend(detail.synonyms.iter().cloned());
    let own = auto_search::dedupe_strings(own);
    let mut siblings = auto_search::collect_sibling_aliases(detail, &own);
    for rel in &detail.relations {
        for title in [&rel.title_romaji, &rel.title_english, &rel.title_native] {
            if !title.trim().is_empty() {
                siblings.push(title.clone());
            }
        }
    }
    for sibling in auto_search::detect_sibling_entries_in_pack(filenames, detail) {
        if !sibling.matched_subtitle.trim().is_empty() {
            siblings.push(sibling.matched_subtitle.clone());
        }
        for title in [
            &sibling.title_romaji,
            &sibling.title_english,
            &sibling.title_native,
        ] {
            if !title.trim().is_empty() {
                siblings.push(title.clone());
            }
        }
    }
    AliasSet {
        own,
        siblings: auto_search::dedupe_strings(siblings),
        expected_season: auto_search::infer_season_from_detail(detail),
        franchise_names: auto_search::franchise_names(detail),
        franchise: None,
    }
}

/// Aliases from a provider detail plus what only the series' row knows:
/// its alternate titles (the names groups use when the provider's don't
/// match) and its numbering offset, which the franchise is loaded with.
/// Every verdict path uses these, so a pack named by an alternate title
/// gets the same verdict everywhere.
pub async fn aliases_for_detail(
    db: &SqlitePool,
    row: Option<&series::Series>,
    detail: AnimeDetail,
    filenames: &[String],
) -> AliasSet {
    let alt = row.map(|r| r.alternate_titles.clone()).unwrap_or_default();
    let detail = auto_search::with_alternate_titles(detail, &alt);
    let offset = row.map_or(0, |r| r.cumulative_prior_episodes);
    let alternates = row.map(|r| r.alternate_title_list()).unwrap_or_default();
    let franchise =
        crate::services::identify::load_franchise(db, &detail, offset, &alternates).await;
    aliases_from_detail(&detail, filenames).with_franchise(franchise)
}

/// Aliases for a grab the sweep or the import path holds: the cached
/// metadata when there is one, else the series row's own titles (no
/// siblings, no season). `None` when the series row is gone.
pub async fn aliases_for_grab(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    filenames: &[String],
) -> Option<AliasSet> {
    let row = series::get_by_id(db, grab.series_id).await.ok().flatten();
    if let Ok(Some(cached)) = metadata_cache::get_by_series_id(db, grab.series_id).await {
        return Some(aliases_for_detail(db, row.as_ref(), cached.detail, filenames).await);
    }
    let row = row?;
    let mut own = vec![
        row.title.clone(),
        row.title_romaji.clone(),
        row.title_english.clone(),
        row.title_native.clone(),
    ];
    own.extend(row.alternate_title_list());
    let own = auto_search::dedupe_strings(own);
    Some(AliasSet {
        own,
        siblings: Vec::new(),
        expected_season: 0,
        franchise_names: Vec::new(),
        franchise: None,
    })
}

/// Judge the file list and stamp the verdict once. A hash the user
/// restored is stamped `whitelisted` without being judged. Logs a
/// warning the first time a misgrab is recorded.
pub async fn assess_and_stamp(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    filenames: &[String],
    aliases: &AliasSet,
) -> Verdict {
    if grabbed_torrents::is_whitelisted_hash(db, &grab.hash, grab.series_id).await {
        let verdict = Verdict::Verified {
            matched_file: String::new(),
            matched_alias: "whitelisted by the user".to_string(),
            notes: Vec::new(),
        };
        let detail = serde_json::to_string(&verdict.detail(filenames)).unwrap_or_default();
        let _ = grabbed_torrents::stamp_verification(db, grab.id, "whitelisted", &detail).await;
        return verdict;
    }
    // Every file times every alias: milliseconds of CPU for a large pack,
    // kept off the Tokio workers.
    let verdict = {
        let own = aliases.own.clone();
        let siblings = aliases.siblings.clone();
        let files = filenames.to_vec();
        let expected_season = aliases.expected_season;
        let franchise_names = aliases.franchise_names.clone();
        let franchise = aliases.franchise.clone();
        tokio::task::spawn_blocking(move || {
            assess(&VerdictInput {
                own_aliases: &own,
                sibling_aliases: &siblings,
                filenames: &files,
                expected_season,
                franchise_names: &franchise_names,
                franchise: franchise.as_deref(),
            })
        })
        .await
        .unwrap_or(Verdict::Unverifiable {
            reason: "the verdict task did not finish",
        })
    };
    let detail = verdict.detail(filenames);
    let detail_json = serde_json::to_string(&detail).unwrap_or_default();
    let wrote = grabbed_torrents::stamp_verification(db, grab.id, verdict.as_str(), &detail_json)
        .await
        .unwrap_or(false);
    if wrote && verdict.is_misgrab() {
        logger::warn(
            db,
            LogCategory::Grab,
            &format!("Misgrab detected: '{}'", grab.torrent_name),
            &format!(
                "series_id={}, hash={}, files={:?}",
                grab.series_id, grab.hash, detail.files
            ),
        )
        .await;
    } else if wrote {
        logger::debug(
            db,
            LogCategory::Grab,
            &format!(
                "Grab verified as {} : '{}'",
                verdict.as_str(),
                grab.torrent_name
            ),
            &detail.reason,
        )
        .await;
    }
    verdict
}

/// Resolve the aliases for a grab and judge it.
pub async fn assess_grab(db: &SqlitePool, grab: &GrabbedTorrent, filenames: &[String]) -> Verdict {
    match aliases_for_grab(db, grab, filenames).await {
        Some(aliases) => assess_and_stamp(db, grab, filenames, &aliases).await,
        None => {
            let verdict = Verdict::Unverifiable {
                reason: "series row is gone",
            };
            let detail = serde_json::to_string(&verdict.detail(filenames)).unwrap_or_default();
            let _ =
                grabbed_torrents::stamp_verification(db, grab.id, verdict.as_str(), &detail).await;
            verdict
        }
    }
}

/// Taken with `try_lock`: a second sweep returns "already running"
/// instead of racing the client deletes.
static MISGRAB_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// How long the sweep tolerates client errors on `get_files` before
/// giving up on a grab.
const CLIENT_ERROR_GRACE: Duration = Duration::from_secs(30 * 60);
/// Misgrabs per series in a day before the automatic re-search stops,
/// so a series whose every candidate is wrong cannot loop.
pub const RESEARCH_LOOP_BREAKER: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MisgrabAction {
    /// Deleted from the client (with data), blocklisted.
    Removed,
    /// Blocklisted, but still in the client: seed rules apply, the client
    /// is unreachable, or it is a SABnzbd that keeps wrong downloads.
    RemovedNoDelete,
    /// Auto-remove is off: flagged and held, nothing touched.
    Flagged,
}

impl MisgrabAction {
    pub fn as_str(self) -> &'static str {
        match self {
            MisgrabAction::Removed => "removed",
            MisgrabAction::RemovedNoDelete => "removed_no_delete",
            MisgrabAction::Flagged => "flagged",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MisgrabSweepSummary {
    pub verified: usize,
    pub misgrabs: usize,
    pub unverifiable: usize,
    pub remediated: usize,
}

/// Seconds since the row's `grabbed_at`. `None` when it doesn't parse.
fn grab_age_secs(grab: &GrabbedTorrent) -> Option<i64> {
    crate::services::datetime::sqlite_age_secs(&grab.grabbed_at)
}

fn older_than(grab: &GrabbedTorrent, age: Duration) -> bool {
    grab_age_secs(grab).is_some_and(|s| s >= age.as_secs() as i64)
}

/// The sweep's reasons for giving up on a grab it never saw a file list
/// for. Stored as `unverifiable` so the sweep stops asking, but not a
/// judgment of the files: [`reopen_verdict_given_without_files`] takes one
/// back.
const NO_CLIENT: &str = "no download client for this grab";
const NO_METADATA: &str = "no metadata within the grace period";
const CLIENT_ERROR: &str = "download client error";

/// Clears a verdict the sweep gave without a file list (slow magnet
/// metadata, a client that was down), so the import, which judges only a
/// grab with no verdict, judges the files it now has. Those old, poorly
/// seeded releases are the likeliest to be wrong. Returns whether a
/// verdict was taken back.
pub async fn reopen_verdict_given_without_files(db: &SqlitePool, grab_id: i64) -> bool {
    if grabbed_torrents::get_verification(db, grab_id)
        .await
        .as_deref()
        != Some("unverifiable")
    {
        return false;
    }
    let reason = grabbed_torrents::get_verification_detail(db, grab_id)
        .await
        .reason;
    if ![NO_CLIENT, NO_METADATA, CLIENT_ERROR].contains(&reason.as_str()) {
        return false;
    }
    grabbed_torrents::reopen_unverifiable(db, grab_id)
        .await
        .unwrap_or(false)
}

async fn stamp_unverifiable(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    reason: &'static str,
) -> Verdict {
    let verdict = Verdict::Unverifiable { reason };
    let detail = serde_json::to_string(&verdict.detail(&[])).unwrap_or_default();
    let _ = grabbed_torrents::stamp_verification(db, grab.id, verdict.as_str(), &detail).await;
    verdict
}

/// Ask the client for the grab's file list and judge it. `None` means
/// "not yet" (metadata still coming, or a client error): the next tick
/// tries again until the grace period ends.
pub async fn verify_pending_grab(state: &AppState, grab: &GrabbedTorrent) -> Option<Verdict> {
    let Some(client) = state
        .resolve_grab_client(grab.download_client_id, &grab.hash)
        .await
    else {
        if older_than(grab, METADATA_GRACE) {
            return Some(stamp_unverifiable(&state.db, grab, NO_CLIENT).await);
        }
        return None;
    };
    if client.protocol() == "usenet" {
        // SAB reports article names, not media file names.
        return Some(stamp_unverifiable(&state.db, grab, "usenet jobs are not checked").await);
    }
    match client.get_files(&grab.hash).await {
        Ok(files) if files.is_empty() => {
            if older_than(grab, METADATA_GRACE) {
                Some(stamp_unverifiable(&state.db, grab, NO_METADATA).await)
            } else {
                None
            }
        }
        Ok(files) => {
            let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
            Some(assess_grab(&state.db, grab, &names).await)
        }
        Err(e) => {
            if older_than(grab, CLIENT_ERROR_GRACE) {
                logger::warn(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "Could not verify '{}': download client error",
                        grab.torrent_name
                    ),
                    &e,
                )
                .await;
                Some(stamp_unverifiable(&state.db, grab, CLIENT_ERROR).await)
            } else {
                None
            }
        }
    }
}

/// Whether the automatic re-search may run for the series right now.
pub async fn research_allowed(db: &SqlitePool, series_id: i64) -> bool {
    grabbed_torrents::count_recent_misgrabs(db, series_id, 24).await < RESEARCH_LOOP_BREAKER
}

/// Who has a misgrab removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovedBy {
    Sweep,
    /// Dismiss, on a flagged grab.
    Person,
}

/// Why a misgrab stays in its client, if it does. A usenet client's own
/// switch is about what Ryokan removes by itself.
async fn why_kept(
    state: &AppState,
    grab: &GrabbedTorrent,
    client_id: i64,
    protocol: &str,
    by: RemovedBy,
) -> Option<&'static str> {
    if protocol != "usenet" {
        let seeds_on = grabbed_torrents::respects_seed_rules(&state.db, &grab.hash).await;
        return seeds_on.then_some("respect_seed_rules");
    }
    if by == RemovedBy::Person {
        return None;
    }
    match download_clients::get_by_id(&state.db, client_id).await {
        Ok(Some(row)) if row.remove_misgrabs => None,
        Ok(_) => Some("deleting wrong downloads is off for it"),
        Err(_) => Some("its settings could not be read"),
    }
}

/// The toggle-independent core of remediation: delete from the client, files
/// included, unless [`why_kept`], blocklist by hash and title, and fail the
/// history rows. Dismiss uses it directly for a flagged grab.
pub async fn remove_and_blocklist(
    state: &AppState,
    grab: &GrabbedTorrent,
    by: RemovedBy,
) -> Result<MisgrabAction, String> {
    // Blocklist before deleting from the client. In the other order a
    // reconcile in between sees a pending grab with no torrent and marks it
    // removed, and this write (live rows only) then changes nothing,
    // leaving the misgrab off the blocklist. A failed write also returns
    // before anything is deleted.
    grabbed_torrents::mark_failed_by_hash_with_reason(&state.db, &grab.hash, "misgrab")
        .await
        .map_err(|e| format!("blocklist misgrab: {e}"))?;
    let mut action = MisgrabAction::Removed;
    match state.client_to_delete_from(grab).await {
        Ok((client_id, client)) => {
            if let Some(why) = why_kept(state, grab, client_id, client.protocol(), by).await {
                logger::info(
                    &state.db,
                    LogCategory::DownloadClient,
                    &format!(
                        "Keeping misgrab '{}' in the client ({why})",
                        grab.torrent_name
                    ),
                    &grab.hash,
                )
                .await;
                action = MisgrabAction::RemovedNoDelete;
            } else if let Err(e) =
                client_cleanup::delete_with_files(state, client_id, &client, &grab.hash).await
            {
                logger::warn(
                    &state.db,
                    LogCategory::DownloadClient,
                    &format!(
                        "Failed to remove misgrab '{}' from the client",
                        grab.torrent_name
                    ),
                    &e,
                )
                .await;
                action = MisgrabAction::RemovedNoDelete;
            }
        }
        Err(left) => {
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                &format!(
                    "Leaving misgrab '{}' where it is: {left}",
                    grab.torrent_name
                ),
                &grab.hash,
            )
            .await;
            action = MisgrabAction::RemovedNoDelete;
        }
    }
    // Every series the grab fed, or a pack's siblings read as downloading
    // for good.
    let _ = episode_tags::end_rows_of_grab(
        &state.db,
        grab.id,
        grab.series_id,
        &grab.torrent_name,
        episode_tags::GrabEnd::Failed,
    )
    .await;
    Ok(action)
}

/// Act on a detected misgrab. With auto-remove on: delete from the
/// client (unless [`why_kept`]), blocklist by hash and title, fail
/// the history rows, notify, and re-search. With it off: flag, notify,
/// and hold. `research` lets tests and Dismiss skip the re-search.
pub async fn remediate(
    state: &AppState,
    grab: &GrabbedTorrent,
    research: bool,
) -> Result<MisgrabAction, String> {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let action = if !cfg.misgrab_auto_remove {
        MisgrabAction::Flagged
    } else {
        remove_and_blocklist(state, grab, RemovedBy::Sweep).await?
    };
    grabbed_torrents::set_misgrab_action(&state.db, grab.id, action.as_str())
        .await
        .map_err(|e| format!("record misgrab action: {e}"))?;

    let detail = grabbed_torrents::get_verification_detail(&state.db, grab.id).await;
    logger::warn(
        &state.db,
        LogCategory::Grab,
        &format!(
            "Misgrab {}: '{}'",
            match action {
                MisgrabAction::Removed => "removed and blocklisted",
                MisgrabAction::RemovedNoDelete => "blocklisted, kept in the client",
                MisgrabAction::Flagged => "flagged and held",
            },
            grab.torrent_name
        ),
        &format!(
            "series_id={}, hash={}, files={:?}",
            grab.series_id, grab.hash, detail.files
        ),
    )
    .await;
    notifications::emit_misgrabbed(
        state,
        grab.series_id,
        &grab.torrent_name,
        &grab.hash,
        detail.files,
        action.as_str(),
    )
    .await;

    if research && action != MisgrabAction::Flagged {
        schedule_research(state, grab).await;
    }
    Ok(action)
}

/// Start the search that fills the slot the misgrab vacated. The
/// blocklist keeps the same release from winning again; the daily cap
/// keeps a hopeless series from searching forever.
async fn schedule_research(state: &AppState, grab: &GrabbedTorrent) {
    if !research_allowed(&state.db, grab.series_id).await {
        logger::warn(
            &state.db,
            LogCategory::AutoSearch,
            &format!(
                "Not re-searching after misgrab '{}': {} misgrabs for this series in 24h",
                grab.torrent_name, RESEARCH_LOOP_BREAKER
            ),
            "the series needs a look; check its aliases and the configured indexers",
        )
        .await;
        return;
    }
    crate::services::redownload::search_replacements(state, std::slice::from_ref(grab), "misgrab")
        .await;
}

/// A held misgrab (auto-remove off) whose torrent the user deleted in the
/// client: that says what Dismiss says, so it ends on the blocklist the
/// same way. Otherwise its row stays `pending` for good and blocks a later
/// grab of the release.
///
/// Only the grab's own client, answering, can say a torrent is gone.
/// Nothing is deleted from it here.
///
/// No reconcile reads a held misgrab, so this also keeps when its label was
/// last there and whether it was taken off, which Dismiss goes by
/// ([`AppState::client_to_delete_from`]).
async fn settle_held_misgrabs_that_left(state: &AppState) {
    let held = grabbed_torrents::list_held_misgrabs(&state.db)
        .await
        .unwrap_or_default();
    type Listing = (std::time::Instant, std::collections::HashSet<String>);
    let mut listed: std::collections::HashMap<i64, Option<Listing>> =
        std::collections::HashMap::new();
    for grab in &held {
        let Some(client_id) = grab.download_client_id else {
            continue;
        };
        if !older_than(grab, HELD_MISGRAB_MIN_AGE) {
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = listed.entry(client_id) {
            let taken_at = std::time::Instant::now();
            let listing = match state.client_by_id(client_id).await {
                Some(client) => client.list_scoped().await.ok().map(|items| {
                    let hashes = items.into_iter().map(|item| item.hash.to_lowercase());
                    (taken_at, hashes.collect())
                }),
                None => None,
            };
            slot.insert(listing);
        }
        let Some(Some((taken_at, hashes))) = listed.get(&client_id) else {
            continue;
        };
        if hashes.contains(&grab.hash.to_lowercase()) {
            unlabeled::listed(&state.db, grab, *taken_at).await;
            continue;
        }
        // Not under Ryokan's category or label is not deleted.
        let Some(client) = state.client_by_id(client_id).await else {
            continue;
        };
        let label_age = grabbed_torrents::label_age_secs(&state.db, grab).await;
        match client.why_unlisted(&grab.hash, label_age).await {
            Ok(Unlisted::Gone) => {}
            Ok(Unlisted::Elsewhere(_)) => {
                let _ = grabbed_torrents::label_taken_off(&state.db, grab.id).await;
                continue;
            }
            Ok(Unlisted::Listed | Unlisted::LostLabel) | Err(_) => continue,
        }
        if !grabbed_torrents::mark_failed_if_pending(&state.db, grab.id, "misgrab")
            .await
            .unwrap_or(false)
        {
            continue;
        }
        let _ = grabbed_torrents::set_misgrab_action(
            &state.db,
            grab.id,
            MisgrabAction::Removed.as_str(),
        )
        .await;
        let _ = episode_tags::end_rows_of_grab(
            &state.db,
            grab.id,
            grab.series_id,
            &grab.torrent_name,
            episode_tags::GrabEnd::Failed,
        )
        .await;
        logger::info(
            &state.db,
            LogCategory::Grab,
            &format!(
                "Misgrab deleted in the download client, now blocklisted: '{}'",
                grab.torrent_name
            ),
            &format!("series_id={}, hash={}", grab.series_id, grab.hash),
        )
        .await;
    }
}

/// One tick: verify what has not been checked, remediate what has been
/// detected, settle what was held and has left its client.
pub async fn sweep_once(state: &AppState) -> Result<MisgrabSweepSummary, String> {
    sweep_once_with(state, true).await
}

pub async fn sweep_once_with(
    state: &AppState,
    research: bool,
) -> Result<MisgrabSweepSummary, String> {
    let _guard = MISGRAB_LOCK
        .try_lock()
        .map_err(|_| "misgrab sweep is already running".to_string())?;
    let mut summary = MisgrabSweepSummary::default();
    let pending = grabbed_torrents::list_unverified_pending(&state.db, MIN_AGE_SECS)
        .await
        .map_err(|e| format!("list unverified grabs: {e}"))?;
    for grab in &pending {
        match verify_pending_grab(state, grab).await {
            Some(Verdict::Verified { .. }) => summary.verified += 1,
            Some(Verdict::Misgrab { .. }) => summary.misgrabs += 1,
            Some(Verdict::Unverifiable { .. }) => summary.unverifiable += 1,
            None => {}
        }
    }
    let unhandled = grabbed_torrents::list_unhandled_misgrabs(&state.db)
        .await
        .map_err(|e| format!("list misgrabs: {e}"))?;
    for grab in &unhandled {
        match remediate(state, grab, research).await {
            Ok(_) => summary.remediated += 1,
            Err(e) => {
                logger::warn(
                    &state.db,
                    LogCategory::Grab,
                    &format!("Misgrab remediation failed for '{}'", grab.torrent_name),
                    &e,
                )
                .await;
            }
        }
    }
    settle_held_misgrabs_that_left(state).await;
    Ok(summary)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Shadows the real sweep so tests sharing a process (plain `cargo
    /// test`) run one at a time instead of failing on [`MISGRAB_LOCK`].
    pub(crate) async fn sweep_once_with(
        state: &AppState,
        research: bool,
    ) -> Result<MisgrabSweepSummary, String> {
        static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _serial = SERIAL.lock().await;
        super::sweep_once_with(state, research).await
    }

    async fn pool() -> SqlitePool {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        db
    }

    async fn seed(db: &SqlitePool, anilist_id: i64, title: &str, romaji: &str) -> i64 {
        let (id, _) = series::upsert(
            db,
            series::SeriesCore {
                anilist_id,
                mal_id: None,
                title,
                title_romaji: romaji,
                title_english: "",
                title_native: "",
                cover_url: "",
                format: "OVA",
                status: "FINISHED",
                episodes: Some(1),
                season_year: Some(2016),
                end_year: None,
            },
        )
        .await
        .unwrap();
        id
    }

    const GRISAIA: &str = "[Group] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv";

    #[tokio::test]
    async fn assess_grab_falls_back_to_series_titles_when_no_cache_and_stamps_once() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let id = grabbed_torrents::record_grab(&db, "abcd", "[Group] Grisaia", sid, &[1], false)
            .await
            .unwrap()
            .unwrap();
        let grab = grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap();
        let files = vec![GRISAIA.to_string()];
        let verdict = assess_grab(&db, &grab, &files).await;
        assert!(verdict.is_misgrab(), "{verdict:?}");
        assert_eq!(
            grabbed_torrents::get_verification(&db, id).await.as_deref(),
            Some("misgrab")
        );
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Misgrab detected:%'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(n, 1);

        // A second look does not re-stamp or re-log.
        let again = assess_grab(&db, &grab, &files).await;
        assert!(again.is_misgrab());
        let n: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Misgrab detected:%'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(n, 1);

        let legit = vec![
            "[Group] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv"
                .to_string(),
        ];
        let id2 =
            grabbed_torrents::record_grab(&db, "ef01", "[Group] Kowaremono", sid, &[1], false)
                .await
                .unwrap()
                .unwrap();
        let grab2 = grabbed_torrents::get_by_id(&db, id2)
            .await
            .unwrap()
            .unwrap();
        let verdict = assess_grab(&db, &grab2, &legit).await;
        assert!(matches!(verdict, Verdict::Verified { .. }), "{verdict:?}");
        assert_eq!(
            grabbed_torrents::get_verification(&db, id2)
                .await
                .as_deref(),
            Some("verified")
        );
    }

    #[tokio::test]
    async fn assess_and_stamp_honors_whitelist_by_hash() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let old = grabbed_torrents::record_grab(&db, "feed", "[Group] Grisaia", sid, &[1], false)
            .await
            .unwrap()
            .unwrap();
        grabbed_torrents::whitelist_by_hash(&db, "feed", Some(sid))
            .await
            .unwrap();
        let _ = old;
        // The restored torrent is a new row with the same hash.
        grabbed_torrents::mark_failed_by_hash_with_reason(&db, "feed", "misgrab")
            .await
            .unwrap();
        let fresh = grabbed_torrents::record_grab(&db, "feed", "[Group] Grisaia", sid, &[1], false)
            .await
            .unwrap()
            .unwrap();
        let grab = grabbed_torrents::get_by_id(&db, fresh)
            .await
            .unwrap()
            .unwrap();
        let aliases = AliasSet {
            own: vec!["Kowaremono: Risa THE ANIMATION".to_string()],
            siblings: Vec::new(),
            expected_season: 0,
            franchise_names: Vec::new(),
            franchise: None,
        };
        let verdict = assess_and_stamp(&db, &grab, &[GRISAIA.to_string()], &aliases).await;
        assert!(matches!(verdict, Verdict::Verified { .. }), "{verdict:?}");
        assert_eq!(
            grabbed_torrents::get_verification(&db, fresh)
                .await
                .as_deref(),
            Some("whitelisted")
        );
    }

    use crate::services::download_client::test_helpers::RtorrentItem;
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use crate::test_support::build_test_app_state;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    struct FakeClient {
        files: Vec<DownloadFile>,
        files_error: bool,
        protocol: &'static str,
        /// The hashes `list_scoped` answers with; `None` is an error.
        listed: Mutex<Option<Vec<String>>>,
        /// It has them outside Ryokan's category.
        elsewhere: std::sync::atomic::AtomicBool,
        delete_calls: Mutex<Vec<(String, bool)>>,
        /// When set, the grab's state as it stood each time the client
        /// was asked to delete.
        watch: Option<SqlitePool>,
        states_at_delete: Mutex<Vec<String>>,
    }

    impl FakeClient {
        fn with_files(names: &[&str]) -> Self {
            FakeClient {
                files: names
                    .iter()
                    .map(|n| DownloadFile {
                        name: n.to_string(),
                        size: 1_000_000,
                        progress: 0.0,
                        wanted: true,
                    })
                    .collect(),
                files_error: false,
                protocol: "torrent",
                listed: Mutex::new(Some(Vec::new())),
                elsewhere: std::sync::atomic::AtomicBool::new(false),
                delete_calls: Mutex::new(Vec::new()),
                watch: None,
                states_at_delete: Mutex::new(Vec::new()),
            }
        }
        fn deletes(&self) -> Vec<(String, bool)> {
            self.delete_calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl DownloadClient for FakeClient {
        async fn test(&self) -> Result<String, String> {
            Ok("fake".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            let all = self.list_all().await?;
            let elsewhere = self.elsewhere.load(std::sync::atomic::Ordering::SeqCst);
            Ok(if elsewhere { Vec::new() } else { all })
        }
        async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
            let listed = self.listed.lock().unwrap().clone();
            Ok(listed
                .ok_or("simulated list error")?
                .into_iter()
                .map(|hash| DownloadItem {
                    name: format!("torrent-{hash}"),
                    hash,
                    size: 1,
                    progress: 1.0,
                    dlspeed: 0,
                    state: "stalledUP".to_string(),
                    category: "anime".to_string(),
                    eta: 0,
                    save_path: String::new(),
                    content_path: String::new(),
                    state_kind: crate::services::download_client::DownloadItemState::Seeding,
                    seeding_done: false,
                })
                .collect())
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            if self.files_error {
                Err("simulated client error".into())
            } else {
                Ok(self.files.clone())
            }
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
            if let Some(db) = &self.watch {
                let state: String =
                    sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE hash = ?")
                        .bind(hash)
                        .fetch_one(db)
                        .await
                        .unwrap();
                self.states_at_delete.lock().unwrap().push(state);
            }
            self.delete_calls
                .lock()
                .unwrap()
                .push((hash.to_string(), delete_files));
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
        fn protocol(&self) -> &'static str {
            self.protocol
        }
    }

    const GRISAIA_FILES: &[&str] = &[
        "[Group] Grisaia Phantom Trigger The Animation/[Group] Grisaia Phantom Trigger The Animation - 01 (BD 1920p x.264-10Bit Flac) [2E112DAF].mkv",
        "[Group] Grisaia Phantom Trigger The Animation/[Group] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv",
    ];
    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    /// A pending grab old enough for the sweep to look at.
    async fn seed_grab(db: &SqlitePool, sid: i64, name: &str, age_secs: i64) -> i64 {
        let id = grabbed_torrents::record_grab(db, HASH, name, sid, &[1], false)
            .await
            .unwrap()
            .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', ? || ' seconds') WHERE id = ?")
            .bind(format!("-{age_secs}"))
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        id
    }

    async fn state_with(db: SqlitePool, client: Arc<FakeClient>) -> AppState {
        build_test_app_state(db, Some(client as Arc<dyn DownloadClient>))
    }

    #[tokio::test]
    async fn sweep_stamps_verified_when_files_match() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let id = seed_grab(&db, sid, "[Group] Kowaremono Risa", 60).await;
        let client = Arc::new(FakeClient::with_files(&[
            "[Group] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv",
        ]));
        let state = state_with(db.clone(), client.clone()).await;
        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!(summary.verified, 1);
        assert_eq!(summary.misgrabs, 0);
        assert_eq!(
            grabbed_torrents::get_verification(&db, id).await.as_deref(),
            Some("verified")
        );
        assert!(client.deletes().is_empty());
        // Second tick: nothing left to verify.
        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!(summary, MisgrabSweepSummary::default());
    }

    #[tokio::test]
    async fn sweep_leaves_a_release_whose_file_hyphenates_a_synonym() {
        let db = pool().await;
        let title = "Seitokai ni mo Ana wa Aru!";
        let sid = seed(&db, 191656, title, title).await;
        let detail: AnimeDetail = serde_json::from_value(serde_json::json!({
            "id": 191656,
            "id_mal": 61578,
            "title_romaji": title,
            "title_english": "Even the Student Council Has Its Holes!",
            "title_native": "生徒会にも穴はある！",
            "synonyms": ["生穴る", "NamaAnaru", "สภานักเรียนฉบับรั่ว!"],
            "format": "TV",
            "status": "RELEASING",
            "status_display": "Releasing",
            "episodes": 12,
            "duration": 24,
            "season": "FALL",
            "season_year": 2026,
            "cover_url": "",
            "banner_url": "",
            "description": "",
            "genres": [],
            "average_score": null,
            "average_score_display": null,
            "score_is_ten_point": false,
            "score_class": "",
            "next_airing_at": null,
            "streaming_episodes": [],
            "relations": [],
        }))
        .unwrap();
        metadata_cache::upsert(&db, sid, 191656, Some(61578), &detail)
            .await
            .unwrap();
        let id = seed_grab(
            &db,
            sid,
            "[Judas] Seitokai ni mo Ana wa Aru! {Even the Student Council Has Its Holes) - S01E11 [1080p][HEVC x265 10bit][Multi-Subs] (Weekly)",
            60,
        )
        .await;
        let client = Arc::new(FakeClient::with_files(&["[Judas] Nama-Anaru - S01E11.mkv"]));
        let state = state_with(db.clone(), client.clone()).await;
        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!((summary.verified, summary.misgrabs), (1, 0));
        assert!(client.deletes().is_empty());
        let grab = grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(grab.state, "pending");
    }

    /// What the sweep makes of a pack grabbed for `title` in rTorrent, and
    /// whether it asked rTorrent to drop it.
    async fn swept_in_rtorrent(
        title: &str,
        release: &str,
        folder: &str,
        files: &[&str],
    ) -> (Option<String>, bool) {
        let db = pool().await;
        let sid = seed(&db, 1, title, title).await;
        let id = seed_grab(&db, sid, release, 60).await;
        let (server, client) = RtorrentItem::pack(HASH, "/downloads/temp", folder, files)
            .serve()
            .await;
        let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
        sweep_once_with(&state, false).await.unwrap();
        let erased = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| String::from_utf8_lossy(&r.body).contains("<methodName>d.erase<"));
        (grabbed_torrents::get_verification(&db, id).await, erased)
    }

    /// Batches whose files carry only the group's short name for the show.
    /// Their folder is what names it.
    #[tokio::test]
    async fn sweep_leaves_an_rtorrent_pack_only_its_folder_names() {
        for (title, folder, tag, files) in [
            (
                "Daitoshokan no Hitsujikai",
                "[Judas] Daitoshokan no Hitsujikai (A Good Librarian Like a Good Shepherd) [BD 1080p][HEVC x265 10bit][Eng-Subs]",
                "(Batch)",
                [
                    "[Judas] Daitokai - S01E01.mkv",
                    "Extras/[Judas] Daitokai - NCED01.mkv",
                ],
            ),
            (
                "Seirei Tsukai no Blade Dance",
                "[Judas] Seirei Tsukai no Blade Dance (Blade Dance of Elementalers) (Season 01) [BD 1080p][HEVC x265 10bit][Eng-Subs]",
                "(Weekly)",
                ["[Judas] Seitsu - S01E01.mkv", "[Judas] Seitsu - S01E02.mkv"],
            ),
        ] {
            let release = format!("{folder} {tag}");
            assert_eq!(
                swept_in_rtorrent(title, &release, folder, &files).await,
                (Some("verified".to_string()), false),
                "{folder}"
            );
        }
    }

    /// A folder that names another show changes nothing for a wrong pack.
    #[tokio::test]
    async fn sweep_still_removes_another_shows_pack_from_rtorrent() {
        let folder = "[Group] Grisaia Phantom Trigger The Animation";
        let files: Vec<&str> = GRISAIA_FILES
            .iter()
            .map(|f| f.split_once('/').unwrap().1)
            .collect();
        assert_eq!(
            swept_in_rtorrent(
                "Kowaremono: Risa THE ANIMATION",
                "[Group] Kowaremono Risa The Animation",
                folder,
                &files
            )
            .await,
            (Some("misgrab".to_string()), true)
        );
    }

    #[tokio::test]
    async fn sweep_removes_blocklists_and_marks_action_for_misgrab() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let id = seed_grab(
            &db,
            sid,
            "[Group] Grisaia Phantom Trigger The Animation",
            60,
        )
        .await;
        episode_tags::record_grab(
            &db,
            sid,
            1,
            &crate::services::source::ClassificationResult::unknown(),
            "[Group] Grisaia Phantom Trigger The Animation",
            "Xonline",
            0,
            false,
        )
        .await
        .unwrap();
        let client = Arc::new(FakeClient::with_files(GRISAIA_FILES));
        let state = state_with(db.clone(), client.clone()).await;

        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!(summary.misgrabs, 1);
        assert_eq!(summary.remediated, 1, "detected and remediated in one tick");
        assert_eq!(client.deletes(), vec![(HASH.to_string(), true)]);

        let row = grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.state, "failed");
        assert_eq!(row.verification.as_deref(), Some("misgrab"));
        assert_eq!(row.misgrab_action.as_deref(), Some("removed"));
        let reason: String =
            sqlx::query_scalar("SELECT failure_reason FROM grabbed_torrents WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(reason, "misgrab");
        assert!(grabbed_torrents::is_blocklisted_release(&db, sid, HASH, "", None).await);
        assert!(
            grabbed_torrents::is_blocklisted_release(
                &db,
                sid,
                "",
                "[Group] Grisaia Phantom Trigger The Animation",
                None
            )
            .await,
            "title is blocklisted for the series too"
        );
        let hist: String = sqlx::query_scalar(
            "SELECT state FROM episode_grab_history WHERE series_id = ? AND episode_number = 1",
        )
        .bind(sid)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(hist, "failed");
        assert_eq!(
            grabbed_torrents::list_misgrabs(&db, "romaji")
                .await
                .unwrap()
                .len(),
            1,
            "on the review tab"
        );
        assert!(
            grabbed_torrents::get_all_pending(&db)
                .await
                .unwrap()
                .is_empty()
        );
        let logged: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logs WHERE message LIKE 'Misgrab removed and blocklisted:%'",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(logged, 1);
    }

    /// The grab is failed before the client deletes, so a reconcile in
    /// between can't mark it removed and keep it off the blocklist.
    #[tokio::test]
    async fn a_misgrab_is_on_the_blocklist_before_its_torrent_leaves_the_client() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        seed_grab(
            &db,
            sid,
            "[Group] Grisaia Phantom Trigger The Animation",
            60,
        )
        .await;
        let mut client = FakeClient::with_files(GRISAIA_FILES);
        client.watch = Some(db.clone());
        let client = Arc::new(client);
        let state = state_with(db.clone(), client.clone()).await;

        sweep_once_with(&state, false).await.unwrap();

        assert_eq!(
            *client.states_at_delete.lock().unwrap(),
            vec!["failed".to_string()]
        );
    }

    #[tokio::test]
    async fn sweep_skips_delete_when_seed_rules_respected() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let id = seed_grab(
            &db,
            sid,
            "[Group] Grisaia Phantom Trigger The Animation",
            60,
        )
        .await;
        grabbed_torrents::set_indexer_attribution(&db, id, Some(1), true, false)
            .await
            .unwrap();
        let client = Arc::new(FakeClient::with_files(GRISAIA_FILES));
        let state = state_with(db.clone(), client.clone()).await;
        sweep_once_with(&state, false).await.unwrap();
        assert!(client.deletes().is_empty(), "seed rules keep the torrent");
        let row = grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.state, "failed");
        assert_eq!(row.misgrab_action.as_deref(), Some("removed_no_delete"));
    }

    #[tokio::test]
    async fn sweep_flags_only_when_auto_remove_off() {
        let db = pool().await;
        let cfg = config::Config {
            misgrab_auto_remove: false,
            ..Default::default()
        };
        config::save_config(&db, &cfg).await.unwrap();
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let id = seed_grab(
            &db,
            sid,
            "[Group] Grisaia Phantom Trigger The Animation",
            60,
        )
        .await;
        let client = Arc::new(FakeClient::with_files(GRISAIA_FILES));
        let state = state_with(db.clone(), client.clone()).await;
        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!((summary.misgrabs, summary.remediated), (1, 1));
        assert!(client.deletes().is_empty());
        let row = grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.state, "pending", "flagged rows keep downloading");
        assert_eq!(row.misgrab_action.as_deref(), Some("flagged"));
        assert!(
            grabbed_torrents::get_all_pending(&db)
                .await
                .unwrap()
                .is_empty(),
            "but never import"
        );
        assert_eq!(
            grabbed_torrents::list_misgrabs(&db, "romaji")
                .await
                .unwrap()[0]
                .status_label(),
            "Held in client, not imported"
        );
    }

    /// Auto-remove off: the user deletes the held misgrab in the client
    /// instead of pressing Dismiss. It ends on the blocklist.
    #[tokio::test]
    async fn a_held_misgrab_deleted_in_the_client_is_over() {
        let db = pool().await;
        let cfg = config::Config {
            misgrab_auto_remove: false,
            ..Default::default()
        };
        config::save_config(&db, &cfg).await.unwrap();
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let title = "[Group] Grisaia Phantom Trigger The Animation";
        let id = seed_grab(&db, sid, title, 300).await;
        grabbed_torrents::set_download_client(&db, id, Some(1))
            .await
            .unwrap();
        episode_tags::record_grab(
            &db,
            sid,
            1,
            &crate::services::source::ClassificationResult::unknown(),
            title,
            "Xonline",
            0,
            false,
        )
        .await
        .unwrap();
        let client = Arc::new(FakeClient::with_files(GRISAIA_FILES));
        *client.listed.lock().unwrap() = Some(vec![HASH.to_uppercase()]);
        let state = state_with(db.clone(), client.clone()).await;
        let row = || async { grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap() };

        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(row().await.misgrab_action.as_deref(), Some("flagged"));
        assert_eq!(row().await.state, "pending", "still in the client");

        // A client that does not answer says nothing about it.
        *client.listed.lock().unwrap() = None;
        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(row().await.state, "pending");

        // Under another category it is not deleted.
        *client.listed.lock().unwrap() = Some(vec![HASH.to_uppercase()]);
        client
            .elsewhere
            .store(true, std::sync::atomic::Ordering::SeqCst);
        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(row().await.state, "pending", "still in the client");

        *client.listed.lock().unwrap() = Some(Vec::new());
        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(row().await.state, "failed", "it is over");
        assert_eq!(row().await.misgrab_action.as_deref(), Some("removed"));
        assert!(client.deletes().is_empty(), "nothing left to delete");
        assert!(grabbed_torrents::is_blocklisted_release(&db, sid, HASH, "", None).await);
        let grabbed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ? AND state = 'grabbed'",
        )
        .bind(sid)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(grabbed, 0, "the episode no longer reads as downloading");

        // The release grabbed again, by hand, is a grab of its own.
        let again = grabbed_torrents::record_grab(&db, HASH, title, sid, &[1], false)
            .await
            .unwrap();
        assert!(again.is_some_and(|new| new != id), "{again:?}");
    }

    /// Auto-remove takes a misgrab out of the client only while it is
    /// Ryokan's there. The release is on the blocklist either way.
    #[tokio::test]
    async fn a_misgrab_the_client_has_elsewhere_is_blocklisted_and_left_there() {
        for (listed, elsewhere, deleted) in [
            (Some(vec![HASH.to_string()]), false, 1),
            (Some(vec![HASH.to_string()]), true, 0),
            (None, false, 0),
        ] {
            let db = pool().await;
            let title = "Kowaremono: Risa THE ANIMATION";
            let sid = seed(&db, 21521, title, title).await;
            let release = "[Group] Grisaia Phantom Trigger The Animation";
            let id = seed_grab(&db, sid, release, 300).await;
            let client = Arc::new(FakeClient::with_files(GRISAIA_FILES));
            *client.listed.lock().unwrap() = listed;
            client
                .elsewhere
                .store(elsewhere, std::sync::atomic::Ordering::SeqCst);
            let state = state_with(db.clone(), client.clone()).await;

            sweep_once_with(&state, false).await.unwrap();

            let row = grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap();
            assert_eq!(row.state, "failed");
            assert_eq!(client.deletes().len(), deleted, "{elsewhere}");
            let action = if deleted == 1 {
                "removed"
            } else {
                "removed_no_delete"
            };
            assert_eq!(row.misgrab_action.as_deref(), Some(action));
        }
    }

    /// A held misgrab too young to be listed yet is not judged gone.
    #[tokio::test]
    async fn a_held_misgrab_just_flagged_is_not_judged_gone() {
        let db = pool().await;
        let cfg = config::Config {
            misgrab_auto_remove: false,
            ..Default::default()
        };
        config::save_config(&db, &cfg).await.unwrap();
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let title = "[Group] Grisaia Phantom Trigger The Animation";
        let id = seed_grab(&db, sid, title, MIN_AGE_SECS + 5).await;
        grabbed_torrents::set_download_client(&db, id, Some(1))
            .await
            .unwrap();
        // The client has the files, and does not list the torrent yet.
        let client = Arc::new(FakeClient::with_files(GRISAIA_FILES));
        let state = state_with(db.clone(), client.clone()).await;
        let row = || async { grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap() };

        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(row().await.misgrab_action.as_deref(), Some("flagged"));
        assert_eq!(row().await.state, "pending", "judged gone at once");

        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-5 minutes')")
            .execute(&db)
            .await
            .unwrap();
        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(row().await.state, "failed");
    }

    /// A misgrabbed pack routed to a second series fails both series'
    /// `grabbed` rows.
    #[tokio::test]
    async fn a_removed_misgrab_fails_the_rows_it_wrote_for_a_sibling_series() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let sibling = seed(&db, 21522, "Kowaremono II", "Kowaremono II").await;
        let title = "[Group] Grisaia Phantom Trigger The Animation";
        let id = seed_grab(&db, sid, title, 60).await;
        grabbed_torrents::record_grab_series_routes(
            &db,
            &[grabbed_torrents::GrabSeriesRoute {
                grab_id: id,
                series_id: sibling,
                file_indices: vec![1],
                episode_numbers: vec![1],
                matched_subtitle: String::new(),
                episode_offset: 0,
            }],
        )
        .await
        .unwrap();
        for series in [sid, sibling] {
            episode_tags::record_grab(
                &db,
                series,
                1,
                &crate::services::source::ClassificationResult::unknown(),
                title,
                "Xonline",
                0,
                true,
            )
            .await
            .unwrap();
        }
        let grab = grabbed_torrents::get_by_id(&db, id).await.unwrap().unwrap();
        let state = state_with(db.clone(), Arc::new(FakeClient::with_files(GRISAIA_FILES))).await;

        remove_and_blocklist(&state, &grab, RemovedBy::Person)
            .await
            .unwrap();

        for series in [sid, sibling] {
            let tag: String = sqlx::query_scalar(
                "SELECT state FROM episode_quality_tags WHERE series_id = ? AND episode_number = 1",
            )
            .bind(series)
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(tag, "failed", "series {series}");
        }
    }

    #[tokio::test]
    async fn sweep_waits_for_metadata_then_gives_up_after_the_grace_period() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let young = seed_grab(&db, sid, "[G] Fresh", 60).await;
        let client = Arc::new(FakeClient::with_files(&[]));
        let state = state_with(db.clone(), client).await;
        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!(summary, MisgrabSweepSummary::default());
        assert_eq!(
            grabbed_torrents::get_verification(&db, young).await,
            None,
            "still waiting"
        );

        sqlx::query(
            "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-20 minutes') WHERE id = ?",
        )
        .bind(young)
        .execute(&db)
        .await
        .unwrap();
        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!(summary.unverifiable, 1);
        assert_eq!(
            grabbed_torrents::get_verification(&db, young)
                .await
                .as_deref(),
            Some("unverifiable")
        );
    }

    #[tokio::test]
    async fn sweep_skips_usenet_grabs() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let id = seed_grab(&db, sid, "[Group] Grisaia", 60).await;
        let mut client = FakeClient::with_files(GRISAIA_FILES);
        client.protocol = "usenet";
        let client = Arc::new(client);
        let state = state_with(db.clone(), client.clone()).await;
        let summary = sweep_once_with(&state, false).await.unwrap();
        assert_eq!(summary.unverifiable, 1);
        assert_eq!(summary.misgrabs, 0);
        assert_eq!(
            grabbed_torrents::get_verification(&db, id).await.as_deref(),
            Some("unverifiable")
        );
        assert!(client.deletes().is_empty());
    }

    #[tokio::test]
    async fn sweep_retries_on_client_error_before_giving_up() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        let id = seed_grab(&db, sid, "[G] Flaky", 60).await;
        let mut client = FakeClient::with_files(GRISAIA_FILES);
        client.files_error = true;
        let state = state_with(db.clone(), Arc::new(client)).await;
        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(grabbed_torrents::get_verification(&db, id).await, None);
        sqlx::query(
            "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-40 minutes') WHERE id = ?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(
            grabbed_torrents::get_verification(&db, id).await.as_deref(),
            Some("unverifiable")
        );
    }

    #[tokio::test]
    async fn research_allowed_is_false_after_three_recent_misgrabs() {
        let db = pool().await;
        let sid = seed(
            &db,
            21521,
            "Kowaremono: Risa THE ANIMATION",
            "Kowaremono: Risa THE ANIMATION",
        )
        .await;
        assert!(research_allowed(&db, sid).await);
        for i in 0..RESEARCH_LOOP_BREAKER {
            let id = grabbed_torrents::record_grab(
                &db,
                &format!("{i:040}"),
                &format!("[G] Wrong {i}"),
                sid,
                &[1],
                false,
            )
            .await
            .unwrap()
            .unwrap();
            grabbed_torrents::stamp_verification(&db, id, "misgrab", "{}")
                .await
                .unwrap();
            grabbed_torrents::mark_failed_by_hash_with_reason(&db, &format!("{i:040}"), "misgrab")
                .await
                .unwrap();
        }
        assert!(!research_allowed(&db, sid).await);
    }
}
