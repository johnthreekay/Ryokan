//! Removing finished downloads from their client, gated by the client
//! row's `remove_completed` switch (Sonarr's "Remove Completed"), and
//! [`DownloadDeleter`], the delete behind an upgrade, an episode delete
//! and a series removal, which no switch gates.
//!
//! - [`remove_after_import`] runs on a fully imported grab: a usenet job,
//!   or a torrent imported in move mode, has nothing left to seed.
//!   Hardlink and copy mode torrents keep seeding.
//! - [`sweep_finished_seeds`] walks grabs post-processing really imported
//!   (`imported_at` set: a `mark_completed_no_import` row's download is the
//!   user's only copy; partial imports are excluded) whose item may still
//!   be in a client. Done seeding (`DownloadItem::seeding_done`) is
//!   removed, already gone is stamped, errored is never "done", anything
//!   else waits. Usenet rows present and complete are removed. With the
//!   switch off a torrent that is gone is still stamped, and nothing is
//!   removed.
//!
//! Removal deletes the client's copy of the files: the library has its own
//! (a hardlink, a copy) or the file was moved out. Where it has not, since
//! the client saves into the series folder or the library links to the
//! download, the client drops the download and leaves the files
//! ([`library_use`]). SAB's `del_files=1`
//! no-ops when the history `storage` is the parent complete folder, so the
//! stamped `imported_source_paths` outside the media root are unlinked too.
//! With no media root nothing is unlinked.
//!
//! The "source files gone" rule is deliberately narrow: only rows imported
//! in move mode (the current mode stands in for rows with no stamp), and
//! only when each missing file's parent folder still exists. A dropped
//! download mount takes the folders too and reads as waiting, so it can
//! never empty a seeding client.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, grabbed_torrents};
use crate::services::download_client::{DownloadClient, DownloadItem};
use crate::services::logger;

use super::library_use;

/// How often the finished-seed sweep asks each client for its list.
pub const FINISHED_SEED_SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Serializes sweeps (`try_lock`: a tick that finds one running skips).
pub static SEED_SWEEP_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

static LAST_SWEEP: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

/// Why an item is leaving its client; drives the log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalReason {
    UsenetImported,
    MoveModeImported,
    SeedingDone,
    SourceGone,
}

impl RemovalReason {
    pub fn describe(self) -> &'static str {
        match self {
            RemovalReason::UsenetImported => "usenet job imported, nothing to seed",
            RemovalReason::MoveModeImported => {
                "imported in move mode, the file left the download folder"
            }
            RemovalReason::SeedingDone => "the client reports its seeding rules met",
            RemovalReason::SourceGone => {
                "imported in move mode and the source files are no longer in the download folder"
            }
        }
    }
}

/// One sweep's tally, for tests and the debug line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Items removed from a client.
    pub removed: usize,
    /// Rows stamped because the item was already gone.
    pub gone: usize,
    /// Items still seeding, errored, owed their indexer's seed rules, or
    /// on a client that could not be listed.
    pub waiting: usize,
    /// Client delete calls that failed; the row is retried next pass.
    pub failed: usize,
    /// Rows whose client could not be resolved from the pool.
    pub unresolved: usize,
    /// Rows left alone because their client's "Remove completed
    /// downloads" switch is off.
    pub disabled: usize,
}

/// Remove a just-imported grab's item from its client when nothing is
/// left to seed: a usenet job, or a torrent imported in move mode.
/// Hardlink and copy mode torrents are left for the sweep.
pub(super) async fn remove_after_import(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
    client_id: i64,
    client: &Arc<dyn DownloadClient>,
) {
    if !client_allows_removal(&state.db, client_id).await {
        return;
    }
    let reason = if client.protocol() == "usenet" {
        RemovalReason::UsenetImported
    } else if cfg.post_processing_mode == "move" {
        RemovalReason::MoveModeImported
    } else {
        return;
    };
    // Where the files are was stamped just before the import.
    remove_from_client(state, cfg, grab, client, reason, None).await;
}

