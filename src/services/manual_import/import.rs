//! The step of the manual-import wizard that changes the library.
//!
//! For a `Ready` [`ImportSession`], per matched series: create or reuse
//! the `series` row (`series::upsert`, as Add New does), place every
//! selected file in its season folder through `post_processing::do_file_op`
//! in the session's mode, retire a replaced file through the recycle bin,
//! then run `post_processing::scan_series_for_unclassified` for the classify,
//! tag and history writes, and `write_series_sidecars`.
//!
//! The cancel flag is checked between files, never inside a copy (which
//! would leave a partial file). One import runs at a time ([`IMPORT_LOCK`]):
//! two would race on folder names and the post-processing lock. A series'
//! files are placed under its folder gate (`library_import_into`), so no
//! download is imported into it meanwhile.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use futures_util::FutureExt;

use super::preview::{self, FileStatus, GroupKind, ProjectionContext};
use super::replace::{self, Replacement};
use super::{ImportSession, SeriesGroup, SessionStatus, session};
use crate::AppState;
use crate::models::{
    config, episode_tags, local_metadata, log::LogCategory, metadata_cache, series,
};
use crate::process_wide::ProcessWide;
use crate::services::jellyfin::MetadataFiles;
use crate::services::monitoring as monitoring_service;
use crate::services::naming;
use crate::services::notifications::script;
use crate::services::post_processing::old_files::OldFiles;
use crate::services::recycle;
use crate::services::{
    library_add, library_link, library_root, logger, media, metadata_sync, nfo, plexmatch,
    post_processing, progress,
};

/// One import at a time (`try_lock`: a second confirm gets "already
/// running").
pub static IMPORT_LOCK: ProcessWide<tokio::sync::Mutex<()>> =
    ProcessWide::new(|| tokio::sync::Mutex::new(()));

/// The scan used the session id as its progress id, and its last event may
/// still be buffered at confirm time, so the import uses a distinct id.
pub fn import_progress_id(session_id: &str) -> String {
    format!("{session_id}-import")
}

/// Knobs the tests flip. `hydrate_metadata` gates the provider calls for
/// new series (detail, airings, monitor follow-ups); off, the row comes
/// from the search result alone.
#[derive(Clone, Copy, Debug)]
pub struct ImportOptions {
    pub hydrate_metadata: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            hydrate_metadata: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupReport {
    pub parsed_title: String,
    pub series_title: String,
    pub anilist_id: i64,
    pub series_id: Option<i64>,
    pub folder_name: String,
    pub created: bool,
    pub written: usize,
    pub replaced: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub series_created: usize,
    pub series_merged: usize,
    /// Groups the job did not touch: skipped, unmatched, or nothing
    /// selected to write.
    pub series_skipped: usize,
    pub files_written: usize,
    pub files_replaced: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub bytes_written: u64,
    pub cancelled: bool,
    pub groups: Vec<GroupReport>,
}

impl ImportReport {
    pub fn files_landed(&self) -> usize {
        self.files_written + self.files_replaced
    }
}

/// Flip the session to `Importing`, take the import lock, and run the job
/// in the background under its own progress id.
pub async fn start_import(
    state: &AppState,
    session_id: &str,
    opts: ImportOptions,
) -> Result<(), String> {
    let guard = IMPORT_LOCK
        .try_lock()
        .map_err(|_| "An import is already running. Wait for it to finish.".to_string())?;
    let flipped = session::update(&state.import_sessions, session_id, |s| {
        if s.status == SessionStatus::Ready {
            s.status = SessionStatus::Importing;
            s.cancel.store(false, Ordering::Relaxed);
            true
        } else {
            false
        }
    });
    match flipped {
        Some(true) => {}
        Some(false) => return Err("This preview is not ready to import.".to_string()),
        None => return Err("Preview session not found".to_string()),
    }
    let handle = state
        .progress
        .register(import_progress_id(session_id))
        .await;
    let state = state.clone();
    let id = session_id.to_string();
    tokio::spawn(async move {
        // Held for the job's lifetime; released when the task ends.
        let _guard = guard;
        let fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<ImportReport, String>> + Send>,
        > = Box::pin(run_import(state.clone(), id.clone(), opts));
        let result = progress::scope(
            handle.clone(),
            std::panic::AssertUnwindSafe(fut).catch_unwind(),
        )
        .await;
        let outcome: Result<ImportReport, String> = match result {
            Ok(r) => r,
            Err(_) => Err("The import crashed. See the server log.".to_string()),
        };
        if let Err(msg) = outcome {
            session::update(&state.import_sessions, &id, |s| {
                s.status = SessionStatus::ImportFailed(msg.clone());
            });
            logger::error(
                &state.db,
                LogCategory::Library,
                "Manual import failed",
                &msg,
            )
            .await;
            handle
                .emit("error", "error", "Import failed", Some(msg), true)
                .await;
        }
    });
    Ok(())
}

/// A Replace's second half, once the new file is staged: retire the old
/// files through the recycle bin, all or none, then rename the staged file
/// onto `dest`. A refused recycle must not become an overwrite: the staging is
/// undone (`unstage_upgrade`) and the reason returned. `paths` is (staged,
/// source, dest).
async fn retire_and_swap(
    db: &sqlx::SqlitePool,
    recycle_bin_path: &str,
    series_id: i64,
    series_title: &str,
    old: &[PathBuf],
    mode: &str,
    (staged, src, dest): (&Path, &Path, &Path),
) -> Result<(), String> {
    if let Err(e) =
        recycle::recycle_episode_files(db, recycle_bin_path, Some(series_id), series_title, old)
            .await
    {
        post_processing::unstage_upgrade(db, mode, staged, src).await;
        return Err(e);
    }
    tokio::fs::rename(staged, dest).await.map_err(|e| {
        format!(
            "the new file is staged at {} but could not be renamed into place: {e}",
            staged.display()
        )
    })
}

/// Record a renamed file's original name as its release, the way a
/// download's import records it (a history row naming the library file,
/// an unclassified tag row), so `ReleaseNames::release_of` finds it. The
/// template's name has no source or group, and classifying it would read
/// Unknown.
///
/// A pinned episode's file is recorded whatever its name. The classify scan
/// leaves a pinned row alone, which would go on naming the file that was
/// there before.
async fn remember_own_name(
    db: &sqlx::SqlitePool,
    series_id: i64,
    episode: i32,
    file: &super::CandidateFile,
    dest: &Path,
) {
    let Some(dest_name) = dest.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let renamed = dest_name != file.file_name;
    let size = file.size_bytes as i64;
    for held in episode..episode + file.episode_count.max(1) {
        let pinned = episode_tags::name_pinned_row(db, series_id, held, &file.file_name)
            .await
            .unwrap_or(false);
        if !renamed && !pinned {
            continue;
        }
        let written = episode_tags::record_grab(
            db,
            series_id,
            held,
            &crate::services::source::ClassificationResult::unknown(),
            &file.file_name,
            "",
            size,
            false,
        )
        .await;
        if written.is_err() {
            continue;
        }
        let _ = episode_tags::mark_completed(db, series_id, &[held]).await;
        let _ =
            episode_tags::mark_grab_history_completed(db, series_id, held, dest_name, size).await;
    }
}

/// Record that a person picked the series a landed file went to. Its name
/// may be one nothing else ties to the series (`Kessoku Band - 10`).
async fn remember_the_pick(
    db: &sqlx::SqlitePool,
    series_id: i64,
    episode: i32,
    file: &super::CandidateFile,
    dest: &Path,
) {
    let Some(dest_name) = dest.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let landed = tokio::fs::metadata(dest).await;
    let size = landed.map_or(file.size_bytes, |m| m.len());
    for held in episode..episode + file.episode_count.max(1) {
        if let Err(e) = episode_tags::record_picked_by_hand(
            db,
            series_id,
            held,
            &file.quality_label,
            &file.file_name,
            dest_name,
            size as i64,
        )
        .await
        {
            logger::warn(
                db,
                LogCategory::Library,
                &format!("Manual import: the match picked for {dest_name} was not recorded"),
                &e.to_string(),
            )
            .await;
        }
    }
}

/// Series row for a group: the existing one, or an upsert from the search
/// entry. Returns `(row, created)`.
async fn resolve_series_row(
    db: &sqlx::SqlitePool,
    group: &SeriesGroup,
    title_pref: &str,
) -> Result<(series::Series, bool), String> {
    if let Some(existing) = &group.existing {
        return match series::get_by_id(db, existing.id).await {
            Ok(Some(row)) => Ok((row, false)),
            Ok(None) => Err(format!(
                "{} was removed from the library after the preview",
                existing.title
            )),
            Err(e) => Err(format!("series lookup failed: {e}")),
        };
    }
    let entry = group
        .picked()
        .ok_or_else(|| "no AniList match".to_string())?;
    let title = library_link::pick_title(
        title_pref,
        &entry.title_english,
        &entry.title_romaji,
        &entry.title_native,
    );
    let (id, created) = library_add::upsert_series(
        db,
        series::SeriesCore {
            anilist_id: entry.id,
            mal_id: entry.id_mal,
            title,
            title_romaji: &entry.title_romaji,
            title_english: &entry.title_english,
            title_native: &entry.title_native,
            cover_url: &entry.cover_url,
            format: &entry.format,
            status: &entry.status,
            episodes: entry.episodes,
            season_year: entry.season_year,
            end_year: None,
        },
    )
    .await
    .map_err(|e| format!("series upsert failed: {e}"))?;
    let row = series::get_by_id(db, id)
        .await
        .map_err(|e| format!("series lookup failed: {e}"))?
        .ok_or_else(|| "series vanished after upsert".to_string())?;
    Ok((row, created))
}

/// Claim the series' folder for this import. Waits for a download being
/// imported into it, which can take minutes, and says so. `None` when the
/// import is stopped first.
async fn claim_folder(
    db: &sqlx::SqlitePool,
    series_id: i64,
    title: &str,
    stopped: impl Fn() -> bool,
) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
    let claim = post_processing::library_import_into(db, series_id);
    tokio::pin!(claim);
    let mut said = false;
    loop {
        tokio::select! {
            biased;
            claimed = &mut claim => return Some(claimed),
            () = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
        }
        if stopped() {
            return None;
        }
        if !said {
            said = true;
            progress::emit(
                "import",
                "info",
                format!("Waiting for a download of {title} to be imported"),
                None,
                false,
            )
            .await;
        }
    }
}

/// A series phase 1 placed files in, carried to phase 2.
struct Touched {
    row: series::Series,
    created: bool,
    /// `(first episode, episode count, destination)` per placed file.
    landed: Vec<(i32, i32, PathBuf)>,
}

