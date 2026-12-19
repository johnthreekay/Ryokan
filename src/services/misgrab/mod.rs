//! Misgrab guardrails: verify a grab against the files the download
//! client reports, and remediate the ones that turn out to be a
//! different series.
//!
//! Two halves. The **verdict** (`verdict.rs`) is pure and runs wherever
//! a file list first shows up: the grab-time metadata wait in
//! `auto_expand`, the post-processing import path, or the sweep below.
//! It is stamped once on the grab row (`grabbed_torrents.verification`)
//! and never flips on its own. **Remediation** (delete from the client,
//! blocklist, notify, re-search) runs only from the supervised
//! `misgrab_sweep`, the one place with `AppState` that covers all nine
//! grab paths and survives restarts.

pub mod verdict;

use std::time::Duration;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, metadata_cache, series};
use crate::services::anilist::AnimeDetail;
use crate::services::{auto_search, logger, notifications};

pub use verdict::{Verdict, VerdictInput, assess};

/// How often the sweep looks for unverified grabs and unhandled
/// misgrabs.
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
    /// Title segments naming the franchise, not the series (issue #300).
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

/// Aliases from a provider detail with what only the series' row knows
/// folded in: its alternate titles (the names the groups use when the
/// provider's do not match) and its numbering offset, which the
/// franchise is loaded with. Every verdict is reached with these; the
/// auto-expand one read the bare detail, and a pack named by an
/// alternate title was a misgrab there and verified everywhere else.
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
    // Pure CPU (regex normalization and a title parse per path
    // segment) over every file times every alias; a large pack with
    // a wide sibling set is milliseconds of work that must not sit on
    // a Tokio worker.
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

/// Resolve the aliases for a grab and judge it. Used by the sweep and
/// the import path; the grab-time spawn already holds a detail and
/// calls `assess_and_stamp` directly.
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

// ── Sweep and remediation ────────────────────────────────────────────

/// `try_lock` shape: the supervised tick and any manual trigger share
/// this so a second sweep returns "already running" instead of racing
/// the client deletes.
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
    /// Blocklisted, but the torrent stays because seed rules apply, the
    /// client is unreachable, or it is a usenet job.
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

/// Seconds since the row's `grabbed_at` (SQLite `CURRENT_TIMESTAMP`
/// form). `None` when the timestamp does not parse.
fn grab_age_secs(grab: &GrabbedTorrent) -> Option<i64> {
    crate::services::datetime::sqlite_age_secs(&grab.grabbed_at)
}

fn older_than(grab: &GrabbedTorrent, age: Duration) -> bool {
    grab_age_secs(grab).is_some_and(|s| s >= age.as_secs() as i64)
}

/// The sweep's reasons for giving up on a grab it never saw a file
/// list for. Stored as `unverifiable` like any verdict, so the sweep
/// stops asking, but not a judgment of the files:
/// [`reopen_verdict_given_without_files`] takes one back.
const NO_CLIENT: &str = "no download client for this grab";
const NO_METADATA: &str = "no metadata within the grace period";
const CLIENT_ERROR: &str = "download client error";

/// A grab the sweep gave up on before it could read a file list (a
/// magnet whose metadata was slow, a client that was down) has a
/// stored verdict nobody reached by looking at its files. The import
/// judges only a grab with no verdict, so such a grab was imported
/// unjudged; these are the old, poorly seeded releases most likely to
/// be wrong. Called by the import once the file list is in hand: the
/// give-up is taken back, and the import's own judging stamps the
/// verdict the files earn. Returns whether a verdict was taken back.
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
/// "not yet": metadata is still on its way, or the client is having a
/// moment, and the next tick tries again until the grace period ends.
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