/// Throttled, serialized wrapper for the post-processing loop.
pub async fn sweep_finished_seeds(state: &AppState) {
    let Ok(_running) = SEED_SWEEP_LOCK.try_lock() else {
        return;
    };
    {
        let mut last = LAST_SWEEP.lock().unwrap();
        if let Some(t) = *last
            && t.elapsed() < FINISHED_SEED_SWEEP_INTERVAL
        {
            return;
        }
        *last = Some(Instant::now());
    }
    if let Err(e) = sweep_finished_seeds_now(state).await {
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            "Finished-seed sweep failed",
            &e,
        )
        .await;
    }
}

/// One pass over every imported grab whose item may still sit in a
/// client. Each client is listed once per pass; a client that cannot
/// be listed leaves its rows for the next pass. Public for tests; the
/// loop calls [`sweep_finished_seeds`].
pub async fn sweep_finished_seeds_now(state: &AppState) -> Result<SweepReport, String> {
    let mut report = SweepReport::default();
    let Some(cfg) = config::get_config(&state.db)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(report);
    };
    // Same gate as `run_once`.
    if !cfg.post_processing_enabled || cfg.media_root.trim().is_empty() {
        return Ok(report);
    }
    // With the library's share gone, which downloads its files are links
    // into can't be told.
    if !super::media_root_is_there(&state.db, &cfg).await {
        return Ok(report);
    }
    let rows = grabbed_torrents::list_imported_in_client(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    if rows.is_empty() {
        return Ok(report);
    }
    // On these the client stopped at its own limit, not the indexer's.
    let owed: HashSet<i64> = grabbed_torrents::list_seed_rules_owed(&state.db)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|grab| grab.id)
        .collect();
    // Listing cache keyed by the client's Arc address. The Arc is kept
    // in the value so the allocation cannot be recycled under the key
    // if the pool is rebuilt mid-sweep; `None` records a failed list.
    type Listing = Option<HashMap<String, DownloadItem>>;
    let mut listings: HashMap<usize, (Arc<dyn DownloadClient>, Listing)> = HashMap::new();
    let mut gone: Vec<i64> = Vec::new();
    let mut switches: HashMap<i64, bool> = HashMap::new();
    for grab in &rows {
        let Some((client_id, client)) = client_holding(state, grab).await else {
            report.unresolved += 1;
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = switches.entry(client_id) {
            slot.insert(client_allows_removal(&state.db, client_id).await);
        }
        let removes = switches[&client_id];
        // With the switch off a usenet job is not even looked for.
        // SABnzbd drops old jobs from its history by itself, and a stamp
        // would make the episode delete leave their files behind.
        if !removes && client.protocol() == "usenet" {
            report.disabled += 1;
            continue;
        }
        let key = Arc::as_ptr(&client) as *const () as usize;
        if let std::collections::hash_map::Entry::Vacant(slot) = listings.entry(key) {
            let listed = match client.list_scoped().await {
                Ok(items) => Some(
                    items
                        .into_iter()
                        .map(|i| (i.hash.to_lowercase(), i))
                        .collect::<HashMap<_, _>>(),
                ),
                Err(e) => {
                    // `run_once` already logs a failed list.
                    tracing::debug!(error = %e, "finished-seed sweep could not list a client");
                    None
                }
            };
            slot.insert((client.clone(), listed));
        }
        let Some(by_hash) = listings.get(&key).and_then(|(_, l)| l.as_ref()) else {
            report.waiting += 1;
            continue;
        };
        let Some(item) = by_hash.get(&grab.hash.to_lowercase()) else {
            gone.push(grab.id);
            report.gone += 1;
            continue;
        };
        if !removes {
            report.disabled += 1;
            continue;
        }
        let reason = if client.protocol() == "usenet" {
            item.state_kind
                .is_complete()
                .then_some(RemovalReason::UsenetImported)
        } else if source_gone_after_move(state, &cfg, grab).await {
            Some(RemovalReason::SourceGone)
        } else if item.state_kind.is_errored() {
            // An errored item is never "finished seeding".
            None
        } else if item.seeding_done && !owed.contains(&grab.id) {
            Some(RemovalReason::SeedingDone)
        } else {
            None
        };
        match reason {
            None => report.waiting += 1,
            Some(reason) => {
                let usenet = client.protocol() == "usenet";
                let place = library_use::listed_place(&state.db, client_id, item, usenet).await;
                if remove_from_client(state, &cfg, grab, &client, reason, Some(place)).await {
                    report.removed += 1;
                } else {
                    report.failed += 1;
                }
            }
        }
    }
    if !gone.is_empty()
        && let Err(e) = grabbed_torrents::stamp_client_removed_many(&state.db, &gone).await
    {
        tracing::debug!(error = %e, "finished-seed sweep could not stamp vanished items");
    }
    tracing::debug!(
        removed = report.removed,
        gone = report.gone,
        waiting = report.waiting,
        failed = report.failed,
        unresolved = report.unresolved,
        disabled = report.disabled,
        "finished-seed sweep"
    );
    Ok(report)
}

