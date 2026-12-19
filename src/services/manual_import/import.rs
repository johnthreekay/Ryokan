//! The mutation step of the manual-import wizard (#122, part B).
//!
//! Runs over a `Ready` [`ImportSession`] and, per non-skipped matched
//! series: creates or reuses the `series` row (by AniList / MAL id,
//! through `series::upsert` like the Add Series path), lands every
//! selected file under `<media_root>/<folder>/Season 01/` through
//! `post_processing::do_file_op` in the session's mode, retires the
//! old file through the recycle bin when the preview said "Replace",
//! then hands the folder to `post_processing::scan_series_for_unclassified`
//! for the same classify + tag + history writes an external drop-in
//! gets, and finishes with `write_series_sidecars` (artwork, NFOs).
//!
//! Progress streams through the session's import progress id; the
//! cancel flag on the session is checked between files (never inside
//! a copy, which would leave a partial file at the destination). One
//! import runs at a time ([`IMPORT_LOCK`]): two concurrent jobs could
//! race on folder names and on the post-processing lock.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::Ordering;

use futures_util::FutureExt;

use super::preview::{self, FileStatus, GroupKind, ProjectionContext};
use super::{ImportSession, SeriesGroup, SessionStatus, session};
use crate::AppState;
use crate::models::{
    config, episode_tags, local_metadata, log::LogCategory, metadata_cache, series,
};
use crate::services::jellyfin::MetadataFiles;
use crate::services::monitoring as monitoring_service;
use crate::services::naming;
use crate::services::recycle::{self, RecycleKind};
use crate::services::{
    library_link, logger, media, metadata_sync, nfo, plexmatch, post_processing, progress,
};

/// One import at a time. `try_lock`, same shape as the RSS / upgrade
/// locks: a second confirm while one runs gets "already running".
pub static IMPORT_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// The scan job already used the session id as its progress id, and
/// its terminal event may still be buffered when the user confirms.
/// A distinct id keeps the import's toast from consuming it.
pub fn import_progress_id(session_id: &str) -> String {
    format!("{session_id}-import")
}

/// Knobs the tests flip. `hydrate_metadata` gates the AniList detail
/// fetch + airing stamp for newly created series; off, the series
/// row is built from the search result alone and NFOs get the
/// minimal series-row shape.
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

