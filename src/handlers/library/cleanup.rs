//! Per-series file and download cleanup, shared by the per-row Remove
//! ([`crud::remove_series`]) and bulk delete so the path-traversal guard,
//! the seed rules, the SAB source-path cleanup and the media-server
//! refresh can't drift apart. Don't give either caller its own copy.
//!
//! [`crud::remove_series`]: super::crud::remove_series

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::{config, grabbed_torrents, series};
use crate::services::media::{self, EpisodeFile, FolderScan};
use crate::services::post_processing::client_cleanup::DownloadDeleter;
use crate::services::recycle::{self, RecycleKind, RecycleOutcome};
use crate::services::{library_root, own_season};

/// What deleting a series' files takes from its folder. The remove dialog
/// and the delete both read this one plan, so the dialog counts exactly
/// what goes.
///
/// A folder can hold more than the series: one taken over from Sonarr has
/// every season of the show in it, and only this season is being deleted.
#[derive(Debug, Clone, Default)]
pub(super) struct FolderPlan {
    /// The folder goes with everything in it: no episode in it reads as
    /// another season's, and all of it could be read.
    pub whole: bool,
    /// The series' own episode files.
    pub files: Vec<EpisodeFile>,
    /// The folder's other videos: other seasons' episodes, specials, and
    /// videos that name no episode. They go with a whole folder and stay
    /// in a kept one, since nothing on record says whose they are.
    pub others: usize,
    /// The size of the videos that go.
    pub bytes: u64,
}

impl FolderPlan {
    async fn of(db: &SqlitePool, series_id: i64, media_root: &str, folder_name: &str) -> Self {
        let scan = media::scan_series_videos(media_root, folder_name).await;
        Self::read(db, series_id, scan).await
    }

    pub(super) async fn read(db: &SqlitePool, series_id: i64, scan: FolderScan) -> Self {
        let size = |files: &[EpisodeFile]| files.iter().map(|f| f.size_bytes).sum::<u64>();
        let go =
            own_season::files_to_delete(db, series_id, scan.episodes, &scan.specials, &scan.others)
                .await;
        let whole = go.stay == 0 && !go.foreign_others && scan.read_whole;
        let mut bytes = size(&go.files);
        if whole {
            bytes += size(&scan.specials) + size(&scan.others);
        }
        Self {
            whole,
            others: go.stay + scan.specials.len() + scan.others.len(),
            files: go.files,
            bytes,
        }
    }

    pub(super) fn size_display(&self) -> String {
        media::format_size(self.bytes)
    }

    /// Why the folder is kept, for the dialog and the messages after it.
    pub(super) fn kept_because(&self) -> String {
        match self.others {
            0 => "part of it could not be read".to_string(),
            1 => "1 other video in it may belong to another season or show".to_string(),
            n => format!("{n} other videos in it may belong to another season or show"),
        }
    }
}

/// Outcome of one series' cleanup, a field per step.
#[derive(Debug)]
pub struct SeriesCleanupReport {
    /// Grabs handled: the client took the delete, or seed rules kept the
    /// torrent seeding.
    pub torrents_removed: u64,
    /// Per-grab errors, empty when every grab was handled.
    pub torrent_failures: Vec<String>,
    /// `"skipped"` (no media root or folder name), `"recycled"`,
    /// `"removed"`, `"missing"` (already gone), `"refused"` (resolves
    /// outside the media root, or a bad name), `"shared"` (another series
    /// names the same folder, so it is kept), `"kept"` (the series' own
    /// episode files went, the folder stays for what else is in it) or
    /// `"error"`. The page words `"error"` as "still on disk", so what is
    /// gone in part is `"recycled_partly"` (the bin has all of the folder)
    /// or `"removed_partly"` (of the folder, or of the series' own files).
    pub folder_status: &'static str,
    /// Detail for `folder_status`: the path, the other series' title for
    /// `"shared"`, the reason for `"kept"`, what stayed for the `_partly`
    /// ones, or the error.
    pub folder_detail: String,
    /// How many episode files in the folder were found to be the series'
    /// own. A `"kept"` folder with none lost nothing.
    pub own_files: usize,
    /// `"skipped"` (no media server), `"refreshed"` or `"error"`.
    pub jellyfin_status: &'static str,
}

impl SeriesCleanupReport {
    /// Every client took its delete and the folder is gone (or was
    /// skipped).
    pub fn is_clean(&self) -> bool {
        self.torrent_failures.is_empty()
            && matches!(
                self.folder_status,
                "recycled" | "removed" | "missing" | "skipped"
            )
    }

    /// Everything of the series itself is gone, whether or not its folder
    /// stays for other videos. Not when none of them could be told to be
    /// the series' own: its episodes may be among them.
    pub fn own_files_gone(&self) -> bool {
        match self.folder_status {
            "recycled" | "removed" | "missing" => true,
            "kept" => self.own_files > 0,
            _ => false,
        }
    }

    /// Files of the series are gone from the library that were there
    /// before, all of them or not.
    fn took_files(&self) -> bool {
        match self.folder_status {
            "recycled" | "removed" | "recycled_partly" | "removed_partly" => true,
            "kept" => self.own_files > 0,
            _ => false,
        }
    }

    /// One line saying what was left behind, for when `is_clean()` is
    /// false. It travels as JSON, not in an `HX-Trigger` header, so any
    /// UTF-8 in `folder_detail` is fine.
    pub fn partial_failure_reason(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self.folder_status {
            "refused" => parts.push("folder refused (resolves outside media root)".to_string()),
            "shared" => parts.push(format!(
                "files kept because {} uses the same folder",
                self.folder_detail
            )),
            "recycled_partly" => parts.push(format!(
                "the folder is in the recycle bin, but part of it could not be removed from the library: {}",
                self.folder_detail
            )),
            "removed_partly" => parts.push(format!(
                "part of the folder could not be deleted: {}",
                self.folder_detail
            )),
            "kept" if self.own_files == 0 => parts.push(format!(
                "nothing was deleted from the series folder: {}",
                self.folder_detail
            )),
            "kept" => parts.push(format!("series folder kept: {}", self.folder_detail)),
            "error" => parts.push(format!("folder error: {}", self.folder_detail)),
            _ => {}
        }
        if !self.torrent_failures.is_empty() {
            parts.push(format!("torrent: {}", self.torrent_failures.join("; ")));
        }
        if parts.is_empty() {
            "partial cleanup failure".to_string()
        } else {
            parts.join("; ")
        }
    }
}

/// What the cleanup answers, with nothing touched, while a download or
/// Library Import is filing into the series, or while an earlier delete of
/// its files still runs (its request may have timed out).
pub const IMPORT_RUNNING: &str = "An import or another delete of this series is running right now. Try again when it has finished.";

/// Delete a series' downloads and folder, for a removal with
/// `delete_files`. In order:
///
/// 1. Delete each grab's download from its client, except one under seed
///    rules, another series' download, or a torrent no longer in Ryokan's
///    category ([`DownloadDeleter`]). Then unlink a SAB job's stamped
///    source paths (the client's own delete is unreliable for those),
///    each only when `episodes::sources_to_unlink` shows it still holds a
///    file of the series folder.
///    The series' live `grabbed_torrents` rows end here, before the folder,
///    which can take minutes: a release grabbed meanwhile is a new grab.
/// 2. Canonicalize the media root and the series folder and require the
///    folder strictly inside the root before `services::recycle::recycle`.
///    This guard is security-critical: a corrupted `folder_name`
///    (`"../escape"`) would otherwise delete any directory. The folder
///    goes whole only when it is the series' alone ([`FolderPlan`]).
///    Otherwise its own episode files go, with the season folders that
///    leaves without a video, and the series folder stays.
/// 3. Drop the rows that ended. Not before the folder: a file the library
///    scan recorded under a grab's release would then pass for one Ryokan
///    imported (`ReleaseNames::imported_for_sure`).
/// 4. Ask the media server to rescan (best effort).
///
/// The row is not removed here: callers do that last
/// ([`remove_series_row`]), since it is the irreversible step.
pub async fn cleanup_series_files(
    state: &AppState,
    series_id: i64,
    folder_name: &str,
    series_title: &str,
    media_root: Option<&str>,
    recycle_bin_path: &str,
) -> Result<SeriesCleanupReport, String> {
    cleanup_files(
        state,
        series_id,
        folder_name,
        series_title,
        media_root,
        recycle_bin_path,
        GrabRows::Delete,
    )
    .await
}

/// The same cleanup for a series that stays in the library: its grab
/// rows are kept, the live ones marked `removed`, so its history and
/// blocklist survive. The caller clears the episode tags afterwards.
pub async fn cleanup_series_files_keeping_series(
    state: &AppState,
    series_id: i64,
    folder_name: &str,
    series_title: &str,
    media_root: Option<&str>,
    recycle_bin_path: &str,
) -> Result<SeriesCleanupReport, String> {
    cleanup_files(
        state,
        series_id,
        folder_name,
        series_title,
        media_root,
        recycle_bin_path,
        GrabRows::Keep,
    )
    .await
}

/// The removal's last step: the series' row
/// (`series::remove_listing_live_grabs`), plus what its cascade would
/// leave behind in a download client. Use this, never `series::remove`.
///
/// * A grab recorded after the cleanup listed the downloads (a search
///   still running, another tab) is live now. With `downloads_too` it is
///   removed by the cleanup's rules; without, it stays.
/// * An open file picker for the series is cancelled as its own cancel
///   would, or its Confirm resumes a torrent for a series that is gone.
pub async fn remove_series_row(
    state: &AppState,
    series_id: i64,
    downloads_too: bool,
) -> Result<(), sqlx::Error> {
    let departed = series::remove_listing_live_grabs(&state.db, series_id).await?;
    if downloads_too {
        let mut deleter = DownloadDeleter::default();
        for grab in &departed {
            if grab.hash.is_empty()
                || grab.respect_seed_rules
                || grabbed_torrents::hash_in_use_elsewhere(
                    &state.db, &grab.hash, series_id, grab.id,
                )
                .await
            {
                continue;
            }
            let Some((client_id, client)) = state
                .resolve_grab_client_with_id(grab.download_client_id, &grab.hash)
                .await
            else {
                tracing::warn!(
                    grab_id = grab.id,
                    hash = %grab.hash,
                    "series delete: a download grabbed during the removal was left where it is: {}",
                    state.why_no_grab_client(grab.download_client_id).await
                );
                continue;
            };
            if let Err(err) = deleter
                .delete(&state.db, grab.id, &grab.hash, (client_id, &client))
                .await
            {
                tracing::warn!(
                    grab_id = grab.id,
                    hash = %grab.hash,
                    error = %err,
                    "series delete: a download grabbed during the removal could not be removed"
                );
            }
        }
    }
    close_open_pickers(state, series_id).await;
    Ok(())
}

/// Cancel every file picker open for a series that is gone
/// (`handlers::grab::grab_cancel`'s rules).
async fn close_open_pickers(state: &AppState, series_id: i64) {
    let open = match crate::models::pending_grabs::list_for_series(&state.db, series_id).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(series_id, error = %err, "series delete: could not list open previews");
            return;
        }
    };
    for row in open {
        let client = match row.download_client_id {
            Some(id) => state.client_by_id(id).await,
            None => state.default_download_client().await,
        };
        if let Some(client) = client
            && let Err(err) =
                crate::handlers::grab::take_back_preview(&state.db, &*client, &row).await
        {
            tracing::warn!(
                preview_id = %row.preview_id,
                hash = %row.info_hash,
                error = %err,
                "series delete: the open preview's torrent could not be removed"
            );
        }
        let _ = crate::models::pending_grabs::delete(&state.db, &row.preview_id).await;
    }
}