/// The client a grab's download is in, or `None` when that can't be told
/// now: its own client is switched off ([`only_stands_in`]), or none is
/// configured.
pub(super) async fn client_holding(
    state: &AppState,
    grab: &grabbed_torrents::GrabbedTorrent,
) -> Option<(i64, Arc<dyn DownloadClient>)> {
    let (client_id, client) = state
        .resolve_grab_client_with_id(grab.download_client_id, &grab.hash)
        .await?;
    if only_stands_in(&state.db, grab.download_client_id, client_id).await {
        return None;
    }
    Some((client_id, client))
}

/// Whether the pool's default (`client_id`) only stands in for the grab's
/// own client, which is switched off. That client still holds the item, so
/// the default's "not here" says nothing about it. A deleted client's
/// grabs are the default's; a client row that can't be read counts as
/// switched off.
async fn only_stands_in(db: &sqlx::SqlitePool, stamped: Option<i64>, client_id: i64) -> bool {
    match stamped {
        Some(stamped) if stamped != client_id => !matches!(
            crate::models::download_clients::get_by_id(db, stamped).await,
            Ok(None)
        ),
        _ => false,
    }
}

/// Deletes the download of a grab that is replaced or deleted, files
/// included ([`library_use::delete_download`]), unless it is no longer
/// Ryokan's: a delete by hash takes a torrent whatever category or label it
/// has by now, and one the user moved out of Ryokan's is theirs to seed.
///
/// Lists each client once, so use one value for a run of deletes.
#[derive(Default)]
pub struct DownloadDeleter {
    /// What each client lists as Ryokan's, by pool id and hash.
    listed: HashMap<i64, Result<HashMap<String, DownloadItem>, String>>,
}

impl DownloadDeleter {
    /// `Ok(false)` when the client does not list the torrent as Ryokan's:
    /// it is left alone and the grab stamped `client_removed_at`. A client
    /// that can't be listed is an `Err` and deletes nothing.
    ///
    /// `client` is the grab's as `AppState::resolve_grab_client_with_id`
    /// gives it, `stamped` the grab's own `download_client_id`.
    ///
    /// A usenet job is deleted without looking: its id is the client's own
    /// and never another app's, and SABnzbd's history forgets jobs whose
    /// files are still there.
    pub async fn delete(
        &mut self,
        db: &sqlx::SqlitePool,
        grab_id: i64,
        stamped: Option<i64>,
        hash: &str,
        (client_id, client): (i64, &Arc<dyn DownloadClient>),
    ) -> Result<bool, String> {
        let mut place = None;
        if client.protocol() != "usenet" {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.listed.entry(client_id) {
                slot.insert(client.list_scoped().await.map(|items| {
                    items
                        .into_iter()
                        .map(|item| (item.hash.to_lowercase(), item))
                        .collect()
                }));
            }
            let ours = self.listed[&client_id]
                .as_ref()
                .map_err(|e| format!("could not list the client's downloads: {e}"))?;
            let Some(item) = ours.get(&hash.to_lowercase()) else {
                if !only_stands_in(db, stamped, client_id).await
                    && let Err(e) = grabbed_torrents::stamp_client_removed(db, grab_id).await
                {
                    tracing::debug!(grab_id, error = %e, "could not stamp client_removed_at");
                }
                return Ok(false);
            };
            place = Some(library_use::listed_place(db, client_id, item, false).await);
        }
        library_use::delete_download(db, grab_id, hash, client, place)
            .await
            .map(|_| true)
    }
}

