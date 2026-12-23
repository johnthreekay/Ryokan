//! Per-episode endpoints: delete, cancel, grab history, mark failed, the
//! progress poll and the JSON snapshot.

use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, State},
    response::{IntoResponse, Response},
};
use axum_htmx::HxRequest;
use serde::Serialize;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, download_clients, episode_tags, grabbed_torrents};
use crate::services::own_season::{self, Doubts};
use crate::services::post_processing::client_cleanup::{FilesLeft, delete_with_files};
use crate::services::post_processing::client_paths;
use crate::services::recycle::{self, RecycleKind, RecycleOutcome};
use crate::services::{auto_search, logger, media};

use super::pages::build_episodes;
use super::reconcile::{
    resolve_error_status, resolve_series_context, resolve_series_context_with,
    resolve_tracked_series,
};
use super::search::run_replacement_search;
use super::{Episode, MarkEpisodeFailedForm};

/// A file's identity: (device, inode). An inode number alone repeats
/// across filesystems, so a download dir on another disk could hold an
/// unrelated file with the media file's inode number.
type FileId = (u64, u64);

/// Removes every regular file under `root` (4 levels deep, as
/// `walk_video_files`) with this (device, inode), then the directories that
/// became empty, stopping below `root` (the configured complete dir).
/// Returns the removed paths. Best-effort: errors are swallowed, since the
/// library-side delete already succeeded.
///
/// Finds SABnzbd's hardlink sources, which its own `del_files=1` misses,
/// whatever its history's `storage` field says.
#[cfg(unix)]
async fn remove_hardlinks_with_inode(
    root: &std::path::Path,
    inode: FileId,
) -> Vec<std::path::PathBuf> {
    use std::os::unix::fs::MetadataExt;

    fn walk(dir: &std::path::Path, depth: u32, inode: FileId, out: &mut Vec<std::path::PathBuf>) {
        const MAX_DEPTH: u32 = 4;
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                walk(&path, depth + 1, inode, out);
            } else if meta.is_file() && (meta.dev(), meta.ino()) == inode {
                out.push(path);
            }
        }
    }

    let root = root.to_path_buf();
    let inode_arg = inode;
    tokio::task::spawn_blocking(move || {
        let mut found = Vec::new();
        walk(&root, 0, inode_arg, &mut found);
        let mut removed = Vec::new();
        for p in found {
            if std::fs::remove_file(&p).is_ok() {
                removed.push(p);
            }
        }
        // Remove emptied parents, never `root` itself.
        let root_canon = std::fs::canonicalize(&root).unwrap_or(root.clone());
        for p in &removed {
            let mut parent = p.parent();
            while let Some(dir) = parent {
                if let Ok(canon) = std::fs::canonicalize(dir)
                    && canon == root_canon
                {
                    break;
                }
                if std::fs::remove_dir(dir).is_err() {
                    break;
                }
                parent = dir.parent();
            }
        }
        removed
    })
    .await
    .unwrap_or_default()
}

#[cfg(not(unix))]
async fn remove_hardlinks_with_inode(
    _root: &std::path::Path,
    _inode: FileId,
) -> Vec<std::path::PathBuf> {
    Vec::new()
}

/// A file in the library, as far as a file in a download folder can be
/// compared with it.
#[derive(Clone, Copy)]
pub(super) struct LibraryFile {
    pub id: Option<FileId>,
    /// `None` when only a shared inode may count as proof.
    pub size: Option<u64>,
}

/// Every regular file under a series folder, for
/// [`sources_to_unlink`]. Same depth as the scanner's walk. With `only`,
/// those files and no others: the ones a delete takes from a folder that
/// stays.
pub(super) async fn library_files(
    series_dir: std::path::PathBuf,
    only: Option<Vec<std::path::PathBuf>>,
) -> Vec<LibraryFile> {
    fn of(meta: &std::fs::Metadata) -> LibraryFile {
        LibraryFile {
            id: file_id(meta),
            size: Some(meta.len()),
        }
    }
    fn walk(dir: &std::path::Path, depth: u32, out: &mut Vec<LibraryFile>) {
        if depth > 4 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                walk(&entry.path(), depth + 1, out);
            } else if meta.is_file() {
                out.push(of(&meta));
            }
        }
    }
    tokio::task::spawn_blocking(move || {
        if let Some(only) = only {
            return only
                .iter()
                .filter_map(|path| std::fs::metadata(path).ok())
                .filter(|meta| meta.is_file())
                .map(|meta| of(&meta))
                .collect();
        }
        let mut out = Vec::new();
        walk(&series_dir, 0, &mut out);
        out
    })
    .await
    .unwrap_or_default()
}

#[cfg(unix)]
fn file_id(meta: &std::fs::Metadata) -> Option<FileId> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn file_id(_meta: &std::fs::Metadata) -> Option<FileId> {
    None
}

/// Which of a grab's stamped source paths may be unlinked when the
/// `library` files are deleted. A stamped path is only where a file was at
/// import; a move import vacates the name and another download can take
/// it. A path is returned only when all of this holds:
///
/// * the grab is `imported`, its item has not left the client, and it was
///   not a move import (which leaves nothing behind);
/// * its client is a usenet client. A torrent's files are its client's to
///   delete, and taking one from under a seeding torrent breaks it;
/// * the file is the imported one: it shares an inode with a library file
///   (hardlink), or has a library file's size and has not been written
///   since the import (copy).
pub(super) async fn sources_to_unlink(
    state: &AppState,
    grab: &grabbed_torrents::ImportSources,
    library: &[LibraryFile],
) -> Vec<String> {
    if grab.state != "imported" || grab.client_removed || grab.import_mode == "move" {
        return Vec::new();
    }
    let usenet = match state
        .resolve_grab_client(grab.download_client_id, &grab.hash)
        .await
    {
        Some(client) => client.protocol() == "usenet",
        None => crate::services::download_client::is_usenet_job_id(&grab.hash),
    };
    if !usenet {
        return Vec::new();
    }
    let paths = grab.paths.clone();
    let library = library.to_vec();
    let imported_at = grab.imported_at;
    tokio::task::spawn_blocking(move || {
        paths
            .into_iter()
            .filter(|path| is_imported_file(std::path::Path::new(path), &library, imported_at))
            .collect()
    })
    .await
    .unwrap_or_default()
}

fn is_imported_file(
    path: &std::path::Path,
    library: &[LibraryFile],
    imported_at: Option<i64>,
) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let id = file_id(&meta);
    if id.is_some() && library.iter().any(|f| f.id == id) {
        return true;
    }
    let untouched = imported_at.is_some_and(|at| {
        meta.modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .is_some_and(|m| m.as_secs() as i64 <= at)
    });
    untouched && library.iter().any(|f| f.size == Some(meta.len()))
}

/// The episode's tag row as (state, release title).
async fn tag_row(
    db: &sqlx::SqlitePool,
    series_id: i64,
    episode_number: i32,
) -> Option<(String, String)> {
    sqlx::query_as(
        "SELECT state, release_title FROM episode_quality_tags \
         WHERE series_id = ? AND episode_number = ?",
    )
    .bind(series_id)
    .bind(episode_number)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
}

/// Shared with the post-import removal.
pub(super) use crate::services::post_processing::remove_stamped_source_paths;