/// What step 3 of the cleanup does with the series' `grabbed_torrents`
/// rows, all `removed` or ended before.
#[derive(Clone, Copy)]
enum GrabRows {
    /// The series is being removed: drop them.
    Delete,
    /// The series stays: keep them.
    Keep,
}

async fn cleanup_files(
    state: &AppState,
    series_id: i64,
    folder_name: &str,
    series_title: &str,
    media_root: Option<&str>,
    recycle_bin_path: &str,
    grab_rows: GrabRows,
) -> Result<SeriesCleanupReport, String> {
    let mut report = SeriesCleanupReport {
        torrents_removed: 0,
        torrent_failures: Vec::new(),
        folder_status: "skipped",
        folder_detail: String::new(),
        own_files: 0,
        jellyfin_status: "skipped",
    };

    // Refused while an import files into this folder; no import begins
    // until this is done.
    let _deleting = crate::services::post_processing::deletes_files_of(&state.db, series_id)
        .ok_or_else(|| IMPORT_RUNNING.to_string())?;

    // 1. Downloads. Failing to list the grabs is the one error returned
    //    to the caller; every later error goes into the report. A grab
    //    after `last_grab` is a new one, which the cleanup leaves alone.
    let last_grab = grabbed_torrents::last_id(&state.db)
        .await
        .map_err(|e| format!("list_grabbed_torrents: {e}"))?;
    let hashes = grabbed_torrents::get_all_for_series(&state.db, series_id)
        .await
        .map_err(|e| format!("list_grabbed_torrents: {e}"))?;

    // Read before the folder goes: a stamped source path is unlinked
    // only when it still holds one of the folder's files.
    let sources = grabbed_torrents::import_sources_for_series(&state.db, series_id)
        .await
        .unwrap_or_default();
    let library = match media_root {
        Some(root)
            if !sources.is_empty()
                && !root.trim().is_empty()
                && media::usable_folder_name(folder_name) =>
        {
            let plan = FolderPlan::of(&state.db, series_id, root, folder_name).await;
            let folder = Path::new(root).join(folder_name);
            let only = (!plan.whole).then(|| {
                plan.files
                    .iter()
                    .map(|f| folder.join(&f.filename))
                    .collect()
            });
            super::episodes::library_files(folder, only).await
        }
        _ => Vec::new(),
    };

    let mut deleter = DownloadDeleter::default();
    for &(grab_id, ref hash, dc_id) in &hashes {
        if hash.is_empty() {
            continue;
        }
        // Seed rules outlive the removal: the torrent keeps seeding.
        if grabbed_torrents::respects_seed_rules(&state.db, hash).await {
            report.torrents_removed += 1;
            continue;
        }
        // A download another series now uses (re-grabbed there, or a
        // pack that feeds a sibling) is that series' to remove.
        if grabbed_torrents::hash_in_use_elsewhere(&state.db, hash, series_id, grab_id).await {
            tracing::info!(
                grab_id,
                "series delete: leaving torrent {hash} in the client, another series uses it"
            );
            continue;
        }
        let Some((client_id, client)) = state.resolve_grab_client_with_id(dc_id, hash).await else {
            report.torrent_failures.push(format!(
                "{hash} was left where it is: {}",
                state.why_no_grab_client(dc_id).await
            ));
            continue;
        };
        match deleter
            .delete(&state.db, grab_id, hash, (client_id, &client))
            .await
        {
            Ok(true) => report.torrents_removed += 1,
            Ok(false) => tracing::info!(
                grab_id,
                "series delete: leaving torrent {hash} alone, the client does not list it under Ryokan's category"
            ),
            Err(err) => report.torrent_failures.push(format!("{}: {}", hash, err)),
        }

        // SAB: the client's delete is unreliable when the job's `storage`
        // is the parent complete dir. Only this grab's stamped paths.
        if let Some(stamped) = sources.iter().find(|s| s.grab_id == grab_id) {
            let safe = super::episodes::sources_to_unlink(state, stamped, &library).await;
            if !safe.is_empty() {
                super::episodes::remove_stamped_source_paths(&state.db, &safe).await;
            }
        }
    }

    // Ended now and not after the folder: a live row takes in a release
    // grabbed again (`record_grab`) and one its client has only just
    // answered for (`AheadGrab::sent`), so either would end with it.
    if let Err(err) =
        grabbed_torrents::mark_live_removed_for_series(&state.db, series_id, last_grab).await
    {
        report
            .torrent_failures
            .push(format!("clear grabbed_torrents: {err}"));
    }

    // 2. The folder, behind the traversal guard. Skipped with no media
    //    root or folder name. A folder another series also names (old
    //    rows can share one) is kept, and so is one whose lookup failed.
    let other_owner: Result<Option<String>, String> = if folder_name.trim().is_empty() {
        Ok(None)
    } else {
        series::other_series_in_folder(&state.db, series_id, folder_name)
            .await
            .map_err(|e| e.to_string())
    };
    if let Some(root) = media_root
        && !root.trim().is_empty()
        && !folder_name.trim().is_empty()
        && !crate::services::media::usable_folder_name(folder_name)
    {
        // `.`, `..` or a path: never joined onto the media root.
        report.folder_status = "refused";
        report.folder_detail = format!("unusable folder name {folder_name:?}");
    } else if let Some(root) = media_root
        && !root.trim().is_empty()
        && !folder_name.trim().is_empty()
        && !matches!(other_owner, Ok(None))
    {
        match other_owner {
            Ok(Some(other)) => {
                report.folder_status = "shared";
                report.folder_detail = other;
            }
            Ok(None) => {}
            Err(err) => {
                report.folder_status = "error";
                report.folder_detail = format!("folder owner lookup: {err}");
            }
        }
    } else if let Some(root) = media_root
        && !root.trim().is_empty()
        && !folder_name.trim().is_empty()
    {
        let series_dir = std::path::Path::new(root).join(folder_name);
        // In the empty folder an unmounted share leaves, no file of the
        // series is gone: they are only not to be seen.
        let not_there = match config::get_config(&state.db).await {
            Ok(saved) => {
                let cfg = config::Config {
                    media_root: root.to_string(),
                    recycle_bin_path: recycle_bin_path.to_string(),
                    ..saved.unwrap_or_default()
                };
                let there = library_root::media_root_is_there(&state.db, &cfg).await;
                (!there).then(|| library_root::describe_not_there(&cfg))
            }
            Err(err) => Some(format!("config lookup: {err}")),
        };
        if let Some(why) = not_there {
            report.folder_status = "error";
            report.folder_detail = why;
        } else {
            match tokio::fs::canonicalize(root).await {
                Ok(media_root_canon) => match tokio::fs::canonicalize(&series_dir).await {
                    // Strictly inside: a folder resolving to the root itself
                    // would take every series with it.
                    Ok(series_canon)
                        if series_canon.starts_with(&media_root_canon)
                            && series_canon != media_root_canon =>
                    {
                        // Read now, not before the clients' deletes: those can
                        // take minutes.
                        let plan = FolderPlan::of(&state.db, series_id, root, folder_name).await;
                        report.own_files = plan.files.len();
                        if !plan.whole {
                            let kept = delete_own_files(
                                state,
                                series_id,
                                series_title,
                                recycle_bin_path,
                                &series_canon,
                                &plan,
                            )
                            .await;
                            (report.folder_status, report.folder_detail) = match kept {
                                Ok(()) => ("kept", plan.kept_because()),
                                Err((err, true)) => ("removed_partly", err),
                                Err((err, false)) => ("error", err),
                            };
                        } else {
                            // Into the bin when one is set; a permanent delete
                            // when not. An unwritable bin refuses (Err).
                            match recycle::recycle(
                                &state.db,
                                recycle_bin_path,
                                RecycleKind::SeriesFolder,
                                Some(series_id),
                                series_title,
                                &series_canon,
                            )
                            .await
                            {
                                Ok(RecycleOutcome::Recycled { entry_id }) => {
                                    report.folder_status = "recycled";
                                    report.folder_detail = format!(
                                        "{} (recycle entry {})",
                                        series_canon.display(),
                                        entry_id
                                    );
                                }
                                Ok(RecycleOutcome::RecycledPartly { left, .. }) => {
                                    report.folder_status = "recycled_partly";
                                    report.folder_detail = left;
                                }
                                Ok(RecycleOutcome::DeletedPartly { left }) => {
                                    report.folder_status = "removed_partly";
                                    report.folder_detail = left;
                                }
                                Ok(RecycleOutcome::DirectDeleted) => {
                                    report.folder_status = "removed";
                                    report.folder_detail = series_canon.display().to_string();
                                }
                                Ok(RecycleOutcome::Missing) => {
                                    report.folder_status = "missing";
                                    report.folder_detail = series_canon.display().to_string();
                                }
                                Err(err) => {
                                    report.folder_status = "error";
                                    report.folder_detail =
                                        format!("{}: {}", series_canon.display(), err);
                                }
                            }
                        }
                    }
                    Ok(other) => {
                        report.folder_status = "refused";
                        report.folder_detail = format!(
                            "resolves outside media root: {} -> {}",
                            series_dir.display(),
                            other.display()
                        );
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        report.folder_status = "missing";
                        report.folder_detail = series_dir.display().to_string();
                    }
                    Err(err) => {
                        report.folder_status = "error";
                        report.folder_detail = format!("{}: {}", series_dir.display(), err);
                    }
                },
                Err(err) => {
                    report.folder_status = "error";
                    report.folder_detail = format!("media_root canonicalize: {}", err);
                }
            }
        }
    }

    // 3. The rows leave the series: after the folder, whose files are told
    //    by them. A pack that also feeds a sibling hands its row to the
    //    sibling, or nothing would import the sibling's share.
    let cleared = match grabbed_torrents::hand_shared_grabs_to_siblings(
        &state.db,
        series_id,
        Some(last_grab),
    )
    .await
    {
        Ok(_) => match grab_rows {
            GrabRows::Delete => {
                grabbed_torrents::delete_ended_for_series(&state.db, series_id, last_grab).await
            }
            GrabRows::Keep => Ok(0),
        },
        Err(err) => Err(err),
    };
    if let Err(err) = cleared {
        report
            .torrent_failures
            .push(format!("clear grabbed_torrents: {}", err));
    }

    // 4. Media server rescan, best effort.
    let jellyfin_opt = state.jellyfin.read().await.clone();
    if let Some(jelly) = jellyfin_opt {
        report.jellyfin_status = match jelly.refresh_library().await {
            Ok(()) => "refreshed",
            Err(_) => "error",
        };
    }
    if report.took_files()
        && let Some(root) = media_root
    {
        crate::services::notifications::emit_deleted(
            state,
            series_id,
            None,
            &Path::new(root).join(folder_name).display().to_string(),
        )
        .await;
    }

    Ok(report)
}