/// The toggle-independent core of remediation: delete from the client
/// unless seed rules apply, blocklist by hash and title, and fail the
/// history rows. Dismiss uses it directly for a flagged grab.
pub async fn remove_and_blocklist(
    state: &AppState,
    grab: &GrabbedTorrent,
) -> Result<MisgrabAction, String> {
    // The blocklist entry is written before the torrent leaves the
    // client. In the other order, a reconcile that looked in between
    // (the series page's poll, post-processing) saw a pending grab
    // whose torrent was gone and marked it removed, after which this
    // write, which only touches a live row, changed nothing: the
    // misgrab was off the blocklist and free to be grabbed again. A
    // failed write also returns before anything is deleted.
    grabbed_torrents::mark_failed_by_hash_with_reason(&state.db, &grab.hash, "misgrab")
        .await
        .map_err(|e| format!("blocklist misgrab: {e}"))?;
    let mut action = MisgrabAction::Removed;
    match state
        .resolve_grab_client(grab.download_client_id, &grab.hash)
        .await
    {
        Some(client) if client.protocol() != "usenet" => {
            if grabbed_torrents::respects_seed_rules(&state.db, &grab.hash).await {
                logger::info(
                    &state.db,
                    LogCategory::DownloadClient,
                    &format!(
                        "Keeping misgrab '{}' in the client (respect_seed_rules)",
                        grab.torrent_name
                    ),
                    &grab.hash,
                )
                .await;
                action = MisgrabAction::RemovedNoDelete;
            } else if let Err(e) = client.delete(&grab.hash, true).await {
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
        Some(_) => action = MisgrabAction::RemovedNoDelete,
        None => {
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                &format!(
                    "No download client to remove misgrab '{}' from",
                    grab.torrent_name
                ),
                &grab.hash,
            )
            .await;
            action = MisgrabAction::RemovedNoDelete;
        }
    }
    // For every series the grab fed: a pack's sibling series read as
    // downloading for good otherwise.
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
/// client (unless seed rules apply), blocklist by hash and title, fail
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
        remove_and_blocklist(state, grab).await?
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
                MisgrabAction::RemovedNoDelete => "blocklisted, torrent kept",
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

/// Kick off the search that fills the slot the misgrab vacated. The
/// blocklist snapshot in the collector keeps the same release from
/// winning again; the loop breaker keeps a hopeless series from
/// searching forever.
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
    crate::services::redownload::search_replacement(state, grab, "misgrab").await;
}

/// A misgrab held in its client (auto-remove off) whose torrent the
/// user then deleted there, which says what Dismiss says: it was wrong.
/// It ends as Dismiss ends it, on the blocklist. Nothing looked at a
/// held misgrab again before, so its row stayed `pending` for good, its
/// episode read as downloading, and a later grab of the release found
/// the row in the way and was never recorded.
///
/// Only a client that answered can say a torrent is gone, and only the
/// one the grab was sent to. Nothing is deleted from it here.
async fn settle_held_misgrabs_that_left(state: &AppState) {
    let held = grabbed_torrents::list_held_misgrabs(&state.db)
        .await
        .unwrap_or_default();
    let mut listed: std::collections::HashMap<i64, Option<std::collections::HashSet<String>>> =
        std::collections::HashMap::new();
    for grab in &held {
        let Some(client_id) = grab.download_client_id else {
            continue;
        };
        if !older_than(grab, HELD_MISGRAB_MIN_AGE) {
            continue;
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = listed.entry(client_id) {
            let hashes = match state.client_by_id(client_id).await {
                Some(client) => client.list_scoped().await.ok().map(|items| {
                    items
                        .into_iter()
                        .map(|item| item.hash.to_lowercase())
                        .collect()
                }),
                None => None,
            };
            slot.insert(hashes);
        }
        let Some(Some(hashes)) = listed.get(&client_id) else {
            continue;
        };
        if hashes.contains(&grab.hash.to_lowercase())
            || !grabbed_torrents::mark_failed_if_pending(&state.db, grab.id, "misgrab")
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
/// detected, settle what was held and has left its client. Split from the interval loop so tests can drive a single
/// tick against a seeded database.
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
mod tests {
    use super::*;

    /// The sweep takes the process-wide [`MISGRAB_LOCK`] with
    /// `try_lock` and errors when it is held. Tests that share a
    /// process (plain `cargo test`; nextest gives each its own) would
    /// overlap, so this wrapper, which shadows the real function for
    /// this module, runs one sweep at a time.
    async fn sweep_once_with(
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

    const GRISAIA: &str = "[Xonline] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv";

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
        let id = grabbed_torrents::record_grab(&db, "abcd", "[Xonline] Grisaia", sid, &[1], false)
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
            "[H-Enc] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv"
                .to_string(),
        ];
        let id2 =
            grabbed_torrents::record_grab(&db, "ef01", "[H-Enc] Kowaremono", sid, &[1], false)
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
        let old = grabbed_torrents::record_grab(&db, "feed", "[Xonline] Grisaia", sid, &[1], false)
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
        let fresh =
            grabbed_torrents::record_grab(&db, "feed", "[Xonline] Grisaia", sid, &[1], false)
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

    // ── Sweep and remediation ────────────────────────────────────────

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
        "[Xonline] Grisaia Phantom Trigger The Animation/[Xonline] Grisaia Phantom Trigger The Animation - 01 (BD 1920p x.264-10Bit Flac) [2E112DAF].mkv",
        "[Xonline] Grisaia Phantom Trigger The Animation/[Xonline] Grisaia Phantom Trigger The Animation - 02 (BD 1920p x.264-10Bit Flac) [02964F5A].mkv",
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
        let id = seed_grab(&db, sid, "[H-Enc] Kowaremono Risa", 60).await;
        let client = Arc::new(FakeClient::with_files(&[
            "[H-Enc] Kowaremono Risa The Animation 01-02/Kowaremono Risa The Animation - 01.mkv",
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
            "[Xonline] Grisaia Phantom Trigger The Animation",
            60,
        )
        .await;
        episode_tags::record_grab(
            &db,
            sid,
            1,
            &crate::services::source::ClassificationResult::unknown(),
            "[Xonline] Grisaia Phantom Trigger The Animation",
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
        assert!(grabbed_torrents::is_blocklisted_release(&db, sid, HASH, "").await);
        assert!(
            grabbed_torrents::is_blocklisted_release(
                &db,
                sid,
                "",
                "[Xonline] Grisaia Phantom Trigger The Animation"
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

    /// The torrent used to leave the client first and the grab fail
    /// second. A reconcile that looked in between (the series page's
    /// poll, post-processing) found a pending grab with no torrent and
    /// marked it removed, and the failing write, which only touches a
    /// live row, then changed nothing: the misgrab was never on the
    /// blocklist.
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
            "[Xonline] Grisaia Phantom Trigger The Animation",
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
            "[Xonline] Grisaia Phantom Trigger The Animation",
            60,
        )
        .await;
        grabbed_torrents::set_indexer_attribution(&db, id, Some(1), true)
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
            "[Xonline] Grisaia Phantom Trigger The Animation",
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

    /// Auto-remove off: the misgrab is held. The user deletes the
    /// torrent in the client instead of pressing Dismiss. Its row used
    /// to stay `pending` for good, its episode `grabbed`, and a later
    /// grab of the release was never recorded.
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
        let title = "[Xonline] Grisaia Phantom Trigger The Animation";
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

        *client.listed.lock().unwrap() = Some(Vec::new());
        sweep_once_with(&state, false).await.unwrap();
        assert_eq!(row().await.state, "failed", "it is over");
        assert_eq!(row().await.misgrab_action.as_deref(), Some("removed"));
        assert!(client.deletes().is_empty(), "nothing left to delete");
        assert!(grabbed_torrents::is_blocklisted_release(&db, sid, HASH, "").await);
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

    /// A torrent the client has only just been given can be missing
    /// from its list for a moment. A held misgrab that young is not
    /// judged gone, which would blocklist a release the user may yet
    /// restore, with nothing having left the client.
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
        let title = "[Xonline] Grisaia Phantom Trigger The Animation";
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

    /// A misgrabbed pack that routes files to a second series wrote
    /// `grabbed` rows for both. Removing it failed the rows of the
    /// series it was grabbed for only, and the other series' episodes
    /// read as downloading for good.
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
        let title = "[Xonline] Grisaia Phantom Trigger The Animation";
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

        remove_and_blocklist(&state, &grab).await.unwrap();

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
        let id = seed_grab(&db, sid, "[Xonline] Grisaia", 60).await;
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