#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/delete-file/{episode_number}",
    tag = "Library",
    summary = "Delete episode file",
    description = "Delete the on-disk media file for a specific episode.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number"),
    ),
    responses(
        (status = 200, description = "File deleted", body = serde_json::Value),
        (status = 400, description = "Series not in library or no file found"),
        (status = 409, description = "The file's name leaves open which episode it is, or says nothing of the series"),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn delete_episode_file(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path((request_id, episode_number)): Path<(i64, i32)>,
) -> Response {
    let deleting = delete_file_of(state, is_htmx, request_id, episode_number);
    crate::services::shutdown::to_the_end("deleting an episode file", deleting).await
}

async fn delete_file_of(
    state: AppState,
    is_htmx: bool,
    request_id: i64,
    episode_number: i32,
) -> Response {
    // Serves the JSON shape to non-htmx callers and, for the htmx modal,
    // an empty body with the result in `HX-Trigger`, so the modal footer
    // doesn't grow to fit a message. The JS row update and toast key off
    // the trigger.
    let json_err = |status: axum::http::StatusCode, msg: &str| -> Response {
        if is_htmx {
            episode_delete_trigger(
                status,
                episode_number,
                &[episode_number],
                false,
                msg,
                None,
                false,
            )
        } else {
            let body = Json(serde_json::json!({"ok": false, "message": msg}));
            (status, body).into_response()
        }
    };

    let (tracked_row, _, _detail) = match resolve_series_context(&state.db, request_id).await {
        Ok(v) => v,
        Err(e) => return json_err(resolve_error_status(&e), &e),
    };

    let tracked = match tracked_row {
        Some(t) => t,
        None => return json_err(axum::http::StatusCode::BAD_REQUEST, "Series not in library"),
    };

    let cfg = match config::get_config(&state.db).await.ok().flatten() {
        Some(c) => c,
        None => return json_err(axum::http::StatusCode::INTERNAL_SERVER_ERROR, "No config"),
    };

    // `holds`: a multi-episode file is the file for every episode in its
    // span. The series' own file first, as the page shows it, then one
    // whose season is unclear, never another season's (`S02E05` in a merged
    // folder is not episode 5, nor is `K-On!!/05`) nor one its name calls
    // something else (`Special 01`). One that says nothing of the series is
    // shown, and refused: it may be another show's.
    let files = crate::services::own_season::read_files(
        &state.db,
        tracked.id,
        i64::from(tracked.episodes.unwrap_or(0)),
        media::scan_series_folder(&cfg.media_root, &tracked.folder_name).await,
    )
    .await;
    let files = own_season::surest_first(&state.db, tracked.id, files).await;
    let target = files.held().find(|f| f.holds(episode_number));

    // `Show - 23 The Origin of Blind Obedience - 2` reads as episode 2 and
    // is episode 23, and `Show S2 - 05` is season 2's. With no other file
    // for the episode, or once that one is deleted, a click would take it.
    if let Some(file) = target
        && Doubts::load(&state.db, &tracked).await.about(file)
    {
        logger::info(
            &state.db,
            LogCategory::Library,
            &format!(
                "Did not delete '{}' of '{}': its name does not say for sure that it is episode {}",
                file.filename, tracked.title, episode_number
            ),
            "",
        )
        .await;
        return json_err(
            axum::http::StatusCode::CONFLICT,
            &format!(
                "Nothing was deleted: \"{}\" doesn't say for sure that it is episode {}. If it is, \
                 delete the file yourself, or add the show's name as written there to the \
                 alternate titles.",
                file.filename, episode_number
            ),
        );
    }

    match target {
        None => json_err(
            axum::http::StatusCode::NOT_FOUND,
            "Episode file not found on disk",
        ),
        Some(file) if files.is_unplaced(file) => json_err(
            axum::http::StatusCode::CONFLICT,
            &format!(
                "Not deleted: \"{}\" goes by another name than this series. If it is this \
                 series' own, add that name to its alternate titles first.",
                file.filename
            ),
        ),
        Some(file) => {
            let series_dir = std::path::Path::new(&cfg.media_root).join(&tracked.folder_name);
            let full_path = series_dir.join(&file.filename);

            // The resolved path must still be inside the media root. Only
            // the folder is resolved: a linked episode is deleted as the
            // link, wherever it leads, and never as the file it names.
            let media_root_canon = match tokio::fs::canonicalize(&cfg.media_root).await {
                Ok(p) => p,
                Err(e) => {
                    return json_err(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        &format!("Failed to resolve media root: {}", e),
                    );
                }
            };
            let folder = full_path.parent().unwrap_or(&series_dir);
            let full_path_canon = match tokio::fs::canonicalize(folder).await {
                Ok(p) => p.join(full_path.file_name().unwrap_or_default()),
                Err(e) => {
                    return json_err(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        &format!("Failed to resolve file: {}", e),
                    );
                }
            };
            if !full_path_canon.starts_with(&media_root_canon) {
                logger::warn(
                    &state.db,
                    LogCategory::Library,
                    "Refused to delete file outside media root",
                    &format!(
                        "series_id={}, requested={}, resolved={}, media_root={}",
                        tracked.id,
                        full_path.display(),
                        full_path_canon.display(),
                        media_root_canon.display()
                    ),
                )
                .await;
                return json_err(
                    axum::http::StatusCode::BAD_REQUEST,
                    "File resolves outside media root",
                );
            }

            // Take the inode before removal: a SABnzbd hardlink source
            // shares it, and SAB's `del_files=1` leaves the source when its
            // history's `storage` points at the complete root (it won't rm
            // that recursively). A link has none to give: the inode behind
            // it is the file that stays.
            let media_meta = tokio::fs::symlink_metadata(&full_path_canon).await.ok();
            let is_link = media_meta.as_ref().is_some_and(|m| m.is_symlink());
            let media_meta = media_meta.filter(|_| !is_link);
            let media_inode = media_meta.as_ref().and_then(file_id);
            let media_size = media_meta.as_ref().map(|m| m.len());

            // The video and its companions (`.nfo`, subtitles, thumbnail)
            // go to the recycle bin together, or are unlinked when no bin
            // is configured.
            let recycle_entry_id: Option<String> = match recycle::recycle(
                &state.db,
                &cfg.recycle_bin_path,
                RecycleKind::Episode,
                Some(tracked.id),
                &tracked.title,
                &full_path_canon,
            )
            .await
            {
                Ok(
                    RecycleOutcome::Recycled { entry_id }
                    | RecycleOutcome::RecycledPartly { entry_id, .. },
                ) => Some(entry_id),
                Ok(RecycleOutcome::DirectDeleted | RecycleOutcome::DeletedPartly { .. }) => None,
                Ok(RecycleOutcome::Missing) => {
                    return json_err(
                        axum::http::StatusCode::NOT_FOUND,
                        "Episode file not found on disk",
                    );
                }
                Err(e) => {
                    return json_err(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        &format!("Failed to delete file: {}", e),
                    );
                }
            };
            // The .plexmatch lists the folder's episode files.
            crate::services::plexmatch::sync(&state.db, &cfg, &tracked).await;
            crate::services::notifications::emit_deleted(
                &state,
                tracked.id,
                Some(file.episode_number),
                &full_path.display().to_string(),
            )
            .await;

            // The file is gone for every episode it held.
            let held: Vec<i32> = file.episodes().collect();
            let mut imported_grabs: Vec<grabbed_torrents::GrabbedTorrent> = Vec::new();
            for ep in &held {
                // With another grab of the episode under way (an upgrade),
                // the tag row and newest live history row are that
                // download's. Clearing them would read as missing while it
                // downloads and leave the file's own row `completed`.
                let downloading =
                    !grabbed_torrents::find_pending_for_episode(&state.db, tracked.id, *ep)
                        .await
                        .unwrap_or_default()
                        .is_empty()
                        && tag_row(&state.db, tracked.id, *ep)
                            .await
                            .is_some_and(|(tag_state, _)| tag_state == "grabbed");
                if downloading {
                    let _ = episode_tags::forget_displaced_tag(&state.db, tracked.id, *ep).await;
                    let _ =
                        episode_tags::mark_file_history_removed(&state.db, tracked.id, *ep).await;
                } else {
                    let _ = episode_tags::clear_episode_tag(&state.db, tracked.id, *ep).await;
                    // `clear_episode_tag` touches only the tag table; the
                    // latest history row becomes `removed` so the episode
                    // dialog shows the deletion.
                    let _ =
                        episode_tags::mark_grab_history_removed(&state.db, tracked.id, *ep).await;
                }

                for grab in grabbed_torrents::find_imported_for_episode(&state.db, tracked.id, *ep)
                    .await
                    .unwrap_or_default()
                {
                    if !imported_grabs.iter().any(|g| g.id == grab.id) {
                        imported_grabs.push(grab);
                    }
                }
            }

            // What each grab of the series imported from, read once.
            let sources = grabbed_torrents::import_sources_for_series(&state.db, tracked.id)
                .await
                .unwrap_or_default();

            // No grab claims this episode, but an old wide-walk SAB import
            // may have stamped the file onto a sibling job's grab. Look
            // through every grab's stamped paths for the deleted file's
            // other hard link. Only the inode counts: a same-size file
            // proves nothing for a grab that never claimed the episode.
            if imported_grabs.is_empty() && media_inode.is_some() {
                let library = [LibraryFile {
                    id: media_inode,
                    size: None,
                }];
                let mut targets: Vec<String> = Vec::new();
                for grab in &sources {
                    targets.extend(sources_to_unlink(&state, grab, &library).await);
                }
                if !targets.is_empty() {
                    let removed = remove_stamped_source_paths(&state.db, &targets).await;
                    if !removed.is_empty() {
                        logger::info(
                            &state.db,
                            LogCategory::PostProcess,
                            &format!(
                                "Removed {} orphan source file(s) for episode {} via inode fallback",
                                removed.len(),
                                episode_number
                            ),
                            &removed
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                        )
                        .await;
                    }
                }
            }

            let mut qbit_removed: Vec<String> = Vec::new();
            // Why each download that is still in its client is.
            let mut torrent_errors: Vec<String> = Vec::new();
            if !imported_grabs.is_empty() {
                let mut deleter =
                    crate::services::post_processing::client_cleanup::DownloadDeleter::default();
                for grab in &imported_grabs {
                    if grab.is_batch {
                        continue;
                    }
                    if grab.hash.is_empty() {
                        continue;
                    }
                    // The file behind a link can be the download's own, and
                    // only the link was asked to go.
                    if is_link {
                        logger::info(
                            &state.db,
                            LogCategory::DownloadClient,
                            &format!(
                                "Leaving {} in the download client: the deleted library file was a symlink, which can name the torrent's own file",
                                grab.torrent_name
                            ),
                            &grab.hash,
                        )
                        .await;
                        let _ = grabbed_torrents::mark_removed(&state.db, grab.id).await;
                        continue;
                    }
                    // A private-tracker grab with seed rules: the client
                    // decides when seeding ends. The row is still marked
                    // removed so the upgrade sweep doesn't grab it again.
                    if grabbed_torrents::respects_seed_rules(&state.db, &grab.hash).await {
                        logger::info(
                            &state.db,
                            LogCategory::DownloadClient,
                            &format!(
                                "Skipping client delete for {} (respect_seed_rules); client will stop on its own ratio policy",
                                grab.torrent_name
                            ),
                            &grab.hash,
                        )
                        .await;
                        let _ = grabbed_torrents::mark_removed(&state.db, grab.id).await;
                        continue;
                    }
                    // A download seen leaving its client is not asked for
                    // again: whatever sits under its hash now is someone
                    // else's, and a delete by hash would take its data.
                    let left_client = grabbed_torrents::client_removed_at(&state.db, grab.id)
                        .await
                        .is_some();
                    let Some((client_id, client)) = state
                        .resolve_grab_client_with_id(grab.download_client_id, &grab.hash)
                        .await
                    else {
                        // Marked removed all the same, as after a client's
                        // error below.
                        if !left_client {
                            let why = state.why_no_grab_client(grab.download_client_id).await;
                            logger::warn(
                                &state.db,
                                LogCategory::DownloadClient,
                                &format!("Leaving '{}' where it is: {why}", grab.torrent_name),
                                &grab.hash,
                            )
                            .await;
                            torrent_errors.push(why);
                        }
                        let _ = grabbed_torrents::mark_removed(&state.db, grab.id).await;
                        continue;
                    };
                    let delete_result = if left_client {
                        Ok(false)
                    } else {
                        deleter
                            .delete(&state.db, grab.id, &grab.hash, (client_id, &client))
                            .await
                    };

                    // Source-side cleanup for a usenet job, since SAB's
                    // `del_files=1` no-ops when its history `storage` is
                    // the complete root. First the stamped source paths
                    // (`import_torrent` records them), each only if
                    // `sources_to_unlink` shows it is still the imported
                    // file. Then, for grabs imported before stamping, an
                    // inode walk for the deleted file's other hard link
                    // in the job folder.
                    //
                    // Nothing for a torrent, an item gone from the client
                    // or a move import: the path can be another
                    // download's by then.
                    let stamped = sources.iter().find(|s| s.grab_id == grab.id);
                    let library = [LibraryFile {
                        id: media_inode,
                        size: media_size,
                    }];
                    let gone_from_client = grabbed_torrents::client_removed_at(&state.db, grab.id)
                        .await
                        .is_some()
                        || grabbed_torrents::import_mode(&state.db, grab.id)
                            .await
                            .as_deref()
                            == Some("move");
                    if let Some(stamped) = stamped {
                        let safe = sources_to_unlink(&state, stamped, &library).await;
                        let removed = remove_stamped_source_paths(&state.db, &safe).await;
                        if !removed.is_empty() {
                            logger::info(
                                &state.db,
                                LogCategory::PostProcess,
                                &format!(
                                    "Removed {} source file(s) for episode {} via import-time stamps",
                                    removed.len(),
                                    episode_number
                                ),
                                &removed
                                    .iter()
                                    .map(|p| p.display().to_string())
                                    .collect::<Vec<_>>()
                                    .join(", "),
                            )
                            .await;
                        }
                    } else if let Some(ino) = media_inode
                        && client.protocol() == "usenet"
                        && !gone_from_client
                    {
                        // Ask the client for the live content path: an old
                        // stamped `client_content_path` can predate SAB's
                        // `canonical_job_path` narrowing and be the complete
                        // root, while `list_scoped` gives the job folder.
                        let live_path = match client.list_scoped().await {
                            Ok(items) => items
                                .into_iter()
                                .find(|i| i.hash == grab.hash)
                                .map(|i| i.content_path),
                            Err(_) => None,
                        };
                        let stamped_path =
                            grabbed_torrents::get_client_content_path(&state.db, grab.id).await;
                        let content_path = live_path
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(stamped_path);
                        if !content_path.trim().is_empty() {
                            let download_path = download_clients::get_by_id(&state.db, client_id)
                                .await
                                .ok()
                                .flatten()
                                .map(|row| row.download_path)
                                .unwrap_or_default();
                            let candidate =
                                client_paths::resolve(&content_path, "", &download_path, true)
                                    .await
                                    .apply(&content_path);
                            let removed =
                                remove_hardlinks_with_inode(std::path::Path::new(&candidate), ino)
                                    .await;
                            if !removed.is_empty() {
                                logger::info(
                                    &state.db,
                                    LogCategory::PostProcess,
                                    &format!(
                                        "Removed {} source hardlink(s) for episode {} via inode match in '{}'",
                                        removed.len(),
                                        episode_number,
                                        candidate
                                    ),
                                    &removed
                                        .iter()
                                        .map(|p| p.display().to_string())
                                        .collect::<Vec<_>>()
                                        .join(", "),
                                )
                                .await;
                            } else {
                                logger::warn(
                                    &state.db,
                                    LogCategory::PostProcess,
                                    &format!(
                                        "No source files matched inode for episode {} under '{}'",
                                        episode_number, candidate
                                    ),
                                    &format!("dev={} inode={} hash={}", ino.0, ino.1, grab.hash),
                                )
                                .await;
                            }
                        }
                    }

                    // Mark removed whatever the client answered: the user
                    // asked, the file is gone and the cleanup ran. SAB
                    // errors on housekeeping (an nzo_id its retention
                    // already purged), and gating on it left the row
                    // `imported` for a deleted file.
                    match delete_result {
                        Ok(true) => {
                            qbit_removed.push(grab.torrent_name.clone());
                        }
                        Ok(false) if left_client => {}
                        Ok(false) => {
                            logger::info(
                                &state.db,
                                LogCategory::DownloadClient,
                                &format!(
                                    "Leaving torrent {} alone: the client does not list it under Ryokan's category",
                                    grab.torrent_name
                                ),
                                &grab.hash,
                            )
                            .await;
                        }
                        Err(e) => {
                            logger::warn(
                                &state.db,
                                LogCategory::DownloadClient,
                                &format!(
                                    "Download client delete returned an error for episode {} torrent '{}' — proceeding with grab cleanup anyway",
                                    episode_number, grab.torrent_name
                                ),
                                &e,
                            )
                            .await;
                            torrent_errors.push(e);
                        }
                    }
                    let _ = grabbed_torrents::mark_removed(&state.db, grab.id).await;
                }
            }

            logger::info(
                &state.db,
                LogCategory::Library,
                &format!("Deleted episode {} file: {}", episode_number, file.filename),
                &format!(
                    "series_id={}, path={}, qbit_removed={}",
                    tracked.id,
                    full_path_canon.display(),
                    qbit_removed.len()
                ),
            )
            .await;

            if is_htmx {
                // The toast's title already names the episode, so the body
                // says what's actionable.
                let mut msg = if recycle_entry_id.is_some() {
                    "Restorable from the Recycle Bin until it is purged.".to_string()
                } else if held.len() > 1 {
                    format!(
                        "Episodes {}-{} removed from disk.",
                        file.episode_number, file.episode_last
                    )
                } else {
                    format!("Episode {} file removed.", episode_number)
                };
                if !qbit_removed.is_empty() {
                    msg.push_str(&format!(
                        " {} torrent(s) removed from client.",
                        qbit_removed.len()
                    ));
                }
                if let Some(why) = torrent_errors.first() {
                    let more = match torrent_errors.len() - 1 {
                        0 => String::new(),
                        n => format!(" (and {n} more)"),
                    };
                    msg.push_str(&format!(
                        " A download could not be removed from the download client: {}{more}.",
                        why.trim_end_matches('.')
                    ));
                }
                episode_delete_trigger(
                    axum::http::StatusCode::OK,
                    episode_number,
                    &held,
                    true,
                    &msg,
                    recycle_entry_id.as_deref(),
                    !torrent_errors.is_empty(),
                )
            } else {
                (
                    axum::http::StatusCode::OK,
                    Json(serde_json::json!({
                        "ok": true,
                        "deleted": file.filename,
                        "episode_numbers": held,
                        "qbit_removed": qbit_removed,
                        "torrent_errors": torrent_errors,
                        "recycle_entry_id": recycle_entry_id,
                    })),
                )
                    .into_response()
            }
        }
    }
}

/// The HTMX response for `delete_episode_file`: an empty body (so the
/// modal footer doesn't reflow) and an `HX-Trigger` JSON payload, read by
/// the `ryokan-episode-deleted` listener in
/// `static/js/series_episode_modal.js` for the row update and the toast.
///
/// The payload goes through `responses::hx_trigger_value`, which escapes it
/// to ASCII: headers have no charset, so a raw non-ASCII byte arrives as
/// Latin-1, garbling the toast or breaking htmx's JSON parse so the event
/// never fires. Torrent names are not echoed; the count is enough.
/// `recycle_entry_id` (8 hex) lets the toast offer Undo. `episode_numbers`
/// is every episode the file held, or the requested one on an error.
/// `download_left` is set when a download of the file is still in its
/// client, which `message` then says.
fn episode_delete_trigger(
    status: axum::http::StatusCode,
    episode_number: i32,
    episode_numbers: &[i32],
    ok: bool,
    message: &str,
    recycle_entry_id: Option<&str>,
    download_left: bool,
) -> Response {
    let payload = serde_json::json!({
        "ryokan-episode-deleted": {
            "ok": ok,
            "episode_number": episode_number,
            "episode_numbers": episode_numbers,
            "message": crate::handlers::responses::trigger_message(message),
            "recycle_entry_id": recycle_entry_id,
            "download_left": download_left,
        }
    });
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = status;
    // Never a bare event name as a fallback: the listener would get a
    // string `event.detail` and report "Unknown error". The escaped
    // payload is a valid header value whatever the message holds.
    resp.headers_mut().insert(
        "HX-Trigger",
        crate::handlers::responses::hx_trigger_value(&payload),
    );
    resp
}

/// What `cancel-pending` is asked to do beyond cancelling.
#[derive(Debug, Default, serde::Deserialize)]
pub struct CancelPendingQuery {
    /// Answer with what a cancel would remove, and remove nothing.
    #[serde(default)]
    pub preview: bool,
    /// The caller has been told the download holds more than this
    /// episode and wants all of it removed.
    #[serde(default)]
    pub whole_download: bool,
}

/// Cancels the downloads under way for an episode: each is removed from its
/// client with its data and marked `removed`, and its rows are undone
/// (`episode_tags::clear_grab_rows_for_removal`), so the episode goes back
/// to its file's tag, or to missing.
///
/// Only `pending` grabs. An imported download of the episode (the library
/// file still seeding, a pack with files yet to import) is never touched,
/// even though every upgrade in flight makes the tag read `grabbed`.
///
/// A pack is removed whole or not at all. A download holding more than
/// this episode is refused with 409 and the list of what it holds, until
/// `whole_download` says the caller has seen it; then every episode's rows
/// are cleared. Deselecting one file isn't an option: SABnzbd can't, the
/// other clients have no file list before the metadata, and the episode
/// would have to be mapped to a file as the import will.
#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/cancel-pending/{episode_number}",
    tag = "Library",
    summary = "Cancel pending episode grab",
    description = "Remove the episode's downloads in flight from their client, mark the grabs removed, and undo the rows they wrote. Does not search again. A download that holds more than this episode is refused with 409 unless `whole_download` is set. With `preview`, answers what would be removed and changes nothing.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number"),
        ("preview" = Option<bool>, Query, description = "Only report what a cancel would remove"),
        ("whole_download" = Option<bool>, Query, description = "Remove a download that holds other episodes too"),
    ),
    responses(
        (status = 200, description = "Pending grab canceled", body = serde_json::Value),
        (status = 400, description = "Series not in library"),
        (status = 404, description = "No pending grab found for this episode"),
        (status = 409, description = "The download holds more than this episode"),
    ),
)]
pub async fn cancel_pending_episode(
    State(state): State<AppState>,
    Path((request_id, episode_number)): Path<(i64, i32)>,
    axum::extract::Query(query): axum::extract::Query<CancelPendingQuery>,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    let json_err = |status: axum::http::StatusCode, msg: &str| {
        (
            status,
            Json(serde_json::json!({"ok": false, "message": msg})),
        )
    };

    let tracked = match resolve_tracked_series(&state.db, request_id).await {
        Ok(Some(t)) => t,
        Ok(None) => return json_err(axum::http::StatusCode::BAD_REQUEST, "Series not in library"),
        Err(e) => {
            return json_err(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                &e.to_string(),
            );
        }
    };

    let pending =
        match grabbed_torrents::find_pending_for_episode(&state.db, tracked.id, episode_number)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                return json_err(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    &e.to_string(),
                );
            }
        };

    if pending.is_empty() {
        // Nothing is downloading, so a `grabbed` tag is drift and only the
        // tag is put right: `completed` when its release was imported,
        // otherwise that release's rows for this episode are undone.
        let stuck = tag_row(&state.db, tracked.id, episode_number)
            .await
            .filter(|(tag_state, _)| tag_state == "grabbed");
        let Some((_, release_title)) = stuck else {
            return json_err(
                axum::http::StatusCode::NOT_FOUND,
                "No pending grab found for this episode",
            );
        };
        if query.preview {
            return (
                axum::http::StatusCode::OK,
                Json(serde_json::json!({
                    "ok": true,
                    "preview": true,
                    "downloads": 0,
                    "whole_download_needed": false,
                    "episodes": Vec::<String>::new(),
                    "other_series": Vec::<serde_json::Value>::new(),
                })),
            );
        }
        let landed =
            grabbed_torrents::find_imported_for_episode(&state.db, tracked.id, episode_number)
                .await
                .unwrap_or_default()
                .iter()
                .any(|g| g.torrent_name == release_title);
        if landed {
            let _ = episode_tags::mark_completed(&state.db, tracked.id, &[episode_number]).await;
        } else {
            let _ = episode_tags::clear_grab_rows_for_removal(
                &state.db,
                tracked.id,
                &release_title,
                Some(&[episode_number]),
            )
            .await;
        }
        return (
            axum::http::StatusCode::OK,
            Json(serde_json::json!({
                "ok": true,
                "cancelled": 0,
                "torrent_failures": Vec::<String>::new(),
                "note": "Nothing was downloading. The episode's state was corrected.",
            })),
        );
    }

    // What these downloads hold, by series: the grab's own episodes and a
    // pack's routes to sibling series.
    let grab_ids: Vec<i64> = pending.iter().map(|g| g.id).collect();
    let routes = grabbed_torrents::get_series_routes_for_grabs(&state.db, &grab_ids)
        .await
        .unwrap_or_default();
    let series_of = |grab: &grabbed_torrents::GrabbedTorrent| -> Vec<(i64, Vec<i32>)> {
        let mut held = vec![(grab.series_id, grab.episode_numbers.clone())];
        for route in routes.get(&grab.id).into_iter().flatten() {
            held.push((route.series_id, route.episode_numbers.clone()));
        }
        held
    };
    let mut holds: std::collections::BTreeMap<i64, std::collections::BTreeSet<i32>> =
        std::collections::BTreeMap::new();
    for grab in &pending {
        for (series_id, episodes) in series_of(grab) {
            holds.entry(series_id).or_default().extend(episodes);
        }
    }
    let here: Vec<i32> = holds
        .remove(&tracked.id)
        .map(|eps| eps.into_iter().collect())
        .unwrap_or_default();
    let mut other_series: Vec<serde_json::Value> = Vec::new();
    for (series_id, episodes) in &holds {
        if episodes.is_empty() {
            continue;
        }
        let title = crate::models::series::get_by_id(&state.db, *series_id)
            .await
            .ok()
            .flatten()
            .map(|s| s.title)
            .unwrap_or_default();
        let episodes: Vec<i32> = episodes.iter().copied().collect();
        other_series.push(serde_json::json!({
            "title": title,
            "episodes": grabbed_torrents::episode_run_labels(&episodes),
        }));
    }
    let whole_download_needed =
        here.iter().any(|ep| *ep != episode_number) || !other_series.is_empty();
    let holds_json = serde_json::json!({
        "downloads": pending.len(),
        "whole_download_needed": whole_download_needed,
        "episodes": grabbed_torrents::episode_run_labels(&here),
        "other_series": other_series,
    });
    if query.preview || (whole_download_needed && !query.whole_download) {
        let mut body = holds_json;
        body["ok"] = serde_json::json!(query.preview);
        if query.preview {
            body["preview"] = serde_json::json!(true);
            return (axum::http::StatusCode::OK, Json(body));
        }
        body["message"] = serde_json::json!(
            "This download holds more than this episode. Cancel the whole download to remove it."
        );
        return (axum::http::StatusCode::CONFLICT, Json(body));
    }

    tracing::debug!(
        target: "ryokan::library",
        series_id = tracked.id,
        episode = episode_number,
        grab_ids = ?grab_ids,
        grab_names = ?pending.iter().map(|g| g.torrent_name.clone()).collect::<Vec<_>>(),
        "cancel_pending_episode: matching grabs"
    );

    let mut removed_count = 0;
    let mut being_imported = false;
    let mut torrent_failures: Vec<String> = Vec::new();
    let mut files_left: Vec<String> = Vec::new();
    let mut files_not_found: Vec<String> = Vec::new();
    for grab in &pending {
        // The row first, and only while still `pending`: one imported
        // since the lookup is not this handler's to delete. Nor is one
        // the import is filing now (`end_unless_filing`): marked removed
        // under it, the release would replace the file on disk anyway.
        use grabbed_torrents::{Ended, Ending};
        match grabbed_torrents::end_unless_filing(&state.db, grab.id, Ending::Removed).await {
            Ok(Ended::Yes) => removed_count += 1,
            Ok(Ended::NotPending) => continue,
            Ok(Ended::BeingImported) => {
                being_imported = true;
                continue;
            }
            Err(e) => {
                logger::warn(
                    &state.db,
                    LogCategory::Library,
                    &format!(
                        "Failed to mark grab {} as removed during cancel for S?E{:02}",
                        grab.id, episode_number
                    ),
                    &e.to_string(),
                )
                .await;
                continue;
            }
        }
        // Report a removal only when a client was asked for this very
        // download and took the delete. A hashless grab or a switched-off
        // client otherwise reads as removed while it keeps downloading.
        let removed = match download_to_remove(&state, grab).await {
            Ok((client_id, client, hash)) => {
                delete_with_files(&state, client_id, &client, &hash).await
            }
            Err(why) => Err(why),
        };
        match &removed {
            Ok(Some(FilesLeft::At(path))) => files_left.push(path.display().to_string()),
            Ok(Some(FilesLeft::NotFoundAt(path))) => {
                files_not_found.push(path.display().to_string());
            }
            _ => {}
        }
        if let Err(e) = removed {
            torrent_failures.push(format!("{}: {}", grab.torrent_name, e));
            logger::warn(
                &state.db,
                LogCategory::DownloadClient,
                &format!(
                    "Failed to remove pending torrent for S?E{:02} cancel: '{}'",
                    episode_number, grab.torrent_name
                ),
                &e,
            )
            .await;
        }
        let _ = episode_tags::end_rows_of_grab(
            &state.db,
            grab.id,
            grab.series_id,
            &grab.torrent_name,
            episode_tags::GrabEnd::Removed,
        )
        .await;
    }

    logger::info(
        &state.db,
        LogCategory::Library,
        &format!("Canceled pending grab for episode {}", episode_number),
        &format!(
            "series_id={}, cancelled={}, qbit_failures={}",
            tracked.id,
            removed_count,
            torrent_failures.len()
        ),
    )
    .await;

    let mut body = serde_json::json!({
        "ok": true,
        "cancelled": removed_count,
        "torrent_failures": torrent_failures,
        "files_left": files_left,
        "files_not_found": files_not_found,
    });
    if being_imported && removed_count == 0 {
        body["note"] = serde_json::json!("The download has finished and is being imported.");
    }
    (axum::http::StatusCode::OK, Json(body))
}