/// Delete the plan's files, each with its sidecars, and the season folders
/// that leaves with no more than [`only_leftovers`]. `series_dir` is
/// canonical and stays. One file's failure doesn't stop the rest: the error
/// counts them and quotes the first, and says whether any other file did go.
async fn delete_own_files(
    state: &AppState,
    series_id: i64,
    series_title: &str,
    recycle_bin_path: &str,
    series_dir: &Path,
    plan: &FolderPlan,
) -> Result<(), (String, bool)> {
    let mut failures: Vec<String> = Vec::new();
    let mut emptied: BTreeSet<PathBuf> = BTreeSet::new();
    for file in &plan.files {
        let result = match own_file_path(series_dir, &file.filename).await {
            Ok(Some(path)) => {
                if let Some(dir) = path.parent() {
                    emptied.insert(dir.to_path_buf());
                }
                recycle::recycle(
                    &state.db,
                    recycle_bin_path,
                    RecycleKind::Episode,
                    Some(series_id),
                    series_title,
                    &path,
                )
                .await
                .map(|_| ())
            }
            Ok(None) => Ok(()),
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            failures.push(format!("{}: {err}", file.filename));
        }
    }
    let root = series_dir.to_path_buf();
    let left_over = tokio::task::spawn_blocking(move || leftover_folders(&root, &emptied))
        .await
        .unwrap_or_default();
    for folder in left_over {
        // The episodes are gone whatever comes of this: `recycle` logs what
        // stays in part.
        if let Err(e) = recycle::recycle(
            &state.db,
            recycle_bin_path,
            RecycleKind::SeasonFolder,
            Some(series_id),
            series_title,
            &folder,
        )
        .await
        {
            tracing::warn!("series delete: {} stays: {e}", folder.display());
        }
    }

    // The .plexmatch lists the folder's episode files.
    if let (Ok(Some(cfg)), Ok(Some(row))) = (
        config::get_config(&state.db).await,
        series::get_by_id(&state.db, series_id).await,
    ) {
        crate::services::plexmatch::sync(&state.db, &cfg, &row).await;
    }

    match failures.first() {
        None => Ok(()),
        Some(first) => Err((
            format!(
                "{} of {} episode files could not be deleted ({first})",
                failures.len(),
                plan.files.len()
            ),
            failures.len() < plan.files.len(),
        )),
    }
}

/// Of the folders files were deleted from, the outermost ones below `root`
/// with nothing but leftovers in them. The empty ones are removed at once.
fn leftover_folders(root: &Path, emptied: &BTreeSet<PathBuf>) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    for dir in emptied {
        let below_root = |dir: &&Path| *dir != root && dir.starts_with(root);
        let outermost = dir
            .ancestors()
            .take_while(below_root)
            .take_while(|dir| only_leftovers(dir))
            .last();
        found.extend(outermost.map(Path::to_path_buf));
    }
    found.retain(|dir| !recycle::remove_empty_folders(dir));
    found
}

/// A folder of no use without its episodes: all that is in it is what Ryokan
/// or a media server made for them. Any other file, or a link, keeps it.
fn only_leftovers(dir: &Path) -> bool {
    let trickplay = has_extension(dir, &["trickplay"]);
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.into_iter().all(|entry| {
            let Ok(entry) = entry else { return false };
            let path = entry.path();
            match entry.file_type() {
                Ok(ty) if ty.is_dir() && trickplay => only_images(&path),
                Ok(ty) if ty.is_dir() => only_leftovers(&path),
                Ok(ty) if ty.is_file() && trickplay => is_image(&path),
                Ok(ty) if ty.is_file() => is_season_file(&path),
                _ => false,
            }
        })
    })
}

/// A width's folder in a trickplay folder (`320 - 10x10/0.jpg`).
fn only_images(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| {
        entries.into_iter().all(|entry| {
            entry.is_ok_and(|e| e.file_type().is_ok_and(|ty| ty.is_file()) && is_image(&e.path()))
        })
    })
}

