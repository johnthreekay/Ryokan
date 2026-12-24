//! Recycle bin. Every library delete goes through [`recycle`]: the file
//! (with its companions) or the series folder moves into
//! `<recycle_bin_path>/<YYYY-MM-DD>/<entry_id>/` beside a `manifest.json`
//! naming where it came from. [`purge_old`] runs from the hourly `cleanup`
//! task.
//!
//! An empty `recycle_bin_path` turns the bin off: deletes are permanent,
//! each logged as a `Library` info line. A configured but unwritable bin
//! refuses the delete (fail closed, as Sonarr does: a full disk or a bad
//! mount is when the safety net is needed), logs a `System` warn and
//! raises [`RECYCLE_UNWRITABLE`] for the page banners.
//!
//! Recycling within one mount is a rename, which keeps hardlinks to the
//! seeding copy. Across mounts it copies through a `.ryokan-tmp` sibling,
//! writes the manifest, and only then removes the originals. A folder can
//! refuse to go in part (a subfolder another user made): the entry stays,
//! since it can hold the only copy of what went, and the outcome says what
//! is left.
//!
//! An episode file can be a symlink. The link is what is recycled, deleted
//! and restored. The file it names isn't the library's, and stays.

pub mod helpers;
pub mod manifest;
#[cfg(test)]
mod tests;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use time::Date;

use crate::models::log::LogCategory;
use crate::process_wide::ProcessWide;
use crate::services::{datetime, health, logger};

use helpers::Placed;
pub use helpers::{is_valid_entry_id, remove_empty_folders};
pub use manifest::{MANIFEST_FILE, RecycleKind, RecycleManifest};

/// Set when a delete was refused because the bin is unwritable. Cleared by
/// the next successful recycle or a passing [`check_unwritable`].
pub static RECYCLE_UNWRITABLE: ProcessWide<AtomicBool> = ProcessWide::new(Default::default);

pub fn is_unwritable() -> bool {
    RECYCLE_UNWRITABLE.load(Ordering::Relaxed)
}

/// `(when, bin path, entry count)` behind [`cached_entry_count`], so a
/// Library render doesn't walk the bin. Every mutating call here drops it.
static ENTRY_COUNT_CACHE: ProcessWide<Mutex<Option<(Instant, String, u64)>>> =
    ProcessWide::new(Default::default);
const ENTRY_COUNT_TTL: Duration = Duration::from_secs(60);

pub async fn cached_entry_count(bin_path: &str) -> u64 {
    let bin = bin_path.trim().to_string();
    if bin.is_empty() {
        return 0;
    }
    if let Some((at, cached_bin, n)) = ENTRY_COUNT_CACHE.lock().unwrap().as_ref()
        && cached_bin == &bin
        && at.elapsed() < ENTRY_COUNT_TTL
    {
        return *n;
    }
    let n = list_entries(&bin)
        .await
        .map(|v| v.len() as u64)
        .unwrap_or(0);
    *ENTRY_COUNT_CACHE.lock().unwrap() = Some((Instant::now(), bin, n));
    n
}

fn invalidate_entry_count() {
    *ENTRY_COUNT_CACHE.lock().unwrap() = None;
}

/// `(when, bin path, unwritable)` behind [`check_unwritable`].
static PROBE_CACHE: ProcessWide<Mutex<Option<(Instant, String, bool)>>> =
    ProcessWide::new(Default::default);
const PROBE_TTL: Duration = Duration::from_secs(30);
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// `true` when a bin is configured and can't be written now. Keeps
/// [`RECYCLE_UNWRITABLE`] in step, so a fixed mount clears the warning.
/// Cached for 30s so page loads don't keep waking a spun-down disk, and a
/// hung network mount times out as unwritable. An empty path is never
/// unwritable.
pub async fn check_unwritable(bin_path: &str, media_root: &str) -> bool {
    let bin = bin_path.trim().to_string();
    if bin.is_empty() {
        return false;
    }
    if let Some((at, cached_bin, v)) = PROBE_CACHE.lock().unwrap().as_ref()
        && cached_bin == &bin
        && at.elapsed() < PROBE_TTL
    {
        return *v;
    }
    let unwritable = !matches!(
        tokio::time::timeout(PROBE_TIMEOUT, probe_writable(&bin, media_root)).await,
        Ok(Ok(()))
    );
    *PROBE_CACHE.lock().unwrap() = Some((Instant::now(), bin, unwritable));
    RECYCLE_UNWRITABLE.store(unwritable, Ordering::Relaxed);
    unwritable
}

/// Drop the probe cache (settings save changed the path).
pub fn invalidate_probe_cache() {
    *PROBE_CACHE.lock().unwrap() = None;
}

