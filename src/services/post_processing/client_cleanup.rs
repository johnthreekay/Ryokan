//! Removing finished downloads from their client, gated by the client
//! row's `remove_completed` switch (Sonarr's "Remove Completed"), and
//! [`DownloadDeleter`], the delete behind an upgrade, an episode delete
//! and a series removal, which no switch gates. [`delete_with_files`] is a
//! person's own Remove or Cancel, and the removal of a misgrab.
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
//! ([`library_use`]). SAB's `del_files=1` leaves what a finished job
//! unpacked, so the stamped `imported_source_paths` outside the media root
//! are unlinked too.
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
use crate::models::download_clients::DownloadClientRow;
use crate::models::log::LogCategory;
use crate::models::{config, grabbed_torrents};
use crate::services::download_client::sabnzbd::{Reported, reported_output};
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
        let Some((client_id, client)) = state
            .resolve_grab_client_with_id(grab.download_client_id, &grab.hash)
            .await
        else {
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
    /// gives it: never one standing in for a client that is turned off,
    /// whose "not here" would say nothing about the download.
    ///
    /// A usenet job is deleted without looking: its id is the client's own
    /// and never another app's, and SABnzbd's history forgets jobs whose
    /// files are still there.
    pub async fn delete(
        &mut self,
        db: &sqlx::SqlitePool,
        grab_id: i64,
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
                if let Err(e) = grabbed_torrents::stamp_client_removed(db, grab_id).await {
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

/// Files a delete did not take, for the person who asked for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilesLeft {
    /// They are there, and may not be this download's alone.
    At(PathBuf),
    /// They are not where Ryokan looked.
    NotFoundAt(PathBuf),
}

/// Delete a download that nobody wants, with its files: the queue's Remove,
/// Cancel download, and a misgrab. The answer is what was left.
///
/// SABnzbd's `del_files` takes only what a job has not unpacked yet. What a
/// finished job left in the complete folder is removed here, as Sonarr does
/// it (`Sabnzbd.cs::RemoveItem`), and only when it is shown to be that
/// job's alone ([`remove_output`]). Everything is looked up first: the job
/// leaves the history with the delete. A failed lookup never holds the
/// delete up.
pub async fn delete_with_files(
    state: &AppState,
    client_id: i64,
    client: &Arc<dyn DownloadClient>,
    hash: &str,
) -> Result<Option<FilesLeft>, String> {
    let output = if client.protocol() == "usenet" {
        finished_output(state, client_id, client, hash).await
    } else {
        None
    };
    let left = client.delete_with_files(hash).await?;
    let Some(output) = output else {
        return Ok(left.map(FilesLeft::At));
    };
    let (job, path, reported_at) = (
        output.job.clone(),
        output.path.clone(),
        output.reported_at.clone(),
    );
    let removal = tokio::task::spawn_blocking(move || remove_output(&output))
        .await
        .unwrap_or_else(|e| Removal::Left(e.to_string()));
    match removal {
        Removal::NothingThere => Ok(None),
        Removal::Removed => {
            logger::info(
                &state.db,
                LogCategory::DownloadClient,
                &format!("Deleted the files of '{job}'"),
                &path.display().to_string(),
            )
            .await;
            Ok(None)
        }
        Removal::NotFound => {
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                &format!("Removed '{job}' from the download client, but its files were not found"),
                &format!(
                    "Looked for {}. The client had them at {reported_at}. If they are still there, \
                     check the client's Download path.",
                    path.display()
                ),
            )
            .await;
            Ok(Some(FilesLeft::NotFoundAt(path)))
        }
        Removal::Left(why) => {
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                &format!("Removed '{job}' from the download client, but its files are still there"),
                &format!("{}: {why}", path.display()),
            )
            .await;
            Ok(Some(FilesLeft::At(path)))
        }
    }
}

/// What a finished usenet job left.
struct JobOutput {
    /// The job's name in SAB.
    job: String,
    /// The path in SAB's words.
    reported_at: String,
    /// The same as Ryokan sees it.
    path: PathBuf,
    /// What SAB says is there.
    reported: Reported,
    /// Why it may be another download's too.
    doubt: Option<String>,
    /// The library. Blank: nothing can be shown to be outside it.
    media_root: String,
    /// The clients' Download paths.
    download_folders: Vec<PathBuf>,
}

/// What became of a job's files.
enum Removal {
    Removed,
    /// Already gone from a folder Ryokan sees as SAB does.
    NothingThere,
    NotFound,
    /// Still there, and why.
    Left(String),
}