fn is_image(path: &Path) -> bool {
    has_extension(path, &["jpg", "jpeg", "png", "webp", "tbn"])
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| extensions.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

/// `season.nfo`, or artwork under one of the names media servers give a
/// season's (`folder.jpg`, `season01-poster.jpg`, `fanart2.jpg`).
fn is_season_file(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if name.eq_ignore_ascii_case("season.nfo") {
        return true;
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let stem = stem.to_ascii_lowercase();
    let art = [
        "folder",
        "poster",
        "cover",
        "banner",
        "fanart",
        "backdrop",
        "landscape",
        "thumb",
        "logo",
        "clearlogo",
        "clearart",
    ];
    is_image(path)
        && (art.contains(&stem.trim_end_matches(|c: char| c.is_ascii_digit()))
            || stem.starts_with("season"))
}

/// The path of a series' file, `None` when it is gone. Its folder must
/// resolve inside the series folder: a season linked in from elsewhere may
/// be another series' own.
async fn own_file_path(series_dir: &Path, filename: &str) -> Result<Option<PathBuf>, String> {
    let path = series_dir.join(filename);
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err("not a file".to_string());
    };
    match tokio::fs::canonicalize(dir).await {
        Ok(dir) if dir.starts_with(series_dir) => Ok(Some(dir.join(name))),
        Ok(dir) => Err(format!("its folder is a link to {}", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::RemoveSeriesForm;
    use super::super::crud::remove_series;
    use crate::models::{grabbed_torrents, pending_grabs};
    use crate::services::download_client::{AddOutcome, DownloadClient, DownloadItem};
    use crate::test_support::{
        build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series, seeding_item,
    };
    use async_trait::async_trait;
    use axum::extract::State;
    use axum::response::Json as AxumJson;
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    /// A client that knows what it holds: an add puts the hash in, a
    /// delete takes it out.
    #[derive(Default)]
    struct HoldingClient {
        held: Mutex<HashSet<String>>,
        deletes: Mutex<Vec<String>>,
    }

    impl HoldingClient {
        fn holds(&self, hash: &str) -> bool {
            self.held.lock().unwrap().contains(hash)
        }
        fn hold(&self, hash: &str) {
            self.held.lock().unwrap().insert(hash.to_string());
        }
        fn deletes(&self) -> Vec<String> {
            self.deletes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl crate::test_support::FakeClient for HoldingClient {
        async fn add_torrent(&self, _url: &str, hash: &str) -> Result<AddOutcome, String> {
            self.held.lock().unwrap().insert(hash.to_string());
            Ok(AddOutcome::Added)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            let held = self.held.lock().unwrap();
            Ok(held.iter().map(|hash| seeding_item(hash)).collect())
        }
        async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
            self.held.lock().unwrap().remove(hash);
            self.deletes.lock().unwrap().push(hash.to_string());
            Ok(())
        }
    }

    fn form(id: i64, delete_files: bool) -> RemoveSeriesForm {
        RemoveSeriesForm {
            id,
            delete_files: Some(delete_files),
            add_exclusion: None,
        }
    }

    fn state_with(db: &sqlx::SqlitePool) -> (crate::AppState, Arc<HoldingClient>) {
        let client = Arc::new(HoldingClient::default());
        let as_dyn: Arc<dyn DownloadClient> = client.clone();
        (build_test_app_state(db.clone(), Some(as_dyn)), client)
    }

    fn route(
        grab_id: i64,
        series_id: i64,
        files: &[usize],
        episodes: &[i32],
    ) -> grabbed_torrents::GrabSeriesRoute {
        grabbed_torrents::GrabSeriesRoute {
            grab_id,
            series_id,
            file_indices: files.to_vec(),
            episode_numbers: episodes.to_vec(),
            matched_subtitle: String::new(),
            episode_offset: 0,
        }
    }

    /// A pack grabbed for A that auto-expand also routes to sibling B.
    /// Removing A hands the grab row to B, so B's share still imports. A's
    /// own download goes only when its files were to go.
    #[tokio::test]
    async fn removing_a_packs_parent_series_keeps_the_siblings_share() {
        for (delete_files, in_bulk) in [(true, false), (false, false), (true, true), (false, true)]
        {
            let db = in_memory_pool().await;
            let a = seed_series(&db, 2101, "Pack Parent").await;
            let b = seed_series(&db, 2102, "Pack Sibling").await;
            let grab =
                seed_grabbed_torrent(&db, a, "hash-pack", "[G] Parent + Sibling", &[1, 2, 3]).await;
            sqlx::query("UPDATE grabbed_torrents SET is_batch = 1 WHERE id = ?")
                .bind(grab)
                .execute(&db)
                .await
                .unwrap();
            let own = seed_grabbed_torrent(&db, a, "hash-own", "[G] Parent - 04", &[4]).await;
            grabbed_torrents::record_grab_series_routes(
                &db,
                &[
                    route(grab, a, &[0, 1, 2], &[1, 2, 3]),
                    route(grab, b, &[3, 4], &[1, 2]),
                ],
            )
            .await
            .unwrap();
            let (state, client) = state_with(&db);
            client.hold("hash-pack");
            client.hold("hash-own");

            if in_bulk {
                let request = super::super::bulk::BulkDeleteRequest {
                    series_ids: vec![a],
                    delete_files,
                    remove_series: true,
                    add_exclusion: false,
                };
                let _ = super::super::bulk::bulk_delete(State(state), AxumJson(request)).await;
            } else {
                let _ = remove_series(State(state), AxumJson(form(a, delete_files)))
                    .await
                    .expect("handler ok");
            }

            let row = grabbed_torrents::get_by_id(&db, grab)
                .await
                .unwrap()
                .unwrap_or_else(|| {
                    panic!("delete_files={delete_files}: the pack's grab row is gone")
                });
            assert_eq!(row.series_id, b, "the sibling owns the grab now");
            assert_eq!(row.state, "pending");
            assert_eq!(row.episode_numbers, vec![1, 2], "the sibling's episodes");
            let routes = grabbed_torrents::get_series_routes(&db, grab)
                .await
                .unwrap();
            assert_eq!(routes.len(), 1);
            assert_eq!(routes[0].series_id, b);
            assert_eq!(routes[0].file_indices, vec![3, 4]);
            assert!(
                client.holds("hash-pack"),
                "the pack the sibling uses was deleted from the client"
            );
            assert_eq!(client.holds("hash-own"), !delete_files, "in_bulk={in_bulk}");
            assert!(
                grabbed_torrents::get_by_id(&db, own)
                    .await
                    .unwrap()
                    .is_none(),
                "the removed series' own grab stays behind"
            );
        }
    }

    /// The download is in a client that is turned off. The default is not
    /// asked to delete it in its place, and the answer says where it stays.
    #[tokio::test]
    async fn a_download_in_a_turned_off_client_is_reported_and_not_deleted_elsewhere() {
        let db = in_memory_pool().await;
        let series = seed_series(&db, 2110, "Seedbox Show").await;
        sqlx::query(
            "INSERT INTO download_clients (id, name, kind, url, enabled) \
             VALUES (2, 'Seedbox', 'qbittorrent', 'http://seedbox', 0)",
        )
        .execute(&db)
        .await
        .unwrap();
        let grab =
            seed_grabbed_torrent(&db, series, "hash-seedbox", "[G] Seedbox Show - 01", &[1]).await;
        grabbed_torrents::set_download_client(&db, grab, Some(2))
            .await
            .unwrap();
        let (state, default) = state_with(&db);
        // The same release in the default too: added there by hand.
        default.hold("hash-seedbox");

        let AxumJson(answer) = remove_series(State(state), AxumJson(form(series, true)))
            .await
            .expect("handler ok");
        let answer = serde_json::to_value(&answer).unwrap();

        assert!(default.deletes().is_empty(), "{:?}", default.deletes());
        let errors = answer["torrent_errors"].to_string();
        assert!(
            errors.contains("its download client (Seedbox) is turned off"),
            "{answer}"
        );
    }

    /// A grab marked failed without blocklisting is `removed` with its
    /// torrent still in the client: removing the series with its files
    /// deletes that download too.
    #[tokio::test]
    async fn a_download_given_up_with_mark_failed_goes_with_the_series() {
        let db = in_memory_pool().await;
        let series = seed_series(&db, 2103, "Given Up").await;
        let given_up = async |hash: &str, episode: i32| {
            let title = format!("[G] Given Up - {episode:02}");
            let id = seed_grabbed_torrent(&db, series, hash, &title, &[episode]).await;
            grabbed_torrents::end_pending(&db, id, grabbed_torrents::End::Failed(""))
                .await
                .unwrap();
            grabbed_torrents::release_failed_to_removed(&db, id)
                .await
                .unwrap();
        };
        given_up("hash-given-up", 1).await;
        // Grabbed again and cancelled since: whatever holds the hash now
        // is not Ryokan's.
        given_up("hash-cancelled-since", 2).await;
        let again =
            seed_grabbed_torrent(&db, series, "hash-cancelled-since", "[G] Again", &[2]).await;
        grabbed_torrents::mark_removed(&db, again).await.unwrap();
        let (state, client) = state_with(&db);
        client.hold("hash-given-up");
        client.hold("hash-cancelled-since");

        let _ = remove_series(State(state), AxumJson(form(series, true)))
            .await
            .expect("handler ok");

        assert_eq!(client.deletes(), vec!["hash-given-up".to_string()]);
    }

    /// A torrent moved to a category of the user's own is no longer listed
    /// as Ryokan's. The client would still delete it by hash, files
    /// included, so removing the series must not ask.
    #[tokio::test]
    async fn a_torrent_moved_out_of_the_category_outlives_its_series() {
        let db = in_memory_pool().await;
        let series = seed_series(&db, 2104, "Moved Out").await;
        for (hash, episode) in [("hash-moved", 1), ("hash-ours", 2)] {
            let id = seed_grabbed_torrent(&db, series, hash, "[G] Moved Out", &[episode]).await;
            crate::test_support::mark_imported(&db, id).await.unwrap();
        }
        let (state, client) = state_with(&db);
        client.hold("hash-ours");

        let answer = remove_series(State(state), AxumJson(form(series, true)))
            .await
            .expect("handler ok");

        assert_eq!(client.deletes(), vec!["hash-ours".to_string()]);
        assert_eq!(answer["torrents_removed"].as_u64(), Some(1), "{answer:?}");
    }

    /// After the hand-over, the removed series' files are nobody's: the
    /// import must not file them under the sibling.
    #[tokio::test]
    async fn a_handed_over_grab_says_its_unrouted_files_are_nobodys() {
        let db = in_memory_pool().await;
        let a = seed_series(&db, 2111, "Pack Parent").await;
        let b = seed_series(&db, 2112, "Pack Sibling").await;
        let grab = seed_grabbed_torrent(&db, a, "hash-pack2", "[G] Parent + Sibling", &[1]).await;
        let plain = seed_grabbed_torrent(&db, b, "hash-plain", "[G] Sibling - 03", &[3]).await;
        grabbed_torrents::record_grab_series_routes(&db, &[route(grab, b, &[1], &[1])])
            .await
            .unwrap();
        assert!(!grabbed_torrents::imports_routed_files_only(&db, grab).await);
        let (state, _client) = state_with(&db);

        let _ = remove_series(State(state), AxumJson(form(a, false)))
            .await
            .expect("handler ok");

        assert!(grabbed_torrents::imports_routed_files_only(&db, grab).await);
        assert!(!grabbed_torrents::imports_routed_files_only(&db, plain).await);
    }

    /// A grab still waiting on its client when the series is removed with
    /// its files must not land in the client with no row and no series.
    #[tokio::test]
    async fn a_grab_being_sent_while_its_series_is_removed_is_not_left_in_the_client() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 2121, "Removed Mid Grab").await;
        let (state, client) = state_with(&db);
        let hash = "0123456789abcdef0123456789abcdef01234567";

        let ahead = grabbed_torrents::AheadGrab::write(
            &db,
            grabbed_torrents::GrabAhead {
                usenet_post: None,
                hash,
                torrent_name: "[G] Removed Mid Grab - 01",
                series_id,
                is_batch: false,
                download_client_id: None,
                source_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                chosen_by: grabbed_torrents::ChosenBy::Person,
                indexer_id: None,
            },
        )
        .await;
        let removal = tokio::spawn(remove_series(
            State(state.clone()),
            AxumJson(form(series_id, true)),
        ));
        // The removal runs while the client is still answering the add.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        client.add_torrent("magnet:", hash).await.unwrap();
        let _ = ahead
            .sent(hash, "[G] Removed Mid Grab - 01", series_id, &[1], false)
            .await;
        let _ = removal.await.unwrap().expect("handler ok");

        assert!(
            crate::models::series::get_by_id(&db, series_id)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !client.holds(hash),
            "the release stayed in the client with no grab row and no series"
        );
    }

    /// A series with one file and an imported grab, whose folder is deleted
    /// while `sql` runs. The delete of a folder is logged when it is gone.
    async fn with_grabs_during_the_folder_delete(
        root: &std::path::Path,
        sql: impl Fn(i64) -> String,
    ) -> (sqlx::SqlitePool, i64) {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 2131, "Late Grab").await;
        let dir = root.join("Late Grab/Season 01");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Late Grab - S01E01.mkv"), b"x").unwrap();
        let cfg = crate::models::config::Config {
            media_root: root.display().to_string(),
            ..Default::default()
        };
        crate::models::config::save_config(&db, &cfg).await.unwrap();
        let old = seed_grabbed_torrent(&db, id, "old", "[G] Late Grab - 01", &[1]).await;
        crate::test_support::mark_imported(&db, old).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE TRIGGER during AFTER INSERT ON logs \
             WHEN NEW.message = 'Recycle bin not configured. Deleted permanently.' \
             BEGIN {} END",
            sql(id)
        )))
        .execute(&db)
        .await
        .unwrap();
        (db, id)
    }

    const INSERT_GRAB: &str = "INSERT OR IGNORE INTO grabbed_torrents \
        (series_id, hash, torrent_name, episode_numbers, state)";

    /// RSS, a push or a search in another tab grabs the series while its
    /// folder is being deleted, which can take minutes. That download leaves
    /// the client too.
    #[tokio::test]
    async fn a_grab_made_while_the_folder_is_deleted_goes_with_the_series() {
        let root = tempfile::tempdir().unwrap();
        let (db, id) = with_grabs_during_the_folder_delete(root.path(), |id| {
            format!("{INSERT_GRAB} VALUES ({id}, 'late', '[G] Late Grab - 02', '[2]', 'pending');")
        })
        .await;
        let (state, client) = state_with(&db);
        client.hold("old");
        client.hold("late");

        let answer = remove_series(State(state), AxumJson(form(id, true)))
            .await
            .expect("handler ok")
            .0;

        assert_eq!(answer["folder"], "removed", "{answer}");
        assert_eq!(client.deletes(), ["old", "late"]);
    }

    /// The same for "delete files only": what was grabbed meanwhile is still
    /// imported. A new release, the imported one again (`record_grab`), one
    /// whose client only answers now (`AheadGrab::sent`), and a pack that
    /// feeds another series too.
    #[tokio::test]
    async fn a_grab_made_while_only_the_files_are_deleted_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let (db, id) = with_grabs_during_the_folder_delete(root.path(), |id| {
            format!(
                "{INSERT_GRAB} VALUES ({id}, 'late', '[G] Late Grab - 02', '[2]', 'pending'); \
                 {INSERT_GRAB} VALUES ({id}, 'old', '[G] Late Grab - 01', '[1]', 'pending'); \
                 UPDATE grabbed_torrents SET state = 'pending' \
                  WHERE hash = 'old' AND state = 'imported'; \
                 UPDATE grabbed_torrents SET episode_numbers = '[3]' \
                  WHERE hash = 'sent' AND state = 'pending'; \
                 {INSERT_GRAB} VALUES ({id}, 'sent', '[G] Late Grab - 03', '[3]', 'pending'); \
                 {INSERT_GRAB} VALUES ({id}, 'pack', '[G] Late Grab + Other', '[4]', 'pending'); \
                 INSERT INTO grabbed_torrent_series (grab_id, series_id) \
                  SELECT g.id, s.id FROM grabbed_torrents g, series s \
                   WHERE g.hash = 'pack' AND s.title = 'Other Show';"
            )
        })
        .await;
        seed_series(&db, 2132, "Other Show").await;
        seed_grabbed_torrent(&db, id, "sent", "[G] Late Grab - 03", &[3]).await;
        let gone = seed_grabbed_torrent(&db, id, "gone", "[G] Late Grab - 05", &[5]).await;
        let (state, client) = state_with(&db);
        client.hold("old");
        client.hold("gone");

        let request = super::super::bulk::BulkDeleteRequest {
            series_ids: vec![id],
            delete_files: true,
            remove_series: false,
            add_exclusion: false,
        };
        let _ = super::super::bulk::bulk_delete(State(state), AxumJson(request)).await;

        assert!(!root.path().join("Late Grab").exists());
        assert_eq!(client.deletes().len(), 2, "{:?}", client.deletes());
        let live: Vec<(String, String)> = sqlx::query_as(
            "SELECT hash, episode_numbers FROM grabbed_torrents \
             WHERE series_id = ? AND state = 'pending' ORDER BY hash",
        )
        .bind(id)
        .fetch_all(&db)
        .await
        .unwrap();
        let grabbed = |hash: &str, episodes: &str| (hash.to_string(), episodes.to_string());
        assert_eq!(
            live,
            [
                grabbed("late", "[2]"),
                grabbed("old", "[1]"),
                grabbed("pack", "[4]"),
                grabbed("sent", "[3]"),
            ]
        );
        let gone = grabbed_torrents::get_by_id(&db, gone).await.unwrap();
        assert_eq!(gone.unwrap().state, "removed");
    }

    /// A picker open for the series (a paused preview torrent and its
    /// `pending_grabs` row) is closed by the removal.
    #[tokio::test]
    async fn removing_a_series_closes_its_open_file_picker() {
        for delete_files in [true, false] {
            let db = in_memory_pool().await;
            let series_id = seed_series(&db, 2131, "Picker Open").await;
            let other = seed_series(&db, 2132, "Other Show").await;
            let (state, client) = state_with(&db);
            let ours = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let present = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            let theirs = "cccccccccccccccccccccccccccccccccccccccc";
            for hash in [ours, present, theirs] {
                client.add_torrent("magnet:", hash).await.unwrap();
            }
            pending_grabs::create(
                &db,
                "p-ours",
                ours,
                "qbittorrent",
                None,
                Some(series_id),
                "{}",
                true,
                None,
            )
            .await
            .unwrap();
            // Already in the client when the preview opened: not the
            // preview's to delete.
            pending_grabs::create(
                &db,
                "p-present",
                present,
                "qbittorrent",
                None,
                Some(series_id),
                "{}",
                false,
                None,
            )
            .await
            .unwrap();
            pending_grabs::create(
                &db,
                "p-theirs",
                theirs,
                "qbittorrent",
                None,
                Some(other),
                "{}",
                true,
                None,
            )
            .await
            .unwrap();

            let _ = remove_series(State(state), AxumJson(form(series_id, delete_files)))
                .await
                .expect("handler ok");

            assert!(pending_grabs::get(&db, "p-ours").await.unwrap().is_none());
            assert!(
                pending_grabs::get(&db, "p-present")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(pending_grabs::get(&db, "p-theirs").await.unwrap().is_some());
            assert!(
                !client.holds(ours),
                "the preview's torrent was left paused in the client"
            );
            assert!(
                client.holds(present),
                "a torrent the preview did not add was deleted"
            );
            assert!(client.holds(theirs), "another series' preview was deleted");
        }
    }
}