/// The download a cancelled grab is, and the client holding it. `Err` means
/// no client was asked, and the download, if any, is still there.
///
/// * A torrent the client has filed outside Ryokan's category or label is an
///   `Err` too: it may be somebody else's by now. A usenet job is always
///   Ryokan's own, by its id.
/// * The client is the one the grab was sent to. A switched-off one still
///   holds the download, so no other is asked in its place (the torrent
///   default answers a delete of an unknown hash with success). For a grab
///   with no client, or whose client row is gone, it is the one that has
///   the download (`AppState::client_to_delete_from`).
/// * A hashless grab is found as post-processing finds it
///   (`post_processing::hashless_download`): the one download of its name
///   that is no other grab's, or the one its magnet names. Two candidates,
///   or none, is an `Err`.
async fn download_to_remove(
    state: &AppState,
    grab: &grabbed_torrents::GrabbedTorrent,
) -> Result<
    (
        i64,
        std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
        String,
    ),
    String,
> {
    const NO_CLIENT: &str = "no download client is set up to ask";
    const NO_ANSWER: &str = "its download client did not answer";
    if !grab.hash.is_empty() {
        use crate::services::download_client::LeftThere;
        let (client_id, client) =
            state
                .client_to_delete_from(grab)
                .await
                .map_err(|left| match left {
                    LeftThere::NoClient(why) => why,
                    LeftThere::NoAnswer(_) => NO_ANSWER.to_string(),
                    LeftThere::FiledElsewhere => format!("{left} there, so it was left alone"),
                })?;
        return Ok((client_id, client, grab.hash.clone()));
    }
    let pool = state.download_clients.read().await.clone();
    let its_client = match grab.download_client_id {
        Some(id) => match pool.clients.get(&id) {
            Some(client) => Some((id, client.clone())),
            None => match crate::models::download_clients::get_by_id(&state.db, id).await {
                Ok(None) => None,
                _ => return Err("its download client is turned off".to_string()),
            },
        },
        None => None,
    };
    let candidates: Vec<(
        i64,
        std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
    )> = match its_client {
        Some(client) => vec![client],
        None => pool
            .clients
            .iter()
            .map(|(id, client)| (*id, client.clone()))
            .collect(),
    };
    if candidates.is_empty() {
        return Err(NO_CLIENT.to_string());
    }
    let mut listed: Vec<(usize, crate::services::download_client::DownloadItem)> = Vec::new();
    for (at, (_, client)) in candidates.iter().enumerate() {
        let items = tokio::time::timeout(
            crate::handlers::downloads::QUEUE_LIST_TIMEOUT,
            client.list_scoped(),
        )
        .await
        .map_err(|_| NO_ANSWER)?
        .map_err(|_| NO_ANSWER)?;
        listed.extend(items.into_iter().map(|item| (at, item)));
    }
    let items: Vec<&crate::services::download_client::DownloadItem> =
        listed.iter().map(|(_, item)| item).collect();
    let found = crate::services::post_processing::hashless_download(&state.db, grab, &items)
        .await
        .ok_or("Ryokan cannot tell which download in the client it is")?;
    let at = listed
        .iter()
        .find(|(_, item)| std::ptr::eq(item, found))
        .map(|(at, _)| *at)
        .ok_or(NO_CLIENT)?;
    let (client_id, client) = candidates[at].clone();
    Ok((client_id, client, found.hash.clone()))
}