/// The job, in two phases. Phase 1 places files: per group, resolve the
/// series row, settle the folder, and hardlink / copy / move each selected
/// file. No network, so a cancel between files loses nothing. Phase 2
/// finishes each touched series: metadata for new series (the slow part),
/// episode NFOs, the classify scan and the sidecars. The scan runs even
/// after a cancel so what landed is tagged; the sidecars are left to the
/// periodic tasks, and metadata that is not in to the background, as for
/// any add.
///
/// Sets the session to `Done(report)` itself, so an awaiting caller sees
/// what the page does.
pub async fn run_import(
    state: AppState,
    session_id: String,
    opts: ImportOptions,
) -> Result<ImportReport, String> {
    let state = &state;
    let Some(sess) = session::get(&state.import_sessions, &session_id) else {
        return Err("The preview has expired.".to_string());
    };
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| format!("Settings could not be read: {e}"))?
        .unwrap_or_default();
    let media_root = cfg.media_root.trim().to_string();
    if media_root.is_empty() {
        return Err("The media root is not set.".to_string());
    }
    // An unmounted share takes no import, and only folders below the root
    // are the import's to create.
    if !library_root::media_root_is_there(&state.db, &cfg).await {
        return Err(format!(
            "The media root is not there. {}",
            library_root::describe_not_there(&cfg)
        ));
    }
    let mode = sess.mode.as_str();
    let cancel = sess.cancel.clone();
    // A stop of Ryokan is a cancel: the current file is finished and what
    // landed is tagged in phase 2. The hold keeps the process alive until
    // then.
    let _importing = crate::services::shutdown::hold("manual import");
    let stopped = || cancel.load(Ordering::Relaxed) || crate::services::shutdown::requested();

    // Follow-ups of the monitor choices: a watch-list pass when a created
    // series follows the list, and the sequel check for Future Seasons.
    let mut sync_wanted = false;
    let mut future_seasons_roots: Vec<i64> = Vec::new();

    // Folders owned by a series row, which no other series may be given.
    // Grows as this run creates series.
    let mut owned_folders: HashSet<String> = series::get_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.folder_name)
        .filter(|f| !f.is_empty())
        .collect();

    // What the review said. A copy of an episode another card's file is
    // taken for stays out here too, and a Replace it did not show is not
    // done.
    let losers = preview::episode_losers(&sess.groups);
    let reviewed: Vec<preview::GroupView> = {
        let disk: HashSet<String> = media::list_media_folders(&media_root).into_iter().collect();
        let ctx = ProjectionContext {
            media_root: &media_root,
            owned_folders: &owned_folders,
            disk_folders: &disk,
            title_pref: &cfg.title_language,
            series_folder_format: &cfg.series_folder_format,
            season_folder_format: &cfg.season_folder_format,
            episode_file_format: &cfg.episode_file_format,
        };
        preview::project_groups(&sess.groups, &ctx)
    };
    let total_writes: usize = reviewed.iter().map(|v| v.counts.writes()).sum();

    let mut report = ImportReport::default();
    let mut done_files = 0usize;
    let mut touched: Vec<Touched> = Vec::new();
    // One listing of the media root, kept current as this run creates
    // folders, rather than a blocking readdir per group (slow on a
    // network mount).
    let mut disk: HashSet<String> = media::list_media_folders(&media_root).into_iter().collect();

    // ── Phase 1: land files ─────────────────────────────────────────
    for ((stored, losers), reviewed) in sess.groups.iter().zip(&losers).zip(&reviewed) {
        if stopped() {
            report.cancelled = true;
            break;
        }
        // Fresh library row and tags per group: the preview's snapshot may
        // be stale, and projecting from it would re-import what is there.
        let mut group = stored.clone();
        super::resolve_existing(&state.db, &mut group).await;
        // The claim on the series' folder, held until this group is done.
        let mut filing = None;
        let existing = group.existing.as_ref().filter(|_| !group.skipped);
        if let Some((id, title)) = existing.map(|e| (e.id, e.title.clone())) {
            filing = claim_folder(&state.db, id, &title, stopped).await;
            if filing.is_none() {
                report.cancelled = true;
                break;
            }
            // Again, for what a download it waited for brought.
            super::resolve_existing(&state.db, &mut group).await;
        }
        let group = &group;
        let ctx = ProjectionContext {
            media_root: &media_root,
            owned_folders: &owned_folders,
            disk_folders: &disk,
            title_pref: &cfg.title_language,
            series_folder_format: &cfg.series_folder_format,
            season_folder_format: &cfg.season_folder_format,
            episode_file_format: &cfg.episode_file_format,
        };
        let view = preview::project_group_among(group, losers, &ctx);
        let mut gr = GroupReport {
            parsed_title: group.parsed_title.clone(),
            anilist_id: group.picked().map(|e| e.id).unwrap_or(0),
            ..Default::default()
        };
        if !matches!(view.kind, GroupKind::New | GroupKind::Merge) || view.counts.writes() == 0 {
            report.series_skipped += 1;
            gr.skipped = group.files.len();
            gr.series_title = group
                .picked()
                .map(|e| preview::entry_title(e, &cfg.title_language).to_string())
                .unwrap_or_default();
            report.groups.push(gr);
            continue;
        }

        progress::emit(
            "import",
            "info",
            format!("Preparing {}", group.parsed_title),
            Some(format!("{done_files} of {total_writes} files")),
            false,
        )
        .await;

        let (mut row, created) =
            match resolve_series_row(&state.db, group, &cfg.title_language).await {
                Ok(v) => v,
                Err(e) => {
                    gr.errors.push(e);
                    gr.skipped = group.files.len();
                    report.series_skipped += 1;
                    report.groups.push(gr);
                    continue;
                }
            };
        if filing.is_none() {
            filing = claim_folder(&state.db, row.id, &row.title, stopped).await;
            if filing.is_none() {
                report.cancelled = true;
                break;
            }
        }
        gr.series_id = Some(row.id);
        // User-facing text follows the title language, not `series.title`.
        let series_title = nfo::title_for_preference(&row, &cfg.title_language);
        gr.series_title = series_title.clone();
        gr.created = created;

        // Folder: a created series keeps the upsert's name unless an
        // unowned folder of that name exists (the preview showed the
        // suffixed name, which no other series has either). A tracked series with no folder, or an unusable
        // one (`.` / `..` from an old row, which would put files in or
        // above the media root), gets one the same way.
        let usable = media::usable_folder_name(&row.folder_name);
        if created || !usable {
            let base = if !usable {
                let generated = naming::series_folder(
                    &cfg.series_folder_format,
                    &cfg.title_language,
                    &naming::SeriesNames::from_series(&row),
                );
                // Never another series' folder, as in `series::upsert`.
                match series::unique_series_folder(
                    &state.db,
                    generated,
                    row.season_year,
                    Some(row.id),
                )
                .await
                {
                    Ok(name) => name,
                    Err(e) => {
                        gr.errors.push(format!("could not set folder name: {e}"));
                        report.series_skipped += 1;
                        gr.skipped = group.files.len();
                        report.groups.push(gr);
                        continue;
                    }
                }
            } else {
                row.folder_name.clone()
            };
            let (folder, _) = preview::unique_folder_name(&base, &ctx);
            if folder != row.folder_name {
                if let Err(e) = series::update_folder(&state.db, row.id, &folder).await {
                    gr.errors.push(format!("could not set folder name: {e}"));
                }
                row.folder_name = folder;
            }
        }
        owned_folders.insert(row.folder_name.clone());
        disk.insert(row.folder_name.clone());
        gr.folder_name = row.folder_name.clone();

        if created {
            // The review's monitor choice, written as every monitor picker
            // writes one: a mode is pinned, and the sync choice leaves the
            // series unpinned at `none` until the list answers. The default
            // is Future Episodes, so an imported library doesn't start a
            // backfill. With no account linked (unlinked since the review)
            // the sync choice would sit at `none` for good, so it gets the
            // default.
            let asked_sync = group.monitor == crate::models::monitoring::SYNC_CHOICE;
            let follows_list =
                asked_sync && crate::services::external_sync::has_linked_account(&state.db).await;
            let mode = if follows_list {
                crate::models::monitoring::MonitorMode::None
            } else if asked_sync {
                crate::models::monitoring::MonitorMode::from_str(
                    crate::services::manual_import::DEFAULT_MONITOR,
                )
            } else {
                crate::models::monitoring::MonitorMode::from_str(&group.monitor)
            };
            let _ = series::update_monitor_mode_with_override(
                &state.db,
                row.id,
                mode.as_str(),
                !follows_list,
            )
            .await;
            sync_wanted |= follows_list;
            if mode == crate::models::monitoring::MonitorMode::FutureSeasons {
                future_seasons_roots.push(row.id);
            }
            report.series_created += 1;
        } else {
            report.series_merged += 1;
        }

        let series_root = Path::new(&media_root).join(&row.folder_name);
        let mut landed: Vec<(i32, i32, PathBuf)> = Vec::new();
        // The qualities the review judged the files against. One the
        // library has none for yet was not among them.
        let on_record = group
            .existing
            .as_ref()
            .map(|e| e.on_record())
            .unwrap_or_default();
        // The library as it is before any of these files lands
        // (`replace::old_files`). What a Replace takes is told from this
        // alone.
        let numbered = || group.files.iter().filter(|f| f.episode.is_some());
        let before = replace::old_files(
            &state.db,
            &cfg,
            &media_root,
            &row,
            &numbered().collect::<Vec<_>>(),
        )
        .await;
        let before: HashMap<&Path, OldFiles> =
            numbered().map(|f| f.path.as_path()).zip(before).collect();

        for at in preview::landing_order(&group.files) {
            let (file, fv, said) = (&group.files[at], &view.files[at], &reviewed.files[at]);
            if stopped() {
                report.cancelled = true;
                break;
            }
            let replacing = match fv.status {
                FileStatus::Import => false,
                // With nothing to retire it goes the same way: the episode's
                // tag is another file's, and is written anew.
                FileStatus::WouldReplace | FileStatus::ImportBeside => true,
                FileStatus::Special => {
                    // Into the Specials folder under its own name, no
                    // episode row, never replacing anything.
                    progress::emit(
                        "import",
                        "info",
                        format!("Importing {} special {}", series_title, file.file_name),
                        Some(format!("{} of {total_writes} files", done_files + 1)),
                        false,
                    )
                    .await;
                    let specials_dir = Path::new(&media_root)
                        .join(&row.folder_name)
                        .join(post_processing::SPECIALS_FOLDER);
                    // Below the media root only (`create_dirs_below`): a
                    // root that went away is not made again.
                    let made = {
                        let (root, dir) = (PathBuf::from(&media_root), specials_dir.clone());
                        tokio::task::spawn_blocking(move || {
                            post_processing::create_dirs_below(&root, &dir)
                        })
                        .await
                        .unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())))
                    };
                    if let Err(e) = made {
                        gr.errors.push(format!("{}: {e}", file.rel_path));
                        report.files_failed += 1;
                        done_files += 1;
                        continue;
                    }
                    let dest = specials_dir.join(&file.file_name);
                    if post_processing::name_is_taken(&dest)
                        && !post_processing::files_share_inode(&file.path, &dest)
                    {
                        gr.errors.push(format!(
                            "{}: a different file is already in the Specials folder, left alone",
                            file.rel_path
                        ));
                        report.files_failed += 1;
                        done_files += 1;
                        continue;
                    }
                    match post_processing::do_file_op_below(
                        Path::new(&media_root),
                        mode,
                        &file.path,
                        &dest,
                    )
                    .await
                    {
                        Ok(_) => {
                            gr.written += 1;
                            report.files_written += 1;
                            report.bytes_written += file.size_bytes;
                        }
                        Err(e) => {
                            gr.errors.push(format!("{}: {e}", file.rel_path));
                            report.files_failed += 1;
                        }
                    }
                    done_files += 1;
                    continue;
                }
                _ => {
                    gr.skipped += 1;
                    report.files_skipped += 1;
                    continue;
                }
            };
            let Some(ep) = file.episode else {
                gr.skipped += 1;
                report.files_skipped += 1;
                continue;
            };
            progress::emit(
                "import",
                "info",
                format!("Importing {} E{:02}", series_title, ep),
                Some(format!("{} of {total_writes} files", done_files + 1)),
                false,
            )
            .await;

            // The preview's name for it (`import_file_name`): a renumbered
            // file is renamed so later disk checks read the right episode.
            let dest = replace::destination(&cfg, &media_root, &row, file);
            // A Replace's old files, retired once the new one is in place.
            let mut old_files: Vec<PathBuf> = Vec::new();
            if replacing {
                // The review's question again.
                let before = &before[file.path.as_path()];
                let decision = replace::decide(file, &dest, before, &on_record);
                if decision == Replacement::SameFile {
                    gr.skipped += 1;
                    report.files_skipped += 1;
                    done_files += 1;
                    continue;
                }
                // With no answer there the library was away for the review.
                let shown = matches!(
                    said.status,
                    FileStatus::WouldReplace | FileStatus::ImportBeside
                ) && stored
                    .existing
                    .as_ref()
                    .and_then(|e| e.replaces.get(&file.path))
                    .is_none_or(|showed| decision.is_as_shown(showed));
                let refusal = match &decision {
                    // The library got the episode after the review: from
                    // another card of this import, or from a download.
                    _ if !shown => {
                        Some("the library already has a file for this episode".to_string())
                    }
                    Replacement::HoldsMore(held) => Some(format!(
                        "the file on disk holds {held}, more than this file"
                    )),
                    Replacement::NotJudged(held) => Some(format!(
                        "the library's file for {held} has no quality on record yet"
                    )),
                    Replacement::Retires(_) | Replacement::Adds { .. } | Replacement::SameFile => {
                        None
                    }
                };
                if let Some(why) = refusal {
                    gr.errors
                        .push(format!("{}: {why}, left alone", file.rel_path));
                    report.files_failed += 1;
                    done_files += 1;
                    continue;
                }
                if let Replacement::Retires(old) = decision {
                    old_files = old;
                }
                let slot = preview::episode_label(file.episode, file.episode_count);
                before
                    .log_left(&state.db, LogCategory::Library, &row, &slot)
                    .await;
            }

            // Backstop for a preview that knew of no file for the episode:
            // another group of this run (two folders, one series) or a new
            // arrival may have placed one. Never a second file per episode.
            if !replacing
                && replace::old_files(&state.db, &cfg, &media_root, &row, &[file])
                    .await
                    .iter()
                    .flat_map(|old| &old.files)
                    .any(|f| !post_processing::files_share_inode(&file.path, &f.path))
            {
                gr.errors.push(format!(
                    "{}: the library already has a file for this episode, left alone",
                    file.rel_path
                ));
                report.files_failed += 1;
                done_files += 1;
                continue;
            }

            // A custom script still at work on the episode's file would put
            // its output over the new one, or delete it.
            if script::at_work_on(&series_root, ep..=ep + file.episode_count.max(1) - 1).is_some() {
                gr.errors.push(format!(
                    "{}: a custom script has not finished with this episode's file, left alone",
                    file.rel_path
                ));
                report.files_failed += 1;
                done_files += 1;
                continue;
            }

            // Backstop for the preview's "Already on disk": a stranger at
            // the destination is never overwritten (`do_file_op` or the
            // swap would unlink it outside the recycle bin). The same inode
            // is a re-import and passes to `do_file_op`'s no-op, and a file
            // the Replace retires is gone by the swap.
            if post_processing::name_is_taken(&dest)
                && !post_processing::files_share_inode(&file.path, &dest)
                && !old_files
                    .iter()
                    .any(|old| *old == dest || post_processing::files_share_inode(old, &dest))
            {
                gr.errors.push(format!(
                    "{}: a different file is already at the destination, left alone",
                    file.rel_path
                ));
                report.files_failed += 1;
                done_files += 1;
                continue;
            }
            // A Replace is place-then-swap, as post-processing's upgrade:
            // the new file lands under the staging name first and the old
            // one is retired only once it is there, so a source that cannot
            // be read, a share that dropped or a full disk leaves the
            // library's episode in place. Missing folders are made below
            // the media root only: a root that drops mid-import is not
            // recreated on the local disk.
            let landing = if replacing {
                post_processing::staging_path(&dest)
            } else {
                dest.clone()
            };
            match post_processing::do_file_op_below(
                Path::new(&media_root),
                mode,
                &file.path,
                &landing,
            )
            .await
            {
                Ok(_) => {
                    if replacing {
                        if let Err(e) = retire_and_swap(
                            &state.db,
                            &cfg.recycle_bin_path,
                            row.id,
                            &series_title,
                            &old_files,
                            mode,
                            (&landing, &file.path, &dest),
                        )
                        .await
                        {
                            gr.errors
                                .push(format!("{}: could not replace, {e}", file.rel_path));
                            report.files_failed += 1;
                            done_files += 1;
                            continue;
                        }
                        for held in ep..ep + file.episode_count.max(1) {
                            let _ =
                                episode_tags::mark_grab_history_replaced(&state.db, row.id, held)
                                    .await;
                            // A pinned episode keeps its override
                            // (`clear_episode_tag` would blank it, which the
                            // preview never offered).
                            let pinned = group
                                .existing
                                .as_ref()
                                .and_then(|e| e.tags.get(&held))
                                .is_some_and(|t| t.manual_override);
                            if !pinned {
                                let _ =
                                    episode_tags::clear_episode_tag(&state.db, row.id, held).await;
                            }
                        }
                    }
                    // A Replace that retired nothing (the episode's file is
                    // gone, or no name there says it is the episode) only
                    // added a file.
                    if old_files.is_empty() {
                        gr.written += 1;
                        report.files_written += 1;
                    } else {
                        gr.replaced += 1;
                        report.files_replaced += 1;
                    }
                    report.bytes_written += file.size_bytes;
                    remember_own_name(&state.db, row.id, ep, file, &dest).await;
                    if group.picked_by_hand {
                        remember_the_pick(&state.db, row.id, ep, file, &dest).await;
                    }
                    landed.push((ep, file.episode_count.max(1), dest));
                }
                Err(e) => {
                    gr.errors.push(format!("{}: {e}", file.rel_path));
                    report.files_failed += 1;
                    logger::warn(
                        &state.db,
                        LogCategory::Library,
                        &format!("Manual import: failed to {} {}", mode, file.rel_path),
                        &e.to_string(),
                    )
                    .await;
                }
            }
            done_files += 1;
        }

        if !landed.is_empty() {
            touched.push(Touched {
                row,
                created,
                landed,
            });
        }
        report.groups.push(gr);
        if report.cancelled {
            break;
        }
    }

    // ── Phase 2: finish each touched series ─────────────────────────
    let total_series = touched.len();
    for (i, t) in touched.iter().enumerate() {
        let series_title = nfo::title_for_preference(&t.row, &cfg.title_language);
        let cancelled = stopped();
        if cancelled {
            report.cancelled = true;
        }
        if t.created && opts.hydrate_metadata && !cancelled {
            progress::emit(
                "finish",
                "info",
                format!("Fetching metadata for {}", series_title),
                Some(format!("{} of {total_series} series", i + 1)),
                false,
            )
            .await;
            if let Err(e) =
                metadata_sync::refresh_series_metadata(&state.db, &t.row, cfg.force_mal_fallback)
                    .await
            {
                logger::warn(
                    &state.db,
                    LogCategory::Library,
                    &format!("Manual import: metadata fetch failed for {}", series_title),
                    &e,
                )
                .await;
            }
        }
        if t.created {
            let _ = monitoring_service::recompute_series_monitoring(&state.db, t.row.id).await;
        }

        let ep_meta = local_metadata::get_episode_map_for_series(&state.db, t.row.id)
            .await
            .unwrap_or_default();
        let runtime_minutes = metadata_cache::get_by_series_id(&state.db, t.row.id)
            .await
            .ok()
            .flatten()
            .and_then(|c| c.detail.duration);
        // The episode NFOs, when NFOs are the files the media server is
        // given (`MetadataFiles`).
        let episode_nfos = MetadataFiles::of(&cfg) == MetadataFiles::Nfo;
        for (ep, count, dest) in t.landed.iter().filter(|_| episode_nfos) {
            // One `<episodedetails>` per episode the file holds.
            let entries: Vec<nfo::EpisodeNfoEntry> = (*ep..*ep + *count)
                .map(|n| {
                    let (title, aired) = ep_meta
                        .get(&n)
                        .map(|m| {
                            let title = if !m.title_english.is_empty() {
                                m.title_english.clone()
                            } else if !m.title.is_empty() {
                                m.title.clone()
                            } else {
                                m.title_romaji.clone()
                            };
                            (title, m.aired.clone())
                        })
                        .unwrap_or_default();
                    nfo::EpisodeNfoEntry {
                        episode: n,
                        title,
                        aired,
                    }
                })
                .collect();
            let _ = nfo::write_multi_episode_nfo(
                &dest.with_extension("nfo"),
                &series_title,
                1,
                &entries,
                runtime_minutes,
            )
            .await;
        }

        progress::emit(
            "finish",
            "info",
            format!("Classifying {}", series_title),
            Some(format!("{} of {total_series} series", i + 1)),
            false,
        )
        .await;
        // The library sweep's classify, tag and history writes, for this
        // series. Runs even after a cancel so what landed is tagged.
        let _ = post_processing::scan_series_for_unclassified(state, t.row.id).await;
        if cancelled {
            // Files placed before the cancel are in the folder, so Plex's
            // file lists them.
            plexmatch::sync(&state.db, &cfg, &t.row).await;
            continue;
        }
        if let Err(e) = post_processing::write_series_sidecars(state, t.row.id).await {
            logger::warn(
                &state.db,
                LogCategory::Library,
                &format!("Manual import: sidecar write failed for {}", series_title),
                &e,
            )
            .await;
        }
        if t.created && opts.hydrate_metadata {
            let db = state.db.clone();
            let sid = t.row.id;
            tokio::spawn(async move {
                let _ = crate::services::airing_refresh::refresh_for_series(&db, sid).await;
            });
        }
    }

    if opts.hydrate_metadata {
        let created = touched.iter().filter(|t| t.created);
        let created: Vec<_> = created.map(|t| t.row.clone()).collect();
        library_add::start_missing_hydration(state, &created, cfg.force_mal_fallback).await;
    }

    let summary = format!(
        "root={}, mode={}, created={}, merged={}, written={}, replaced={}, skipped={}, failed={}, bytes={}, cancelled={}",
        sess.root.display(),
        mode,
        report.series_created,
        report.series_merged,
        report.files_written,
        report.files_replaced,
        report.files_skipped,
        report.files_failed,
        report.bytes_written,
        report.cancelled
    );
    logger::info(
        &state.db,
        LogCategory::Library,
        if report.cancelled {
            "Manual import canceled"
        } else {
            "Manual import complete"
        },
        &summary,
    )
    .await;

    // The monitor follow-ups, after phase 2 cached each new series'
    // relations. Gated like the metadata fetch (both reach the providers).
    if opts.hydrate_metadata {
        for series_id in &future_seasons_roots {
            crate::services::future_seasons::check_series(state, *series_id).await;
        }
        if sync_wanted {
            let sync_state = state.clone();
            tokio::spawn(async move {
                crate::services::external_sync::sync_after_choice(&sync_state).await;
            });
        }
    }

    let (kind, title) = if report.cancelled {
        ("warn", "Import canceled")
    } else if report.files_failed > 0 {
        ("warn", "Import finished with errors")
    } else {
        ("success", "Import complete")
    };
    let body = format!(
        "{} imported, {} replaced, {} skipped, {} failed",
        report.files_written, report.files_replaced, report.files_skipped, report.files_failed
    );
    session::update(&state.import_sessions, &session_id, |s| {
        s.status = SessionStatus::Done(Box::new(report.clone()));
    })
    .ok_or_else(|| "The preview has expired.".to_string())?;
    progress::emit("done", kind, title, Some(body), true).await;
    Ok(report)
}