/// A folder that holds more than the series being deleted.
#[cfg(test)]
mod shared_folder_tests {
    use super::super::bulk::{BulkDeleteRequest, BulkOutcome, bulk_delete};
    use super::super::crud::remove_series;
    use super::super::pages::series_detail;
    use super::super::{RemoveSeriesForm, SeriesIdKind};
    use crate::models::config::{Config, get_config, get_library_root_seen, save_config};
    use crate::models::{episode_tags, metadata_cache};
    use crate::services::anibridge;
    use crate::services::library_root::media_root_is_there;
    use crate::services::notifications::NotificationEvent;
    use crate::test_support::{
        build_test_app_state, in_memory_pool, record_notifications, seed_series,
    };
    use axum::Json;
    use axum::extract::{Path as UrlPath, Query, State};
    use sqlx::SqlitePool;
    use std::path::Path;

    const SHOW: &str = "Mob Psycho 100";
    const OWN: [&str; 2] = [
        "Season 1/[Judas] Mob Psycho 100 - S01E05.mkv",
        "Season 1/[Judas] Mob Psycho 100 - S01E09.mkv",
    ];
    const SECOND_SEASON: [&str; 2] = [
        "Season 2/[Judas] Mob Psycho 100 - S02E03.mkv",
        "Season 2/[Judas] Mob Psycho 100 - S02E06.mkv",
    ];
    const OVA: &str = "Specials/[Judas] Mob Psycho 100 - OVA.mkv";

    struct Library {
        root: tempfile::TempDir,
        db: SqlitePool,
        id: i64,
    }

    impl Library {
        /// The first season in the library, over a show folder holding
        /// `files`.
        async fn with(files: &[&str], bin: bool) -> Self {
            let root = tempfile::tempdir().unwrap();
            let db = in_memory_pool().await;
            let id = seed_series(&db, 21507, SHOW).await;
            sqlx::query("UPDATE series SET episodes = 12, status = 'FINISHED' WHERE id = ?")
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            let library = Self { root, db, id };
            std::fs::create_dir_all(library.show()).unwrap();
            for file in files {
                library.put(file);
            }
            let bin = if bin {
                library.root.path().join("bin").display().to_string()
            } else {
                String::new()
            };
            let cfg = Config {
                media_root: library.media().display().to_string(),
                recycle_bin_path: bin,
                ..Default::default()
            };
            save_config(&library.db, &cfg).await.unwrap();
            library
        }

        fn media(&self) -> std::path::PathBuf {
            self.root.path().join("media")
        }

        fn show(&self) -> std::path::PathBuf {
            self.media().join(SHOW)
        }

        fn put(&self, file: &str) {
            let path = self.show().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, vec![0; 1024]).unwrap();
        }