/// Get grab history for a specific episode.
#[utoipa::path(
    get,
    path = "/api/series/{anilist_id}/grab-history/{episode_number}",
    tag = "Library",
    summary = "Get episode grab history",
    description = "Returns the grab history for a specific episode, including quality tags and release info.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number"),
    ),
    responses(
        (status = 200, description = "Grab history entries", body = Vec<episode_tags::GrabHistoryEntry>),
        (status = 400, description = "Series not in library"),
    ),
)]
pub async fn get_episode_grab_history(
    State(state): State<AppState>,
    Path((request_id, episode_number)): Path<(i64, i32)>,
) -> Result<Json<Vec<episode_tags::GrabHistoryEntry>>, (axum::http::StatusCode, String)> {
    let series_id = resolve_tracked_series(&state.db, request_id)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "Series not in library".to_string(),
        ))?
        .id;

    let history = episode_tags::get_grab_history(&state.db, series_id, episode_number)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(history))
}

/// Mark a grab as failed and re-trigger auto-search for the episode.
#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/mark-failed/{episode_number}",
    tag = "Library",
    summary = "Mark episode grab as failed",
    description = "Give up on a grab that is still under way and search for another release. The grab is not imported when it finishes. Its download stays in the client, and no other download is touched. With `blocklist`, the release stays on the blocklist afterwards.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number"),
    ),
    request_body = MarkEpisodeFailedForm,
    responses(
        (status = 200, description = "Re-search report", body = auto_search::AutoSearchReport),
        (status = 400, description = "Series not in library, or the grab is another episode's"),
        (status = 409, description = "The grab is no longer under way"),
    ),
)]
pub async fn mark_episode_failed(
    State(state): State<AppState>,
    Path((request_id, episode_number)): Path<(i64, i32)>,
    Json(form): Json<MarkEpisodeFailedForm>,
) -> Result<Json<auto_search::AutoSearchReport>, (axum::http::StatusCode, String)> {
    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let row = tracked_row.ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Series not in library".to_string(),
    ))?;

    let failed = fail_chosen_grab(&state, row.id, episode_number, form.history_id).await?;

    let target = auto_search::SearchTarget::for_episode(&detail, episode_number);
    let state_clone = state.clone();
    let blocklist = form.blocklist;
    // The search and what follows run in their own task: a request dropped
    // mid-search must still take an unticked release off the blocklist.
    let handle = tokio::spawn(async move {
        let report = run_replacement_search(
            &state_clone,
            &row,
            vec![target],
            crate::services::nyaa::Asked::by_person(),
        )
        .await;
        settle_failed_grab(&state_clone.db, &failed, blocklist).await;
        report
    });
    let report = handle.await.map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Search task failed: {}", e),
        )
    })??;

    Ok(Json(report))
}