/// Recompute a Ready session's outcome counts for the confirm step.
pub fn writes_for(session: &ImportSession, ctx: &ProjectionContext<'_>) -> usize {
    preview::project_groups(&session.groups, ctx)
        .iter()
        .map(|v| v.counts.writes())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::config::{Config, save_config};
    use crate::services::anilist::AnimeEntry;
    use crate::services::manual_import::{CandidateFile, ImportMode, parse::TitleSource};
    use crate::services::source;
    use crate::test_support::{Sequel, build_test_app_state, in_memory_pool, seed_series};
    use std::fs;

    /// The library's files an import of `episode` finds, by name.
    async fn files_in_slot(
        db: &sqlx::SqlitePool,
        media_root: &str,
        row: &series::Series,
        episode: i32,
    ) -> Vec<String> {
        let file = candidate(Path::new(media_root), "new.mkv", Some(episode));
        let cfg = config::Config::default();
        let old = replace::old_files(db, &cfg, media_root, row, &[&file]).await;
        old.into_iter()
            .flat_map(|old| old.files)
            .map(|f| f.name)
            .collect()
    }

    #[tokio::test]
    async fn replace_takes_this_seasons_file_over_another_seasons_namesake() {
        // A merged Sonarr-style folder: a replace of episode 5 must not
        // take `S02E05`.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let s1 = root.join("Show/Season 01");
        let s2 = root.join("Show/Season 02");
        std::fs::create_dir_all(&s1).unwrap();
        std::fs::create_dir_all(&s2).unwrap();
        std::fs::write(s1.join("Show - S01E05.mkv"), b"x").unwrap();
        std::fs::write(s2.join("Show - S02E05.mkv"), b"x").unwrap();
        let root_s = root.to_str().unwrap();
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_200_001, "Show").await;
        sqlx::query("UPDATE series SET folder_name = 'Show', episodes = 12 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let found = files_in_slot(&db, root_s, &row, 5).await;
        assert_eq!(found, ["Season 01/Show - S01E05.mkv"]);

        // With no season-1 file, the other one may be the series': nothing
        // says which season this is.
        std::fs::remove_file(s1.join("Show - S01E05.mkv")).unwrap();
        let found = files_in_slot(&db, root_s, &row, 5).await;
        assert_eq!(found.len(), 1);
        // Once it is known to be a first season, it is not.
        sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let found = files_in_slot(&db, root_s, &row, 5).await;
        assert!(found.is_empty(), "{found:?}");
    }

    /// `- 13` after 12 episodes can be the season's first episode counted
    /// on or a disc release's OVA, so a replace of episode 1 leaves it.
    #[tokio::test]
    async fn replace_leaves_a_file_that_may_not_be_the_episode() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("Show")).unwrap();
        std::fs::write(tmp.path().join("Show/[Disc] Show - 13.mkv"), b"x").unwrap();
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_200_002, "Show Season 2").await;
        sqlx::query(
            "UPDATE series SET folder_name = 'Show', episodes = 12, \
             cumulative_prior_episodes = 12, cumulative_offset_known = 1 WHERE id = ?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let root = tmp.path().to_str().unwrap();
        for (episode, found) in [(1, 0), (13, 1)] {
            let files = files_in_slot(&db, root, &row, episode).await;
            assert_eq!(files.len(), found, "episode {episode}: {files:?}");
        }
    }

    #[tokio::test]
    async fn replace_leaves_a_file_that_says_nothing_of_the_series() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("Show");
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "JoJo's Bizarre Adventure - S01E05.mkv",
            "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 05 [720p].mkv",
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_200_003, "Show").await;
        sqlx::query("UPDATE series SET folder_name = 'Show', episodes = 12 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let root = tmp.path().to_str().unwrap();
        let found = files_in_slot(&db, root, &row, 5).await;
        assert!(found.is_empty(), "{found:?}");
    }

    fn entry(id: i64, english: &str) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: format!("{english} Romaji"),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: Some(2020),
            source: "anilist".into(),
            average_score: None,
        }
    }

    fn touch(p: &Path) -> u64 {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let bytes = p.file_name().unwrap().to_string_lossy().into_owned();
        fs::write(p, bytes.as_bytes()).unwrap();
        bytes.len() as u64
    }

    fn candidate(root: &Path, rel: &str, episode: Option<i32>) -> CandidateFile {
        let path = root.join(rel);
        let size = touch(&path);
        let file_name = Path::new(rel)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        CandidateFile {
            path,
            rel_path: rel.to_string(),
            file_name: file_name.clone(),
            size_bytes: size,
            parsed_title: Some("Show".into()),
            title_source: TitleSource::Filename,
            season: None,
            episode,
            year: None,
            group: None,
            quality_label: source::classify_release_sync(&file_name, None).label(),
            selected: true,
            unticked_for: None,
            episode_count: 1,
            special: false,
            special_by_place: false,
            source_episode: None,
        }
    }

    fn group(files: Vec<CandidateFile>, entry: AnimeEntry) -> SeriesGroup {
        SeriesGroup {
            key: "show".into(),
            parsed_title: "Show".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "Show".into(),
            files,
            candidates: vec![entry],
            pick: Some(0),
            picked_by_hand: false,
            low_confidence: false,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        }
    }

    #[tokio::test]
    async fn every_group_matching_a_library_series_is_marked_existing() {
        // Two groups resolving to one library series both read existing.
        let db = in_memory_pool().await;
        crate::test_support::seed_series(&db, 7001, "Show").await;
        let mut groups = vec![
            group(Vec::new(), entry(7001, "Show")),
            group(Vec::new(), entry(7001, "Show")),
            group(Vec::new(), entry(7002, "Another Show")),
        ];
        crate::services::manual_import::resolve_existing_all(&db, &mut groups).await;
        assert!(groups[0].existing.is_some());
        assert!(
            groups[1].existing.is_some(),
            "the second group of the same series is in the library too"
        );
        assert!(groups[2].existing.is_none());
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        media: PathBuf,
        src: PathBuf,
        bin: PathBuf,
        state: AppState,
    }

    async fn fixture(mode: &str, with_bin: bool) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let src = tmp.path().join("src");
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&media).unwrap();
        fs::create_dir_all(&src).unwrap();
        let db = in_memory_pool().await;
        let cfg = Config {
            media_root: media.to_string_lossy().into_owned(),
            recycle_bin_path: if with_bin {
                bin.to_string_lossy().into_owned()
            } else {
                String::new()
            },
            post_processing_mode: mode.to_string(),
            ..Config::default()
        };
        save_config(&db, &cfg).await.unwrap();
        Fixture {
            _tmp: tmp,
            media,
            src,
            bin,
            state: build_test_app_state(db, None),
        }
    }

    fn ready_session(
        state: &AppState,
        root: &Path,
        mode: ImportMode,
        groups: Vec<SeriesGroup>,
    ) -> String {
        let mut s = ImportSession::new(session::mint_id(), root.to_path_buf(), mode, false, false);
        s.status = SessionStatus::Ready;
        s.stats.files = groups.iter().map(|g| g.files.len()).sum();
        s.groups = groups;
        let id = s.id.clone();
        session::insert(&state.import_sessions, s);
        id
    }

    const OPTS: ImportOptions = ImportOptions {
        hydrate_metadata: false,
    };

    #[cfg(unix)]
    fn same_inode(a: &Path, b: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let (ma, mb) = (fs::metadata(a).unwrap(), fs::metadata(b).unwrap());
        ma.dev() == mb.dev() && ma.ino() == mb.ino()
    }

    /// The Media Server card decides which files an import leaves: none
    /// with the switch off, and for Plex a `.plexmatch` in place of the
    /// NFOs, listing the files under their imported names.
    #[tokio::test]
    async fn the_files_for_the_media_server_follow_its_card() {
        use crate::services::anibridge;
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        // AniList 100 is season 2 of TMDB show 500.
        anibridge::seed_tmdb_episode_spans_for_tests(&[(500, 2, 1, 12, 100, 1)]).await;
        let nfos = |media: &Path| -> Vec<PathBuf> {
            walkdir::WalkDir::new(media)
                .into_iter()
                .flatten()
                .map(|e| e.into_path())
                .filter(|p| p.extension().is_some_and(|x| x == "nfo"))
                .collect()
        };
        let import = |f: &Fixture| {
            let files = vec![
                candidate(&f.src, "Show/[G] Show - 01 [WEB 1080p].mkv", Some(1)),
                candidate(&f.src, "Show/[G] Show - 02 [WEB 1080p].mkv", Some(2)),
            ];
            let id = ready_session(
                &f.state,
                &f.src,
                ImportMode::Hardlink,
                vec![group(files, entry(100, "Show"))],
            );
            run_import(f.state.clone(), id, OPTS)
        };
        let with = |f: &Fixture, change: fn(&mut Config)| {
            let db = f.state.db.clone();
            async move {
                let mut cfg = config::get_config(&db).await.unwrap().unwrap();
                change(&mut cfg);
                save_config(&db, &cfg).await.unwrap();
            }
        };

        let off = fixture("hardlink", false).await;
        with(&off, |cfg| cfg.write_nfo_files = false).await;
        let report = import(&off).await.unwrap();
        assert_eq!(report.files_written, 2, "{report:?}");
        assert_eq!(nfos(&off.media), Vec::<PathBuf>::new());
        assert!(!off.media.join("Show/.plexmatch").exists());

        let plex = fixture("hardlink", false).await;
        with(&plex, |cfg| cfg.media_server_kind = "plex".to_string()).await;
        let report = import(&plex).await.unwrap();
        assert_eq!(report.files_written, 2, "{report:?}");
        assert_eq!(nfos(&plex.media), Vec::<PathBuf>::new());
        assert_eq!(
            fs::read_to_string(plex.media.join("Show/.plexmatch")).unwrap(),
            "# Written by Ryokan. Changes to this file are overwritten.\n\
             tmdbid: 500\n\
             ep: S02E01: Season 01/[G] Show - 01 [WEB 1080p].mkv\n\
             ep: S02E02: Season 01/[G] Show - 02 [WEB 1080p].mkv\n"
        );
        anibridge::clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_renumbered_file_lands_under_a_name_for_its_new_episode() {
        // Part 2's `- 13` is its episode 1, and later disk checks read the
        // name.
        let f = fixture("hardlink", false).await;
        let mut abs = candidate(&f.src, "Show/[G] Show - 13 [WEB 1080p].mkv", Some(1));
        abs.source_episode = Some(13);
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(vec![abs], entry(100, "Show"))],
        );
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_written, 1, "{report:?}");
        let row = series::get_by_anilist_id(&f.state.db, 100)
            .await
            .unwrap()
            .expect("series created");
        let on_disk = media::scan_series_folder(&f.media.to_string_lossy(), &row.folder_name).await;
        assert_eq!(on_disk.len(), 1, "{on_disk:?}");
        assert_eq!(on_disk[0].episode_number, 1, "{}", on_disk[0].filename);
        assert!(
            !on_disk[0].filename.contains("- 13"),
            "{}",
            on_disk[0].filename
        );
    }

    #[tokio::test]
    async fn a_file_the_import_renames_keeps_the_quality_its_name_gave() {
        // A renumbered file's template name has no source; the original
        // name must be what classify reads, or a BD file reads Unknown.
        let f = fixture("hardlink", false).await;
        let mut abs = candidate(&f.src, "Show/[G] Show - 13 [BD 1080p].mkv", Some(1));
        abs.source_episode = Some(13);
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(vec![abs], entry(100, "Show"))],
        );
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_written, 1, "{report:?}");
        let row = series::get_by_anilist_id(&f.state.db, 100)
            .await
            .unwrap()
            .unwrap();
        let tags = episode_tags::get_for_series(&f.state.db, row.id)
            .await
            .unwrap();
        assert_eq!(tags[&1].quality_tag, "BD-1080p");
        assert_eq!(tags[&1].state, "completed");
        assert_eq!(tags[&1].release_title, "[G] Show - 13 [BD 1080p].mkv");
    }

    #[tokio::test]
    async fn a_file_already_in_the_library_is_not_replaced_with_itself() {
        // A rescan of a hardlinked import whose tag reads lower than the
        // file's name: the "old" file is the one being imported.
        let f = fixture("hardlink", true).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        let src = candidate(&f.src, "Show/[G] Show - 01 [BD 1080p].mkv", Some(1));
        let in_library = f.media.join("Show/Season 01/Show - S01E01.mkv");
        fs::create_dir_all(in_library.parent().unwrap()).unwrap();
        fs::hard_link(&src.path, &in_library).unwrap();
        let low = source::classify_release_sync("Show - 01 [WEB 720p].mkv", None);
        episode_tags::record_grab(&f.state.db, sid, 1, &low, "Show - S01E01.mkv", "", 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[1])
            .await
            .unwrap();
        let mut g = group(vec![src], entry(100, "Show"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert_eq!(review(&f, &g).await.status, FileStatus::AlreadyPresent);
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();

        assert_eq!(report.files_replaced, 0, "{report:?}");
        assert!(in_library.exists());
        assert!(!f.bin.exists() || walkdir::WalkDir::new(&f.bin).into_iter().count() <= 1);
    }

    #[tokio::test]
    async fn an_episode_another_group_just_imported_is_not_imported_twice() {
        // Two folders resolving to one new series, each with a copy of
        // episode 1 under another name: only one lands.
        let f = fixture("hardlink", false).await;
        let first = group(
            vec![candidate(&f.src, "A/[G] Show - 01 [BD 1080p].mkv", Some(1))],
            entry(100, "Show"),
        );
        let second = group(
            vec![
                candidate(&f.src, "B/[H] Show - 01 [WEB 720p].mkv", Some(1)),
                candidate(&f.src, "B/[H] Show - 02 [WEB 720p].mkv", Some(2)),
            ],
            entry(100, "Show"),
        );
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![first, second]);

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();

        let row = series::get_by_anilist_id(&f.state.db, 100)
            .await
            .unwrap()
            .unwrap();
        let on_disk = media::scan_series_folder(&f.media.to_string_lossy(), &row.folder_name).await;
        let mut episodes: Vec<i32> = on_disk.iter().map(|e| e.episode_number).collect();
        episodes.sort_unstable();
        assert_eq!(episodes, vec![1, 2], "{on_disk:?}");
        assert_eq!(report.files_written, 2, "{report:?}");
    }

    #[tokio::test]
    async fn an_episode_that_arrived_after_the_review_is_not_replaced() {
        // The review said Import. A download lands the episode, at a lower
        // quality, before the confirm.
        let f = fixture("move", false).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        let incoming = candidate(&f.src, "Show/[G] Show - 01 [BD 1080p].mkv", Some(1));
        let source = incoming.path.clone();
        let mut g = group(vec![incoming], entry(100, "Show"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        let id = ready_session(&f.state, &f.src, ImportMode::Move, vec![g]);

        let name = "Show - 01 [WEB 720p].mkv";
        let arrived = f.media.join("Show/Season 01").join(name);
        touch(&arrived);
        let class = source::classify_release_sync(name, None);
        episode_tags::record_grab(&f.state.db, sid, 1, &class, name, "", 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[1])
            .await
            .unwrap();

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(
            (report.files_replaced, report.files_failed),
            (0, 1),
            "{report:?}"
        );
        assert!(arrived.exists());
        assert!(source.exists());
    }

    #[tokio::test]
    async fn a_missing_media_root_is_not_created_by_an_import() {
        // The library share is not mounted: nothing is made on the local
        // disk.
        let f = fixture("hardlink", false).await;
        fs::remove_dir_all(&f.media).unwrap();
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(
                vec![candidate(
                    &f.src,
                    "Show/[G] Show - 01 [BD 1080p].mkv",
                    Some(1),
                )],
                entry(100, "Show"),
            )],
        );
        let outcome = run_import(f.state.clone(), id, OPTS).await;
        assert!(outcome.is_err(), "{outcome:?}");
        assert!(!f.media.exists(), "the import created the media root");
    }

    #[tokio::test]
    async fn an_import_into_an_unmounted_librarys_folder_is_refused() {
        // The share is away and an empty folder is in its place. A folder
        // made in it would also pass for the library from then on.
        let f = fixture("hardlink", false).await;
        let other = seed_series(&f.state.db, 7001, "Frieren").await;
        let folder = f.media.join("Frieren");
        fs::create_dir_all(&folder).unwrap();
        let name = "Frieren - S01E01.mkv";
        fs::write(folder.join(name), b"video").unwrap();
        let class = source::classify_release_sync(name, None);
        episode_tags::record_grab(&f.state.db, other, 1, &class, name, "", 5, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&f.state.db, other, &[1])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(&f.state.db, other, 1, name, 5)
            .await
            .unwrap();
        fs::rename(&f.media, f.media.with_extension("nas")).unwrap();
        fs::create_dir(&f.media).unwrap();

        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(
                vec![candidate(
                    &f.src,
                    "Show/[G] Show - 01 [BD 1080p].mkv",
                    Some(1),
                )],
                entry(100, "Show"),
            )],
        );
        let error = run_import(f.state.clone(), id, OPTS).await.unwrap_err();
        assert!(
            error.starts_with("The media root is not there. ")
                && error.contains("Check that the library is mounted"),
            "{error}"
        );
        assert_eq!(fs::read_dir(&f.media).unwrap().count(), 0);
        let cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
        assert!(!library_root::media_root_is_there(&f.state.db, &cfg).await);
    }

    #[tokio::test]
    async fn anilist_entries_sharing_a_mal_id_import_as_two_series() {
        // AniList splits Steel Ball Run into 1st STAGE and 2nd - 3rd STAGE,
        // both MAL 61469. Each group must get its own series, not merge
        // into the other by MAL id.
        let f = fixture("copy", false).await;
        let dir = "JoJo (2012)/Season 06";
        let mut first = entry(190327, "SBR 1st STAGE");
        first.id_mal = Some(61469);
        let mut second = entry(210482, "SBR 2nd - 3rd STAGE");
        second.id_mal = Some(61469);
        let stage_one = vec![candidate(
            &f.src,
            &format!("{dir}/JoJo - S06E01.mkv"),
            Some(1),
        )];
        let stage_two: Vec<_> = (2..=3)
            .map(|n| {
                let mut c = candidate(&f.src, &format!("{dir}/JoJo - S06E0{n}.mkv"), Some(n - 1));
                c.source_episode = Some(n);
                c
            })
            .collect();
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Copy,
            vec![group(stage_one, first), group(stage_two, second)],
        );

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.series_created, 2, "{report:?}");
        assert_eq!(report.series_merged, 0, "{report:?}");
        assert_eq!(report.files_written, 3, "{report:?}");
        assert_eq!(report.files_skipped, 0, "{report:?}");

        let media_root = f.media.to_string_lossy().into_owned();
        for (anilist_id, title, episodes) in [
            (190327, "SBR 1st STAGE", vec![1]),
            (210482, "SBR 2nd - 3rd STAGE", vec![1, 2]),
        ] {
            let row = series::get_by_anilist_id(&f.state.db, anilist_id)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{title} not in the library"));
            assert_eq!(row.title, title);
            assert_eq!(row.mal_id, Some(61469));
            let mut on_disk: Vec<i32> = media::scan_series_folder(&media_root, &row.folder_name)
                .await
                .iter()
                .map(|f| f.episode_number)
                .collect();
            on_disk.sort();
            assert_eq!(on_disk, episodes, "{title} in {}", row.folder_name);
        }
    }

    #[tokio::test]
    async fn a_created_series_gets_the_monitor_choice_made_on_the_review() {
        // Three series, three choices: a mode, the sync choice, and
        // Future Seasons. An account is linked, which the sync choice
        // needs.
        let f = fixture("hardlink", false).await;
        crate::models::external_accounts::link(
            &f.state.db,
            crate::models::external_accounts::LinkRequest {
                provider: crate::models::external_accounts::PROVIDER_ANILIST.to_string(),
                provider_user_id: "1".to_string(),
                username: "u".to_string(),
                access_token: "tok".to_string(),
                refresh_token: String::new(),
                access_token_expires_at: None,
                score_format: "POINT_10".to_string(),
            },
        )
        .await
        .unwrap();
        let mut groups = Vec::new();
        for (anilist_id, name, choice) in [
            (201, "Alpha", "missing"),
            (202, "Beta", crate::models::monitoring::SYNC_CHOICE),
            (203, "Gamma", "future_seasons"),
        ] {
            let rel = format!("{name}/[G] {name} - 01 [WEB 1080p].mkv");
            let mut g = group(
                vec![candidate(&f.src, &rel, Some(1))],
                entry(anilist_id, name),
            );
            g.monitor = choice.to_string();
            groups.push(g);
        }
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, groups);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.series_created, 3);

        let row = |anilist_id| {
            let db = f.state.db.clone();
            async move {
                series::get_by_anilist_id(&db, anilist_id)
                    .await
                    .unwrap()
                    .expect("series created")
            }
        };
        // A mode: written and pinned.
        let alpha = row(201).await;
        assert_eq!(alpha.monitor_mode, "missing");
        assert!(alpha.monitor_mode_manual_override);
        // The sync choice: nothing monitored and not pinned, so the
        // watch-list sync may write the list's mode.
        let beta = row(202).await;
        assert_eq!(beta.monitor_mode, "none");
        assert!(!beta.monitor_mode_manual_override);
        // Future Seasons: none of its own episodes, pinned.
        let gamma = row(203).await;
        assert_eq!(gamma.monitor_mode, "future_seasons");
        assert!(gamma.monitor_mode_manual_override);
        let monitored =
            crate::models::monitoring::get_monitored_episode_numbers(&f.state.db, gamma.id)
                .await
                .unwrap();
        assert!(monitored.is_empty(), "{monitored:?}");
    }

    #[tokio::test]
    async fn the_sync_choice_with_no_account_linked_is_the_default() {
        // Sync was chosen, then the account unlinked before the import: the
        // series gets the default rather than wait for a missing list.
        let f = fixture("hardlink", false).await;
        let rel = "Solo/[G] Solo - 01 [WEB 1080p].mkv";
        let mut g = group(vec![candidate(&f.src, rel, Some(1))], entry(301, "Solo"));
        g.monitor = crate::models::monitoring::SYNC_CHOICE.to_string();
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
        run_import(f.state.clone(), id, OPTS).await.unwrap();
        let row = series::get_by_anilist_id(&f.state.db, 301)
            .await
            .unwrap()
            .expect("series created");
        assert_eq!(row.monitor_mode, "future");
        assert!(row.monitor_mode_manual_override);
    }

    #[tokio::test]
    async fn imports_new_series_by_hardlink_and_tags_episodes() {
        let f = fixture("hardlink", false).await;
        let files = vec![
            candidate(&f.src, "Show/[G] Show - 01 [WEB 1080p].mkv", Some(1)),
            candidate(&f.src, "Show/[G] Show - 02 [WEB 1080p].mkv", Some(2)),
            candidate(&f.src, "Show/[G] Show - NCOP.mkv", None),
        ];
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(files, entry(100, "Show: Title"))],
        );

        let report = run_import(f.state.clone(), id.clone(), OPTS).await.unwrap();
        assert_eq!(report.series_created, 1);
        assert_eq!(report.series_merged, 0);
        assert_eq!(report.files_written, 2);
        assert_eq!(report.files_skipped, 1, "NCOP has no episode number");
        assert_eq!(report.files_failed, 0);
        assert!(!report.cancelled);
        assert_eq!(report.groups.len(), 1);
        assert!(report.groups[0].created);
        assert_eq!(report.groups[0].folder_name, "Show_ Title");

        let row = series::get_by_anilist_id(&f.state.db, 100)
            .await
            .unwrap()
            .expect("series created");
        assert_eq!(row.folder_name, "Show_ Title");
        assert_eq!(row.monitor_mode, "future", "imports don't backfill");
        assert!(
            row.monitor_mode_manual_override,
            "written like any monitor choice: pinned, so a sync leaves it"
        );
        assert_eq!(row.title, "Show: Title");

        let season = f.media.join("Show_ Title").join("Season 01");
        let dest1 = season.join("[G] Show - 01 [WEB 1080p].mkv");
        assert!(dest1.exists());
        assert!(season.join("[G] Show - 02 [WEB 1080p].mkv").exists());
        assert!(!season.join("[G] Show - NCOP.mkv").exists());
        #[cfg(unix)]
        assert!(
            same_inode(&f.src.join("Show/[G] Show - 01 [WEB 1080p].mkv"), &dest1),
            "hardlinked, not copied"
        );
        assert!(
            season.join("[G] Show - 01 [WEB 1080p].nfo").exists(),
            "episode NFO"
        );
        assert!(
            f.media.join("Show_ Title").join("tvshow.nfo").exists(),
            "series NFO"
        );
        assert!(season.join("season.nfo").exists(), "season NFO");

        let tags = episode_tags::get_for_series(&f.state.db, row.id)
            .await
            .unwrap();
        assert_eq!(tags.len(), 2, "one tag per landed episode: {tags:?}");
        assert_eq!(tags[&1].state, "completed");
        assert_eq!(tags[&1].quality_tag, "WEB-1080p");

        match session::get(&f.state.import_sessions, &id).unwrap().status {
            SessionStatus::Done(r) => assert_eq!(*r, report),
            other => panic!("expected Done, got {other:?}"),
        }

        // Projecting again against the now-tracked series leaves nothing
        // to write.
        let mut g = session::get(&f.state.import_sessions, &id)
            .unwrap()
            .groups
            .remove(0);
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert!(g.existing.is_some());
        let owned: HashSet<String> = [row.folder_name.clone()].into_iter().collect();
        let disk: HashSet<String> = media::list_media_folders(&f.media.to_string_lossy())
            .into_iter()
            .collect();
        let ctx = ProjectionContext {
            media_root: &f.media.to_string_lossy(),
            owned_folders: &owned,
            disk_folders: &disk,
            title_pref: "english",
            series_folder_format: naming::DEFAULT_SERIES_FOLDER_FORMAT,
            season_folder_format: naming::DEFAULT_SEASON_FOLDER_FORMAT,
            episode_file_format: naming::DEFAULT_EPISODE_FILE_FORMAT,
        };
        let view = preview::project_group(&g, &ctx);
        assert_eq!(view.kind, GroupKind::Merge);
        assert_eq!(view.counts.writes(), 0);
        assert_eq!(view.counts.present, 2);
        let again = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(again.files_written, 0);
        assert_eq!(again.series_skipped, 1);
    }

    #[tokio::test]
    async fn season_sidecars_go_into_the_configured_season_folder() {
        // The sidecars go into the files' season folder, not a fixed
        // `Season 01`.
        let f = fixture("hardlink", false).await;
        let mut cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
        cfg.season_folder_format = "Season {season.number}".into();
        config::save_config(&f.state.db, &cfg).await.unwrap();
        let files = vec![candidate(
            &f.src,
            "Show/[G] Show - 01 [WEB 1080p].mkv",
            Some(1),
        )];
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(files, entry(100, "Show"))],
        );
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_written, 1, "{report:?}");
        let show = f.media.join("Show");
        assert!(show.join("Season 1/[G] Show - 01 [WEB 1080p].mkv").exists());
        assert!(show.join("Season 1/season.nfo").exists(), "season NFO");
        assert!(show.join("tvshow.nfo").exists(), "series NFO");
        assert!(!show.join("Season 01").exists(), "no stray season folder");
    }

    #[tokio::test]
    async fn merge_replaces_lower_quality_through_recycle_bin() {
        let f = fixture("hardlink", true).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        // What the library holds: a WEB 720p ep 1, tagged and completed.
        let old = f.media.join("Show/Season 01/Show - 01 [WEB 720p].mkv");
        touch(&old);
        let old_class = source::classify_release_sync("Show - 01 [WEB 720p].mkv", None);
        episode_tags::record_grab(
            &f.state.db,
            sid,
            1,
            &old_class,
            "Show - 01 [WEB 720p].mkv",
            "",
            1,
            false,
        )
        .await
        .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[1])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(
            &f.state.db,
            sid,
            1,
            "Show - 01 [WEB 720p].mkv",
            1,
        )
        .await
        .unwrap();

        let files = vec![
            candidate(&f.src, "Show/[G] Show - 01 [BD 1080p].mkv", Some(1)),
            candidate(&f.src, "Show/[G] Show - 02 [BD 1080p].mkv", Some(2)),
        ];
        let mut g = group(files, entry(100, "Show"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert!(g.existing.is_some(), "resolved by AL id");
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.series_merged, 1);
        assert_eq!(report.series_created, 0);
        assert_eq!(report.files_replaced, 1);
        assert_eq!(report.files_written, 1);
        assert_eq!(report.files_failed, 0, "{:?}", report.groups[0].errors);

        assert!(!old.exists(), "old file retired");
        let in_bin = walkdir::WalkDir::new(&f.bin)
            .into_iter()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy() == "Show - 01 [WEB 720p].mkv");
        assert!(in_bin, "old file landed in the recycle bin");
        assert!(
            f.media
                .join("Show/Season 01/[G] Show - 01 [BD 1080p].mkv")
                .exists()
        );
        assert!(
            f.media
                .join("Show/Season 01/[G] Show - 02 [BD 1080p].mkv")
                .exists()
        );

        let tags = episode_tags::get_for_series(&f.state.db, sid)
            .await
            .unwrap();
        assert_eq!(
            tags[&1].quality_tag, "BD-1080p",
            "re-tagged from the new file"
        );
        assert_eq!(tags[&2].quality_tag, "BD-1080p");
        let states: Vec<String> = sqlx::query_scalar(
            "SELECT state FROM episode_grab_history WHERE series_id = ? AND episode_number = 1 ORDER BY id",
        )
        .bind(sid)
        .fetch_all(&f.state.db)
        .await
        .unwrap();
        assert_eq!(
            states,
            vec!["replaced".to_string(), "completed".to_string()]
        );
    }

    /// The script of the file's own import is still encoding it: its output
    /// would land on top of the file put there now.
    #[tokio::test]
    async fn a_file_a_custom_script_works_on_is_not_replaced() {
        let f = fixture("hardlink", false).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        let old = f.media.join("Show/Season 01/Show - 01 [WEB 720p].mkv");
        touch(&old);
        let class = source::classify_release_sync("Show - 01 [WEB 720p].mkv", None);
        episode_tags::record_grab(
            &f.state.db,
            sid,
            1,
            &class,
            "Show - 01 [WEB 720p].mkv",
            "",
            1,
            false,
        )
        .await
        .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[1])
            .await
            .unwrap();
        let _at_work = script::claim(
            &crate::services::notifications::NotificationEvent::Imported {
                series_id: sid,
                series_title: "Show".into(),
                episode_number: 1,
                special: false,
                source_path: String::new(),
                dest_path: old.display().to_string(),
                quality_tag: String::new(),
                change: Default::default(),
            },
        );

        let files = vec![
            candidate(&f.src, "Show/[G] Show - 01 [BD 1080p].mkv", Some(1)),
            candidate(&f.src, "Show/[G] Show - 02 [BD 1080p].mkv", Some(2)),
        ];
        let mut g = group(files, entry(100, "Show"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();

        assert_eq!(report.files_replaced, 0);
        assert_eq!(report.files_failed, 1);
        assert!(
            report.groups[0].errors[0].contains("a custom script has not finished"),
            "{:?}",
            report.groups[0].errors
        );
        assert!(old.exists());
        assert_eq!(report.files_written, 1, "episode 2 has nothing to wait for");
    }

    const PICTURE_DRAMA_2: &str = "[Kametsu] Princess Principal - Picture Dramas (BD 1080p Hi10 FLAC) [Dual-Audio]/[Kametsu] Princess Principal Picture Drama - 02 (BD 1080p Hi10 FLAC) [3D80A3AA].mkv";

    /// A library series with `files` in its folder, each holding its own
    /// name, and episode `ep` tagged WEB 1080p. Returns the series id and
    /// its folder.
    async fn library_from_before(
        f: &Fixture,
        (anilist_id, title): (i64, &str),
        ep: i32,
        files: &[&str],
    ) -> (i64, PathBuf) {
        let sid = seed_series(&f.state.db, anilist_id, title).await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12, folder_name = ? WHERE id = ?")
            .bind(media::sanitize_folder_name(title))
            .bind(sid)
            .execute(&f.state.db)
            .await
            .unwrap();
        let folder = f.media.join(media::sanitize_folder_name(title));
        for name in files {
            touch(&folder.join(name));
        }
        let release = format!("{title} - {ep:02} [WEB 1080p].mkv");
        let class = source::classify_release_sync(&release, None);
        episode_tags::record_grab(&f.state.db, sid, ep, &class, &release, "", 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[ep])
            .await
            .unwrap();
        (sid, folder)
    }

    /// Reviews and imports `file` as episode `ep` of a library series.
    async fn import_one(
        f: &Fixture,
        (anilist_id, title): (i64, &str),
        ep: i32,
        file: &str,
    ) -> ImportReport {
        let mut g = group(
            vec![candidate(&f.src, file, Some(ep))],
            entry(anilist_id, title),
        );
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert!(g.existing.is_some());
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
        run_import(f.state.clone(), id, OPTS).await.unwrap()
    }

    /// A library from before Ryokan, a disc's Picture Dramas added to the
    /// show's folder, no recycle bin: a Replace of episode 2 deletes
    /// episode 2 and nothing else.
    #[tokio::test]
    async fn a_replace_leaves_the_picture_drama_of_the_same_number() {
        const SHOW: (i64, &str) = (98505, "Princess Principal");
        const OLD: &str = "[HorribleSubs] Princess Principal - 02 [1080p].mkv";
        const NEW: &str = "[Sav1or] Princess Principal - S01E02 - case1 Dancy Conspiracy [BD][1080p][AV1][OPUS][Dual Audio].mkv";
        let f = fixture("hardlink", false).await;
        let (sid, folder) = library_from_before(&f, SHOW, 2, &[OLD, PICTURE_DRAMA_2]).await;

        let report = import_one(&f, SHOW, 2, &format!("Princess Principal/Season 1/{NEW}")).await;

        assert_eq!(
            (report.files_replaced, report.files_failed),
            (1, 0),
            "{report:?}"
        );
        assert!(
            !folder.join(OLD).exists(),
            "episode 2's old file is retired"
        );
        assert!(folder.join("Season 01").join(NEW).exists());
        assert!(
            folder.join(PICTURE_DRAMA_2).exists(),
            "the Picture Drama was deleted with episode 2"
        );
        let tags = episode_tags::get_for_series(&f.state.db, sid)
            .await
            .unwrap();
        assert_eq!(tags[&2].release_title, NEW);
        assert_eq!(tags[&2].quality_tag, "BD-1080p");
    }

    /// The commentary of an episode kept beside it stays. With no other file
    /// of the episode it is the episode's, and is replaced as one.
    #[tokio::test]
    async fn a_replace_leaves_the_commentary_beside_the_episode() {
        const SHOW: (i64, &str) = (98505, "Princess Principal");
        const NEW: &str = "[Sav1or] Princess Principal - S01E02 - case1 Dancy Conspiracy [BD][1080p][AV1][OPUS][Dual Audio].mkv";
        const COPIES: [&str; 2] = [
            "Princess Principal - 02 (Audio Commentary) [BD].mkv",
            "Season 01/Princess Principal - S01E02 [Commentary].mkv",
        ];
        for copy in COPIES {
            for old in [
                "[HorribleSubs] Princess Principal - 02 [1080p].mkv",
                "Season 01/Princess Principal - S01E02.mkv",
            ] {
                for files in [[old, copy], [copy, old]] {
                    let f = fixture("hardlink", false).await;
                    let (_, folder) = library_from_before(&f, SHOW, 2, &files).await;
                    let report = import_one(&f, SHOW, 2, NEW).await;
                    assert_eq!(
                        (report.files_replaced, report.files_failed),
                        (1, 0),
                        "{files:?}: {report:?}"
                    );
                    assert!(!folder.join(old).exists(), "{files:?}");
                    assert!(folder.join(copy).exists(), "{copy} was deleted with {old}");
                    assert!(folder.join("Season 01").join(NEW).exists());
                }
            }
            let f = fixture("hardlink", false).await;
            let (_, folder) = library_from_before(&f, SHOW, 2, &[copy]).await;
            let report = import_one(&f, SHOW, 2, NEW).await;
            assert_eq!(report.files_replaced, 1, "{copy}: {report:?}");
            assert!(!folder.join(copy).exists());
        }

        // The commentary's name says it is the episode, and nothing of the
        // file under the name the template gives. Only a file with another
        // number in its name gets that one.
        const RENUMBERED: &str = "[Group] Princess Principal - 14 [BD 1080p].mkv";
        for old in ["Season 01/02.mkv", "Season 01/02.mp4"] {
            let f = fixture("hardlink", false).await;
            let mut cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
            cfg.episode_file_format = BARE.into();
            save_config(&f.state.db, &cfg).await.unwrap();
            let (_, folder) = library_from_before(&f, SHOW, 2, &[old, COPIES[0]]).await;
            let report = import_one(&f, SHOW, 2, RENUMBERED).await;
            assert_eq!(report.files_replaced, 1, "{old}: {report:?}");
            let landed = folder.join("Season 01/02.mkv");
            assert_eq!(fs::read_to_string(landed).unwrap(), RENUMBERED);
            assert!(!folder.join("Season 01/02.mp4").exists());
            assert!(folder.join(COPIES[0]).exists(), "deleted with {old}");
        }
    }

    /// The scan reads both files as episode 2, and the second is episode 23,
    /// "The Origin of Blind Obedience: 2".
    #[tokio::test]
    async fn a_replace_leaves_a_file_with_an_earlier_number() {
        const SHOW: (i64, &str) = (113415, "Jujutsu Kaisen");
        const OLD: &str = "Jujutsu Kaisen - 02 [480p].mkv";
        const OTHER: &str = "Jujutsu Kaisen - 23 The Origin of Blind Obedience - 2.mkv";
        let f = fixture("hardlink", false).await;
        let (_, folder) = library_from_before(&f, SHOW, 2, &[OLD, OTHER]).await;

        let report = import_one(
            &f,
            SHOW,
            2,
            "JJK/[Group] Jujutsu Kaisen - 02 [BD 1080p].mkv",
        )
        .await;

        assert_eq!(
            (report.files_replaced, report.files_failed),
            (1, 0),
            "{report:?}"
        );
        assert!(!folder.join(OLD).exists());
        assert!(folder.join(OTHER).exists(), "episode 23 was deleted");
    }

    /// Every later season's tag is unclear in the folder of a sequel whose
    /// names give no season. Another show's file that has one is not
    /// the episode's old file.
    #[tokio::test]
    async fn a_replace_leaves_a_stranger_whose_season_is_unclear() {
        use crate::services::anibridge;
        const SHOW: (i64, &str) = (142_329, "Kimetsu no Yaiba: Yuukaku-hen");
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (SHOW.0, 348_545, 3, 1, 11),
            (101_922, 348_545, 1, 1, 26),
        ])
        .await;
        for stranger in ["Laid-Back Camp - S02E02.mkv", "Laid-Back Camp - S03E02.mkv"] {
            let f = fixture("hardlink", false).await;
            let (_, folder) = library_from_before(&f, SHOW, 2, &[stranger]).await;

            let new = "Demon Slayer - Kimetsu no Yaiba (2019) - S03E02 - Infiltrating the Entertainment District [Bluray-1080p][Opus 2.0][AV1]-BlackRabbit.mkv";
            let report = import_one(&f, SHOW, 2, new).await;

            assert_eq!(
                (report.files_written, report.files_replaced),
                (1, 0),
                "{report:?}"
            );
            let placed: Vec<_> = fs::read_dir(folder.join("Season 01"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".mkv"))
                .collect();
            assert_eq!(placed.len(), 1, "{placed:?}");
            assert!(folder.join(stranger).exists(), "{stranger} was deleted");
        }
    }

    /// `Kessoku Band` is no name of Bocchi the Rock!, and only the person
    /// says whose the files are. A match Ryokan made itself says nothing, nor
    /// does a stranger put beside them later.
    #[tokio::test]
    async fn files_of_a_match_picked_by_hand_are_the_series_own() {
        use crate::handlers::library::{episodes::delete_episode_file, recycle::restore};
        use axum::extract::{Path as UrlPath, State};
        use axum::http::StatusCode;
        const SHOW: (i64, &str) = (130_003, "Bocchi the Rock!");
        const TEN: &str = "Kessoku Band - 10.mkv";
        const TWO: &str = "[Judas] Kessoku Band - 02 [1080p].mkv";
        const STRANGER: &str = "JoJo's Bizarre Adventure - S01E04.mkv";
        for by_hand in [true, false] {
            let f = fixture("hardlink", true).await;
            let db = &f.state.db;
            let mut double = candidate(&f.src, "Kessoku Band - 07-08.mkv", Some(7));
            double.episode_count = 2;
            // Renumbered, so it lands under Ryokan's name for the episode.
            let mut renamed = candidate(&f.src, "Kessoku Band - 23.mkv", Some(11));
            renamed.source_episode = Some(23);
            let files = vec![
                candidate(&f.src, TEN, Some(10)),
                candidate(&f.src, TWO, Some(2)),
                double,
                renamed,
            ];
            let mut g = group(files, entry(SHOW.0, SHOW.1));
            g.picked_by_hand = by_hand;
            let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
            let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
            assert_eq!(report.files_written, 4, "{report:?}");

            let sid: i64 = sqlx::query_scalar("SELECT id FROM series")
                .fetch_one(db)
                .await
                .unwrap();
            // One row for each episode, as for any import.
            let rows: Vec<(i32, String, String, bool)> = sqlx::query_as(
                "SELECT episode_number, release_title, quality_tag, picked_by_hand \
                 FROM episode_grab_history WHERE state = 'completed' ORDER BY episode_number",
            )
            .fetch_all(db)
            .await
            .unwrap();
            let row = |ep: i32, name: &str, quality: &str| {
                (ep, name.to_string(), quality.to_string(), by_hand)
            };
            let quality_of = |ep: i32| rows.iter().find(|r| r.0 == ep).unwrap().2.clone();
            assert_eq!(
                rows,
                [
                    row(2, TWO, &quality_of(2)),
                    row(7, "Kessoku Band - 07-08.mkv", &quality_of(7)),
                    row(8, "Kessoku Band - 07-08.mkv", &quality_of(8)),
                    row(10, TEN, &quality_of(10)),
                    row(11, "Kessoku Band - 23.mkv", &quality_of(11)),
                ]
            );
            let tags = episode_tags::get_for_series(db, sid).await.unwrap();
            for ep in [2, 10] {
                assert_eq!(tags[&ep].state, "completed");
                assert_eq!(tags[&ep].quality_tag, quality_of(ep));
            }

            let detail = crate::test_support::finished_detail(SHOW.0, SHOW.1, SHOW.1, 12);
            crate::models::metadata_cache::upsert(db, sid, SHOW.0, None, &detail)
                .await
                .unwrap();
            let folder = f.media.join(media::sanitize_folder_name(SHOW.1));
            let at = |name: &str| folder.join("Season 01").join(name);
            touch(&at(STRANGER));
            let removal = || async {
                let root = f.media.to_str().unwrap();
                let name = folder.file_name().unwrap().to_str().unwrap();
                let files = media::scan_series_folder(root, name).await;
                assert_eq!(files.len(), 5);
                let removal =
                    crate::services::own_season::files_to_delete(db, sid, files, &[], &[]).await;
                (removal.files.len(), removal.stay)
            };
            assert_eq!(removal().await, if by_hand { (4, 1) } else { (1, 4) });

            let delete = |episode: i32| {
                let state = f.state.clone();
                async move {
                    let resp = delete_episode_file(
                        State(state),
                        axum_htmx::HxRequest(false),
                        UrlPath((SHOW.0, episode)),
                    )
                    .await;
                    let status = resp.status();
                    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await;
                    let body: serde_json::Value = serde_json::from_slice(&body.unwrap()).unwrap();
                    (status, body)
                }
            };
            assert_eq!(delete(4).await.0, StatusCode::CONFLICT);
            assert!(at(STRANGER).exists());
            for (episode, name) in [(10, TEN), (2, TWO)] {
                if !by_hand {
                    assert_eq!(delete(episode).await.0, StatusCode::CONFLICT, "{name}");
                    assert!(at(name).exists());
                    continue;
                }
                let (status, body) = delete(episode).await;
                assert_eq!((status, at(name).exists()), (StatusCode::OK, false));
                // Undo gives back the same file, still the series'.
                let entry = body["recycle_entry_id"].as_str().unwrap().to_string();
                let back = restore(State(f.state.clone()), UrlPath(entry)).await;
                assert_eq!((back.status(), at(name).exists()), (StatusCode::OK, true));
                assert_eq!(removal().await, (4, 1));
                assert_eq!(delete(episode).await.0, StatusCode::OK, "{name}");
                assert!(!at(name).exists());
                touch(&at(name));
            }
        }
    }

    /// A franchise in one folder, as its pack ships: the Picture Dramas
    /// and the sequel's episode 1 are not the first season's.
    #[tokio::test]
    async fn a_replace_leaves_the_franchises_other_files_of_the_same_number() {
        const SHOW: (i64, &str) = (1575, "Code Geass: Hangyaku no Lelouch");
        const OLD: &str =
            "Season 01/Code Geass_ Hangyaku no Lelouch - S01E01 - The Day a New Demon was Born.mkv";
        const BESIDE: [&str; 5] = [
            "Picture Drama/Code Geass Hangyaku no Lelouch R1 Picture Drama/Code Geass Hangyaku no Lelouch R1 Picture Drama 01.mkv",
            "Picture Drama/Code Geass Hangyaku no Lelouch R2 Picture Drama/Code Geass Hangyaku no Lelouch R2 Picture Drama 01.mkv",
            "Code Geass Hangyaku no Lelouch R2/Code Geass Hangyaku no Lelouch R2 2x01.mkv",
            "[DeadFish] Code Geass R2 - 01 [BD][720p][AAC].mp4",
            "[Exiled-Destiny]_Code_Geass_Picture_Drama_Ep01_(E367EE20).mkv",
        ];
        let f = fixture("hardlink", false).await;
        let (_, folder) =
            library_from_before(&f, SHOW, 1, &[&[OLD], BESIDE.as_slice()].concat()).await;

        let new =
            "[neovzn] Code Geass Lelouch of the Rebellion - S01E01v3 (BD Remux 1080p FLAC).mkv";
        let report = import_one(&f, SHOW, 1, new).await;

        assert_eq!(report.files_replaced, 1, "{report:?}");
        assert!(!folder.join(OLD).exists());
        assert!(folder.join("Season 01").join(new).exists());
        let gone: Vec<&str> = BESIDE
            .into_iter()
            .filter(|name| !folder.join(name).exists())
            .collect();
        assert!(gone.is_empty(), "deleted with episode 1: {gone:?}");
    }

    /// The episode was tagged from the Picture Drama's name: the file is
    /// added and nothing is retired, and the review says so.
    #[tokio::test]
    async fn a_replace_with_nothing_to_retire_is_an_import() {
        const SHOW: (i64, &str) = (98505, "Princess Principal");
        let f = fixture("hardlink", false).await;
        let (_, folder) = library_from_before(&f, SHOW, 2, &[PICTURE_DRAMA_2]).await;

        let new = "[Sav1or] Princess Principal - S01E02 - case1 Dancy Conspiracy [BD][1080p][AV1][OPUS][Dual Audio].mkv";
        let row = review_one(&f, SHOW, 2, new).await;
        assert_eq!(
            (row.status, row.status_label),
            (FileStatus::ImportBeside, "Import")
        );
        let report = import_one(&f, SHOW, 2, new).await;

        assert_eq!(
            (report.files_written, report.files_replaced),
            (1, 0),
            "{report:?}"
        );
        assert!(folder.join("Season 01").join(new).exists());
        assert!(folder.join(PICTURE_DRAMA_2).exists());
    }

    const EGYPT_ARC: (i64, &str) = (
        20799,
        "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
    );
    const EGYPT_ARC_27: &str =
        "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders Egypt Arc - 27 [1080p].mkv";

    /// Battle in Egypt, 24 episodes after 24 of Stardust Crusaders in the
    /// same TVDB season, its episode 3 tagged and `files` in its folder.
    /// The caller holds `anibridge::TEST_CACHE_LOCK`.
    async fn egypt_arc(f: &Fixture, files: &[&str]) -> PathBuf {
        crate::services::anibridge::seed_tvdb_ranges_for_tests(&[
            (20_474, 262_954, 2, 1, 24),
            (EGYPT_ARC.0, 262_954, 2, 25, 48),
        ])
        .await;
        let (sid, folder) = library_from_before(f, EGYPT_ARC, 3, files).await;
        sqlx::query(
            "UPDATE series SET episodes = 24, cumulative_prior_episodes = 24, \
             cumulative_offset_known = 1, cumulative_offset_source = 'rule' WHERE id = ?",
        )
        .bind(sid)
        .execute(&f.state.db)
        .await
        .unwrap();
        folder
    }

    /// The library's episode 3 goes by a name AniList does not have, which
    /// is not enough to delete it on, so it stays beside the new file. The
    /// review says what the import does.
    #[tokio::test]
    async fn the_review_says_when_the_old_copy_stays() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let f = fixture("hardlink", false).await;
        let folder = egypt_arc(&f, &[EGYPT_ARC_27]).await;
        let new = "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - Battle in Egypt - 03 [BD 1080p].mkv";

        let row = review_one(&f, EGYPT_ARC, 3, new).await;
        assert_eq!(
            (row.status_label, row.existing_label()),
            ("Import", "keeps WEB-1080p".to_string())
        );
        let report = import_one(&f, EGYPT_ARC, 3, new).await;
        assert_eq!(
            (
                report.files_written,
                report.files_replaced,
                report.files_failed
            ),
            (1, 0, 0),
            "{report:?}"
        );
        assert!(folder.join(EGYPT_ARC_27).exists());
        assert!(folder.join("Season 01").join(new).exists());
    }

    /// Under the show's own name the old file is replaced, as the review
    /// says, and an episode whose file is gone is a plain import.
    #[tokio::test]
    async fn the_review_says_replace_only_for_a_file_that_goes() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let new = "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - Battle in Egypt - 03 [BD 1080p].mkv";
        let old = "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - Battle in Egypt - 03 [WEB 1080p].mkv";
        for (files, label, have, counted) in [
            (vec![old], "Replace", "have WEB-1080p", (0, 1)),
            (vec![], "Import", "", (1, 0)),
        ] {
            let f = fixture("hardlink", false).await;
            let folder = egypt_arc(&f, &files).await;
            fs::create_dir_all(&folder).unwrap();
            let row = review_one(&f, EGYPT_ARC, 3, new).await;
            assert_eq!(
                (row.status_label, row.existing_label().as_str()),
                (label, have)
            );
            let report = import_one(&f, EGYPT_ARC, 3, new).await;
            assert_eq!((report.files_written, report.files_replaced), counted);
            assert!(!folder.join(old).exists());
        }
    }

    /// A file that arrived after the review is not one the user saw go.
    #[tokio::test]
    async fn a_review_that_kept_the_old_copy_replaces_none_that_came_since() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        let f = fixture("hardlink", false).await;
        let folder = egypt_arc(&f, &[EGYPT_ARC_27]).await;
        let new = "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - Battle in Egypt - 03 [BD 1080p].mkv";
        let mut g = group(
            vec![candidate(&f.src, new, Some(3))],
            entry(EGYPT_ARC.0, EGYPT_ARC.1),
        );
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert_eq!(review(&f, &g).await.status, FileStatus::ImportBeside);
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
        let since = folder.join(
            "[Group] JoJo's Bizarre Adventure - Stardust Crusaders - Battle in Egypt - 03 [WEB 1080p].mkv",
        );
        touch(&since);

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();

        assert_eq!(
            (report.files_replaced, report.files_failed),
            (0, 1),
            "{report:?}"
        );
        assert!(since.exists());
    }

    /// The library's file holds episodes 3 and 4, and the new one only 3.
    #[tokio::test]
    async fn the_review_says_when_the_librarys_file_holds_more() {
        const SHOW: (i64, &str) = (100, "Show");
        const DOUBLE: &str = "Show - 03-04 [WEB 720p].mkv";
        let f = fixture("hardlink", false).await;
        let (_, folder) = library_from_before(&f, SHOW, 3, &[DOUBLE]).await;
        let new = "Show - 03 [BD 1080p].mkv";

        let row = review_one(&f, SHOW, 3, new).await;
        assert_eq!(
            (row.status, row.existing_label()),
            (
                FileStatus::AlreadyPresent,
                "have WEB-1080p as E03-E04".to_string()
            )
        );
        let report = import_one(&f, SHOW, 3, new).await;
        assert_eq!((report.files_written, report.files_replaced), (0, 0));
        assert!(folder.join(DOUBLE).exists());
    }

    /// The library's drive is away during the review, so what its files are
    /// is not known: the tags are all there is to go by.
    #[tokio::test]
    async fn a_review_with_the_library_away_goes_by_the_tags() {
        let f = fixture("hardlink", false).await;
        let old = "Show - 03 [WEB 1080p].mkv";
        library_from_before(&f, (100, "Show"), 3, &[old]).await;
        fs::rename(&f.media, f.media.with_extension("away")).unwrap();
        let new = "Show - 03 [BD 1080p].mkv";
        let row = review_one(&f, (100, "Show"), 3, new).await;
        assert_eq!(row.status, FileStatus::WouldReplace);
    }

    const EIGHTY_SIX: (i64, &str) = (116589, "86 EIGHTY-SIX");
    const EIGHTY_SIX_1: &str = "Season 01/86 EIGHTY-SIX - S01E01.mkv";
    const TRIX_1: &str = "[Trix] 86 (Eighty-Six) S01E01 (AV1 1080p Opus).mkv";

    /// What the review says about `file` as episode 1 of 86, and the
    /// quality it says the library has.
    async fn review_trix(f: &Fixture, file: &str) -> (FileStatus, String) {
        let view = review_one(f, EIGHTY_SIX, 1, file).await;
        (view.status, view.existing_quality)
    }

    /// The review's row for `file` as episode `ep` of a library series.
    async fn review_one(
        f: &Fixture,
        (anilist_id, title): (i64, &str),
        ep: i32,
        file: &str,
    ) -> preview::FileView {
        let mut g = group(
            vec![candidate(&f.src, file, Some(ep))],
            entry(anilist_id, title),
        );
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        review(f, &g).await
    }

    /// The review's row for the one file of a group in the library.
    async fn review(f: &Fixture, g: &SeriesGroup) -> preview::FileView {
        review_all(f, std::slice::from_ref(g)).await.remove(0)
    }

    /// The review's rows for the files of the groups of one library series.
    async fn review_all(f: &Fixture, groups: &[SeriesGroup]) -> Vec<preview::FileView> {
        let cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
        let folders = HashSet::from([groups[0].existing.as_ref().unwrap().folder_name.clone()]);
        let views = preview::project_groups(
            groups,
            &ProjectionContext {
                media_root: &f.media.to_string_lossy(),
                owned_folders: &folders,
                disk_folders: &folders,
                title_pref: "english",
                series_folder_format: naming::DEFAULT_SERIES_FOLDER_FORMAT,
                season_folder_format: naming::DEFAULT_SEASON_FOLDER_FORMAT,
                episode_file_format: &cfg.episode_file_format,
            },
        );
        views.into_iter().flat_map(|view| view.files).collect()
    }

    /// Episode 1 in the library, its quality set to BD 1080p by hand.
    async fn eighty_six_pinned(f: &Fixture) -> (i64, PathBuf) {
        let (sid, folder) = library_from_before(f, EIGHTY_SIX, 1, &[EIGHTY_SIX_1]).await;
        episode_tags::set_manual_override(&f.state.db, sid, 1, "BluRay", "1080p", false, false, "")
            .await
            .unwrap();
        (sid, folder)
    }

    /// Deleted on the series page, the episode is imported again. The
    /// choice waits for the next file, and protects that one.
    #[tokio::test]
    async fn a_quality_set_by_hand_does_not_outlive_its_file() {
        let pinned = (FileStatus::Pinned, "BD-1080p".to_string());
        let f = fixture("hardlink", false).await;
        let (sid, folder) = eighty_six_pinned(&f).await;
        assert_eq!(review_trix(&f, TRIX_1).await, pinned);

        // What the page's delete does.
        fs::remove_file(folder.join(EIGHTY_SIX_1)).unwrap();
        episode_tags::clear_episode_tag(&f.state.db, sid, 1)
            .await
            .unwrap();
        assert_eq!(
            review_trix(&f, TRIX_1).await,
            (FileStatus::Import, String::new())
        );

        // Restored from the recycle bin: held again.
        touch(&folder.join(EIGHTY_SIX_1));
        assert_eq!(review_trix(&f, TRIX_1).await, pinned);
        fs::remove_file(folder.join(EIGHTY_SIX_1)).unwrap();

        let report = import_one(&f, EIGHTY_SIX, 1, TRIX_1).await;
        assert_eq!(
            (report.files_written, report.files_failed),
            (1, 0),
            "{report:?}"
        );
        assert!(folder.join("Season 01").join(TRIX_1).exists());
        let tags = episode_tags::get_for_series(&f.state.db, sid)
            .await
            .unwrap();
        assert!(tags[&1].manual_override);
        assert_eq!(tags[&1].quality_tag, "BD-1080p");
        assert_eq!(review_trix(&f, &format!("copy/{TRIX_1}")).await, pinned);
    }

    /// The file imported for a pinned episode is the one on record, under a
    /// name of its own or the template's, whether the page or something else
    /// deleted the file that was there. Once unpinned the row is all the new
    /// file's.
    #[tokio::test]
    async fn a_file_imported_for_a_pinned_episode_is_on_record_as_itself() {
        const SHOW: (i64, &str) = (100, "Show");
        const OLD: &str = "Season 01/Show - S01E01.mkv";
        for deleted_on_the_page in [true, false] {
            for new in [
                "[G] Show - 01 [BD 1080p].mkv",
                "[G] Show - 13 [BD 1080p].mkv",
            ] {
                let case = format!("{new}, deleted on the page: {deleted_on_the_page}");
                let f = fixture("hardlink", false).await;
                let db = &f.state.db;
                let (sid, folder) = library_from_before(&f, SHOW, 1, &[OLD]).await;
                episode_tags::mark_grab_history_completed(db, sid, 1, "Show - S01E01.mkv", 1)
                    .await
                    .unwrap();
                episode_tags::set_manual_override(db, sid, 1, "DVD", "480p", false, false, "")
                    .await
                    .unwrap();
                fs::remove_file(folder.join(OLD)).unwrap();
                if deleted_on_the_page {
                    episode_tags::clear_episode_tag(db, sid, 1).await.unwrap();
                    episode_tags::mark_grab_history_removed(db, sid, 1)
                        .await
                        .unwrap();
                }

                let report = import_one(&f, SHOW, 1, new).await;

                assert_eq!(report.files_written, 1, "{case}: {report:?}");
                let row = || async {
                    let tag = episode_tags::get_for_series(db, sid)
                        .await
                        .unwrap()
                        .remove(&1)
                        .unwrap();
                    (tag.quality_tag, tag.release_title)
                };
                let expected = |quality: &str| (quality.to_string(), new.to_string());
                assert_eq!(row().await, expected("DVD-480p"), "{case}");

                episode_tags::set_manual_override(db, sid, 1, "", "", false, false, "")
                    .await
                    .unwrap();
                assert_eq!(row().await, expected("BD-1080p"), "{case}, unpinned");
            }
        }
    }

    /// The pinned episode's next file is on its way. The grab leaves the
    /// pinned row as it was, so only the grab itself says so.
    #[tokio::test]
    async fn a_pinned_episode_on_its_way_waits_for_its_download() {
        const RSS: &str = "[SubsPlease] 86 - Eighty Six - 01 (1080p) [1B13598F].mkv";
        for deleted_on_the_page in [true, false] {
            let f = fixture("hardlink", false).await;
            let (sid, folder) = eighty_six_pinned(&f).await;
            fs::remove_file(folder.join(EIGHTY_SIX_1)).unwrap();
            if deleted_on_the_page {
                episode_tags::clear_episode_tag(&f.state.db, sid, 1)
                    .await
                    .unwrap();
            }
            let class = source::classify_release_sync(RSS, None);
            episode_tags::record_grab(&f.state.db, sid, 1, &class, RSS, "SubsPlease", 1, false)
                .await
                .unwrap();
            crate::models::grabbed_torrents::record_grab(
                &f.state.db,
                "aabb",
                RSS,
                sid,
                &[1],
                false,
            )
            .await
            .unwrap();

            assert_eq!(
                review_trix(&f, TRIX_1).await,
                (FileStatus::Downloading, String::new())
            );
            let report = import_one(&f, EIGHTY_SIX, 1, TRIX_1).await;
            assert_eq!(report.files_written, 0, "{report:?}");
        }
    }

    /// The file went outside Ryokan, so its tag still reads `completed`.
    /// Only a folder that can be read shows that it is gone.
    #[tokio::test]
    async fn a_pin_is_let_go_only_when_its_file_is_known_to_be_gone() {
        let f = fixture("hardlink", false).await;
        let (sid, folder) = eighty_six_pinned(&f).await;
        // Another series, or the root would look like an unmounted share.
        fs::create_dir(f.media.join("Another Show")).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        assert_eq!(review_trix(&f, TRIX_1).await.0, FileStatus::Import);

        // A download the choice was made for is still one.
        sqlx::query("UPDATE episode_quality_tags SET state = 'grabbed' WHERE series_id = ?")
            .bind(sid)
            .execute(&f.state.db)
            .await
            .unwrap();
        assert_eq!(review_trix(&f, TRIX_1).await.0, FileStatus::Downloading);

        // The folder is on a mount that dropped, then the whole library is.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(f.media.join("not mounted"), &folder).unwrap();
            assert_eq!(review_trix(&f, TRIX_1).await.0, FileStatus::Pinned);
            fs::remove_file(&folder).unwrap();
        }
        fs::rename(&f.media, f.media.with_file_name("unmounted")).unwrap();
        assert_eq!(review_trix(&f, TRIX_1).await.0, FileStatus::Pinned);
        // The mount point, empty, of a library that has a file on record.
        fs::create_dir(&f.media).unwrap();
        let (other, _) = library_from_before(&f, (100, "Show"), 1, &[]).await;
        episode_tags::mark_grab_history_completed(&f.state.db, other, 1, "Show - 01.mkv", 5)
            .await
            .unwrap();
        assert_eq!(review_trix(&f, TRIX_1).await.0, FileStatus::Pinned);
    }

    /// A file that is not the episode's by its name, at the very name the
    /// new file would take: not retired, so not overwritten either.
    #[tokio::test]
    async fn a_replace_does_not_overwrite_a_file_it_does_not_retire() {
        let f = fixture("hardlink", false).await;
        let name = "Show Picture Drama - 01 [BD 1080p].mkv";
        let (_, folder) = library_from_before(&f, (100, "Show"), 1, &[]).await;
        let there = folder.join("Season 01").join(name);
        touch(&there);
        fs::write(&there, b"the library's own").unwrap();

        let row = review_one(&f, (100, "Show"), 1, name).await;
        assert_eq!(row.status, FileStatus::AlreadyOnDisk);
        let report = import_one(&f, (100, "Show"), 1, name).await;

        assert_eq!(
            (report.files_replaced, report.files_written),
            (0, 0),
            "{report:?}"
        );
        assert_eq!(fs::read(&there).unwrap(), b"the library's own");
        let left: Vec<String> = fs::read_dir(folder.join("Season 01"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, vec![name.to_string()], "nothing staged is left");
    }

    /// A Replace whose new file cannot be placed (the source went away
    /// between the review and the confirm) leaves the library's file and
    /// its tag where they are.
    #[tokio::test]
    async fn a_replace_that_cannot_place_its_file_keeps_the_library_s() {
        let f = fixture("hardlink", false).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        let old = f.media.join("Show/Season 01/Show - 01 [WEB 720p].mkv");
        touch(&old);
        let old_class = source::classify_release_sync("Show - 01 [WEB 720p].mkv", None);
        episode_tags::record_grab(
            &f.state.db,
            sid,
            1,
            &old_class,
            "Show - 01 [WEB 720p].mkv",
            "",
            1,
            false,
        )
        .await
        .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[1])
            .await
            .unwrap();

        let files = vec![candidate(
            &f.src,
            "Show/[G] Show - 01 [BD 1080p].mkv",
            Some(1),
        )];
        let mut g = group(files, entry(100, "Show"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert!(g.existing.is_some());
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);

        // The source drive drops after the review.
        fs::remove_file(f.src.join("Show/[G] Show - 01 [BD 1080p].mkv")).unwrap();

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_replaced, 0);
        assert_eq!(report.files_failed, 1, "{:?}", report.groups[0].errors);
        assert!(
            old.exists(),
            "the library's episode was deleted although nothing replaced it"
        );
        let tags = episode_tags::get_for_series(&f.state.db, sid)
            .await
            .unwrap();
        assert!(tags.contains_key(&1), "its tag row went with it");
    }

    /// A Replace whose old file the recycle bin refuses, in move mode: the
    /// staged file goes back to the source, so neither copy is lost and
    /// nothing is left under the staging name.
    #[tokio::test]
    async fn a_refused_recycle_puts_a_moved_file_back() {
        let f = fixture("move", false).await;
        // A bin whose parent is a regular file can't be created.
        let blocker = f.media.parent().unwrap().join("blocker");
        fs::write(&blocker, b"not a dir").unwrap();
        let mut cfg = crate::models::config::get_config(&f.state.db)
            .await
            .unwrap()
            .unwrap();
        cfg.recycle_bin_path = blocker.join("recycle").to_string_lossy().into_owned();
        save_config(&f.state.db, &cfg).await.unwrap();
        let sid = seed_series(&f.state.db, 100, "Show").await;
        let old = f.media.join("Show/Season 01/Show - 01 [WEB 720p].mkv");
        touch(&old);
        let old_class = source::classify_release_sync("Show - 01 [WEB 720p].mkv", None);
        episode_tags::record_grab(
            &f.state.db,
            sid,
            1,
            &old_class,
            "Show - 01 [WEB 720p].mkv",
            "",
            1,
            false,
        )
        .await
        .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[1])
            .await
            .unwrap();

        let files = vec![candidate(
            &f.src,
            "Show/[G] Show - 01 [BD 1080p].mkv",
            Some(1),
        )];
        let src_file = files[0].path.clone();
        let mut g = group(files, entry(100, "Show"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        let id = ready_session(&f.state, &f.src, ImportMode::Move, vec![g]);

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_replaced, 0);
        assert_eq!(report.files_failed, 1, "{:?}", report.groups[0].errors);
        assert!(old.exists(), "the library's file stays");
        assert!(src_file.exists(), "the moved file is back at its source");
        let season: Vec<String> = fs::read_dir(old.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".mkv") || n.ends_with(".ryokan-new"))
            .collect();
        assert_eq!(season, vec!["Show - 01 [WEB 720p].mkv".to_string()]);
    }

    /// A Replace over two old files, episode 5 a link and episode 6 in a
    /// folder Ryokan can't write to: nothing goes until both can, and the
    /// file the link names stays either way.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_replace_retires_all_of_its_old_files_or_none() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture("hardlink", false).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        let named = f.src.join("seeding/Show - 05 [WEB 720p].mkv");
        let five = f.media.join("Show/Season 01/Show - 05 [WEB 720p].mkv");
        let locked = f.media.join("Show/Season 1");
        let six = locked.join("Show - 06 [WEB 720p].mkv");
        for path in [&named, &six] {
            touch(path);
        }
        fs::create_dir_all(five.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&named, &five).unwrap();
        for ep in [5, 6] {
            let name = format!("Show - 0{ep} [WEB 720p].mkv");
            let class = source::classify_release_sync(&name, None);
            episode_tags::record_grab(&f.state.db, sid, ep, &class, &name, "", 1, false)
                .await
                .unwrap();
        }
        episode_tags::mark_completed(&f.state.db, sid, &[5, 6])
            .await
            .unwrap();
        let import = async || {
            let mut file = candidate(&f.src, "Show/[G] Show - 05-06 [BD 1080p].mkv", Some(5));
            file.episode_count = 2;
            let mut g = group(vec![file], entry(100, "Show"));
            crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
            let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
            run_import(f.state.clone(), id, OPTS).await.unwrap()
        };

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        // Root writes anywhere, so there is nothing to refuse.
        if fs::write(locked.join("probe"), b"").is_err() {
            let report = import().await;
            assert_eq!(report.files_failed, 1, "{:?}", report.groups[0].errors);
            assert!(five.exists(), "episode 5 went although nothing replaced it");
            assert!(six.exists());
        }

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        let report = import().await;
        assert_eq!(report.files_replaced, 1, "{:?}", report.groups[0].errors);
        assert!(
            !five.is_symlink() && !six.exists(),
            "the old files are gone"
        );
        assert!(named.exists(), "the file the link names was deleted");
    }

    /// Two seasons kept in the second one's folder. The first season's
    /// episode 2 has the same number, and every word of its name is in the
    /// second's.
    #[tokio::test]
    async fn a_replace_in_a_sequels_folder_leaves_the_first_seasons_episode() {
        use crate::services::anibridge;
        use crate::test_support::YOUJO_SENKI_2;
        const OLD: &str = "Season 01/[Erai-raws] Youjo Senki II - 02 [480p].mkv";
        const FIRST_SEASON: [&str; 4] = [
            "[HorribleSubs] Youjo Senki - 02 [1080p].mkv",
            // Episode 5 to a scan that knows no series, 2 by its name.
            "Youjo Senki - Episode 02 - Prologue - 5.mkv",
            "[Judas] Youjo Senki - S01E02.mkv",
            "Season 01/Saga of Tanya the Evil - S01E02.mkv",
        ];
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(YOUJO_SENKI_2.anilist_id, 1, 2, Some(0))])
            .await;
        let f = fixture("hardlink", false).await;
        let sid = crate::test_support::seed_sequel(&f.state.db, &YOUJO_SENKI_2).await;
        let row = series::get_by_id(&f.state.db, sid).await.unwrap().unwrap();
        let folder = f.media.join(&row.folder_name);
        touch(&folder.join(OLD));
        for name in FIRST_SEASON {
            touch(&folder.join(name));
        }
        let class = source::classify_release_sync(OLD, None);
        episode_tags::record_grab(&f.state.db, sid, 2, &class, OLD, "", 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[2])
            .await
            .unwrap();

        let report = import_one(
            &f,
            (YOUJO_SENKI_2.anilist_id, YOUJO_SENKI_2.english),
            2,
            "Youjo Senki S2/[SubsPlease] Youjo Senki S2 - 02 (1080p).mkv",
        )
        .await;

        assert_eq!(
            (report.files_replaced, report.files_failed),
            (1, 0),
            "{report:?}"
        );
        assert!(!folder.join(OLD).exists(), "the season's old file is gone");
        for name in FIRST_SEASON {
            assert!(folder.join(name).exists(), "{name} was deleted");
        }
    }

    /// The sequel's old episode 2 under the name the template gives the new
    /// one, with no import on record. The name alone says nothing, and only
    /// that file is the episode's: the first season's stays.
    #[tokio::test]
    async fn a_replace_takes_the_old_file_under_the_new_ones_name() {
        use crate::services::anibridge;
        use crate::test_support::YOUJO_SENKI_2;
        const FIRST_SEASON: &str = "[HorribleSubs] Youjo Senki - 02 [1080p].mkv";
        const NEW: &str = "[Group] Youjo Senki II - S02E02 [BD 1080p].mkv";
        const SHOW: (i64, &str) = (YOUJO_SENKI_2.anilist_id, YOUJO_SENKI_2.english);
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(YOUJO_SENKI_2.anilist_id, 1, 2, Some(0))])
            .await;
        for (template, old, lands_as) in [
            (BARE, "02.mkv", "02.mkv"),
            (BARE, "02.mp4", "02.mkv"),
            (TAGGED, "S01E02.mkv", "S01E02.mkv"),
        ] {
            let f = fixture("hardlink", true).await;
            let mut cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
            cfg.episode_file_format = template.into();
            save_config(&f.state.db, &cfg).await.unwrap();
            let sid = crate::test_support::seed_sequel(&f.state.db, &YOUJO_SENKI_2).await;
            let row = series::get_by_id(&f.state.db, sid).await.unwrap().unwrap();
            let folder = f.media.join(&row.folder_name);
            touch(&folder.join("Season 01").join(old));
            touch(&folder.join(FIRST_SEASON));
            let release = "Youjo Senki II - 02 [WEB 1080p].mkv";
            let class = source::classify_release_sync(release, None);
            episode_tags::record_grab(&f.state.db, sid, 2, &class, release, "", 1, false)
                .await
                .unwrap();
            episode_tags::mark_completed(&f.state.db, sid, &[2])
                .await
                .unwrap();

            let said = review_one(&f, SHOW, 2, NEW).await;
            assert_eq!(
                (said.status, said.existing_label().as_str()),
                (FileStatus::WouldReplace, "have WEB-1080p"),
                "{old}"
            );
            assert!(
                said.dest.ends_with(&format!("Season 01/{lands_as}")),
                "{}",
                said.dest
            );
            let report = import_one(&f, SHOW, 2, NEW).await;
            assert_eq!(
                (report.files_replaced, report.files_failed),
                (1, 0),
                "{old}: {report:?}"
            );
            let landed = folder.join("Season 01").join(lands_as);
            assert_eq!(fs::read_to_string(landed).unwrap(), NEW);
            let recycled = walkdir::WalkDir::new(&f.bin)
                .into_iter()
                .flatten()
                .filter(|e| e.file_name() == old)
                .count();
            assert_eq!(recycled, 1, "{old} goes to the recycle bin");
            assert!(folder.join(FIRST_SEASON).exists(), "{old}");
        }
    }

    /// `02 [1080p WEB-DL].mkv` says nothing alone. It is episode 2 where the
    /// template gives the episode that name, whatever quality the new file
    /// is, and nothing in particular under any other template.
    #[tokio::test]
    async fn a_replace_takes_an_old_file_only_the_template_names() {
        const SHOW: (i64, &str) = (98505, "Princess Principal");
        const OLD: &str = "Season 01/02 [1080p WEB-DL].mkv";
        const NEW: &str = "[Group] Princess Principal - 02 [BD 1080p].mkv";
        for (template, status) in [
            (
                "{episode.number:00} [{quality.full}]{ext}",
                FileStatus::WouldReplace,
            ),
            (
                naming::DEFAULT_EPISODE_FILE_FORMAT,
                FileStatus::ImportBeside,
            ),
        ] {
            let f = fixture("hardlink", true).await;
            let mut cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
            cfg.episode_file_format = template.into();
            save_config(&f.state.db, &cfg).await.unwrap();
            let (_, folder) = library_from_before(&f, SHOW, 2, &[OLD]).await;

            assert_eq!(review_one(&f, SHOW, 2, NEW).await.status, status);
            let report = import_one(&f, SHOW, 2, NEW).await;

            assert_eq!(report.files_failed, 0, "{report:?}");
            assert!(folder.join("Season 01").join(NEW).exists());
            let goes = status == FileStatus::WouldReplace;
            assert_eq!(folder.join(OLD).exists(), !goes, "{template}");
        }
    }

    const TAGGED: &str = "S{season.number:00}E{episode.number:00}{ext}";
    const BARE: &str = "{episode.number:00}{ext}";

    /// Twelve episodes after eleven, all in TVDB's season 1: there `S01E12`
    /// is the second part's episode 1 and `S01E23` its episode 12.
    const EIGHTY_SIX_2: Sequel = Sequel {
        anilist_id: 131586,
        romaji: "86: Eighty Six Part 2",
        english: "86 EIGHTY-SIX Part 2",
        episodes: 12,
        prequel_id: EIGHTY_SIX.0,
        prequel_romaji: "86: Eighty Six",
        prequel_english: EIGHTY_SIX.1,
        prequel_episodes: 11,
    };

    /// Thirteen after twelve, so `S01E13` is episode 1 and the name of
    /// episode 13.
    const SPY_FAMILY_2: Sequel = Sequel {
        anilist_id: 142838,
        romaji: "SPY×FAMILY Part 2",
        english: "SPY x FAMILY Cour 2",
        episodes: 13,
        prequel_id: 140960,
        prequel_romaji: "SPY×FAMILY",
        prequel_english: "SPY x FAMILY",
        prequel_episodes: 12,
    };

    /// Both parts are in TVDB's season 1, one after the other. The caller
    /// holds `anibridge::TEST_CACHE_LOCK`.
    async fn split_season_1(part: &Sequel) {
        let prior = part.prequel_episodes;
        crate::services::anibridge::seed_tvdb_ranges_for_tests(&[
            (part.prequel_id, 1, 1, 1, prior),
            (part.anilist_id, 1, 1, prior + 1, prior + part.episodes),
        ])
        .await;
    }

    /// A library with a recycle bin, episode files named by `template`, and
    /// `files` in the folder of `sequel`, whose episodes `tagged` are on
    /// record as WEB 1080p. Returns the folder.
    async fn sequel_library(
        sequel: &Sequel,
        template: &str,
        files: &[String],
        tagged: &[i32],
    ) -> (Fixture, PathBuf) {
        naming::validate(naming::TemplateKind::EpisodeFile, template).expect("Settings takes it");
        let f = fixture("hardlink", true).await;
        let mut cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
        cfg.episode_file_format = template.into();
        save_config(&f.state.db, &cfg).await.unwrap();
        let sid = crate::test_support::seed_sequel(&f.state.db, sequel).await;
        let row = series::get_by_id(&f.state.db, sid).await.unwrap().unwrap();
        let folder = f.media.join(&row.folder_name);
        for name in files {
            touch(&folder.join(name));
        }
        for &ep in tagged {
            let release = format!("{} - {ep:02} [WEB 1080p].mkv", sequel.english);
            let class = source::classify_release_sync(&release, None);
            episode_tags::record_grab(&f.state.db, sid, ep, &class, &release, "", 1, false)
                .await
                .unwrap();
            episode_tags::mark_completed(&f.state.db, sid, &[ep])
                .await
                .unwrap();
        }
        (f, folder)
    }

    /// A card with the BD file of each of `episodes`, numbered as TVDB does.
    async fn bd_card(f: &Fixture, part: &Sequel, episodes: &[i32]) -> SeriesGroup {
        let files = episodes
            .iter()
            .map(|&ep| {
                let shown = ep + part.prequel_episodes;
                let name = bd_name(part, ep);
                let mut file = candidate(&f.src, &name, Some(ep));
                file.source_episode = Some(shown);
                file
            })
            .collect();
        let mut card = group(files, entry(part.anilist_id, part.english));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut card).await;
        card
    }

    fn bd_name(part: &Sequel, ep: i32) -> String {
        let shown = ep + part.prequel_episodes;
        format!(
            "[Group] {} - S01E{shown} [BD 1080p].mkv",
            part.prequel_english
        )
    }

    /// What the review says of each file, and the import's report.
    async fn review_and_import(
        f: &Fixture,
        cards: Vec<SeriesGroup>,
    ) -> (Vec<FileStatus>, ImportReport) {
        let said = review_all(f, &cards).await;
        let mut named = binned(f);
        named.extend(
            said.iter()
                .flat_map(|row| row.removes.iter().map(|old| old.name.clone())),
        );
        named.sort();
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, cards);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(named, binned(f), "the review names every file that goes");
        (said.into_iter().map(|row| row.status).collect(), report)
    }

    /// Of `files`, those that no longer hold what [`touch`] wrote.
    fn changed(folder: &Path, files: &[String]) -> Vec<String> {
        files
            .iter()
            .filter(|name| {
                let path = folder.join(name);
                let own = path.file_name().unwrap().to_str().unwrap();
                fs::read_to_string(&path).ok().as_deref() != Some(own)
            })
            .cloned()
            .collect()
    }

    /// The videos in the recycle bin, by name.
    fn binned(f: &Fixture) -> Vec<String> {
        let mut found: Vec<String> = walkdir::WalkDir::new(&f.bin)
            .into_iter()
            .flatten()
            .filter(|e| {
                e.path()
                    .extension()
                    .is_some_and(|x| x == "mkv" || x == "mp4")
            })
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        found.sort();
        found
    }

    fn owned<const N: usize>(names: [&str; N]) -> Vec<String> {
        names.map(String::from).to_vec()
    }

    /// The library has TVDB's numbers and the template no series name, so
    /// the new episode 12 gets the name episode 1 has. The mappings know the
    /// show, or do not have it yet.
    #[tokio::test]
    async fn a_replace_leaves_another_episode_that_has_the_new_ones_name() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        for (template, library) in [
            (
                TAGGED,
                owned([
                    "Season 01/S01E12.mkv",
                    "Season 01/S01E13.mkv",
                    "Season 01/S01E22.mkv",
                    "Season 01/S01E23.mkv",
                ]),
            ),
            (
                BARE,
                owned([
                    "Season 01/12.mkv",
                    "Season 01/13.mkv",
                    "Season 01/22.mkv",
                    "Season 01/23.mkv",
                ]),
            ),
        ] {
            // Its own old file is there or not.
            for (mapped, held) in [
                (true, &library[..]),
                (true, &library[..3]),
                (false, &library[..]),
                (false, &library[..2]),
            ] {
                if mapped {
                    split_season_1(&EIGHTY_SIX_2).await;
                } else {
                    crate::services::anibridge::seed_tvdb_placements_for_tests(&[]).await;
                }
                let (f, folder) = sequel_library(&EIGHTY_SIX_2, template, held, &[12]).await;
                let card = bd_card(&f, &EIGHTY_SIX_2, &[12]).await;
                let (said, report) = review_and_import(&f, vec![card]).await;
                assert_eq!(said, [FileStatus::AlreadyOnDisk], "{mapped}: {held:?}");
                assert_eq!(changed(&folder, held), Vec::<String>::new());
                assert_eq!(binned(&f), Vec::<String>::new());
                assert_eq!(
                    (report.files_replaced, report.files_written),
                    (0, 0),
                    "{report:?}"
                );
            }
        }
    }

    /// The folder has the first season too. Beside a file that says it is
    /// the sequel's episode, one that only has the name is not.
    #[tokio::test]
    async fn a_replace_leaves_the_first_seasons_file_that_has_the_new_ones_name() {
        use crate::services::anibridge;
        use crate::test_support::YOUJO_SENKI_2;
        const NAMED: &str = "[SubsPlease] Youjo Senki II - 02 (480p).mkv";
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(YOUJO_SENKI_2.anilist_id, 1, 2, Some(0))])
            .await;
        for (template, library) in [
            (
                TAGGED,
                owned(["Season 01/S01E02.mkv", "Season 02/S02E02.mkv"]),
            ),
            (TAGGED, owned(["Season 01/S01E02.mkv", NAMED])),
            (BARE, owned(["Season 01/02.mkv", NAMED])),
        ] {
            let (f, folder) = sequel_library(&YOUJO_SENKI_2, template, &library, &[2]).await;
            let new = "[Judas] Youjo Senki II - S02E02 [BD 1080p].mkv";
            let mut card = group(
                vec![candidate(&f.src, new, Some(2))],
                entry(YOUJO_SENKI_2.anilist_id, YOUJO_SENKI_2.english),
            );
            crate::services::manual_import::resolve_existing(&f.state.db, &mut card).await;
            let (said, _) = review_and_import(&f, vec![card]).await;
            assert_eq!(said, [FileStatus::AlreadyOnDisk], "{library:?}");
            assert_eq!(changed(&folder, &library), Vec::<String>::new());
            assert_eq!(binned(&f), Vec::<String>::new());
        }
    }

    /// Every episode of a second part over its old files, which go by TVDB's
    /// numbers. The first one in is `S01E01`, beside which `S01E13` would no
    /// longer read as episode 2, and the last gets the name of the first
    /// one's old file.
    #[tokio::test]
    async fn a_whole_part_replaces_all_the_files_the_review_says() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        split_season_1(&EIGHTY_SIX_2).await;
        let all: Vec<i32> = (1..=12).collect();
        let backwards: Vec<i32> = (1..=12).rev().collect();
        for (template, show, episodes) in [
            (TAGGED, "", &all),
            (TAGGED, "", &backwards),
            (
                naming::DEFAULT_EPISODE_FILE_FORMAT,
                "86 EIGHTY-SIX - ",
                &all,
            ),
        ] {
            let library: Vec<String> = (12..=23)
                .map(|shown| format!("Season 01/{show}S01E{shown}.mkv"))
                .collect();
            let (f, folder) = sequel_library(&EIGHTY_SIX_2, template, &library, &all).await;
            let card = bd_card(&f, &EIGHTY_SIX_2, episodes).await;
            let (said, report) = review_and_import(&f, vec![card]).await;
            assert_eq!(said, [FileStatus::WouldReplace; 12], "{template}");
            assert_eq!(
                (
                    report.files_replaced,
                    report.files_written,
                    report.files_failed
                ),
                (12, 0, 0),
                "{template}: {report:?}"
            );
            let old: Vec<String> = library
                .iter()
                .map(|name| name.trim_start_matches("Season 01/").to_string())
                .collect();
            assert_eq!(binned(&f), old, "{template}");
            let mut held: Vec<String> = fs::read_dir(folder.join("Season 01"))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|path| path.extension().is_some_and(|x| x == "mkv"))
                .map(|path| {
                    let name = path.file_stem().unwrap().to_string_lossy().into_owned();
                    let ep = name.rsplit_once('E').unwrap().1;
                    format!("{ep} {}", fs::read_to_string(&path).unwrap())
                })
                .collect();
            held.sort();
            let expected: Vec<String> = all
                .iter()
                .map(|ep| format!("{ep:02} {}", bd_name(&EIGHTY_SIX_2, *ep)))
                .collect();
            assert_eq!(held, expected, "{template}");
        }
    }

    /// The name is free only once the file that has it is replaced.
    #[tokio::test]
    async fn an_episode_whose_name_no_other_row_frees_is_left_out() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        split_season_1(&EIGHTY_SIX_2).await;
        let library: Vec<String> = (12..=23)
            .map(|shown| format!("Season 01/S01E{shown}.mkv"))
            .collect();
        let all: Vec<i32> = (1..=12).collect();
        let (f, folder) = sequel_library(&EIGHTY_SIX_2, TAGGED, &library, &all).await;
        let mut card = bd_card(&f, &EIGHTY_SIX_2, &all).await;
        card.files[0].selected = false;
        let (said, report) = review_and_import(&f, vec![card]).await;
        assert_eq!(said[0], FileStatus::Deselected);
        assert_eq!(said[1..11], [FileStatus::WouldReplace; 10]);
        assert_eq!(said[11], FileStatus::AlreadyOnDisk);
        assert_eq!(
            (report.files_replaced, report.files_failed),
            (10, 0),
            "{report:?}"
        );
        assert_eq!(changed(&folder, &library), library[1..11]);
    }

    /// Once episode 2 is in as `S01E02`, the files beside it no longer read
    /// as counted on from the first part, and the `S01E14` it replaced can be
    /// the only one that said so. `S01E13` is still episode 1.
    #[tokio::test]
    async fn a_file_that_lands_does_not_change_which_episode_an_old_one_is() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        split_season_1(&SPY_FAMILY_2).await;
        // With episode 13's own old file, and without.
        for shown in [&[13, 14, 25][..], &[13, 14]] {
            let names = |ext: &str| -> Vec<String> {
                let name = |n: &i32| format!("Season 01/S01E{n}.{ext}");
                shown.iter().map(name).collect()
            };
            // On one card, and on two: the second is read after the first
            // landed.
            let library = names("mkv");
            for two_cards in [false, true] {
                let (f, folder) =
                    sequel_library(&SPY_FAMILY_2, TAGGED, &library, &[1, 2, 13]).await;
                let cards = if two_cards {
                    vec![
                        bd_card(&f, &SPY_FAMILY_2, &[2]).await,
                        bd_card(&f, &SPY_FAMILY_2, &[13]).await,
                    ]
                } else {
                    vec![bd_card(&f, &SPY_FAMILY_2, &[2, 13]).await]
                };
                let (said, report) = review_and_import(&f, cards).await;
                assert_eq!(said, [FileStatus::WouldReplace, FileStatus::AlreadyOnDisk]);
                assert_eq!(changed(&folder, &library), library[1..2], "{report:?}");
                assert_eq!(binned(&f), ["S01E14.mkv"]);
            }

            // In another container the old file is not in the new one's way,
            // and `S01E13` is still not what the new episode 13 replaces.
            let library = names("mp4");
            let (f, folder) = sequel_library(&SPY_FAMILY_2, TAGGED, &library, &[1, 2, 13]).await;
            let cards = vec![
                bd_card(&f, &SPY_FAMILY_2, &[2]).await,
                bd_card(&f, &SPY_FAMILY_2, &[13]).await,
            ];
            let (said, report) = review_and_import(&f, cards).await;
            let of_13 = if shown.len() == 3 {
                FileStatus::WouldReplace
            } else {
                FileStatus::ImportBeside
            };
            assert_eq!(said, [FileStatus::WouldReplace, of_13]);
            assert_eq!(changed(&folder, &library), library[1..], "{report:?}");
            assert_eq!(binned(&f).len(), library.len() - 1);
            // Alone, `S01E13` can be either episode, and the new one lands
            // beside it as the review said.
            assert_eq!(report.files_failed, 0, "{report:?}");
        }
    }

    /// The same with the episodes in two imports, one after the other: the
    /// second scan finds no more than `S01E13`.
    #[tokio::test]
    async fn a_number_left_alone_by_an_earlier_import_is_not_replaced() {
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        split_season_1(&SPY_FAMILY_2).await;
        let library = owned(["Season 01/S01E13.mkv", "Season 01/S01E14.mkv"]);
        let (f, folder) = sequel_library(&SPY_FAMILY_2, TAGGED, &library, &[1, 2, 13]).await;
        for (episode, says) in [
            (2, FileStatus::WouldReplace),
            (13, FileStatus::AlreadyOnDisk),
        ] {
            let card = bd_card(&f, &SPY_FAMILY_2, &[episode]).await;
            let (said, report) = review_and_import(&f, vec![card]).await;
            assert_eq!(said, [says], "{report:?}");
            assert_eq!(report.files_failed, 0, "{report:?}");
            assert_eq!(changed(&folder, &library), library[1..]);
            assert_eq!(binned(&f), ["S01E14.mkv"]);
        }
    }

    /// A part longer than the one before it: `S01E14` to `S01E22` are its
    /// first nine episodes, or its last.
    #[tokio::test]
    async fn a_replace_leaves_numbers_a_longer_part_has_twice() {
        const SENGOKU_YOUKO_2: Sequel = Sequel {
            anilist_id: 173694,
            romaji: "Sengoku Youko: Senma Konton-hen",
            english: "Sengoku Youko: The Thousandfold Chaos Arc",
            episodes: 22,
            prequel_id: 161476,
            prequel_romaji: "Sengoku Youko",
            prequel_english: "Sengoku Youko",
            prequel_episodes: 13,
        };
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        split_season_1(&SENGOKU_YOUKO_2).await;
        let library: Vec<String> = (14..=22)
            .map(|n| format!("Season 01/S01E{n}.mkv"))
            .collect();
        for (template, said) in [
            (TAGGED, FileStatus::AlreadyOnDisk),
            (
                naming::DEFAULT_EPISODE_FILE_FORMAT,
                FileStatus::ImportBeside,
            ),
        ] {
            let library = (template, &library[..]);
            assert_nothing_goes(&SENGOKU_YOUKO_2, library, None, 14, said).await;
        }
    }

    /// Another show's file in the folder, whose season is unclear, is not in
    /// the way of an episode the library does not have.
    #[tokio::test]
    async fn an_import_lands_beside_another_shows_file() {
        use crate::services::anibridge;
        const SHOW: (i64, &str) = (142_329, "Kimetsu no Yaiba: Yuukaku-hen");
        const STRANGER: &str = "Laid-Back Camp - S03E05.mkv";
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (SHOW.0, 348_545, 3, 1, 11),
            (101_922, 348_545, 1, 1, 26),
        ])
        .await;
        let f = fixture("hardlink", false).await;
        let (_, folder) = library_from_before(&f, SHOW, 2, &[STRANGER]).await;
        let new = "Demon Slayer - Kimetsu no Yaiba (2019) - S03E05 - Things Are Gonna Get Real Flashy!! [Bluray-1080p][Opus 2.0][AV1]-BlackRabbit.mkv";

        let report = import_one(&f, SHOW, 5, new).await;

        assert_eq!(
            (report.files_written, report.files_failed),
            (1, 0),
            "{report:?}"
        );
        assert_eq!(changed(&folder, &owned([STRANGER])), Vec::<String>::new());
    }

    /// Imports `episode` of `part` over a library that has nothing which is
    /// surely that episode, and expects the review to say `said` and every
    /// old file to stay.
    async fn assert_nothing_goes(
        part: &Sequel,
        (template, library): (&str, &[String]),
        ours: Option<(i32, &str)>,
        episode: i32,
        said: FileStatus,
    ) {
        let (f, folder) = sequel_library(part, template, library, &[episode]).await;
        if let Some((episode, name)) = ours {
            let release = "[Group] an earlier import (BD 1080p)";
            let class = source::classify_release_sync(release, None);
            let sid = series::get_all(&f.state.db).await.unwrap()[0].id;
            episode_tags::record_grab(&f.state.db, sid, episode, &class, release, "", 1, false)
                .await
                .unwrap();
            episode_tags::mark_grab_history_completed(&f.state.db, sid, episode, name, 1)
                .await
                .unwrap();
        }
        let card = bd_card(&f, part, &[episode]).await;
        let (says, report) = review_and_import(&f, vec![card]).await;
        assert_eq!(says, [said], "{library:?}");
        assert_eq!(changed(&folder, library), Vec::<String>::new());
        assert_eq!(binned(&f), Vec::<String>::new());
        assert_eq!(report.files_replaced, 0, "{report:?}");
        assert_eq!(report.files_written, usize::from(said.writes()));
    }

    /// Which episode an old file is can be told, or can't, whatever it is
    /// called besides its number: an episode that Ryokan imported does not
    /// renumber the ones beside it, and a folder can have both parts.
    #[tokio::test]
    async fn a_replace_leaves_a_file_that_may_be_another_episode() {
        const TITLED: &str = "S{season.number:00}E{episode.number:00} - {episode.title}{ext}";
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        split_season_1(&EIGHTY_SIX_2).await;
        let titled = owned([
            "Season 01/S01E02 - Rito.mkv",
            "Season 01/S01E12 - Truth Is.mkv",
            "Season 01/S01E14 - Nice to Meet You.mkv",
            "Season 01/S01E22 - Shin.mkv",
        ]);
        assert_nothing_goes(
            &EIGHTY_SIX_2,
            (TITLED, &titled),
            Some((2, "S01E02 - Rito.mkv")),
            12,
            FileStatus::ImportBeside,
        )
        .await;
        assert_nothing_goes(
            &EIGHTY_SIX_2,
            (
                naming::DEFAULT_EPISODE_FILE_FORMAT,
                &owned(["Season 01/86 EIGHTY-SIX - S01E12.mkv"]),
            ),
            None,
            12,
            FileStatus::ImportBeside,
        )
        .await;
        let both: Vec<String> = (1..=23)
            .map(|n| format!("Season 01/S01E{n:02}.mkv"))
            .collect();
        assert_nothing_goes(
            &EIGHTY_SIX_2,
            (TAGGED, &both),
            None,
            2,
            FileStatus::AlreadyOnDisk,
        )
        .await;
    }

    /// TVDB's season 2 has both halves, so `S02E05` in the second one's
    /// folder may be the first one's episode.
    #[tokio::test]
    async fn a_replace_leaves_a_file_whose_season_is_unclear() {
        /// After the 38 episodes of the first season and the first half.
        const REZERO_2_PART_2: Sequel = Sequel {
            anilist_id: 119661,
            romaji: "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2",
            english: "Re:ZERO -Starting Life in Another World- Season 2 Part 2",
            episodes: 12,
            prequel_id: 108632,
            prequel_romaji: "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
            prequel_english: "Re:ZERO -Starting Life in Another World- Season 2",
            prequel_episodes: 38,
        };
        let _cache = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        crate::services::anibridge::seed_tvdb_ranges_for_tests(&[
            (21355, 1, 1, 1, 25),
            (REZERO_2_PART_2.prequel_id, 1, 2, 1, 13),
            (REZERO_2_PART_2.anilist_id, 1, 2, 14, 25),
        ])
        .await;
        for template in [TAGGED, naming::DEFAULT_EPISODE_FILE_FORMAT] {
            assert_nothing_goes(
                &REZERO_2_PART_2,
                (template, &owned(["Season 02/S02E05.mkv"])),
                None,
                5,
                FileStatus::ImportBeside,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn a_replaced_grabs_release_does_not_tag_the_file_that_replaced_it() {
        // Episode 1 came from a DVD grab; the import replaces it with a BD
        // file, which must be classified by its own name, not the grab's.
        let f = fixture("hardlink", true).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        let dvd = "[BH25] Show - 01 (DVD 480p) [HHHH0001].mkv";
        let old = f.media.join("Show/Season 01/Show - S01E01.mkv");
        touch(&old);
        let grab = crate::models::grabbed_torrents::record_grab(
            &f.state.db,
            "dvdhash",
            dvd,
            sid,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        crate::test_support::mark_imported(&f.state.db, grab)
            .await
            .unwrap();
        let dvd_class = source::classify_release_sync(dvd, None);
        episode_tags::record_grab(&f.state.db, sid, 1, &dvd_class, dvd, "", 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&f.state.db, sid, &[1])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(&f.state.db, sid, 1, "Show - S01E01.mkv", 1)
            .await
            .unwrap();

        let bd = "[G] Show - 01 (BD 1080p FLAC) [ABCDEF01].mkv";
        let mut g = group(
            vec![candidate(&f.src, &format!("Show/{bd}"), Some(1))],
            entry(100, "Show"),
        );
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_replaced, 1, "{report:?}");

        let tags = episode_tags::get_for_series(&f.state.db, sid)
            .await
            .unwrap();
        assert_eq!(tags[&1].quality_tag, "BD-1080p");
        assert_eq!(tags[&1].release_title, bd);
    }

    #[tokio::test]
    async fn titles_follow_the_configured_language_everywhere() {
        let f = fixture("hardlink", false).await;
        let mut cfg = config::get_config(&f.state.db).await.unwrap().unwrap();
        cfg.title_language = "romaji".into();
        config::save_config(&f.state.db, &cfg).await.unwrap();
        // A tracked series whose stored `title` is the English one.
        let sid = seed_series(&f.state.db, 100, "Show").await;
        sqlx::query("UPDATE series SET title = 'Show English', title_english = 'Show English', title_romaji = 'Show Romaji' WHERE id = ?")
            .bind(sid)
            .execute(&f.state.db)
            .await
            .unwrap();
        let files = vec![candidate(&f.src, "Show/Show - 01.mkv", Some(1))];
        let mut e = entry(100, "Show English");
        e.title_romaji = "Show Romaji".into();
        let mut g = group(files, e);
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert_eq!(
            g.existing.as_ref().map(|x| x.title.as_str()),
            Some("Show Romaji"),
            "the merge badge follows the preference, not series.title"
        );
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.groups[0].series_title, "Show Romaji");

        // A created series is titled in the preference too.
        let files = vec![candidate(&f.src, "Other/Other - 01.mkv", Some(1))];
        let mut e = entry(200, "Other English");
        e.title_romaji = "Other Romaji".into();
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(files, e)],
        );
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.groups[0].series_title, "Other Romaji");
        let row = series::get_by_anilist_id(&f.state.db, 200)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.title, "Other Romaji");
    }

    #[tokio::test]
    async fn a_stranger_at_the_destination_is_never_overwritten() {
        let f = fixture("copy", false).await;
        seed_series(&f.state.db, 100, "Show").await;
        // Untagged file already sitting where the import would write.
        let dest = f.media.join("Show/Season 01/Show - 01.mkv");
        touch(&dest);
        std::fs::write(&dest, b"the original").unwrap();
        let files = vec![candidate(&f.src, "Show/Show - 01.mkv", Some(1))];
        let mut g = group(files, entry(100, "Show"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        let id = ready_session(&f.state, &f.src, ImportMode::Copy, vec![g]);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_written, 0, "{:?}", report.groups[0].errors);
        assert_eq!(std::fs::read(&dest).unwrap(), b"the original", "left alone");
        // The preview shows it as "Already on disk"; the phase-1 backstop
        // covers a preview that didn't.
        assert!(
            report.groups[0].skipped == 1
                || report.groups[0]
                    .errors
                    .iter()
                    .any(|e| e.contains("already at the destination")),
            "{:?}",
            report.groups[0]
        );
    }

    #[tokio::test]
    async fn cancelled_before_start_writes_nothing() {
        let f = fixture("hardlink", false).await;
        let files = vec![candidate(&f.src, "Show/Show - 01.mkv", Some(1))];
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(files, entry(100, "Show"))],
        );
        session::get(&f.state.import_sessions, &id)
            .unwrap()
            .cancel
            .store(true, Ordering::Relaxed);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert!(report.cancelled);
        assert_eq!(report.files_written, 0);
        assert!(
            series::get_by_anilist_id(&f.state.db, 100)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!f.media.join("Show").exists());
    }

    #[tokio::test]
    async fn unowned_folder_collision_suffixes_at_import_time() {
        let f = fixture("copy", false).await;
        fs::create_dir_all(f.media.join("Show")).unwrap();
        let files = vec![candidate(&f.src, "Show/Show - 01.mkv", Some(1))];
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Copy,
            vec![group(files, entry(100, "Show"))],
        );
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.groups[0].folder_name, "Show (2)");
        let row = series::get_by_anilist_id(&f.state.db, 100)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.folder_name, "Show (2)");
        assert!(f.media.join("Show (2)/Season 01/Show - 01.mkv").exists());
        assert!(
            !f.media.join("Show/Season 01").exists(),
            "the stranger's folder is untouched"
        );
    }

    /// Dororo (2019) and Dororo (1969), both "Dororo" in English.
    fn the_two_dororos() -> (AnimeEntry, AnimeEntry) {
        let of = |id: i64, romaji: &str, year: i32| {
            let mut e = entry(id, "Dororo");
            e.title_romaji = romaji.into();
            e.season_year = Some(year);
            e
        };
        (
            of(101347, "Dororo", 2019),
            of(5760, "Dororo to Hyakkimaru", 1969),
        )
    }

    /// The folder each of the two has, and the episodes the scan reads in
    /// it.
    async fn dororo_folders(f: &Fixture) -> Vec<(String, Vec<i32>)> {
        let root = f.media.to_string_lossy().into_owned();
        let mut out = Vec::new();
        for id in [101347, 5760] {
            let row = series::get_by_anilist_id(&f.state.db, id)
                .await
                .unwrap()
                .unwrap();
            let episodes = media::scan_series_folder(&root, &row.folder_name)
                .await
                .iter()
                .map(|f| f.episode_number)
                .collect();
            out.push((row.folder_name, episodes));
        }
        out
    }

    /// A stranger's `Dororo` in the media root pushes the first of the two
    /// to `Dororo (2)`, which is then the first one's and not the second's.
    #[tokio::test]
    async fn two_same_titled_series_beside_a_stranger_folder_get_one_each() {
        let f = fixture("copy", false).await;
        touch(&f.media.join("Dororo/stranger.txt"));
        let (new, old) = the_two_dororos();
        let g1 = group(
            vec![candidate(&f.src, "Dororo (2019)/Dororo - 01.mkv", Some(1))],
            new,
        );
        let g2 = group(
            vec![candidate(&f.src, "Dororo (1969)/Dororo - 02.mkv", Some(2))],
            old,
        );
        let id = ready_session(&f.state, &f.src, ImportMode::Copy, vec![g1, g2]);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_written, 2, "{report:?}");
        assert_eq!(
            dororo_folders(&f).await,
            vec![
                ("Dororo (2)".to_string(), vec![1]),
                ("Dororo (3)".to_string(), vec![2]),
            ]
        );
        let left: Vec<_> = fs::read_dir(f.media.join("Dororo"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, vec!["stranger.txt"]);
    }

    /// The same two in imports of their own, another day.
    #[tokio::test]
    async fn a_later_import_does_not_take_a_same_titled_series_folder() {
        let f = fixture("copy", false).await;
        touch(&f.media.join("Dororo/stranger.txt"));
        let (new, old) = the_two_dororos();
        for (rel, episode, entry) in [
            ("Dororo/Dororo - 01 [BD 1080p].mkv", 1, new),
            ("Dororo to Hyakkimaru/Dororo to Hyakkimaru - 02.mkv", 2, old),
        ] {
            let g = group(vec![candidate(&f.src, rel, Some(episode))], entry);
            let id = ready_session(&f.state, &f.src, ImportMode::Copy, vec![g]);
            run_import(f.state.clone(), id, OPTS).await.unwrap();
        }
        assert_eq!(
            dororo_folders(&f).await,
            vec![
                ("Dororo (2)".to_string(), vec![1]),
                ("Dororo (3)".to_string(), vec![2]),
            ]
        );
    }

    /// Bleach with episodes 14 and 15 as a file each, and a file holding
    /// both to import. `tagged` are the releases on record.
    async fn import_a_double_over(
        tagged: &[(i32, &str)],
        on_disk: [&str; 2],
    ) -> (preview::FileView, ImportReport, Vec<bool>) {
        let f = fixture("hardlink", true).await;
        let sid = seed_series(&f.state.db, 269, "Bleach").await;
        let season = f.media.join("Bleach/Season 01");
        for name in on_disk {
            touch(&season.join(name));
        }
        for (ep, release) in tagged {
            let class = source::classify_release_sync(release, None);
            episode_tags::record_grab(&f.state.db, sid, *ep, &class, release, "", 1, false)
                .await
                .unwrap();
            episode_tags::mark_completed(&f.state.db, sid, &[*ep])
                .await
                .unwrap();
        }
        let mut file = candidate(
            &f.src,
            "Bleach/[Group] Bleach - 014-015 [WEB 720p].mkv",
            Some(14),
        );
        file.episode_count = 2;
        let mut g = group(vec![file], entry(269, "Bleach"));
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        let row = review(&f, &g).await;
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        let kept = on_disk.map(|name| season.join(name).exists()).to_vec();
        (row, report, kept)
    }

    const BLEACH_14_DVD: &str = "[Group] Bleach - 014 [DVD 480p].mkv";
    const BLEACH_15_DVD: &str = "[Group] Bleach - 015 [DVD 480p].mkv";
    const BLEACH_15_REMUX: &str = "[Group] Bleach - 015 [BD 1080p Remux].mkv";

    /// The file of two beats the first episode's DVD and not the second's
    /// Remux, so neither goes.
    #[tokio::test]
    async fn a_double_does_not_replace_a_better_second_episode() {
        let (row, report, kept) = import_a_double_over(
            &[(14, BLEACH_14_DVD), (15, BLEACH_15_REMUX)],
            [BLEACH_14_DVD, BLEACH_15_REMUX],
        )
        .await;
        assert_eq!(row.status, FileStatus::AlreadyPresent);
        assert_eq!(kept, vec![true, true], "{report:?}");
        assert_eq!(
            (report.files_replaced, report.files_written),
            (0, 0),
            "{report:?}"
        );

        let (row, report, kept) = import_a_double_over(
            &[(14, BLEACH_14_DVD), (15, BLEACH_15_DVD)],
            [BLEACH_14_DVD, BLEACH_15_DVD],
        )
        .await;
        assert_eq!(row.status, FileStatus::WouldReplace);
        assert_eq!(kept, vec![false, false], "{report:?}");
        assert_eq!(report.files_replaced, 1, "{report:?}");
    }

    /// The second episode's file is in the library with nothing on record
    /// for it (put there by hand since the last scan), so nobody compared
    /// it with the new one.
    #[tokio::test]
    async fn a_double_does_not_replace_a_file_with_no_quality_on_record() {
        let (row, report, kept) =
            import_a_double_over(&[(14, BLEACH_14_DVD)], [BLEACH_14_DVD, BLEACH_15_REMUX]).await;
        assert_eq!(
            (row.status, row.existing_label()),
            (
                FileStatus::AlreadyPresent,
                "have DVD-480p, E15 not classified yet".to_string()
            )
        );
        assert_eq!(kept, vec![true, true], "{report:?}");
        assert_eq!(
            (report.files_replaced, report.files_written),
            (0, 0),
            "{report:?}"
        );
    }

    /// A library link whose target is offline still has its name: neither a
    /// special nor an episode is put in its place.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_import_does_not_replace_a_link_whose_target_is_offline() {
        for mode in [ImportMode::Hardlink, ImportMode::Copy, ImportMode::Move] {
            let f = fixture("hardlink", false).await;
            let sid = seed_series(&f.state.db, 100, "Show").await;
            sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
                .bind(sid)
                .execute(&f.state.db)
                .await
                .unwrap();
            let special = "[G] Show - OVA 01 [BD 1080p].mkv";
            let episode = "[G] Show - 01 [BD 1080p].mkv";
            let links = [
                f.media.join("Show/Specials").join(special),
                f.media.join("Show/Season 01").join(episode),
            ];
            for link in &links {
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                std::os::unix::fs::symlink("/mnt/offline-drive/video.mkv", link).unwrap();
            }
            let mut ova = candidate(&f.src, &format!("Show/{special}"), Some(1));
            ova.special = true;
            let first = candidate(&f.src, &format!("Show/{episode}"), Some(1));
            let g = group(vec![ova, first], entry(100, "Show"));
            let id = ready_session(&f.state, &f.src, mode, vec![g]);
            let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
            assert_eq!(report.files_written, 0, "{mode:?}: {report:?}");
            for link in &links {
                assert!(link.is_symlink(), "{mode:?}: {}", link.display());
            }
            for name in [special, episode] {
                assert!(f.src.join("Show").join(name).exists(), "{mode:?}: {name}");
            }
        }
    }

    #[tokio::test]
    async fn a_series_stored_with_a_dots_folder_gets_a_real_one() {
        // A row written before `sanitize_folder_name` handled dots can
        // hold `.`: joined onto the media root, that is the root itself.
        let f = fixture("copy", false).await;
        let sid = seed_series(&f.state.db, 100, "Show").await;
        sqlx::query("UPDATE series SET folder_name = '.' WHERE id = ?")
            .bind(sid)
            .execute(&f.state.db)
            .await
            .unwrap();
        let mut g = group(
            vec![candidate(&f.src, "Show/Show - 01.mkv", Some(1))],
            entry(100, "Show"),
        );
        crate::services::manual_import::resolve_existing(&f.state.db, &mut g).await;
        assert!(g.existing.is_some(), "merges into the tracked row");
        let id = ready_session(&f.state, &f.src, ImportMode::Copy, vec![g]);

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_written, 1, "{report:?}");
        let row = series::get_by_id(&f.state.db, sid).await.unwrap().unwrap();
        assert_eq!(row.folder_name, "Show");
        assert!(f.media.join("Show/Season 01/Show - 01.mkv").exists());
        assert!(
            !f.media.join("Season 01").exists() && !f.media.join("tvshow.nfo").exists(),
            "nothing lands in the media root"
        );
    }

    #[tokio::test]
    async fn move_mode_removes_the_source() {
        let f = fixture("move", false).await;
        let files = vec![candidate(&f.src, "Show/Show - 01.mkv", Some(1))];
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Move,
            vec![group(files, entry(100, "Show"))],
        );
        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();
        assert_eq!(report.files_written, 1);
        assert!(!f.src.join("Show/Show - 01.mkv").exists(), "moved away");
        assert!(f.media.join("Show/Season 01/Show - 01.mkv").exists());
    }

    #[tokio::test]
    async fn start_import_requires_ready_and_holds_the_lock() {
        let f = fixture("hardlink", false).await;
        let files = vec![candidate(&f.src, "Show/Show - 01.mkv", Some(1))];
        let id = ready_session(
            &f.state,
            &f.src,
            ImportMode::Hardlink,
            vec![group(files, entry(100, "Show"))],
        );
        // Not Ready: refused.
        session::update(&f.state.import_sessions, &id, |s| {
            s.status = SessionStatus::Scanning
        });
        let err = start_import(&f.state, &id, OPTS).await.unwrap_err();
        assert!(err.contains("not ready"), "{err}");
        session::update(&f.state.import_sessions, &id, |s| {
            s.status = SessionStatus::Ready
        });
        // Lock held elsewhere: refused with "already running".
        let guard = IMPORT_LOCK.lock().await;
        let err = start_import(&f.state, &id, OPTS).await.unwrap_err();
        assert!(err.contains("already running"), "{err}");
        drop(guard);
        start_import(&f.state, &id, OPTS).await.unwrap();
        for _ in 0..200 {
            if matches!(
                session::get(&f.state.import_sessions, &id).unwrap().status,
                SessionStatus::Done(_)
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        match session::get(&f.state.import_sessions, &id).unwrap().status {
            SessionStatus::Done(r) => assert_eq!(r.files_written, 1),
            other => panic!("expected Done, got {other:?}"),
        }
        assert_eq!(import_progress_id("abc"), "abc-import");
    }
}