#[derive(Debug, PartialEq, Eq)]
pub enum RecycleOutcome {
    /// Moved into the bin under `entry_id`.
    Recycled { entry_id: String },
    /// All of it is in the bin under `entry_id`, but `left` names something
    /// that could not be removed from where it was.
    RecycledPartly { entry_id: String, left: String },
    /// The bin is off: permanently deleted.
    DirectDeleted,
    /// The bin is off: some of a folder is permanently deleted, and `left`
    /// says why the rest is not.
    DeletedPartly { left: String },
    /// Nothing at `path`.
    Missing,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RestoreOutcome {
    Restored {
        final_path: PathBuf,
    },
    /// Something already exists at the original location; nothing moved.
    ConflictAtTarget,
    /// The original location's parent (series folder for an episode,
    /// media root for a series folder) no longer exists; nothing moved.
    OriginalLocationMissing,
    /// The manifest's `original_path` is not under the current media root.
    /// Nothing moved: restore never places files outside the library.
    OutsideMediaRoot,
}

/// One entry as listed from disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecycleEntry {
    pub entry_id: String,
    /// The `YYYY-MM-DD` bucket the entry lives under.
    pub date: String,
    pub dir: PathBuf,
    pub manifest: RecycleManifest,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PurgeReport {
    pub entries: u64,
    pub bytes: u64,
    pub date_dirs: u64,
    /// What could not be deleted, such as a folder in a recycled series that
    /// another user made. Everything else was.
    pub left: Option<String>,
}

/// Move `path` into the recycle bin, or delete it when the bin is off.
/// `series_title` only feeds the list page.
pub async fn recycle(
    db: &SqlitePool,
    bin_path: &str,
    kind: RecycleKind,
    series_id: Option<i64>,
    series_title: &str,
    path: &Path,
) -> Result<RecycleOutcome, String> {
    let bin = bin_path.trim().to_string();
    let path_owned = path.to_path_buf();
    let title = series_title.to_string();
    // Asked before the caller writes the delete into the history.
    let release = match series_id {
        Some(id) if kind == RecycleKind::Episode && !bin.is_empty() => {
            crate::services::post_processing::release_of_library_file(db, id, path).await
        }
        _ => None,
    };

    let bin_for_task = bin.clone();
    let path_for_task = path_owned.clone();
    let inner = tokio::task::spawn_blocking(move || {
        recycle_blocking(
            &bin_for_task,
            kind,
            series_id,
            &title,
            &path_for_task,
            release,
            false,
        )
    })
    .await
    .map_err(|e| format!("recycle task panicked: {e}"))?;

    match inner {
        Ok(Inner::Recycled {
            entry_id,
            manifest,
            left,
        }) => {
            RECYCLE_UNWRITABLE.store(false, Ordering::Relaxed);
            invalidate_entry_count();
            let message = format!(
                "Recycled {} for '{}'",
                kind.as_str().replace('_', " "),
                manifest.series_title
            );
            let detail = format!(
                "entry={} files={} bytes={} from={}",
                entry_id,
                manifest.files.len(),
                manifest.size_bytes,
                manifest.original_path
            );
            let Some(left) = left else {
                logger::info(db, LogCategory::Library, &message, &detail).await;
                return Ok(RecycleOutcome::Recycled { entry_id });
            };
            logger::warn(
                db,
                LogCategory::Library,
                &format!("{message}, but part of it could not be removed from the library"),
                &format!("{detail} left={left}"),
            )
            .await;
            Ok(RecycleOutcome::RecycledPartly { entry_id, left })
        }
        Ok(Inner::DeletedPartly { left }) => {
            logger::warn(
                db,
                LogCategory::Library,
                "Recycle bin not configured. Part of a folder was deleted permanently.",
                &format!("path={} left={left}", path_owned.display()),
            )
            .await;
            Ok(RecycleOutcome::DeletedPartly { left })
        }
        Ok(Inner::DirectDeleted) => {
            log_direct_delete(db, &path_owned).await;
            Ok(RecycleOutcome::DirectDeleted)
        }
        Ok(Inner::Missing) => Ok(RecycleOutcome::Missing),
        Err(InnerErr::Unwritable(reason)) => {
            if !RECYCLE_UNWRITABLE.swap(true, Ordering::Relaxed) {
                health::ask();
            }
            logger::warn(
                db,
                LogCategory::System,
                "Recycle bin is not writable. Delete refused.",
                &format!(
                    "recycle_bin_path={} path={} error={}",
                    bin,
                    path_owned.display(),
                    reason
                ),
            )
            .await;
            Err(format!(
                "Recycle bin '{}' is not writable. Fix the path or clear it in Settings to delete permanently. ({})",
                bin, reason
            ))
        }
        Err(InnerErr::Io(msg)) => Err(msg),
    }
}

/// Why the bin could not take `paths` now, or `None`. An upgrade asks before
/// it places its new file, which can be a copy of gigabytes, so one that
/// waits for the bin copies nothing. `None` is no promise: [`recycle`] can
/// still refuse. With the bin off there is nothing to ask.
pub async fn refusal(bin_path: &str, media_root: &str, paths: &[PathBuf]) -> Option<String> {
    let bin = PathBuf::from(bin_path.trim());
    if bin.as_os_str().is_empty() || paths.is_empty() {
        return None;
    }
    let probed = probe_writable(bin_path, media_root).await;
    RECYCLE_UNWRITABLE.store(probed.is_err(), Ordering::Relaxed);
    if let Err(e) = probed {
        return Some(format!(
            "the recycle bin {} is not writable: {e}",
            bin.display()
        ));
    }
    let paths = paths.to_vec();
    tokio::task::spawn_blocking(move || refusal_blocking(&bin, &paths))
        .await
        .unwrap_or_else(|e| Some(format!("recycle check panicked: {e}")))
}

fn refusal_blocking(bin: &Path, paths: &[PathBuf]) -> Option<String> {
    let inside_bin = |path: &PathBuf| {
        matches!(
            (fs::canonicalize(bin), helpers::resolve_folder(path)),
            (Ok(bin), Ok(path)) if path.starts_with(&bin)
        )
    };
    if let Some(path) = paths.iter().find(|path| inside_bin(path)) {
        return Some(format!(
            "the recycle bin {} contains the library file {}",
            bin.display(),
            path.display()
        ));
    }
    let needed = room_needed(bin, paths);
    let free = crate::services::backup::free_bytes(bin)?;
    (needed > free).then(|| {
        format!(
            "the recycle bin {} has {} free and what is replaced needs {}",
            bin.display(),
            human_bytes(free),
            human_bytes(needed)
        )
    })
}

/// The most room the bin's disk needs while `paths` go into it one after
/// the other. A rename needs none, and a copy to another mount the file's
/// size. On the library's own disk that comes back when the original goes,
/// before the next copy, so only the largest of those counts.
fn room_needed(bin: &Path, paths: &[PathBuf]) -> u64 {
    let (mut kept, mut largest) = (0, 0);
    for path in paths {
        let Some(dir) = path.parent() else { continue };
        if same_filesystem(bin, dir) != Some(false) {
            continue;
        }
        let one_disk = shares_room(bin, dir);
        let mut comes_back = 0;
        for file in helpers::companions(path).iter().chain([path]) {
            let size = helpers::path_size(file);
            if one_disk && is_only_link(file) {
                comes_back += size;
            } else {
                kept += size;
            }
        }
        largest = comes_back.max(largest);
    }
    kept + largest
}

/// Whether what is deleted in `dir` makes room in `bin`. Subvolumes of one
/// btrfs disk, datasets of one ZFS pool and shares of one NAS disk have a
/// device number each and report the same free size, give or take what a
/// download writes between the two questions.
#[cfg(unix)]
fn shares_room(bin: &Path, dir: &Path) -> bool {
    use crate::services::backup::free_bytes;
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Path| fs::metadata(path).ok().map(|m| m.dev());
    let one_pool = || {
        let (a, b) = free_bytes(bin).zip(free_bytes(dir))?;
        Some(a.abs_diff(b) < 64 << 20)
    };
    device(bin) == device(dir) || one_pool() == Some(true)
}

#[cfg(not(unix))]
fn shares_room(_bin: &Path, _dir: &Path) -> bool {
    false
}

/// Whether deleting `file` frees its bytes: a download still seeding can
/// hold them too.
#[cfg(unix)]
fn is_only_link(file: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(file).is_ok_and(|m| m.nlink() == 1)
}

#[cfg(not(unix))]
fn is_only_link(_file: &Path) -> bool {
    false
}

async fn log_direct_delete(db: &SqlitePool, path: &Path) {
    logger::info(
        db,
        LogCategory::Library,
        "Recycle bin not configured. Deleted permanently.",
        &format!("path={}", path.display()),
    )
    .await;
}

/// [`recycle`] for the files an upgrade replaces, all of them or none: when
/// one can't go, the ones before it are put back and the error names it.
pub async fn recycle_episode_files(
    db: &SqlitePool,
    bin_path: &str,
    series_id: Option<i64>,
    series_title: &str,
    paths: &[PathBuf],
) -> Result<(), String> {
    if bin_path.trim().is_empty() && paths.len() > 1 {
        let files = paths.to_vec();
        let deleted = tokio::task::spawn_blocking(move || delete_together(&files))
            .await
            .map_err(|e| format!("delete task panicked: {e}"))??;
        for (path, left_over) in &deleted {
            match left_over {
                None => log_direct_delete(db, path).await,
                Some(left_over) => {
                    logger::warn(
                        db,
                        LogCategory::Library,
                        "A replaced episode file is out of the library but could not be deleted",
                        &format!("path={} {left_over}", path.display()),
                    )
                    .await;
                }
            }
        }
        return Ok(());
    }

    let mut recycled: Vec<(&PathBuf, String)> = Vec::new();
    for path in paths {
        match recycle(
            db,
            bin_path,
            RecycleKind::Episode,
            series_id,
            series_title,
            path,
        )
        .await
        {
            // In part: the video went, and a companion of it stayed.
            Ok(
                RecycleOutcome::Recycled { entry_id }
                | RecycleOutcome::RecycledPartly { entry_id, .. },
            ) => recycled.push((path, entry_id)),
            Ok(
                RecycleOutcome::DirectDeleted
                | RecycleOutcome::DeletedPartly { .. }
                | RecycleOutcome::Missing,
            ) => {}
            Err(e) => {
                for (path, entry_id) in recycled.iter().rev() {
                    put_back(db, bin_path, path, entry_id).await;
                }
                return Err(format!("{}: {e}", path.display()));
            }
        }
    }
    Ok(())
}

/// Undo one recycle of [`recycle_episode_files`]. An entry that can't go
/// back stays in the bin, where its page still offers Restore.
async fn put_back(db: &SqlitePool, bin_path: &str, path: &Path, entry_id: &str) {
    let folder = path
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let detail = format!("entry={entry_id} path={}", path.display());
    match restore(bin_path, entry_id, &folder).await {
        Ok(RestoreOutcome::Restored { .. }) => {
            logger::info(
                db,
                LogCategory::Library,
                "Put a recycled episode file back: another file of the episode could not be recycled",
                &detail,
            )
            .await;
        }
        other => {
            logger::error(
                db,
                LogCategory::Library,
                "Could not put a recycled episode file back. It is still in the recycle bin.",
                &format!("{detail} result={other:?}"),
            )
            .await;
        }
    }
}

/// Permanently delete several episode files, or none. A delete can't be
/// undone, so each file is first renamed aside in its own folder: what
/// refuses the delete (the folder's permissions, a lock on a share)
/// refuses the rename too, and then every file gets its name back. The
/// aside name is short, since the file's own may be at the limit, and not
/// one the temp sweep deletes. Returns each path, with where its file still
/// is when the delete itself failed.
fn delete_together(paths: &[PathBuf]) -> Result<Vec<(PathBuf, Option<String>)>, String> {
    let mut aside: Vec<(&PathBuf, PathBuf)> = Vec::new();
    for path in paths {
        let hidden = path.with_file_name(format!(".{}.ryokan-old", helpers::new_entry_id()));
        let renamed = match episode_file_meta(path) {
            Ok(None) => continue,
            Ok(Some(_)) => fs::rename(path, &hidden)
                .map_err(|e| format!("permanent delete of {} failed: {e}", path.display())),
            Err(e) => Err(e),
        };
        if let Err(mut e) = renamed {
            for (path, hidden) in aside.iter().rev() {
                if let Err(back) = fs::rename(hidden, path) {
                    e.push_str(&format!(
                        ". {} could not be put back ({back}) and is now {}",
                        path.display(),
                        hidden.display()
                    ));
                }
            }
            return Err(e);
        }
        aside.push((path, hidden));
    }
    Ok(aside
        .into_iter()
        .map(|(path, hidden)| {
            for companion in helpers::companions(path) {
                let _ = fs::remove_file(&companion);
            }
            let left_over = fs::remove_file(&hidden)
                .err()
                .map(|e| format!("left_at={} error={e}", hidden.display()));
            (path.clone(), left_over)
        })
        .collect())
}

/// `path`'s own metadata when it can be recycled as an episode file, `None`
/// when nothing is there.
fn episode_file_meta(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(m) if helpers::is_file_or_link(path, m.file_type()) => Ok(Some(m)),
        Ok(_) => Err(format!("{} is not a regular file", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("stat {} failed: {e}", path.display())),
    }
}

enum Inner {
    Recycled {
        entry_id: String,
        manifest: RecycleManifest,
        left: Option<String>,
    },
    DirectDeleted,
    DeletedPartly {
        left: String,
    },
    Missing,
}

enum InnerErr {
    /// The bin couldn't be prepared. The delete is refused.
    Unwritable(String),
    /// The move failed. The original is still whole, and so are its
    /// companions.
    Io(String),
}

/// Synchronous body of [`recycle`]. `force_copy` tests the
/// cross-filesystem path.
fn recycle_blocking(
    bin: &str,
    kind: RecycleKind,
    series_id: Option<i64>,
    series_title: &str,
    path: &Path,
    release: Option<String>,
    force_copy: bool,
) -> Result<Inner, InnerErr> {
    match kind {
        RecycleKind::Episode => {
            if episode_file_meta(path).map_err(InnerErr::Io)?.is_none() {
                return Ok(Inner::Missing);
            }
        }
        RecycleKind::SeriesFolder | RecycleKind::SeasonFolder => match fs::symlink_metadata(path) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(InnerErr::Io(format!(
                    "{} is not a directory",
                    path.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Inner::Missing),
            Err(e) => {
                return Err(InnerErr::Io(format!("stat {} failed: {e}", path.display())));
            }
        },
    }

    if bin.is_empty() {
        let left = permanent_delete(kind, path).map_err(|e| {
            InnerErr::Io(format!(
                "permanent delete of {} failed: {e}",
                path.display()
            ))
        })?;
        return Ok(match left {
            Some(left) => Inner::DeletedPartly { left },
            None => Inner::DirectDeleted,
        });
    }
    let bin = Path::new(bin);

    // Create the bin root first so the containment check below can
    // canonicalize it on the first recycle too. `path` is there, so the
    // media root it is in is as well.
    let bin_preexisted = bin.is_dir();
    fs::create_dir_all(bin)
        .map_err(|e| InnerErr::Unwritable(format!("create {}: {e}", bin.display())))?;

    // A bin inside the folder being recycled would move into itself, and a
    // path already inside the bin is a UI bug. Refuse both.
    if let (Ok(bin_canon), Ok(path_canon)) = (fs::canonicalize(bin), helpers::resolve_folder(path))
    {
        if bin_canon.starts_with(&path_canon) {
            if !bin_preexisted {
                let _ = fs::remove_dir(bin);
            }
            return Err(InnerErr::Io(format!(
                "recycle bin {} lives inside {}. Refusing to recycle a folder into itself",
                bin_canon.display(),
                path_canon.display()
            )));
        }
        if path_canon.starts_with(&bin_canon) {
            return Err(InnerErr::Io(format!(
                "{} is already inside the recycle bin",
                path_canon.display()
            )));
        }
    }

    let date = datetime::format_date(datetime::today());
    let date_dir = bin.join(&date);
    fs::create_dir_all(&date_dir)
        .map_err(|e| InnerErr::Unwritable(format!("create {}: {e}", date_dir.display())))?;

    let (entry_id, entry_dir) = {
        let mut picked = None;
        for _ in 0..8 {
            let id = helpers::new_entry_id();
            let dir = date_dir.join(&id);
            match fs::create_dir(&dir) {
                Ok(()) => {
                    picked = Some((id, dir));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(InnerErr::Unwritable(format!(
                        "create {}: {e}",
                        dir.display()
                    )));
                }
            }
        }
        picked.ok_or_else(|| {
            InnerErr::Unwritable("could not allocate a unique entry id".to_string())
        })?
    };

    // Main payload last, so a mid-way failure more likely left it alone.
    let mut sources: Vec<PathBuf> = match kind {
        RecycleKind::Episode => helpers::companions(path),
        RecycleKind::SeriesFolder | RecycleKind::SeasonFolder => Vec::new(),
    };
    sources.push(path.to_path_buf());

    let move_failed = |src: &Path, dst: &Path, e: &dyn std::fmt::Display| {
        InnerErr::Io(format!(
            "recycle move {} -> {} failed: {e}",
            src.display(),
            dst.display()
        ))
    };
    let mut moved: Vec<(PathBuf, PathBuf, Placed)> = Vec::new();
    for src in &sources {
        let Some(name) = src.file_name() else {
            continue;
        };
        let dst = entry_dir.join(name);
        match helpers::place(src, &dst, force_copy) {
            Ok(placed) => moved.push((src.clone(), dst, placed)),
            Err(e) => {
                rollback(&moved, &entry_dir);
                return Err(move_failed(src, &dst, &e));
            }
        }
    }

    let size_bytes = moved.iter().map(|(_, d, _)| helpers::path_size(d)).sum();
    let names = |only_links: bool| -> Vec<String> {
        moved
            .iter()
            .filter(|(_, d, _)| !only_links || d.is_symlink())
            .filter_map(|(_, d, _)| d.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect()
    };
    let manifest = RecycleManifest {
        kind,
        series_id,
        series_title: series_title.to_string(),
        original_path: path.display().to_string(),
        recycled_at: datetime::now_unix(),
        size_bytes,
        files: names(false),
        links: names(true),
        release,
    };
    if let Err(e) = write_manifest(&entry_dir, &manifest) {
        rollback(&moved, &entry_dir);
        return Err(InnerErr::Io(format!("write manifest failed: {e}")));
    }

    // Copied originals go only now that the entry is complete, the payload
    // first: while it is whole nothing is gone, and the recycle can still
    // be refused.
    let mut left = None;
    for (src, dst, placed) in moved.iter().rev() {
        if *placed != Placed::Copied {
            continue;
        }
        match helpers::remove_copied(src, dst) {
            Ok(stayed) => left = left.or(stayed),
            Err(e) if src == path => {
                rollback(&moved, &entry_dir);
                return Err(move_failed(src, dst, &e));
            }
            Err(e) => left = left.or(Some(e)),
        }
    }

    Ok(Inner::Recycled {
        entry_id,
        manifest,
        left,
    })
}

/// Undo a recycle whose originals are all whole still: renamed files go
/// back, and the entry goes with its copies. A file that can't go back
/// keeps the entry, which holds the only one.
fn rollback(moved: &[(PathBuf, PathBuf, Placed)], entry_dir: &Path) {
    let mut whole = true;
    for (src, dst, placed) in moved.iter().rev() {
        if *placed == Placed::Renamed {
            whole &= fs::rename(dst, src).is_ok();
        }
    }
    if whole {
        let _ = fs::remove_dir_all(entry_dir);
        if let Some(date_dir) = entry_dir.parent() {
            helpers::remove_dir_if_empty(date_dir);
        }
    }
}

/// `Some` says what of a folder is still there and why.
fn permanent_delete(kind: RecycleKind, path: &Path) -> io::Result<Option<String>> {
    match kind {
        RecycleKind::Episode => {
            for c in helpers::companions(path) {
                let _ = fs::remove_file(&c);
            }
            fs::remove_file(path).map(|()| None)
        }
        RecycleKind::SeriesFolder | RecycleKind::SeasonFolder => {
            helpers::remove_for_good(path).map_err(io::Error::other)
        }
    }
}

fn write_manifest(entry_dir: &Path, manifest: &RecycleManifest) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(manifest).map_err(io::Error::other)?;
    let final_path = entry_dir.join(MANIFEST_FILE);
    let tmp = entry_dir.join(format!("{MANIFEST_FILE}.tmp"));
    fs::write(&tmp, json)?;
    fs::rename(&tmp, &final_path)
}

fn read_manifest(entry_dir: &Path) -> io::Result<RecycleManifest> {
    let bytes = fs::read(entry_dir.join(MANIFEST_FILE))?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn parse_date_dir(name: &str) -> Option<Date> {
    datetime::parse_date(name)
}

/// Every entry in the bin, newest first. An entry with a missing or bad
/// manifest is skipped, logged to tracing only (this runs on every render).
pub async fn list_entries(bin_path: &str) -> Result<Vec<RecycleEntry>, String> {
    let bin = bin_path.trim().to_string();
    if bin.is_empty() {
        return Ok(Vec::new());
    }
    tokio::task::spawn_blocking(move || list_entries_blocking(Path::new(&bin)))
        .await
        .map_err(|e| format!("list task panicked: {e}"))?
}

fn list_entries_blocking(bin: &Path) -> Result<Vec<RecycleEntry>, String> {
    let date_dirs = match fs::read_dir(bin) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read {}: {e}", bin.display())),
    };
    let mut out = Vec::new();
    for date_entry in date_dirs.flatten() {
        let date_name = date_entry.file_name().to_string_lossy().into_owned();
        if parse_date_dir(&date_name).is_none() {
            continue;
        }
        let Ok(entries) = fs::read_dir(date_entry.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let id = entry.file_name().to_string_lossy().into_owned();
            if !is_valid_entry_id(&id) {
                continue;
            }
            let dir = entry.path();
            match read_manifest(&dir) {
                Ok(manifest) => out.push(RecycleEntry {
                    entry_id: id,
                    date: date_name.clone(),
                    dir,
                    manifest,
                }),
                Err(e) => {
                    tracing::warn!(
                        target: "ryokan::recycle",
                        entry = %dir.display(),
                        error = %e,
                        "skipping recycle entry with unreadable manifest",
                    );
                }
            }
        }
    }
    out.sort_by(|a, b| {
        b.manifest
            .recycled_at
            .cmp(&a.manifest.recycled_at)
            .then_with(|| a.entry_id.cmp(&b.entry_id))
    });
    Ok(out)
}

/// Find one entry by id, validated first so a crafted id can't walk out of
/// the bin.
pub async fn find_entry(bin_path: &str, entry_id: &str) -> Result<Option<RecycleEntry>, String> {
    if !is_valid_entry_id(entry_id) {
        return Err("invalid recycle entry id".to_string());
    }
    let entries = list_entries(bin_path).await?;
    Ok(entries.into_iter().find(|e| e.entry_id == entry_id))
}

/// One normal path component: no separator, no `..`, not absolute.
fn is_plain_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(
        (parts.next(), parts.next()),
        (Some(std::path::Component::Normal(_)), None)
    ) && !name.contains(['/', '\\'])
}

/// Put an entry back where it came from and drop the entry. The manifest
/// path must sit under `media_root`, so a hand-edited manifest can't place
/// files anywhere.
pub async fn restore(
    bin_path: &str,
    entry_id: &str,
    media_root: &str,
) -> Result<RestoreOutcome, String> {
    let Some(entry) = find_entry(bin_path, entry_id).await? else {
        return Err("recycle entry not found".to_string());
    };
    let media_root = media_root.trim().trim_end_matches('/').to_string();
    invalidate_entry_count();
    tokio::task::spawn_blocking(move || restore_blocking(&entry, &media_root))
        .await
        .map_err(|e| format!("restore task panicked: {e}"))?
}

/// Lexical containment: absolute, no `.`/`..` components, under `root`.
/// Not canonicalized: the original path usually no longer exists.
fn path_under_root(path: &Path, root: &str) -> bool {
    use std::path::Component;
    if root.is_empty() || !path.is_absolute() {
        return false;
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    path.starts_with(Path::new(root))
}

fn restore_blocking(entry: &RecycleEntry, media_root: &str) -> Result<RestoreOutcome, String> {
    let original = PathBuf::from(&entry.manifest.original_path);
    // Under the media root as configured, or as it resolves: the delete
    // handlers recycle the resolved path, so with a media root reached
    // through a link the manifest names the real folder.
    let resolved_root = fs::canonicalize(media_root).ok();
    let under_root = path_under_root(&original, media_root)
        || resolved_root
            .as_deref()
            .and_then(Path::to_str)
            .is_some_and(|root| path_under_root(&original, root));
    if !under_root {
        return Ok(RestoreOutcome::OutsideMediaRoot);
    }
    // Every listed name must be a plain file name. The manifest is a file
    // anyone with the bin can edit, and a `..` or absolute name joined below
    // would move anything on disk into the library.
    if let Some(bad) = entry.manifest.files.iter().find(|f| !is_plain_name(f)) {
        return Err(format!(
            "manifest lists '{bad}', which is not a file name inside the entry"
        ));
    }
    // Nor a link `recycle` did not store: it was planted in place of the
    // file, and the library would show whatever it names.
    if let Some(link) = entry
        .manifest
        .files
        .iter()
        .find(|f| !entry.manifest.links.contains(f) && entry.dir.join(f).is_symlink())
    {
        return Err(format!(
            "'{link}' in the entry is a symbolic link, which is not what was recycled"
        ));
    }

    let targets: Vec<(PathBuf, PathBuf)> = match entry.manifest.kind {
        RecycleKind::Episode => {
            let Some(parent) = original.parent() else {
                return Err("manifest original_path has no parent".to_string());
            };
            if !parent.is_dir() {
                // A pruned season dir is fine, a gone series root is not.
                // For a file that sat in the series folder itself, the level
                // up is the media root: its parent was the series root.
                let above = parent.parent();
                let series_root_exists = above.is_some_and(|p| p.is_dir());
                let above_is_media_root = above.is_some_and(|p| {
                    p == Path::new(media_root) || Some(p) == resolved_root.as_deref()
                });
                if !series_root_exists || above_is_media_root {
                    return Ok(RestoreOutcome::OriginalLocationMissing);
                }
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            entry
                .manifest
                .files
                .iter()
                .map(|f| (entry.dir.join(f), parent.join(f)))
                .collect()
        }
        RecycleKind::SeriesFolder | RecycleKind::SeasonFolder => {
            let Some(parent) = original.parent() else {
                return Err("manifest original_path has no parent".to_string());
            };
            if !parent.is_dir() {
                return Ok(RestoreOutcome::OriginalLocationMissing);
            }
            let Some(folder) = entry.manifest.files.first() else {
                return Err("manifest lists no folder".to_string());
            };
            let folder = entry.dir.join(folder);
            // A folder with nothing but empty folders in it is what a
            // delete that only went in part leaves once its last files are
            // gone, and is not in the way.
            helpers::remove_empty_folders(&original);
            // The season's episodes have entries of their own, and may be
            // back already: what goes with them joins them.
            let is_back = fs::symlink_metadata(&original).is_ok_and(|m| m.is_dir());
            if entry.manifest.kind == RecycleKind::SeasonFolder && is_back {
                fs::read_dir(&folder)
                    .and_then(Iterator::collect::<io::Result<Vec<_>>>)
                    .map_err(|e| format!("read {}: {e}", folder.display()))?
                    .iter()
                    .map(|child| (child.path(), original.join(child.file_name())))
                    .collect()
            } else {
                vec![(folder, original.clone())]
            }
        }
    };

    // A link counts as there even when its target is not.
    if targets
        .iter()
        .any(|(_, dst)| dst.exists() || dst.is_symlink())
    {
        return Ok(RestoreOutcome::ConflictAtTarget);
    }

    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (src, dst) in &targets {
        if let Err(e) = helpers::move_path(src, dst, false) {
            // Undo, so the bin stays consistent with its manifest.
            for (s, d) in moved.iter().rev() {
                let _ = helpers::move_path(d, s, false);
            }
            return Err(format!(
                "restore move {} -> {} failed: {e}",
                src.display(),
                dst.display()
            ));
        }
        moved.push((src.clone(), dst.clone()));
    }

    let _ = helpers::remove_for_good(&entry.dir);
    if let Some(date_dir) = entry.dir.parent() {
        helpers::remove_dir_if_empty(date_dir);
    }
    Ok(RestoreOutcome::Restored {
        final_path: original,
    })
}

/// Permanently delete one entry ("Delete now"). An error means it is still
/// whole.
pub async fn delete_entry(bin_path: &str, entry_id: &str) -> Result<PurgeReport, String> {
    let Some(entry) = find_entry(bin_path, entry_id).await? else {
        return Err("recycle entry not found".to_string());
    };
    invalidate_entry_count();
    tokio::task::spawn_blocking(move || {
        let mut report = PurgeReport::default();
        let mut removal = helpers::Removal::default();
        purge_entry(&entry.dir, &mut report, &mut removal);
        if let Some(date_dir) = entry.dir.parent() {
            helpers::remove_dir_if_empty(date_dir);
        }
        report.left = removal.what_stayed();
        match report.left {
            Some(left) if report.entries == 0 => Err(format!("Could not delete {left}")),
            _ => Ok(report),
        }
    })
    .await
    .map_err(|e| format!("delete task panicked: {e}"))?
}

/// Drop every date bucket older than `age_days`. `age_days <= 0` turns
/// auto-purge off. Directories not named as dates are ignored.
pub async fn purge_old(bin_path: &str, age_days: i64) -> Result<PurgeReport, String> {
    let bin = bin_path.trim().to_string();
    if bin.is_empty() || age_days <= 0 {
        return Ok(PurgeReport::default());
    }
    let today = datetime::today();
    invalidate_entry_count();
    tokio::task::spawn_blocking(move || purge_blocking(Path::new(&bin), today, Some(age_days)))
        .await
        .map_err(|e| format!("purge task panicked: {e}"))?
}

/// Permanently delete every entry ("Empty recycle bin").
pub async fn empty(bin_path: &str) -> Result<PurgeReport, String> {
    let bin = bin_path.trim().to_string();
    if bin.is_empty() {
        return Ok(PurgeReport::default());
    }
    let today = datetime::today();
    invalidate_entry_count();
    tokio::task::spawn_blocking(move || purge_blocking(Path::new(&bin), today, None))
        .await
        .map_err(|e| format!("empty task panicked: {e}"))?
}

/// Delete one entry's folder, past what can't be deleted. The manifest goes
/// last, and only once some of the rest did: an entry that is listed can
/// still be restored whole.
fn purge_entry(dir: &Path, report: &mut PurgeReport, removal: &mut helpers::Removal) {
    let is_folder = fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir());
    let children = match fs::read_dir(dir) {
        Ok(children) if is_folder => children,
        // Not to be read, or a link, which only goes itself.
        _ => {
            removal.remove(dir, None);
            return;
        }
    };
    let manifest = dir.join(MANIFEST_FILE);
    let size = read_manifest(dir)
        .map(|m| m.size_bytes)
        .unwrap_or_else(|_| helpers::path_size(dir));
    let before = removal.removed;
    let mut emptied = true;
    for child in children.flatten() {
        if child.path() != manifest {
            emptied &= removal.remove(&child.path(), None);
        }
    }
    if !emptied && removal.removed == before {
        return;
    }
    let _ = fs::remove_file(&manifest);
    let left = if emptied && removal.remove(dir, None) {
        0
    } else {
        helpers::path_size(dir)
    };
    report.entries += 1;
    report.bytes += size.saturating_sub(left);
}

/// `age_days = None` purges every date bucket; `Some(n)` only those whose
/// date is more than `n` days before `today`. What can't be deleted stays
/// and stops nothing else, or the bin would never shrink again.
fn purge_blocking(bin: &Path, today: Date, age_days: Option<i64>) -> Result<PurgeReport, String> {
    let date_dirs = match fs::read_dir(bin) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(PurgeReport::default()),
        Err(e) => return Err(format!("read {}: {e}", bin.display())),
    };
    let mut report = PurgeReport::default();
    let mut removal = helpers::Removal::default();
    for date_entry in date_dirs.flatten() {
        let name = date_entry.file_name().to_string_lossy().into_owned();
        let Some(date) = parse_date_dir(&name) else {
            continue;
        };
        if !date_entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        if let Some(age) = age_days
            && (today - date).whole_days() <= age
        {
            continue;
        }
        let dir = date_entry.path();
        let Ok(entries) = fs::read_dir(&dir) else {
            removal.remove(&dir, None);
            continue;
        };
        for e in entries.flatten() {
            if is_valid_entry_id(&e.file_name().to_string_lossy()) {
                purge_entry(&e.path(), &mut report, &mut removal);
            } else {
                removal.remove(&e.path(), None);
            }
        }
        // Not empty when an entry could not all go, which is noted.
        report.date_dirs += u64::from(fs::remove_dir(&dir).is_ok());
    }
    report.left = removal.what_stayed();
    Ok(report)
}

/// Totals for the "Empty recycle bin" confirmation copy.
pub async fn summary(bin_path: &str) -> Result<(u64, u64), String> {
    let entries = list_entries(bin_path).await?;
    let bytes = entries.iter().map(|e| e.manifest.size_bytes).sum();
    Ok((entries.len() as u64, bytes))
}

/// Writability probe: creates the bin directory if needed and touches a
/// probe file.
///
/// No bin is created while the media root is missing
/// (`post_processing::may_make_folder`).
pub async fn probe_writable(bin_path: &str, media_root: &str) -> Result<(), String> {
    let bin = bin_path.trim().to_string();
    if bin.is_empty() {
        return Err("recycle bin path is empty".to_string());
    }
    let media_root = media_root.to_string();
    tokio::task::spawn_blocking(move || {
        let bin = Path::new(&bin);
        crate::services::post_processing::may_make_folder(bin, &media_root)?;
        fs::create_dir_all(bin).map_err(|e| format!("create {}: {e}", bin.display()))?;
        let probe = bin.join(".ryokan-write-probe");
        fs::write(&probe, b"").map_err(|e| format!("write {}: {e}", probe.display()))?;
        let _ = fs::remove_file(&probe);
        Ok(())
    })
    .await
    .map_err(|e| format!("probe task panicked: {e}"))?
}

/// `true` when a file can be renamed or hardlinked between the two folders.
/// `None` when one can't be read.
///
/// One filesystem is not enough: the kernel also wants one mount, and two
/// Docker volume lines of a disk are two mounts with the same device number.
/// It compares the mounts before it looks for the file, so renaming a name
/// that isn't there tells them apart and changes nothing.
#[cfg(unix)]
pub fn same_filesystem(bin: &Path, media_root: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;
    let a = fs::metadata(bin).ok()?;
    let b = fs::metadata(media_root).ok()?;
    if a.dev() != b.dev() {
        return Some(false);
    }
    let probe = format!(".ryokan-rename-probe-{}", helpers::new_entry_id());
    let refused = fs::rename(bin.join(&probe), media_root.join(&probe))
        .is_err_and(|e| e.kind() == io::ErrorKind::CrossesDevices);
    Some(!refused)
}

#[cfg(not(unix))]
pub fn same_filesystem(_bin: &Path, _media_root: &Path) -> Option<bool> {
    None
}

/// `1.2 GiB` / `340.0 MiB`, binary units like the series page.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}