/// The grab Mark failed gave up on.
pub(super) struct FailedGrab {
    /// Its `pending` rows, now `failed`: blocklisted while the search for
    /// another release runs.
    pub grab_ids: Vec<i64>,
}

/// Mark failed, the part before the search: gives up on the grab whose
/// history row was chosen, and on nothing else.
///
/// * The row must be this episode's and still `grabbed` (409 otherwise):
///   a dialog left open keeps the button after the import.
/// * The release's `pending` grab becomes `failed`, ticked box or not.
///   Left `pending` it would be imported when it finished, and the search
///   could pick the same release again. After the search an unticked box
///   lets it go ([`settle_failed_grab`]).
/// * Every row the release wrote fails, for each series it feeds
///   (`episode_tags::end_rows_of_grab`): a pack is given up on whole. An
///   episode with a file gets that file's tag back.
/// * No download is removed, the chosen one included, as the dialog says.
async fn fail_chosen_grab(
    state: &AppState,
    series_id: i64,
    episode_number: i32,
    history_id: i64,
) -> Result<FailedGrab, (axum::http::StatusCode, String)> {
    let internal = |e: sqlx::Error| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let (row_series, row_episode, release_title, row_state) =
        episode_tags::history_row(&state.db, history_id)
            .await
            .map_err(internal)?
            .ok_or((
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                format!("No grab history entry {history_id}"),
            ))?;
    if row_series != series_id || row_episode != episode_number {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "That grab is not this episode's.".to_string(),
        ));
    }
    if row_state != "grabbed" {
        return Err((
            axum::http::StatusCode::CONFLICT,
            "That grab is no longer under way.".to_string(),
        ));
    }

    let chosen: Vec<grabbed_torrents::GrabbedTorrent> =
        grabbed_torrents::find_pending_for_episode(&state.db, series_id, episode_number)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|g| g.torrent_name == release_title)
            .collect();

    let mut grab_ids = Vec::new();
    for grab in &chosen {
        // Not a grab the import is filing now: failed under it, its file
        // would land anyway.
        use grabbed_torrents::{Ended, Ending};
        match grabbed_torrents::end_unless_filing(&state.db, grab.id, Ending::Failed)
            .await
            .map_err(internal)?
        {
            Ended::Yes => grab_ids.push(grab.id),
            Ended::NotPending => {}
            Ended::BeingImported => {
                return Err((
                    axum::http::StatusCode::CONFLICT,
                    "That download has finished and is being imported.".to_string(),
                ));
            }
        }
    }
    episode_tags::mark_grab_failed(&state.db, history_id)
        .await
        .map_err(internal)?;
    // This series' rows, whether or not a grab is still behind them,
    // then those of every series each grab fed.
    episode_tags::mark_grab_failed_for_release(&state.db, series_id, &release_title)
        .await
        .map_err(internal)?;
    for grab in &chosen {
        episode_tags::end_rows_of_grab(
            &state.db,
            grab.id,
            grab.series_id,
            &release_title,
            episode_tags::GrabEnd::Failed,
        )
        .await
        .map_err(internal)?;
    }
    Ok(FailedGrab { grab_ids })
}