/// The client row's "Remove completed downloads" switch. A client the
/// pool has but the table does not (only tests) reads as off: removal
/// is the destructive side and needs the row to say yes.
async fn client_allows_removal(db: &sqlx::SqlitePool, client_id: i64) -> bool {
    crate::models::download_clients::get_by_id(db, client_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|row| row.remove_completed)
}

/// The move-mode rule: imported in move mode (its stamp, else the current
/// mode), with stamped source paths that are all missing while their parent
/// folders exist. A missing parent means the mount is gone, not the file.
async fn source_gone_after_move(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
) -> bool {
    let mode = grabbed_torrents::import_mode(&state.db, grab.id)
        .await
        .unwrap_or_else(|| cfg.post_processing_mode.clone());
    if mode != "move" {
        return false;
    }
    let stamped = grabbed_torrents::get_imported_source_paths(&state.db, grab.id).await;
    if stamped.is_empty() {
        return false;
    }
    let owned: Vec<PathBuf> = stamped.iter().map(PathBuf::from).collect();
    tokio::task::spawn_blocking(move || {
        owned
            .iter()
            .all(|p| !p.exists() && p.parent().is_some_and(|d| d.is_dir()))
    })
    .await
    .unwrap_or(false)
}

/// Delete the item (and the client's files, unless the library uses them)
/// and stamp the row. A failed delete leaves the row unstamped so the sweep
/// tries again. `place` is where the client lists the item now.
async fn remove_from_client(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
    client: &Arc<dyn DownloadClient>,
    reason: RemovalReason,
    place: Option<String>,
) -> bool {
    let deleted = library_use::delete_download(&state.db, grab.id, &grab.hash, client, place).await;
    let used = match deleted {
        Ok(used) => used,
        Err(e) => {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Could not remove '{}' from the download client",
                    grab.torrent_name
                ),
                &format!("{}; {e}", reason.describe()),
            )
            .await;
            return false;
        }
    };
    let mut detail = format!(
        "{}; hash={}; the client's copy of the files was {}",
        reason.describe(),
        grab.hash,
        if used.is_some() {
            "kept, since the library uses it"
        } else {
            "deleted"
        }
    );
    if client.protocol() == "usenet" && used.is_none() {
        // SAB's del_files=1 no-ops when the history storage path is the
        // parent complete folder; the stamped source paths are exact.
        let stamped = grabbed_torrents::get_imported_source_paths(&state.db, grab.id).await;
        let outside_library = paths_outside(&stamped, &cfg.media_root);
        if !outside_library.is_empty() {
            let removed = remove_stamped_source_paths(&outside_library).await;
            if !removed.is_empty() {
                detail.push_str(&format!(
                    "; unlinked {} source file(s) SAB left behind",
                    removed.len()
                ));
            }
        }
    }
    if let Err(e) = grabbed_torrents::stamp_client_removed(&state.db, grab.id).await {
        tracing::debug!(grab_id = grab.id, error = %e, "could not stamp client_removed_at");
    }
    logger::info(
        &state.db,
        LogCategory::PostProcess,
        &format!("Removed '{}' from the download client", grab.torrent_name),
        &detail,
    )
    .await;
    true
}

/// Drop any stamped path that sits under the media root: a source that
/// is also the library file must never be unlinked here. With no media
/// root to check against nothing can be proven outside it, so nothing
/// is returned.
fn paths_outside(sources: &[String], media_root: &str) -> Vec<String> {
    let root = media_root.trim();
    if root.is_empty() {
        return Vec::new();
    }
    let root = Path::new(root);
    sources
        .iter()
        .filter(|s| !Path::new(s).starts_with(root))
        .cloned()
        .collect()
}

/// Remove each stamped source path (best effort) and then its immediate
/// parent directory if that is now empty (the SAB job folder).
///
/// Never prune further up: the next level is the client's complete folder,
/// which would go too whenever it held only this one job.
pub async fn remove_stamped_source_paths(sources: &[String]) -> Vec<PathBuf> {
    let owned: Vec<PathBuf> = sources.iter().map(PathBuf::from).collect();
    tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        for p in &owned {
            if std::fs::remove_file(p).is_ok() {
                removed.push(p.clone());
            }
        }
        // `remove_dir` fails on a non-empty folder, which is left alone.
        for p in &removed {
            if let Some(dir) = p.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
        removed
    })
    .await
    .unwrap_or_default()
}