/// Flip the session to `Importing`, take the import lock, and run the
/// job in the background under its own progress id. The caller
/// redirects to the wizard page, which watches that id.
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
            Err(_) => Err("the import crashed; see the server log".to_string()),
        };
        if let Err(msg) = outcome {
            session::update(&state.import_sessions, &id, |s| {
                s.status = SessionStatus::Failed(msg.clone());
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

/// Files already under the series folder whose episodes overlap
/// `episode..episode + count` (a multi-episode file, issue #246, is
/// found by any of its episodes), each with the span it holds. Uses the
/// library scanner rather than a `SxxExx` stem match so an externally
/// named file (`Show - 07.mkv`) is found too.
/// Another season's file numbered the same is not the episode's
/// (`services::own_season`); one whose season is unclear is only when the
/// series has none of its own for it.
async fn existing_files_for_episode(
    db: &sqlx::SqlitePool,
    media_root: &str,
    row: &series::Series,
    episode: i32,
    count: i32,
) -> Vec<(PathBuf, media::EpisodeSpan)> {
    let folder = row.folder_name.as_str();
    let last = episode + count.max(1) - 1;
    let files = crate::services::own_season::read_files(
        db,
        row.id,
        i64::from(row.episodes.unwrap_or(0)),
        media::scan_series_folder(media_root, folder).await,
    )
    .await;
    let holding = |files: Vec<media::EpisodeFile>| -> Vec<media::EpisodeFile> {
        files
            .into_iter()
            .filter(|f| f.episode_number <= last && f.episode_last >= episode)
            .collect()
    };
    let mut matching = holding(files.own);
    if matching.is_empty() {
        matching = holding(files.unclear);
    }
    matching
        .into_iter()
        .map(|f| {
            let span = f.span();
            (Path::new(media_root).join(folder).join(f.filename), span)
        })
        .collect()
}

/// A file the import renamed keeps the name it came with as its
/// release. The episode template's name has no source or group in it,
/// and the classify step reads names: a renumbered BD file came out
/// Unknown, below every cutoff. The name is written down the way an
/// import from a download writes the release's (a history row naming
/// the library file, and an unclassified tag row for the classify step
/// to fill), so `ReleaseNames::release_of` finds it. A file that keeps
/// its name needs none of this.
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
    if dest_name == file.file_name {
        return;
    }
    let size = file.size_bytes as i64;
    for held in episode..episode + file.episode_count.max(1) {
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

/// Series row for a group: the existing one for a merge, or an upsert
/// from the AniList search entry (same fields the Add Series modal
/// posts) for a new series. Returns `(row, created)`.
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
    let (id, created) = series::upsert(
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

/// A series phase 1 wrote into, carried to phase 2.
struct Touched {
    row: series::Series,
    created: bool,
    /// `(first episode, episode count, destination)` for every file
    /// that landed.
    landed: Vec<(i32, i32, PathBuf)>,
}

/// The job, in two phases. Phase 1 lands files: per group, resolve
/// the series row (upsert like Add Series), settle the folder, and
/// hardlink / copy / move every selected file. It touches no network,
/// so files arrive fast and a cancel between files loses nothing.
/// Phase 2 finishes each touched series: metadata hydration for new
/// series (the slow part: AniList detail, Jikan episodes, artwork),
/// episode NFOs, the classify + tag scan, and the series sidecars.
/// The scan always runs for a touched series, even after a cancel,
/// so what landed is tagged; hydration and sidecars are skipped past
/// the cancel point and the periodic tasks catch up.
///
/// Sets the session to `Done(report)` itself so a caller awaiting it
/// (tests) sees the same state the page does.
pub async fn run_import(
    state: AppState,
    session_id: String,
    opts: ImportOptions,
) -> Result<ImportReport, String> {
    let state = &state;
    let Some(sess) = session::get(&state.import_sessions, &session_id) else {
        return Err("preview session vanished".to_string());
    };
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| format!("config read failed: {e}"))?
        .unwrap_or_default();
    let media_root = cfg.media_root.trim().to_string();
    if media_root.is_empty() {
        return Err("media root is not set".to_string());
    }
    // A root that is not there is a share that is not mounted. Only the
    // folders below it are an import's to create (post-processing holds
    // the same line, `media_root_is_there`).
    if !tokio::fs::metadata(&media_root)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        return Err(format!(
            "the media root {media_root} is not there, check that the library is mounted"
        ));
    }
    let mode = sess.mode.as_str();
    let cancel = sess.cancel.clone();
    // A stop of Ryokan is a cancel: the file being placed is finished,
    // no further one is started, and what landed is still tagged in
    // phase 2. The hold keeps the process alive until then.
    let _importing = crate::services::shutdown::hold("manual import");
    let stopped = || cancel.load(Ordering::Relaxed) || crate::services::shutdown::requested();

    // What the review's monitor choices ask for once the files have
    // landed: a watch-list pass when a created series follows the
    // list, and the sequel check for each one set to Future Seasons.
    let mut sync_wanted = false;
    let mut future_seasons_roots: Vec<i64> = Vec::new();

    // Folders owned by a series row: a same-named folder on disk is a
    // merge target, not a collision. Grows as this run creates series.
    let mut owned_folders: HashSet<String> = series::get_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.folder_name)
        .filter(|f| !f.is_empty())
        .collect();

    let total_writes: usize = {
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
        sess.groups
            .iter()
            .map(|g| preview::project_group(g, &ctx).counts.writes())
            .sum()
    };

    let mut report = ImportReport::default();
    let mut done_files = 0usize;
    let mut touched: Vec<Touched> = Vec::new();
    // One listing of the media root, maintained as this run creates
    // folders, rather than a readdir per group on a runtime worker
    // (a network mount makes that the >5ms blocking case).
    let mut disk: HashSet<String> = media::list_media_folders(&media_root).into_iter().collect();

    // ── Phase 1: land files ─────────────────────────────────────────
    for stored in &sess.groups {
        if stopped() {
            report.cancelled = true;
            break;
        }
        // Fresh library row + tags per group: the preview's snapshot
        // may be stale (a series added since, or an earlier run of
        // this same session), and projecting from it would re-import
        // what is already there. Fresh folder listing too: earlier
        // groups may have created folders this one collides with.
        let mut group = stored.clone();
        super::resolve_existing(&state.db, &mut group).await;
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
        let view = preview::project_group(group, &ctx);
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
        gr.series_id = Some(row.id);
        // Every user-facing string about this series (report row,
        // toast, recycle manifest, log lines) follows the configured
        // title language, not the frozen `series.title` column.
        let series_title = nfo::title_for_preference(&row, &cfg.title_language);
        gr.series_title = series_title.clone();
        gr.created = created;

        // Folder: a created series keeps the upsert's generated name
        // unless an unowned folder of that name already exists (the
        // preview showed the suffixed name); a tracked series with no
        // folder yet gets one the same way, as does one whose stored
        // name is unusable (`.` / `..` from a title written before
        // `sanitize_folder_name` handled dots), which would otherwise
        // put the files in the media root or above it.
        let usable = media::usable_folder_name(&row.folder_name);
        if created || !usable {
            let base = if !usable {
                let generated = naming::series_folder(
                    &cfg.series_folder_format,
                    &cfg.title_language,
                    &naming::SeriesNames::from_series(&row),
                );
                // Never another series' folder: the rule a new row
                // gets in `series::upsert`.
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
            // The monitor choice made for this series on the review
            // (`SeriesGroup.monitor`), written the way every monitor
            // picker writes one: a mode is pinned, and the sync choice
            // leaves the series unpinned at `none` until the list has
            // answered. Untouched, the choice is Future Episodes:
            // imports don't grab, the user brought what they have, and
            // `future` keeps airing shows moving without a backfill
            // storm across a whole imported library. (It used to be
            // written unpinned, so a linked list could change it at the
            // next sync. Choosing Sync is how to ask for that now.)
            // The sync choice needs a list to follow. With no account
            // linked (it was unlinked after the review was drawn) the
            // series would sit at `none` for good, so it gets the
            // default instead.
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

        let season_dir = Path::new(&media_root)
            .join(&row.folder_name)
            .join(naming::season_folder(
                &cfg.season_folder_format,
                &cfg.title_language,
                &naming::SeriesNames::from_series(&row),
                1,
            ));
        let mut landed: Vec<(i32, i32, PathBuf)> = Vec::new();

        for (file, fv) in group.files.iter().zip(view.files.iter()) {
            if stopped() {
                report.cancelled = true;
                break;
            }
            let replacing = match fv.status {
                FileStatus::Import => false,
                FileStatus::WouldReplace => true,
                FileStatus::Special => {
                    // A special of a TV entry: into the Specials folder
                    // under its own name, no episode row, never
                    // replacing anything.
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
                    // Below the media root only, like every folder this
                    // import makes: a root that went away since the
                    // import began is not made again (`create_dirs_below`).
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
                    if dest.exists() && !post_processing::files_share_inode(&file.path, &dest) {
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

            if replacing {
                // Retire the old file(s) first, through the recycle bin
                // when one is configured. A refused recycle must not
                // become an overwrite: skip the file, keep the reason.
                let old = existing_files_for_episode(
                    &state.db,
                    &media_root,
                    &row,
                    ep,
                    file.episode_count,
                )
                .await;
                // The same rule post-processing applies (issue #246): a
                // file that covers fewer episodes than one it would
                // replace is left alone, or the other episodes would go
                // with the old file.
                // The file to retire is the one being imported (a rescan
                // of a folder imported by hardlink, with a tag that reads
                // lower than the name): it is in the library already.
                // Retiring it sent the library's own file to the bin and
                // linked it back.
                if old
                    .iter()
                    .any(|(path, _)| post_processing::files_share_inode(&file.path, path))
                {
                    gr.skipped += 1;
                    report.files_skipped += 1;
                    done_files += 1;
                    continue;
                }
                let last = ep + file.episode_count.max(1) - 1;
                if let Some((_, wider)) = old.iter().find(|(_, s)| s.first < ep || s.last > last) {
                    gr.errors.push(format!(
                        "{}: the file on disk holds {}, more than this file; left alone",
                        file.rel_path,
                        wider.label()
                    ));
                    report.files_failed += 1;
                    done_files += 1;
                    continue;
                }
                let mut retire_failed = None;
                for (old_path, _) in &old {
                    if let Err(e) = recycle::recycle(
                        &state.db,
                        &cfg.recycle_bin_path,
                        RecycleKind::Episode,
                        Some(row.id),
                        &series_title,
                        old_path,
                    )
                    .await
                    {
                        retire_failed = Some(format!("{}: {e}", old_path.display()));
                        break;
                    }
                }
                if let Some(e) = retire_failed {
                    gr.errors
                        .push(format!("{}: could not replace, {e}", file.rel_path));
                    report.files_failed += 1;
                    done_files += 1;
                    continue;
                }
                for held in ep..ep + file.episode_count.max(1) {
                    let _ = episode_tags::mark_grab_history_replaced(&state.db, row.id, held).await;
                    // A pinned episode keeps its override (`clear_episode_tag`
                    // blanks a pinned row's state, which the preview never
                    // offered to do for a second episode).
                    let pinned = group
                        .existing
                        .as_ref()
                        .and_then(|e| e.tags.get(&held))
                        .is_some_and(|t| t.manual_override);
                    if !pinned {
                        let _ = episode_tags::clear_episode_tag(&state.db, row.id, held).await;
                    }
                }
            }

            // Backstop for a preview that knew of no file for the
            // episode: another group of this run may have landed one a
            // moment ago (two folders resolving to one series), or a
            // file may have arrived since the scan. Never a second file
            // for an episode.
            if !replacing
                && existing_files_for_episode(&state.db, &media_root, &row, ep, file.episode_count)
                    .await
                    .iter()
                    .any(|(path, _)| !post_processing::files_share_inode(&file.path, path))
            {
                gr.errors.push(format!(
                    "{}: the library already has a file for this episode, left alone",
                    file.rel_path
                ));
                report.files_failed += 1;
                done_files += 1;
                continue;
            }

            // The preview's name for it (`import_file_name`): a renumbered
            // file is renamed so later disk checks read the right episode.
            let dest = season_dir.join(preview::import_file_name(
                file,
                &naming::SeriesNames::from_series(&row),
                &cfg.title_language,
                &cfg.episode_file_format,
            ));
            // Backstop for the preview's "Already on disk": a stranger
            // at the destination is never overwritten (do_file_op
            // would unlink it outside the recycle bin). The same-inode
            // case is a re-import of the same file and passes through
            // to do_file_op's no-op.
            if !replacing && dest.exists() && !post_processing::files_share_inode(&file.path, &dest)
            {
                gr.errors.push(format!(
                    "{}: a different file is already at the destination, left alone",
                    file.rel_path
                ));
                report.files_failed += 1;
                done_files += 1;
                continue;
            }
            // The folders the file is missing are made below the media
            // root only: the root was there when the import began, and
            // one that drops during a long import is not made again on
            // the local disk for the rest of the files to land in.
            match post_processing::do_file_op_below(Path::new(&media_root), mode, &file.path, &dest)
                .await
            {
                Ok(_) => {
                    if replacing {
                        gr.replaced += 1;
                        report.files_replaced += 1;
                    } else {
                        gr.written += 1;
                        report.files_written += 1;
                    }
                    report.bytes_written += file.size_bytes;
                    remember_own_name(&state.db, row.id, ep, file, &dest).await;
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
            // One `<episodedetails>` per episode the file holds (issue
            // #246); the usual file has one.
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
        // Same classify + tag + history writes an external drop-in
        // gets from the library sweep, scoped to this series. Runs
        // even after a cancel so what landed is never left untagged.
        let _ = post_processing::scan_series_for_unclassified(state, t.row.id).await;
        if cancelled {
            // The files that landed before the cancel are in the
            // folder: Plex's file lists them, or they would be read by
            // their own names.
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

    // The follow-ups of the monitor choices, after phase 2 has cached
    // each new series' relations. Gated like the metadata fetch: both
    // reach the providers, which the tests must not.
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
    .ok_or_else(|| "preview session vanished".to_string())?;
    progress::emit("done", kind, title, Some(body), true).await;
    Ok(report)
}

/// Recompute a Ready session's outcome counts for the confirm step.
pub fn writes_for(session: &ImportSession, ctx: &ProjectionContext<'_>) -> usize {
    session
        .groups
        .iter()
        .map(|g| preview::project_group(g, ctx).counts.writes())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::config::{Config, save_config};
    use crate::services::anilist::AnimeEntry;
    use crate::services::manual_import::{CandidateFile, ImportMode, parse::TitleSource};
    use crate::services::source;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use std::fs;

    #[tokio::test]
    async fn replace_takes_this_seasons_file_over_another_seasons_namesake() {
        // A merged Sonarr-style folder: `S02E05` used to be recycled
        // along with the real episode 5 on a replace.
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
        let found = existing_files_for_episode(&db, root_s, &row, 5, 1).await;
        let names: Vec<_> = found
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["Show - S01E05.mkv"]);

        // With no season-1 file, the other one may be the series': nothing
        // says which season this is.
        std::fs::remove_file(s1.join("Show - S01E05.mkv")).unwrap();
        let found = existing_files_for_episode(&db, root_s, &row, 5, 1).await;
        assert_eq!(found.len(), 1);
        // Once it is known to be a first season, it is not.
        sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let found = existing_files_for_episode(&db, root_s, &row, 5, 1).await;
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
            episode_count: 1,
            special: false,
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
        // Dogfood A5-2: on a rescan only the first of two groups that
        // resolve to one library series read "Already in library".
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

    /// The Media Server card decides which files an import leaves for
    /// the server: with the switch off none, and for Plex its
    /// `.plexmatch` in place of the NFOs, listing the files under the
    /// names they were imported with.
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
        // Part 2's `- 13` is its episode 1. Kept as `- 13`, every later
        // disk check (upgrade, replace, Delete file) read it as 13.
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
        // A renumbered file gets the episode template's name, which has
        // no source in it, and the classify step then read that name:
        // a BD file came out Unknown, below every cutoff, and a rescan
        // of the same folder offered to replace it with itself.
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
        // A rescan of a folder imported by hardlink, with the library's
        // tag reading lower than the file's name: the "old" file to
        // retire was the very file being imported, and the bin got it.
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
        let id = ready_session(&f.state, &f.src, ImportMode::Hardlink, vec![g]);

        let report = run_import(f.state.clone(), id, OPTS).await.unwrap();

        assert_eq!(report.files_replaced, 0, "{report:?}");
        assert!(in_library.exists());
        assert!(!f.bin.exists() || walkdir::WalkDir::new(&f.bin).into_iter().count() <= 1);
    }

    #[tokio::test]
    async fn an_episode_another_group_just_imported_is_not_imported_twice() {
        // Two folders that resolve to one new series, each with a copy
        // of episode 1 under another name. The preview knows of no file
        // for the series yet, so both read Import, and both landed.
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
    async fn a_missing_media_root_is_not_created_by_an_import() {
        // The library share is not mounted: the import made the path on
        // the local disk and copied the folder into it.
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
    async fn anilist_entries_sharing_a_mal_id_import_as_two_series() {
        // #292: AniList splits Steel Ball Run into 1st STAGE and
        // 2nd - 3rd STAGE, both MAL 61469. One TVDB season folder maps
        // onto both; the second group used to merge into the first by
        // MAL id, rewrite its AniList id, and skip its episode 1.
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
        // The review offered Sync while an account was linked, and it
        // was unlinked before the import ran. Left at `none` unpinned
        // the series would wait for a list that is not there.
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

        // Re-projecting the same group against the now-tracked series
        // shows nothing left to write: the import is idempotent.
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
        // The sidecars used to go into a fixed `Season 01` beside the
        // `Season 1` the files went into.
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

    #[tokio::test]
    async fn a_replaced_grabs_release_does_not_tag_the_file_that_replaced_it() {
        // Episode 1 came from a DVD grab; the import replaces it with a
        // BD file. The grab's row still lists the episode, and the
        // classify step looked the release up by episode: the BD file
        // was tagged DVD-480p, and the next rescan offered the same
        // Replace again.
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
        crate::models::grabbed_torrents::mark_imported(&f.state.db, grab)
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

        let bd = "[Kagura] Show - 01 (BD 1080p FLAC) [ABCDEF01].mkv";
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
        // A tracked series whose frozen `title` is the English one.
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
        // The preview projects it as "Already on disk" (skipped); the
        // phase-1 backstop covers the case where it did not.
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