/// Mark failed, the part after the search: an unticked blocklist box takes
/// the grab off the blocklist as `removed`, so it is still not imported.
async fn settle_failed_grab(db: &sqlx::SqlitePool, failed: &FailedGrab, blocklist: bool) {
    if blocklist {
        return;
    }
    for id in &failed.grab_ids {
        let _ = grabbed_torrents::release_failed_to_removed(db, *id).await;
    }
}

/// The client's view of every episode of a series that still has an item
/// in a client: downloads in flight, and imported episodes still seeding
/// or paused.
#[utoipa::path(
    get,
    path = "/api/series/{anilist_id}/download-progress",
    tag = "Library",
    summary = "Episode download progress",
    description = "Returns the download client's state for every episode of a series that still has an item in a client: downloads in flight, and imported episodes whose torrent is still seeding or paused (`imported: true`).",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
    ),
    responses(
        (status = 200, description = "Download progress per episode", body = Vec<EpisodeProgress>),
        (status = 400, description = "Series not in library"),
    ),
)]
pub async fn episode_download_progress(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
) -> Result<Json<Vec<EpisodeProgress>>, (axum::http::StatusCode, String)> {
    download_progress_within(
        state,
        request_id,
        crate::handlers::downloads::QUEUE_LIST_TIMEOUT,
    )
    .await
}