        /// Every file and folder left in the show's folder.
        fn left(&self) -> Vec<String> {
            fn walk(dir: &Path, root: &Path, out: &mut Vec<String>) {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    return;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    out.push(path.strip_prefix(root).unwrap().display().to_string());
                    if entry.file_type().unwrap().is_dir() {
                        walk(&path, root, out);
                    }
                }
            }
            let mut out = Vec::new();
            walk(&self.show(), &self.show(), &mut out);
            out.sort();
            out
        }

        async fn remove(&self) -> serde_json::Value {
            let form = RemoveSeriesForm {
                id: self.id,
                delete_files: Some(true),
                add_exclusion: None,
            };
            let state = build_test_app_state(self.db.clone(), None);
            remove_series(State(state), Json(form)).await.unwrap().0
        }

        async fn bulk_delete(&self, remove_series: bool) -> BulkOutcome {
            let request = BulkDeleteRequest {
                series_ids: vec![self.id],
                delete_files: true,
                remove_series,
                add_exclusion: false,
            };
            let state = build_test_app_state(self.db.clone(), None);
            bulk_delete(State(state), Json(request)).await.0
        }

        /// The remove dialog's lines on what happens to the folder.
        async fn dialog(&self) -> String {
            let detail = super::super::pages::tests::empty_anime_detail(21507, SHOW, Some(12));
            metadata_cache::upsert(&self.db, self.id, 21507, None, &detail)
                .await
                .unwrap();
            let state = build_test_app_state(self.db.clone(), None);
            let page = series_detail(
                State(state),
                UrlPath(self.id),
                Query(SeriesIdKind::default()),
            )
            .await
            .0;
            let list = page
                .split("remove-series-consequences\">")
                .nth(1)
                .and_then(|rest| rest.split("Every torrent").next())
                .expect("the dialog's list");
            let mut text = String::new();
            let mut in_tag = false;
            for c in list.chars() {
                match c {
                    '<' => in_tag = true,
                    '>' => in_tag = false,
                    c if !in_tag => text.push(c),
                    _ => {}
                }
            }
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    }

    fn all_seasons() -> Vec<&'static str> {
        let mut files = OWN.to_vec();
        files.extend(SECOND_SEASON);
        files.push(OVA);
        files
    }

    const THE_REST: [&str; 6] = [
        "Season 2",
        SECOND_SEASON[0],
        SECOND_SEASON[1],
        "Specials",
        OVA,
        "tvshow.nfo",
    ];

    #[tokio::test]
    async fn removing_one_season_leaves_the_others_in_the_folder() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        for season_known in [true, false] {
            for bin in [false, true] {
                anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
                let library = Library::with(&all_seasons(), bin).await;
                library.put("Season 1/[Judas] Mob Psycho 100 - S01E05.en.srt");
                library.put("tvshow.nfo");
                sqlx::query("UPDATE series SET cumulative_offset_known = ? WHERE id = ?")
                    .bind(season_known)
                    .bind(library.id)
                    .execute(&library.db)
                    .await
                    .unwrap();

                let dialog = library.dialog().await;
                let how = if bin {
                    "will move to the recycle bin"
                } else {
                    "will be deleted from disk"
                };
                assert_eq!(
                    dialog,
                    format!(
                        "Its 2 episode files (2 KiB) {how}. The series folder stays: \
                         3 other videos in it may belong to another season or show."
                    )
                );

                let answer = library.remove().await;
                assert_eq!(library.left(), THE_REST, "known={season_known} bin={bin}");
                assert_eq!(answer["folder"], "kept", "{answer}");
                assert_eq!(
                    answer["folder_detail"],
                    "3 other videos in it may belong to another season or show"
                );
                if bin {
                    let bin = library.root.path().join("bin");
                    let entries = crate::services::recycle::list_entries(bin.to_str().unwrap())
                        .await
                        .unwrap();
                    let mut files: Vec<String> =
                        entries.into_iter().flat_map(|e| e.manifest.files).collect();
                    files.sort();
                    assert_eq!(
                        files,
                        [
                            "[Judas] Mob Psycho 100 - S01E05.en.srt",
                            "[Judas] Mob Psycho 100 - S01E05.mkv",
                            "[Judas] Mob Psycho 100 - S01E09.mkv",
                        ]
                    );
                }
            }
        }
        anibridge::clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_folder_of_one_season_goes_whole_and_the_dialog_counts_all_of_it() {
        let library = Library::with(&[OWN[0], OWN[1], OVA], false).await;
        assert_eq!(
            library.dialog().await,
            "The series folder and its 2 episode files and 1 other video (3 KiB) \
             will be deleted from disk."
        );
        assert_eq!(library.remove().await["folder"], "removed");
        assert!(!library.show().exists());
    }

    /// One event for the series, whether or not the series itself goes. A
    /// delete that took nothing sends none.
    #[tokio::test]
    async fn deleting_a_series_files_is_told_once() {
        let deleted = |event: &NotificationEvent| match event {
            NotificationEvent::Deleted {
                series_id,
                series_title,
                episode_number: None,
                path,
                change,
            } => {
                assert!(change.anilist_id > 0 && change.file_gone);
                assert_eq!(change.titles[0], SHOW);
                (*series_id, series_title.clone(), path.clone())
            }
            other => panic!("not a series delete: {other:?}"),
        };
        for remove_series in [true, false] {
            let library = Library::with(&[OWN[0], OWN[1]], false).await;
            let state = build_test_app_state(library.db.clone(), None);
            let events = record_notifications(&state).await;
            let request = || BulkDeleteRequest {
                series_ids: vec![library.id],
                delete_files: true,
                remove_series,
                add_exclusion: false,
            };
            let _ = bulk_delete(State(state.clone()), Json(request())).await;
            assert!(!library.show().exists());
            // The folder is gone, so there is nothing left to delete.
            let _ = bulk_delete(State(state), Json(request())).await;
            let sent: Vec<_> = events.wait_for(1).await.iter().map(deleted).collect();
            let folder = library.show().display().to_string();
            assert_eq!(sent, [(library.id, SHOW.to_string(), folder)]);
        }
    }

    /// An unrelated show's episodes in the folder, one of them numbered
    /// like the series' own and one that is its only copy of the number.
    #[tokio::test]
    async fn another_show_s_files_stay_when_the_series_is_removed() {
        let strangers = [
            "Season 1/JoJo's Bizarre Adventure - S01E07.mkv",
            "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 05 [720p].mkv",
        ];
        for bin in [false, true] {
            for bulk in [false, true] {
                let files: Vec<&str> = OWN.iter().chain(&strangers).copied().collect();
                let library = Library::with(&files, bin).await;
                let how = if bin {
                    "will move to the recycle bin"
                } else {
                    "will be deleted from disk"
                };
                assert_eq!(
                    library.dialog().await,
                    format!(
                        "Its 2 episode files (2 KiB) {how}. The series folder stays: \
                         2 other videos in it may belong to another season or show."
                    )
                );
                if bulk {
                    library.bulk_delete(true).await;
                } else {
                    library.remove().await;
                }
                assert_eq!(library.left(), ["Season 1", strangers[0], strangers[1]]);
            }
        }
    }

    #[tokio::test]
    async fn the_dialog_for_an_empty_or_missing_folder() {
        let library = Library::with(&[], false).await;
        let expected = "The series folder will be deleted from disk.";
        assert_eq!(library.dialog().await, expected);
        std::fs::remove_dir(library.show()).unwrap();
        assert_eq!(library.dialog().await, expected);
    }

    #[tokio::test]
    async fn bulk_delete_leaves_the_other_seasons_too() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        for remove in [true, false] {
            let library = Library::with(&all_seasons(), false).await;
            library.put("tvshow.nfo");
            let unknown = crate::services::source::ClassificationResult::unknown();
            episode_tags::record_grab(&library.db, library.id, 5, &unknown, "x", "", 1, false)
                .await
                .unwrap();
            episode_tags::mark_completed(&library.db, library.id, &[5])
                .await
                .unwrap();

            let outcome = library.bulk_delete(remove).await;
            assert_eq!(library.left(), THE_REST, "remove={remove}");
            if remove {
                // Nothing in the library points at them any more, so say so.
                assert!(outcome.failed[0].removed, "{outcome:?}");
                assert_eq!(
                    outcome.failed[0].reason,
                    "series folder kept: 3 other videos in it may belong to another season or show"
                );
            } else {
                assert_eq!(outcome.succeeded, [library.id], "{outcome:?}");
                let tags = episode_tags::get_for_series(&library.db, library.id)
                    .await
                    .unwrap();
                assert!(tags.is_empty(), "{:?}", tags.keys());
            }
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// TVDB's first season of SPY x FAMILY is two entries of 12 and 13
    /// episodes, and only the first is being removed.
    #[tokio::test]
    async fn removing_the_first_cour_leaves_the_second_in_the_season_folder() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (21507, 405920, 1, 1, 12),
            (142838, 405920, 1, 13, 25),
        ])
        .await;
        let season: Vec<String> = (1..=25)
            .map(|e| format!("Season 1/Mob Psycho 100 - S01E{e:02}.mkv"))
            .collect();
        let files: Vec<&str> = season.iter().map(String::as_str).collect();
        let library = Library::with(&files, false).await;
        assert_eq!(
            library.dialog().await,
            "Its 12 episode files (12 KiB) will be deleted from disk. The series folder stays: \
             13 other videos in it may belong to another season or show."
        );
        assert_eq!(library.remove().await["folder"], "kept");
        assert_eq!(library.left(), [&["Season 1"], &files[12..]].concat());
        anibridge::clear_cache_for_tests().await;
    }

    /// TVDB's first season of SPY x FAMILY is two entries, whose files can
    /// have one name: Ryokan numbers the second from 1. Once its import is
    /// gone, a file of that name is the first entry's, unless it has the
    /// import's very size.
    #[tokio::test]
    async fn a_file_that_took_a_deleted_imports_name_outlives_the_series() {
        const IMPORT: &str = "Season 1/S01E05.mkv";
        const LATER: &str = "Season 1/S01E14.mkv";
        let release = "[G] SPY x FAMILY Part 2 - 05 (1080p)";
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (140960, 405920, 1, 1, 12),
            (142838, 405920, 1, 13, 25),
        ])
        .await;
        for (deleted, size, taken) in [
            (false, 900, true),
            (true, 900, false),
            (true, 1024, true),
            (false, 1024, true),
        ] {
            let library = Library::with(&[IMPORT, LATER], false).await;
            sqlx::query(
                "UPDATE series SET anilist_id = 142838, title = 'SPY×FAMILY Part 2', \
                 title_romaji = 'SPY×FAMILY Part 2', title_english = 'SPY x FAMILY Cour 2', \
                 format = 'TV', episodes = 13, cumulative_prior_episodes = 12, \
                 cumulative_offset_known = 1 WHERE id = ?",
            )
            .bind(library.id)
            .execute(&library.db)
            .await
            .unwrap();
            let landed = episode_tags::LandedFile {
                release_title: release,
                release_group: "G",
                quality_tag: "WEBDL-1080p",
                file_name: "S01E05.mkv",
                size_bytes: size,
                is_batch: false,
            };
            episode_tags::complete_grab_history(&library.db, library.id, 5, &landed)
                .await
                .unwrap();
            if deleted {
                episode_tags::mark_file_history_removed(&library.db, library.id, 5)
                    .await
                    .unwrap();
            }
            library.remove().await;
            let left: &[&str] = if taken { &[] } else { &["Season 1", IMPORT] };
            assert_eq!(library.left(), left, "deleted: {deleted}, size: {size}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// Both seasons in one folder, and only the second in the library. An
    /// older version's grab of it left no history, so the scan files the first
    /// season's episode 5 under that release, and another show's 7. What the
    /// import itself recorded goes, under the first season's numbers too.
    #[tokio::test]
    async fn a_row_the_scan_wrote_does_not_make_the_first_season_the_series_own() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        for since in [
            Since::Nothing,
            Since::FilesDeleted,
            Since::PackShared,
            Since::PackSharedAndFilesDeleted,
            Since::GrabbedForAnother,
            Since::GrabbedUnderAnotherTitle,
            Since::Unblocked,
        ] {
            remove_the_second_season_after_a_scan(since).await;
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// What became of the grab whose release the scan's rows name.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Since {
        Nothing,
        /// Its files were deleted once and are back: `removed`.
        FilesDeleted,
        /// It feeds another series, and goes to that one with the removal.
        PackShared,
        /// It went to the other series before.
        PackSharedAndFilesDeleted,
        /// The torrent was grabbed again, for another series.
        GrabbedForAnother,
        /// The torrent was grabbed again, from an indexer that names it
        /// otherwise.
        GrabbedUnderAnotherTitle,
        /// It failed, and its blocklist entry was removed.
        Unblocked,
    }

    async fn remove_the_second_season_after_a_scan(since: Since) {
        anibridge::seed_tvdb_placements_for_tests(&[
            (21507, 307375, 1, Some(0)),
            (101338, 307375, 2, Some(0)),
        ])
        .await;
        let imported = "Season 1/Mob Psycho 100 II - S01E10.mkv";
        let stranger = "Season 1/Amagi Brilliant Park - S01E07.mkv";
        let mut files = [OWN, SECOND_SEASON].concat();
        files.extend([stranger, imported]);
        let library = Library::with(&files, false).await;
        sqlx::query(
            "UPDATE series SET anilist_id = 101338, title = 'Mob Psycho 100 II', \
             title_romaji = 'Mob Psycho 100 II', title_english = 'Mob Psycho 100 II', \
             format = 'TV', episodes = 13, cumulative_offset_known = 1 WHERE id = ?",
        )
        .bind(library.id)
        .execute(&library.db)
        .await
        .unwrap();
        let pack = "[Judas] Mob Psycho 100 (Season 2) [BD 1080p]";
        let all: Vec<i32> = (1..=13).collect();
        let grab =
            crate::test_support::seed_grabbed_torrent(&library.db, library.id, "b", pack, &all)
                .await;
        crate::test_support::mark_imported(&library.db, grab)
            .await
            .unwrap();
        // Episode 10 as the import records it. The grab did not know the
        // group, as for a pack that also holds another series.
        let unknown = crate::services::source::ClassificationResult::unknown();
        episode_tags::record_grab(&library.db, library.id, 10, &unknown, pack, "", 1, true)
            .await
            .unwrap();
        let landed = episode_tags::LandedFile {
            release_title: pack,
            release_group: "Judas",
            quality_tag: "BD-1080p",
            file_name: "Mob Psycho 100 II - S01E10.mkv",
            size_bytes: 1024,
            is_batch: true,
        };
        episode_tags::complete_grab_history(&library.db, library.id, 10, &landed)
            .await
            .unwrap();

        let state = build_test_app_state(library.db.clone(), None);
        crate::services::post_processing::scan_library_for_unclassified(&state).await;
        let written: Vec<(i32, String)> = sqlx::query_as(
            "SELECT episode_number, release_title FROM episode_grab_history \
             WHERE series_id = ? AND release_group = '' ORDER BY episode_number",
        )
        .bind(library.id)
        .fetch_all(&library.db)
        .await
        .unwrap();
        for episode in [5, 7, 9] {
            assert!(
                written.contains(&(episode, pack.to_string())),
                "the scan wrote no row for episode {episode}: {written:?}"
            );
        }
        let not_its_own = ["Season 1", stranger, OWN[0], OWN[1]];
        use crate::models::grabbed_torrents;
        let other = seed_series(&library.db, 101339, "Other Show").await;
        match since {
            Since::Nothing | Since::FilesDeleted => {}
            Since::PackShared | Since::PackSharedAndFilesDeleted => {
                let route = grabbed_torrents::GrabSeriesRoute {
                    grab_id: grab,
                    series_id: other,
                    file_indices: vec![20],
                    episode_numbers: vec![1],
                    matched_subtitle: String::new(),
                    episode_offset: 0,
                };
                grabbed_torrents::record_grab_series_routes(&library.db, &[route])
                    .await
                    .unwrap();
            }
            Since::GrabbedForAnother | Since::GrabbedUnderAnotherTitle => {
                let (title, series) = match since {
                    Since::GrabbedForAnother => (pack, other),
                    _ => ("Mob Psycho 100 S02 1080p BluRay", library.id),
                };
                let again =
                    grabbed_torrents::record_grab(&library.db, "b", title, series, &all, true);
                assert_eq!(again.await.unwrap(), Some(grab));
            }
            Since::Unblocked => {
                crate::test_support::mark_failed(&library.db, grab, "")
                    .await
                    .unwrap();
                grabbed_torrents::remove(&library.db, grab).await.unwrap();
            }
        }
        if matches!(
            since,
            Since::FilesDeleted | Since::PackSharedAndFilesDeleted
        ) {
            library.bulk_delete(false).await;
            assert_eq!(library.left(), not_its_own, "{since:?}");
            for file in SECOND_SEASON {
                library.put(file);
            }
        }

        let answer = library.remove().await;
        assert_eq!(answer["folder"], "kept", "{since:?}: {answer}");
        assert_eq!(library.left(), not_its_own, "{since:?}");
    }

    /// A season on a mount that dropped reads as an empty folder: the scan
    /// can't say the folder is the series' alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_that_cannot_be_read_whole_is_kept() {
        let library = Library::with(&OWN, false).await;
        std::os::unix::fs::symlink("/nowhere/at/all", library.show().join("Season 2")).unwrap();
        assert_eq!(
            library.dialog().await,
            "Its 2 episode files (2 KiB) will be deleted from disk. \
             The series folder stays: part of it could not be read."
        );
        assert_eq!(library.remove().await["folder"], "kept");
        assert_eq!(library.left(), ["Season 2"]);
    }

    /// One of the season's own files can't go: the episode that went loses
    /// its tag, though the second season's file has its number, the one
    /// still on disk keeps it, and the answer doesn't say that everything
    /// is still there.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_own_file_that_cannot_go_keeps_its_tag_and_the_rest_is_said_to_be_gone() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        let stuck = "Season 1/Disc 2/[Judas] Mob Psycho 100 - S01E09.mkv";
        let other = "Season 2/[Judas] Mob Psycho 100 - S02E05.mkv";
        let library = Library::with(&[OWN[0], stuck, other], false).await;
        sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
            .bind(library.id)
            .execute(&library.db)
            .await
            .unwrap();
        let locked = library.show().join(stuck);
        let Some(_locked) = crate::test_support::LockedFolders::new(&[locked.parent().unwrap()])
        else {
            return;
        };
        let unknown = crate::services::source::ClassificationResult::unknown();
        for episode in [5, 9] {
            episode_tags::record_grab(
                &library.db,
                library.id,
                episode,
                &unknown,
                "x",
                "",
                1,
                false,
            )
            .await
            .unwrap();
        }
        episode_tags::mark_completed(&library.db, library.id, &[5, 9])
            .await
            .unwrap();

        let outcome = library.bulk_delete(false).await;
        let reason = &outcome.failed[0].reason;
        assert!(
            reason.starts_with("part of the folder could not be deleted: 1 of 2 episode files"),
            "{reason}"
        );
        assert!(outcome.failed[0].files_deleted);
        assert!(!library.show().join(OWN[0]).exists());
        assert!(library.show().join(other).exists());
        let tags = episode_tags::get_for_series(&library.db, library.id)
            .await
            .unwrap();
        assert_eq!(tags.into_keys().collect::<Vec<_>>(), [9]);
        anibridge::clear_cache_for_tests().await;
    }

    /// A season kept as disc files is in containers the library doesn't
    /// list. It is no less somebody's.
    #[tokio::test]
    async fn a_season_in_another_container_keeps_the_folder() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        let mut seasons: Vec<String> = ["m2ts", "mov", "ogm", "mpg", "iso", "rmvb"]
            .iter()
            .map(|ext| format!("Season 2/[Judas] Mob Psycho 100 - S02E01.{ext}"))
            .collect();
        seasons.push("Season 2/BDMV/STREAM/00001.m2ts".to_string());
        seasons.push("Discs/Mob Psycho 100 S2.iso".to_string());
        for second in &seasons {
            let library = Library::with(&[OWN[0], OWN[1], second.as_str()], false).await;
            assert_eq!(
                library.dialog().await,
                "Its 2 episode files (2 KiB) will be deleted from disk. The series folder stays: \
                 1 other video in it may belong to another season or show.",
                "{second}"
            );
            assert_eq!(library.remove().await["folder"], "kept", "{second}");
            assert!(library.show().join(second).is_file(), "{second}");
            assert!(!library.show().join("Season 1").exists(), "{second}");
        }
        // The other way round: the second season goes, and the first is
        // the one on disc.
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 2, Some(0))]).await;
        let first = "Season 1/[Judas] Mob Psycho 100 - S01E05.m2ts";
        let library = Library::with(&[SECOND_SEASON[0], first], false).await;
        sqlx::query("UPDATE series SET title_romaji = 'Mob Psycho 100 II' WHERE id = ?")
            .bind(library.id)
            .execute(&library.db)
            .await
            .unwrap();
        assert_eq!(library.remove().await["folder"], "kept");
        assert_eq!(library.left(), ["Season 1", first]);
        anibridge::clear_cache_for_tests().await;
    }

    /// Every disc calls its files alike, so what says the season is the
    /// folder the disc was put in as it was released, or the image's name.
    #[tokio::test]
    async fn a_later_seasons_disc_in_its_release_folder_keeps_the_folder() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        for second in [
            "Season 2 [BDMV]/BDMV/STREAM/00001.m2ts",
            "Mob Psycho 100 S2/BDMV/STREAM/00001.m2ts",
            "Mob Psycho 100 Season 2/BDMV/STREAM/00001.m2ts",
            "[BDMV] Mob Psycho 100 II/BDMV/STREAM/00001.m2ts",
            "[BDMV][Mob Psycho 100 II][Vol.1-Vol.6 Fin]/Vol.1/BDMV/STREAM/00001.m2ts",
            "Mob Psycho 100 II/VIDEO_TS/VTS_01_1.VOB",
            "Mob Psycho 100 II Vol.1/BDMV/STREAM/00001.m2ts",
            "Mob Psycho 100 II/Season 01/BDMV/STREAM/00001.m2ts",
            "Mob Psycho 100 II/Mob Psycho 100 - NCOP.mkv",
            "Discs/Mob Psycho 100 II Vol.1.iso",
            "Season 1/Mob Psycho 100 II Vol.1.iso",
            "Mob.Psycho.100.S02D01.COMPLETE.BLURAY/BDMV/STREAM/00001.m2ts",
            "S2D1/VIDEO_TS/VTS_01_1.VOB",
            "MOB_PSYCHO_100_II_D1/VIDEO_TS/VTS_01_1.VOB",
            "Discs/S2D1.iso",
            "Discs/MOB_PSYCHO_100_II_D1.iso",
            // A box of the first season and the second.
            "Mob Psycho 100 S1+S2 [BDMV]/BDMV/STREAM/00001.m2ts",
            "Mob Psycho 100 S01+02 [BDMV]/Disc 4/BDMV/STREAM/00001.m2ts",
            "Season 1 & 2 [BDMV]/BDMV/STREAM/00001.m2ts",
            "Mob Psycho 100 S1+S2.iso",
            // Two names on the way that disagree.
            "Mob Psycho 100 & Mob Psycho 100 II [BDMV]/Season 1/BDMV/STREAM/00001.m2ts",
        ] {
            let library = Library::with(&[OWN[0], OWN[1], second], false).await;
            assert_eq!(
                library.dialog().await,
                "Its 2 episode files (2 KiB) will be deleted from disk. The series folder stays: \
                 1 other video in it may belong to another season or show.",
                "{second}"
            );
            assert_eq!(library.remove().await["folder"], "kept", "{second}");
            assert!(library.show().join(second).is_file(), "{second}");
            assert!(!library.show().join(OWN[0]).exists(), "{second}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// The second season with a disc of its own in such a folder. Its
    /// episodes are tagged `S01` as Ryokan names them, and the show's name
    /// tells them from the first season's.
    #[tokio::test]
    async fn a_later_seasons_own_disc_goes_with_it() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 2, Some(0))]).await;
        let disc = "[BDMV] Mob Psycho 100 II/BDMV/STREAM/00001.m2ts";
        let own = "Season 01/Mob Psycho 100 II - S01E03.mkv";
        for (files, folder) in [
            (vec![own, disc], "removed"),
            (vec![own, disc, OWN[0]], "kept"),
            (
                vec![disc, "Mob Psycho 100 S1 [BDMV]/BDMV/STREAM/00001.m2ts"],
                "kept",
            ),
        ] {
            let library = Library::with(&files, false).await;
            sqlx::query("UPDATE series SET title_romaji = 'Mob Psycho 100 II' WHERE id = ?")
                .bind(library.id)
                .execute(&library.db)
                .await
                .unwrap();
            assert_eq!(library.remove().await["folder"], folder, "{files:?}");
            assert!(!library.show().join(own).exists(), "{files:?}");
            if folder == "kept" {
                assert!(library.show().join(files.last().unwrap()).is_file());
            }
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// What is, or may be, the first season's or another entry's beside the
    /// second season stays when that goes.
    #[tokio::test]
    async fn a_later_season_leaves_what_may_be_anothers() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 2, Some(0))]).await;
        let own = "Season 01/Mob Psycho 100 II - S01E03.mkv";
        let own_disc = "Mob.Psycho.100.S02D01.COMPLETE.BLURAY/BDMV/STREAM/00001.m2ts";
        for (others, folder) in [
            (vec![own_disc], "removed"),
            // A folder in the box that names the first season.
            (
                vec!["Mob Psycho 100 & Mob Psycho 100 II [BDMV]/Season 1/BDMV/STREAM/00001.m2ts"],
                "kept",
            ),
            (
                vec!["Season 2/Mob Psycho 100 S1 [BDMV]/BDMV/STREAM/00001.m2ts"],
                "kept",
            ),
            (
                vec!["Mob Psycho 100 S1+S2 [BDMV]/BDMV/STREAM/00001.m2ts"],
                "kept",
            ),
            // A loose file is no word on the disc it lies beside.
            (
                vec![
                    "Mob Psycho 100 S1 [BDMV]/Mob Psycho 100 II - PV.mkv",
                    "Mob Psycho 100 S1 [BDMV]/VIDEO_TS/VTS_01_1.VOB",
                    own_disc,
                ],
                "kept",
            ),
            // The OVA is an entry of its own.
            (
                vec![
                    "Season 01/Mob Psycho 100 II - The First Spirits and Such Company Trip - S01E01.mkv",
                    own_disc,
                ],
                "kept",
            ),
        ] {
            let files = [&[own, SECOND_SEASON[0]], &others[..]].concat();
            let library = Library::with(&files, false).await;
            sqlx::query("UPDATE series SET title_romaji = 'Mob Psycho 100 II' WHERE id = ?")
                .bind(library.id)
                .execute(&library.db)
                .await
                .unwrap();
            assert_eq!(library.remove().await["folder"], folder, "{others:?}");
            assert!(!library.show().join(own).exists(), "{others:?}");
            for other in &others {
                assert_eq!(
                    library.show().join(other).is_file(),
                    folder == "kept",
                    "{other}"
                );
            }
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// The disc files and extras of the series itself number discs,
    /// volumes and titles, not seasons: a folder that is the series' alone
    /// still goes whole.
    #[tokio::test]
    async fn a_series_own_discs_and_extras_go_with_its_folder() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        for own in [
            "BDMV/STREAM/00002.m2ts",
            "Disc 2/BDMV/STREAM/00120.m2ts",
            "Season 1/BDMV/STREAM/00003.m2ts",
            "Disc 2/VIDEO_TS/VTS_02_1.VOB",
            "Mob Psycho 100 Vol.2.iso",
            "Mob Psycho 100 Disc 2.iso",
            "Mob Psycho 100/BDMV/STREAM/00002.m2ts",
            "[BDMV] Mob Psycho 100 Vol.2/BDMV/STREAM/00002.m2ts",
            "[BDMV][Mob Psycho 100][Vol.1-Vol.6 Fin]/Vol.2/BDMV/STREAM/00002.m2ts",
            "Mob Psycho 100 Volume II/BDMV/STREAM/00002.m2ts",
            "Mob Psycho 100 Season 1 [BDMV]/Disc 2/BDMV/STREAM/00002.m2ts",
            "Mob Psycho 100 [BD-BOX 2]/BDMV/STREAM/00002.m2ts",
            "Mob.Psycho.100.S01D02.COMPLETE.BLURAY/BDMV/STREAM/00002.m2ts",
            "MOB_PSYCHO_100_D2/VIDEO_TS/VTS_02_1.VOB",
            "Discs/S1D2.iso",
            "Mob Psycho 100 S01 + 2 OVAs [BDMV]/BDMV/STREAM/00002.m2ts",
            "Mob Psycho 100 (2016)/Disc II/VIDEO_TS/VTS_02_1.VOB",
            "[Moozzi2] Mob Psycho 100 [ BD-BOX 2 ].iso",
            "Season 1/[Judas] Mob Psycho 100 - S01E12.m2ts",
            "Season 1/[Judas] Mob Psycho 100 - NCOP.mkv",
            "Mob Psycho 100 - 05.ogm",
            "Extras/Mob Psycho 100 - PV2.mov",
            "Specials/Mob Psycho 100 - S00E02.m2ts",
        ] {
            let library = Library::with(&[OWN[0], OWN[1], own], false).await;
            assert_eq!(
                library.dialog().await,
                "The series folder and its 2 episode files and 1 other video (3 KiB) \
                 will be deleted from disk.",
                "{own}"
            );
            assert_eq!(library.remove().await["folder"], "removed", "{own}");
            assert!(!library.show().exists(), "{own}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// A later part's season folder, its episodes counted on from the part
    /// before: the opening beside them is no more another season's than
    /// they are.
    #[tokio::test]
    async fn a_split_seasons_extras_go_with_its_episodes() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        let library = Library::with(
            &[
                "Season 06/Mob Psycho 100 - S06E08.mkv",
                "Season 06/Mob Psycho 100 - NCOP.mkv",
            ],
            false,
        )
        .await;
        sqlx::query(
            "UPDATE series SET cumulative_prior_episodes = 1, \
             cumulative_offset_source = 'split', cumulative_offset_season = 6 WHERE id = ?",
        )
        .bind(library.id)
        .execute(&library.db)
        .await
        .unwrap();
        assert_eq!(library.remove().await["folder"], "removed");
        anibridge::clear_cache_for_tests().await;
    }

    async fn tag(library: &Library, episodes: &[i32]) {
        let unknown = crate::services::source::ClassificationResult::unknown();
        for &episode in episodes {
            episode_tags::record_grab(
                &library.db,
                library.id,
                episode,
                &unknown,
                "x",
                "",
                1,
                false,
            )
            .await
            .unwrap();
        }
        episode_tags::mark_completed(&library.db, library.id, episodes)
            .await
            .unwrap();
    }

    async fn tagged(library: &Library) -> Vec<i32> {
        let tags = episode_tags::get_for_series(&library.db, library.id)
            .await
            .unwrap();
        let mut tagged: Vec<i32> = tags.into_keys().collect();
        tagged.sort();
        tagged
    }

    /// The empty folder an unmounted share leaves holds none of the series'
    /// files, and that is no delete: they are still on the share.
    #[tokio::test]
    async fn a_delete_while_the_library_is_not_mounted_is_a_failure() {
        let library = Library::with(&OWN, false).await;
        tag(&library, &[5, 9]).await;
        for episode in [5, 9] {
            episode_tags::mark_grab_history_completed(
                &library.db,
                library.id,
                episode,
                OWN[0],
                1024,
            )
            .await
            .unwrap();
        }
        let away = library.root.path().join("nas");
        std::fs::rename(library.media(), &away).unwrap();
        std::fs::create_dir(library.media()).unwrap();

        let outcome = library.bulk_delete(false).await;

        assert!(outcome.succeeded.is_empty(), "{outcome:?}");
        let failed = &outcome.failed[0];
        assert!(
            failed.reason.contains("Check that the library is mounted"),
            "{failed:?}"
        );
        assert!(!failed.files_deleted && !failed.removed);
        assert_eq!(tagged(&library).await, [5, 9]);

        std::fs::remove_dir(library.media()).unwrap();
        std::fs::rename(&away, library.media()).unwrap();
        assert_eq!(library.bulk_delete(false).await.failed.len(), 0);
        assert!(tagged(&library).await.is_empty());
        assert!(!library.show().join(OWN[0]).exists());
    }

    /// A backup made while the share was away leaves its folder in the mount
    /// point. Removing any series must not take that for the library.
    #[tokio::test]
    async fn a_removal_does_not_take_a_mount_point_with_backups_for_the_library() {
        let mut library = Library::with(&OWN, false).await;
        tag(&library, &[5]).await;
        episode_tags::mark_grab_history_completed(&library.db, library.id, 5, OWN[0], 1024)
            .await
            .unwrap();
        let backups = library.media().join("backups");
        let mut cfg = get_config(&library.db).await.unwrap().unwrap();
        cfg.backup_directory = backups.display().to_string();
        save_config(&library.db, &cfg).await.unwrap();
        std::fs::rename(library.media(), library.root.path().join("nas")).unwrap();
        std::fs::create_dir_all(&backups).unwrap();

        library.id = seed_series(&library.db, 108632, "Re:Zero").await;
        let answer = library.remove().await;

        assert_eq!(answer["folder"], "error", "{answer}");
        assert_eq!(get_library_root_seen(&library.db).await, None);
        assert!(!media_root_is_there(&library.db, &cfg).await);
    }

    /// "Season 3 Part 2" over a folder with the whole third season: none of
    /// the files can be told to be this part's, so none goes and the
    /// answer can't be that they did.
    #[tokio::test]
    async fn a_files_only_delete_that_finds_no_own_file_is_a_failure() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 3, Some(12))]).await;
        let files: Vec<String> = (13..=22)
            .map(|n| format!("Season 03/Attack on Titan - S03E{n}.mkv"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let library = Library::with(&files, false).await;
        sqlx::query(
            "UPDATE series SET title_english = 'Attack on Titan Season 3 Part 2' WHERE id = ?",
        )
        .bind(library.id)
        .execute(&library.db)
        .await
        .unwrap();
        tag(&library, &[1, 2, 10]).await;

        let outcome = library.bulk_delete(false).await;

        assert!(outcome.succeeded.is_empty(), "{outcome:?}");
        let failed = &outcome.failed[0];
        assert_eq!(
            failed.reason,
            "nothing was deleted from the series folder: \
             10 other videos in it may belong to another season or show"
        );
        assert!(!failed.files_deleted && !failed.removed);
        assert_eq!(tagged(&library).await, [1, 2, 10]);
        for file in files {
            assert!(library.show().join(file).is_file(), "{file}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// A media server's trickplay images and the season's own nfo and
    /// poster are nothing without the episodes.
    #[tokio::test]
    async fn what_is_left_of_an_emptied_season_folder_goes_too() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        let tiles = "Season 1/[Judas] Mob Psycho 100 - S01E05.trickplay/320 - 10x10/0.jpg";
        let leftovers = [
            "Season 1/season.nfo",
            "Season 1/folder.jpg",
            "Season 1/season01-poster.jpg",
            tiles,
        ];
        for (bin, extra) in [
            (false, None),
            (true, None),
            (true, Some("Season 1/notes.txt")),
            (false, Some("Season 1/cover art/scan 01.png")),
        ] {
            let library = Library::with(&all_seasons(), bin).await;
            library.put("tvshow.nfo");
            for file in leftovers.iter().chain(&extra) {
                library.put(file);
            }

            assert_eq!(library.remove().await["folder"], "kept");

            if let Some(extra) = extra {
                for file in leftovers.iter().chain([&extra]) {
                    assert!(library.show().join(file).is_file(), "{extra}: {file}");
                }
                assert!(!library.show().join(OWN[0]).exists());
                continue;
            }
            assert_eq!(library.left(), THE_REST, "bin={bin}");
            if bin {
                let bin = library.root.path().join("bin");
                let entries = crate::services::recycle::list_entries(bin.to_str().unwrap())
                    .await
                    .unwrap();
                assert_eq!(entries.len(), 3);
                assert!(
                    entries.iter().any(|e| e.dir.join(tiles).is_file()),
                    "the images can be restored"
                );
            }
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// The images a root-run media server made can't be moved out of the
    /// season folder, but go with it.
    #[cfg(unix)]
    #[tokio::test]
    async fn another_users_trickplay_folder_goes_into_the_bin_with_its_season() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(21507, 307375, 1, Some(0))]).await;
        let library = Library::with(&all_seasons(), true).await;
        library.put("tvshow.nfo");
        let tiles = "Season 1/[Judas] Mob Psycho 100 - S01E05.trickplay/0.jpg";
        library.put(tiles);
        let folder = library.show().join(tiles);
        let Some(locked) = crate::test_support::LockedFolders::new(&[folder.parent().unwrap()])
        else {
            return;
        };

        assert_eq!(library.remove().await["folder"], "kept");

        assert_eq!(library.left(), THE_REST);
        drop(locked);
        for entry in walk_files(&library.root.path().join("bin")) {
            use std::os::unix::fs::PermissionsExt;
            let dir = entry.parent().unwrap();
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755));
        }
        anibridge::clear_cache_for_tests().await;
    }

    fn walk_files(dir: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                out.extend(walk_files(&entry.path()));
            } else {
                out.push(entry.path());
            }
        }
        out
    }

    /// A state whose media server takes a second over a rescan, which the
    /// cleanup asks for between the files and the rows.
    async fn with_slow_media_server(db: &SqlitePool) -> (crate::AppState, wiremock::MockServer) {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};
        let server = MockServer::start().await;
        let slow = ResponseTemplate::new(204).set_delay(std::time::Duration::from_secs(1));
        Mock::given(any()).respond_with(slow).mount(&server).await;
        let state = build_test_app_state(db.clone(), None);
        *state.jellyfin.write().await = Some(crate::services::jellyfin::JellyfinClient::new(
            crate::services::jellyfin::MediaServerKind::Jellyfin,
            &server.uri(),
            "key",
        ));
        (state, server)
    }

    /// A reverse proxy's time limit: the connection closes, and the handler's
    /// future is dropped where it waits.
    async fn cut<T>(request: impl Future<Output = T>) {
        let limit = std::time::Duration::from_millis(500);
        let answer = tokio::time::timeout(limit, request).await;
        assert!(answer.is_err(), "cut before it answered");
        assert!(
            !crate::services::shutdown::global().in_progress().is_empty(),
            "a stop waits for what goes on"
        );
    }

    async fn eventually(db: &SqlitePool, sql: &'static str) -> bool {
        for _ in 0..200 {
            if sqlx::query_scalar::<_, bool>(sql)
                .fetch_one(db)
                .await
                .unwrap()
            {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_removal_whose_request_is_cut_is_still_carried_out() {
        let library = Library::with(&OWN, true).await;
        let (state, _server) = with_slow_media_server(&library.db).await;
        let form = RemoveSeriesForm {
            id: library.id,
            delete_files: Some(true),
            add_exclusion: Some(true),
        };

        cut(remove_series(State(state), Json(form))).await;

        assert!(
            eventually(&library.db, "SELECT COUNT(*) = 0 FROM series").await,
            "the series stays, and says every episode is there"
        );
        assert!(!library.show().exists());
        assert!(
            eventually(
                &library.db,
                "SELECT COUNT(*) = 1 FROM external_sync_exclusions"
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_bulk_delete_whose_request_is_cut_is_still_carried_out() {
        for remove in [true, false] {
            let library = Library::with(&OWN, true).await;
            tag(&library, &[5, 9]).await;
            let other = seed_series(&library.db, 101_347, "Kusuriya no Hitorigoto").await;
            let folder = library.media().join("Kusuriya no Hitorigoto");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("Kusuriya no Hitorigoto - S01E01.mkv"), b"1").unwrap();
            let (state, _server) = with_slow_media_server(&library.db).await;
            let request = BulkDeleteRequest {
                series_ids: vec![library.id, other],
                delete_files: true,
                remove_series: remove,
                add_exclusion: false,
            };

            cut(bulk_delete(State(state), Json(request))).await;

            let done = if remove {
                "SELECT COUNT(*) = 0 FROM series"
            } else {
                "SELECT COUNT(*) = 0 FROM episode_quality_tags"
            };
            assert!(eventually(&library.db, done).await, "remove={remove}");
            assert!(!library.show().exists());
            // The series after the one that was cut.
            for _ in 0..200 {
                if !folder.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(!folder.exists(), "remove={remove}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_in_season_is_never_emptied_at_its_own_place() {
        let library = Library::with(&SECOND_SEASON, false).await;
        let elsewhere = library.media().join("Elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let linked = elsewhere.join("Mob Psycho 100 - S01E01.mkv");
        std::fs::write(&linked, b"video").unwrap();
        std::os::unix::fs::symlink(&elsewhere, library.show().join("Season 1")).unwrap();

        let answer = library.remove().await;
        assert_eq!(answer["folder"], "error", "{answer}");
        assert!(linked.exists());
        assert!(library.show().join(SECOND_SEASON[0]).exists());
    }
}