async fn finished_output(
    state: &AppState,
    client_id: i64,
    client: &Arc<dyn DownloadClient>,
    hash: &str,
) -> Option<JobOutput> {
    let listed = client
        .list_scoped()
        .await
        .inspect_err(|e| tracing::debug!(error = %e, "could not look up a job before its delete"))
        .ok()?;
    let job = listed.iter().find(|i| i.hash.eq_ignore_ascii_case(hash))?;
    if !job.state_kind.is_complete() || job.save_path.is_empty() {
        return None;
    }
    let storage = client.finished_storage(hash).await.ok().flatten();
    let (reported, at) = match storage.as_deref().filter(|storage| !storage.is_empty()) {
        Some(storage) => reported_output(storage, &job.name, &job.category),
        None => (Reported::Unclear, Path::new(&job.save_path)),
    };
    let clients = crate::models::download_clients::list_all(&state.db)
        .await
        .unwrap_or_default();
    let row = clients.iter().find(|row| row.id == client_id);
    let download_path = row.map_or("", |row| row.download_path.as_str());
    // By the folder the job was put in, the deepest one Ryokan sees. The
    // import goes by the job's own name instead, and finds whatever has it
    // anywhere below the Download path: a torrent of the same release.
    let parent = at.parent().unwrap_or(Path::new("")).to_string_lossy();
    let map = super::client_paths::resolve(&parent, "", download_path, false).await;
    let path = PathBuf::from(map.apply(&at.to_string_lossy()));

    let in_this_client = listed.iter().any(|other| {
        let other_at = Path::new(&other.save_path);
        !other.hash.eq_ignore_ascii_case(hash)
            && !other.save_path.is_empty()
            && (other_at.starts_with(at) || at.starts_with(other_at))
    });
    let doubt = if in_this_client {
        Some("another job of the same client was saved there".to_string())
    } else if row.is_none() {
        Some("the client's settings could not be read".to_string())
    } else if reported == Reported::Unclear || tokio::fs::symlink_metadata(&path).await.is_err() {
        // Not deleted whatever the other clients say.
        None
    } else if let Some(other) = another_downloads(state, &clients, client_id, hash, &path).await {
        Some(other)
    } else {
        // An episode can be a link into the job's folder.
        match library_use::library_file_at(&state.db, hash, &path).await {
            Ok(used) => used.map(|file| format!("the library uses them ({})", file.display())),
            Err(e) => Some(format!(
                "could not check whether the library uses them: {e}"
            )),
        }
    };
    let cfg = config::get_config(&state.db).await.ok().flatten();
    Some(JobOutput {
        job: job.name.clone(),
        reported_at: at.display().to_string(),
        path,
        reported,
        doubt,
        media_root: cfg.map(|cfg| cfg.media_root).unwrap_or_default(),
        download_folders: clients
            .iter()
            .map(|row| row.download_path.trim())
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .collect(),
    })
}

/// How long a client gets to list everything it holds.
const LIST_ALL_TIMEOUT: Duration = Duration::from_secs(15);

/// Why what is at `path` may be another download's than usenet job
/// `hash`'s. A torrent of the same release has the job's name, and a
/// Download path that points at the wrong folder makes its files look like
/// the job's. A client that can't be asked can't be ruled out.
async fn another_downloads(
    state: &AppState,
    clients: &[DownloadClientRow],
    client_id: i64,
    hash: &str,
    path: &Path,
) -> Option<String> {
    let pool = state.download_clients.read().await.clone();
    let not_asked = |name: &str| {
        Some(format!(
            "'{name}' is off or did not answer, and they may be one of its downloads"
        ))
    };
    if let Some(off) = clients
        .iter()
        .find(|row| row.id != client_id && !pool.clients.contains_key(&row.id))
    {
        return not_asked(&off.name);
    }
    // (the download, where it can be)
    let mut others: Vec<(String, PathBuf)> =
        match grabbed_torrents::other_content_paths(&state.db, hash).await {
            Ok(grabs) => grabs
                .into_iter()
                .map(|(name, at)| (name, PathBuf::from(at)))
                .collect(),
            Err(e) => return Some(format!("the other grabs could not be read: {e}")),
        };
    // Whatever its category: what the user added by hand is in none of
    // Ryokan's. This client is asked too, for the same reason.
    let lists =
        futures_util::future::join_all(pool.clients.iter().map(|(id, client)| async move {
            let list = tokio::time::timeout(LIST_ALL_TIMEOUT, client.list_all()).await;
            (*id, list)
        }))
        .await;
    for (id, list) in lists {
        let row = clients.iter().find(|row| row.id == id);
        let Ok(Ok(items)) = list else {
            return not_asked(row.map_or("Another download client", |row| &row.name));
        };
        let download_path = row.map_or("", |row| row.download_path.as_str());
        for item in items {
            // The job itself. Two client rows can be one SABnzbd.
            if item.hash.eq_ignore_ascii_case(hash) {
                continue;
            }
            // Not the save path, which is every torrent's in that folder.
            let at = match (item.content_path.is_empty(), item.save_path.is_empty()) {
                (false, _) => item.content_path,
                (true, false) => format!("{}/{}", item.save_path, item.name),
                (true, true) => continue,
            };
            others.extend(
                super::client_paths::places(&at, download_path)
                    .into_iter()
                    .map(|place| (item.name.clone(), place)),
            );
        }
    }
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        others
            .into_iter()
            .find(|(_, other)| overlap(other, &path))
            .map(|(name, _)| format!("the download '{name}' is there"))
    })
    .await
    .unwrap_or_else(|e| Some(e.to_string()))
}