async fn download_progress_within(
    state: AppState,
    request_id: i64,
    client_limit: std::time::Duration,
) -> Result<Json<Vec<EpisodeProgress>>, (axum::http::StatusCode, String)> {
    let tracked = resolve_tracked_series(&state.db, request_id)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "Series not in library".to_string(),
        ))?;

    let mut pending = crate::models::grabbed_torrents::get_all_pending(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Imported grabs whose item hasn't been seen leaving the client: the
    // page shows "seeding" or "paused" beside the quality tag.
    let mut seeding = crate::models::grabbed_torrents::list_imported_in_client(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if pending.is_empty() && seeding.is_empty() {
        return Ok(Json(Vec::new()));
    }

    let grab_ids: Vec<i64> = pending.iter().chain(seeding.iter()).map(|g| g.id).collect();
    let routes_by_grab =
        crate::models::grabbed_torrents::get_series_routes_for_grabs(&state.db, &grab_ids)
            .await
            .unwrap_or_default();

    // A grab's episodes on this series: its routes when auto-expand wrote
    // any (a pack can span series), else its own list when it belongs here.
    let episodes_for = |grab: &crate::models::grabbed_torrents::GrabbedTorrent| -> Vec<i32> {
        match routes_by_grab.get(&grab.id) {
            Some(routes) if !routes.is_empty() => routes
                .iter()
                .filter(|r| r.series_id == tracked.id)
                .flat_map(|r| r.episode_numbers.iter().copied())
                .collect(),
            _ if grab.series_id == tracked.id => grab.episode_numbers.clone(),
            _ => Vec::new(),
        }
    };

    // Drop other series' grabs before listing any client: the page polls
    // this on every view, and listing five clients for nothing took 100 ms.
    pending.retain(|g| !episodes_for(g).is_empty());
    seeding.retain(|g| !episodes_for(g).is_empty());
    if pending.is_empty() && seeding.is_empty() {
        return Ok(Json(Vec::new()));
    }

    // List the clients these grabs were sent to, at once, and merge. A
    // grab with no stamped client, or whose client row is gone, could be in
    // any of its kind, so then every client is listed. Infohashes (40 hex)
    // and SAB's ids (`SABnzbd_nzo_*`, a UUID) never collide in the merge.
    let pool = state.download_clients.read().await.clone();
    if pool.clients.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let any_unresolved = pending.iter().chain(seeding.iter()).any(|g| {
        !g.download_client_id
            .is_some_and(|id| pool.clients.contains_key(&id))
    });
    let to_list: Vec<(
        i64,
        &std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
    )> = if any_unresolved {
        pool.clients.iter().map(|(id, c)| (*id, c)).collect()
    } else {
        let ids: HashSet<i64> = pending
            .iter()
            .chain(seeding.iter())
            .filter_map(|g| g.download_client_id)
            .collect();
        pool.clients
            .iter()
            .filter(|(id, _)| ids.contains(id))
            .map(|(id, c)| (*id, c))
            .collect()
    };
    // A client that doesn't answer within `client_limit` is a failed
    // listing, so its grabs are not reconciled.
    let listed_at = std::time::Instant::now();
    let listings =
        futures_util::future::join_all(to_list.into_iter().map(|(id, client)| async move {
            let listing = tokio::time::timeout(client_limit, client.list_scoped())
                .await
                .unwrap_or_else(|_| Err("no answer in time".to_string()));
            (id, listing)
        }))
        .await;
    let listed_at_unix = crate::services::datetime::now_unix();
    let mut all_torrents: Vec<crate::services::download_client::DownloadItem> = Vec::new();
    let mut failed_clients: HashSet<i64> = HashSet::new();
    for (client_id, listing) in listings {
        match listing {
            Ok(t) => all_torrents.extend(t),
            Err(err) => {
                // One unreachable client mustn't blank the others' grabs.
                failed_clients.insert(client_id);
                tracing::debug!(
                    "episode-progress poll: list_scoped failed for client #{}: {}",
                    client_id,
                    err
                );
            }
        }
    }
    let by_hash: HashMap<String, &crate::services::download_client::DownloadItem> = all_torrents
        .iter()
        .map(|t| (t.hash.to_lowercase(), t))
        .collect();

    let mut results = Vec::new();

    // Imported rows first, so a newer pending grab of the same episode (an
    // upgrade) wins when the poller keys the list by episode. An item gone
    // from every client is skipped; the finished-seed sweep stamps
    // `client_removed_at`.
    for grab in &seeding {
        let ep_nums = episodes_for(grab);
        if ep_nums.is_empty() {
            continue;
        }
        let Some(t) = by_hash.get(&grab.hash.to_lowercase()).copied() else {
            continue;
        };
        for ep in ep_nums {
            results.push(EpisodeProgress {
                episode: ep,
                progress: t.progress,
                speed: t.dlspeed,
                state: t.state.clone(),
                state_kind: t.state_kind,
                hash: t.hash.to_lowercase(),
                imported: true,
                seeding_done: t.seeding_done,
            });
        }
    }

    for grab in &pending {
        let ep_nums = episodes_for(grab);
        if ep_nums.is_empty() {
            continue;
        }

        // A hashless grab (an indexer `.torrent` link with no hash, a usenet
        // job whose id never came back) is looked for by name, as
        // post-processing does.
        let torrent = if !grab.hash.is_empty() {
            by_hash.get(&grab.hash.to_lowercase()).copied()
        } else {
            all_torrents
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(&grab.torrent_name))
        };

        use crate::services::post_processing::unlabeled::{self, Missing};
        let filed_elsewhere;
        let t = if let Some(t) = torrent {
            unlabeled::listed(&state.db, grab, listed_at).await;
            t
        } else {
            // Not found by name is not this poll's to judge: the client
            // names a torrent from its metadata, not the indexer's title.
            if grab.hash.is_empty() {
                continue;
            }
            // Missing means removed only when the listing it would be in
            // came back: a failed `list_scoped` (a client restarting) would
            // mark every grab on it removed, and they'd never be imported.
            // A grab whose client row is gone, or with no stamp, waits until
            // every client that could hold it has answered, and there is
            // one: a usenet client's list says nothing about a torrent. One
            // stamped for a client that is only switched off is never
            // judged: nobody listed that client, and post-processing keeps
            // the grab for when it is back.
            let holders = match grab.download_client_id {
                Some(id) if pool.clients.contains_key(&id) => vec![id],
                Some(id)
                    if !matches!(
                        crate::models::download_clients::get_by_id(&state.db, id).await,
                        Ok(None)
                    ) =>
                {
                    Vec::new()
                }
                _ => pool.could_hold(&grab.hash),
            };
            let listing_came_back =
                !holders.is_empty() && holders.iter().all(|id| !failed_clients.contains(id));
            // Under a new id, the next poll finds it by that.
            if listing_came_back
                && crate::services::post_processing::retried::follow(&state.db, grab, &all_torrents)
                    .await
            {
                continue;
            }
            if !listing_came_back
                || !crate::services::post_processing::grab_is_stale(&grab.grabbed_at, 30)
            {
                continue;
            }
            let holders: Vec<_> = holders
                .into_iter()
                .filter_map(|id| Some((id, pool.clients.get(&id)?.clone())))
                .collect();
            match unlabeled::ask(&state.db, &holders, grab).await {
                Missing::Elsewhere(_, item) => {
                    filed_elsewhere = *item;
                    &filed_elsewhere
                }
                Missing::Wait => continue,
                Missing::Gone => {
                    end_removed_in_client(&state, &pool, grab, listed_at_unix).await;
                    continue;
                }
            }
        };

        // An import pass busy with a long copy may not see the job before
        // it is retried.
        crate::services::post_processing::retried::remember(&state.db, grab, t).await;
        let _ = grabbed_torrents::set_whole_by(&state.db, grab.id, t.secs_left()).await;
        for ep in ep_nums {
            results.push(EpisodeProgress {
                episode: ep,
                progress: t.progress,
                speed: t.dlspeed,
                state: t.state.clone(),
                state_kind: t.state_kind,
                hash: t.hash.to_lowercase(),
                imported: false,
                seeding_done: t.seeding_done,
            });
        }
    }

    Ok(Json(results))
}