/// Whether one of the two is the other or lies inside it. By what is on
/// disk too: a folder can be linked or mounted at two paths.
fn overlap(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    let on_disk = |path: &Path| {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let on_disk = |path: &Path| path.canonicalize().ok();
    let holds = |outer: &Path, inner: &Path| {
        inner.starts_with(outer)
            || inner.ancestors().any(|dir| {
                dir.file_name().is_some()
                    && dir.file_name() == outer.file_name()
                    && on_disk(outer).is_some_and(|id| on_disk(dir) == Some(id))
            })
    };
    holds(a, b) || holds(b, a)
}

/// Removes the job's files when they are shown to be that job's alone.
fn remove_output(output: &JobOutput) -> Removal {
    let path = &output.path;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // Where SAB and Ryokan see the same folder, the user deleted them.
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                && path == Path::new(&output.reported_at)
                && path.parent().is_some_and(Path::is_dir) =>
        {
            return Removal::NothingThere;
        }
        Err(_) => return Removal::NotFound,
    };
    if let Some(doubt) = &output.doubt {
        return Removal::Left(doubt.clone());
    }
    if !is_jobs_own(output, &meta) {
        return Removal::Left("Ryokan cannot tell that they are this download's alone".to_string());
    }
    let removed = if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    removed.map_or_else(|e| Removal::Left(e.to_string()), |()| Removal::Removed)
}

/// Whether what is at the output's path is what SAB says is there: the
/// job's folder, or its one video. A torrent that is one file can have the
/// name of a job's folder. Never a link, never anything in the library, and
/// never a folder that holds the library or a client's whole download
/// folder.
fn is_jobs_own(output: &JobOutput, meta: &std::fs::Metadata) -> bool {
    let as_reported = match output.reported {
        Reported::Folder => meta.is_dir(),
        Reported::Video => meta.is_file(),
        Reported::Unclear => false,
    };
    let media_root = output.media_root.trim();
    if !as_reported || media_root.is_empty() {
        return false;
    }
    let Ok(real) = output.path.canonicalize() else {
        return false;
    };
    let real_or_as_is = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let library = real_or_as_is(Path::new(media_root));
    !real.starts_with(&library)
        && !library.starts_with(&real)
        && !output
            .download_folders
            .iter()
            .any(|folder| real_or_as_is(folder).starts_with(&real))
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
        // SAB's del_files=1 leaves what a finished job unpacked; the
        // stamped source paths are exact.
        let stamped = grabbed_torrents::get_imported_source_paths(&state.db, grab.id).await;
        let outside_library = paths_outside(&stamped, &cfg.media_root);
        if !outside_library.is_empty() {
            let removed = remove_stamped_source_paths(&state.db, &outside_library).await;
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
/// which would go too whenever it held only this one job. A download that
/// was a single file is already in such a folder, and SAB may be about to
/// unpack the next job into it.
pub async fn remove_stamped_source_paths(
    db: &sqlx::SqlitePool,
    sources: &[String],
) -> Vec<PathBuf> {
    let mut owned: Vec<(PathBuf, bool)> = Vec::new();
    for source in sources {
        let lone = grabbed_torrents::is_a_downloads_content_path(db, source).await;
        owned.push((PathBuf::from(source), lone));
    }
    tokio::task::spawn_blocking(move || {
        let mut removed = Vec::new();
        let mut in_job_folder = Vec::new();
        for (p, lone) in &owned {
            if std::fs::remove_file(p).is_ok() {
                removed.push(p.clone());
                if !lone {
                    in_job_folder.push(p.clone());
                }
            }
        }
        // `remove_dir` fails on a non-empty folder, which is left alone.
        for p in &in_job_folder {
            if let Some(dir) = p.parent() {
                let _ = std::fs::remove_dir(dir);
            }
        }
        removed
    })
    .await
    .unwrap_or_default()
}