/// End a grab whose client says it no longer has the download. Only a
/// still-pending one: post-processing may have imported it since the poll
/// read it, and `removed` over `imported` would take the episode's tags.
async fn end_removed_in_client(
    state: &AppState,
    pool: &crate::DownloadClientPool,
    grab: &grabbed_torrents::GrabbedTorrent,
    listed_at: i64,
) {
    if grabbed_torrents::may_get_its_client_back(&state.db, grab.id).await
        || !grabbed_torrents::end_if_gone(&state.db, grab)
            .await
            .unwrap_or(false)
    {
        return;
    }
    // Only the rows this grab wrote, for each series it feeds.
    let _ = episode_tags::end_rows_of_grab(
        &state.db,
        grab.id,
        grab.series_id,
        &grab.torrent_name,
        episode_tags::GrabEnd::Removed,
    )
    .await;
    // Last: the page can be left while the client answers, which ends this
    // request where it stands.
    let client = grab.download_client_id.and_then(|id| pool.clients.get(&id));
    let warning = match client {
        Some(client) => {
            crate::services::post_processing::why_gone(&state.db, &**client, grab.id, listed_at)
                .await
                .unwrap_or_default()
        }
        None => String::new(),
    };
    logger::info(
        &state.db,
        LogCategory::DownloadClient,
        &format!(
            "Torrent removed in download client — reconciling '{}'",
            grab.torrent_name
        ),
        format!(
            "series_id={} grab_id={} hash={} {warning}",
            grab.series_id, grab.id, grab.hash
        )
        .trim_end(),
    )
    .await;
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct EpisodeProgress {
    pub episode: i32,
    pub progress: f64,
    pub speed: i64,
    /// Client-native state string (qBit `stalledUP`, Deluge `Seeding`,
    /// Transmission's numeric code, rtorrent computed). For debugging; UI
    /// code uses `state_kind`.
    pub state: String,
    /// Normalized state ([`DownloadItemState`]).
    pub state_kind: crate::services::download_client::DownloadItemState,
    /// The item's hash (lowercase), so the episode modal can match a
    /// grab-history row to it.
    #[serde(default)]
    pub hash: String,
    /// The file is in the library and this row is what the client still
    /// holds (seeding, stopped at a limit, paused). `false` for a download
    /// in flight, where `progress` is the bar.
    #[serde(default)]
    pub imported: bool,
    /// The client stopped the item because its seeding rules are met (see
    /// [`DownloadItem::seeding_done`](crate::services::download_client::DownloadItem::seeding_done)).
    #[serde(default)]
    pub seeding_done: bool,
}

/// The current episode list for a series. The page's progress poller
/// fetches it when a download leaves the progress response (imported) and
/// patches the row in place.
#[utoipa::path(
    get,
    path = "/api/series/{anilist_id}/episodes",
    tag = "Library",
    summary = "Episode state snapshot",
    description = "Returns the current list of episodes for a series, reflecting on-disk state.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
    ),
    responses(
        (status = 200, description = "Episode state", body = Vec<Episode>),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn series_episodes_json(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
) -> Result<Json<Vec<Episode>>, (axum::http::StatusCode, String)> {
    // One config read for the resolver's MAL switch and the episode
    // list's media root and Kitsu switch.
    let cfg = config::get_config(&state.db).await.ok().flatten();
    let force_mal_fallback = cfg.as_ref().map(|c| c.force_mal_fallback).unwrap_or(false);
    let (db_series, _, detail, _) =
        resolve_series_context_with(&state.db, request_id, false, force_mal_fallback)
            .await
            .map_err(|e| (resolve_error_status(&e), e))?;

    let db_id = db_series.as_ref().map(|s| s.id);
    let folder_name = db_series
        .as_ref()
        .map(|s| s.folder_name.clone())
        .unwrap_or_default();

    let media_root = cfg
        .as_ref()
        .map(|c| c.media_root.clone())
        .unwrap_or_default();
    let force_kitsu_fallback = cfg
        .as_ref()
        .map(|c| c.force_kitsu_fallback)
        .unwrap_or(false);

    let (episodes, _, _, _, _) = build_episodes(
        &state.db,
        &detail,
        db_id,
        &folder_name,
        &media_root,
        force_kitsu_fallback,
    )
    .await;

    Ok(Json(episodes))
}

#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod tests;
