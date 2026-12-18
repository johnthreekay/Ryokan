//! Episode-file management endpoints.
//!
//! Split out of `handlers::library::mod` for readability — these handlers
//! share the per-episode action surface (delete, cancel, grab history,
//! mark-failed, progress poll, JSON snapshot) and depend only on a small
//! set of resolver + builder helpers in the parent module.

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
use crate::models::{config, episode_tags, grabbed_torrents};
use crate::services::recycle::{self, RecycleKind, RecycleOutcome};
use crate::services::{auto_search, logger, media};

use super::pages::build_episodes;
use super::reconcile::{
    resolve_error_status, resolve_series_context, resolve_series_context_with,
    resolve_tracked_series,
};
use super::search::run_auto_search_targets;
use super::{Episode, MarkEpisodeFailedForm};

/// A file's identity: (device, inode). An inode number alone repeats
/// across filesystems, so a download dir on another disk could hold an
/// unrelated file with the media file's inode number.
type FileId = (u64, u64);

/// Walk `root` recursively (depth cap matches `walk_video_files` in
/// post_processing — 4 levels) and remove any regular file whose
/// device and inode equal `inode`. Returns the list of removed paths so the
/// caller can log them. Best-effort: I/O errors during walk or
/// remove are swallowed because this is a cleanup pass after the
/// authoritative media-side delete has already succeeded.
///
/// Used by `delete_episode_file` to scrub SAB-side hardlink sources
/// when the client's own `del_files=1` doesn't reach them — the
/// shared-inode property of hardlinks gives us a reliable way to
/// find the source regardless of how SAB reports its history
/// `storage` field. After file removal, walks back up cleaning out
/// any directories that became empty as a result, stopping at
/// `root` so we never empty out the configured complete dir.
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
        // Walk back up cleaning out emptied parents. Stop at `root`
        // (don't try to rmdir the root itself — that's the user's
        // configured complete dir).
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
                    // Non-empty or permission denied — stop ascending.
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
/// [`sources_to_unlink`]. Same depth as the scanner's walk.
pub(super) async fn library_files(series_dir: std::path::PathBuf) -> Vec<LibraryFile> {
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
                out.push(LibraryFile {
                    id: file_id(&meta),
                    size: Some(meta.len()),
                });
            }
        }
    }
    tokio::task::spawn_blocking(move || {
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
/// library files in `library` are deleted. A stamped path is only where
/// a file was at import; what is there now can be another download's
/// (a move import vacated the name and a later torrent took it). So a
/// path is returned only when all of this holds:
///
/// * the grab is `imported`, its item has not left the client as far
///   as Ryokan knows, and it was not imported by a move (which leaves
///   nothing of its own behind);
/// * its client is a usenet client. A torrent's files are deleted by
///   the client when the torrent is, and a file taken out from under a
///   torrent that stays breaks it;
/// * the file there is the one that was imported: it shares an inode
///   with a library file (a hardlink import), or it has a library
///   file's size and has not been written since the import (a copy).
///
/// Anything else is left where it is.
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
        None => grab.hash.starts_with("SABnzbd_nzo_"),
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

/// Shared with the post-import removal (issue #228); lives in
/// `services::post_processing::client_cleanup`.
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
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn delete_episode_file(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Path((request_id, episode_number)): Path<(i64, i32)>,
) -> Response {
    // The route serves both the legacy JSON shape (POST `/api/...` from
    // a non-htmx caller — kept for any external programmatic consumer)
    // and the migration's declarative shape (htmx `hx-post` from the
    // episode-detail modal). Empty body + an `HX-Trigger` header
    // carrying the result is the canonical "modal-footer button row
    // doesn't grow to fit the message" pattern from the indexer / DC
    // test handlers — the JS-side row update + toast then key off the
    // trigger event.
    let json_err = |status: axum::http::StatusCode, msg: &str| -> Response {
        if is_htmx {
            episode_delete_trigger(status, episode_number, &[episode_number], false, msg, None)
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

    // `holds`: a multi-episode file (issue #246) is the file for every
    // episode in its span, and deleting it clears all of them.
    // The series' own file first, then one whose season is unclear, never
    // another season's: `S02E05` in a merged folder is not episode 5.
    let files = crate::services::own_season::read_files(
        &state.db,
        tracked.id,
        i64::from(tracked.episodes.unwrap_or(0)),
        media::scan_series_folder(&cfg.media_root, &tracked.folder_name).await,
    )
    .await
    .present();
    let target = files.iter().find(|f| f.holds(episode_number));

    match target {
        None => json_err(
            axum::http::StatusCode::NOT_FOUND,
            "Episode file not found on disk",
        ),
        Some(file) => {
            let series_dir = std::path::Path::new(&cfg.media_root).join(&tracked.folder_name);
            let full_path = series_dir.join(&file.filename);

            // Canonicalize and verify the resolved path is still inside
            // the configured media root.
            let media_root_canon = match tokio::fs::canonicalize(&cfg.media_root).await {
                Ok(p) => p,
                Err(e) => {
                    return json_err(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        &format!("Failed to resolve media root: {}", e),
                    );
                }
            };
            let full_path_canon = match tokio::fs::canonicalize(&full_path).await {
                Ok(p) => p,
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

            // Capture the media file's inode BEFORE removal. In
            // hardlink import mode the SAB-side source shares this
            // inode; we use it to find and remove the source after
            // the media-side hardlink is gone. Necessary because
            // SAB's `del_files=1` is unreliable when its history
            // entry's `storage` field points at the parent complete
            // dir (SAB refuses to recursively rm the whole complete
            // root) — leaving the original .mkv intact in
            // `complete/<job-folder>/`.
            #[cfg(unix)]
            let media_inode = {
                use std::os::unix::fs::MetadataExt;
                tokio::fs::metadata(&full_path_canon)
                    .await
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
            };
            #[cfg(not(unix))]
            let media_inode: Option<FileId> = None;
            let media_size = tokio::fs::metadata(&full_path_canon)
                .await
                .ok()
                .map(|m| m.len());

            // Recycle bin (#123): the video plus its companions (`.nfo`,
            // subtitles, thumbnail) move into the bin together; with no
            // bin configured `recycle` unlinks them permanently, which is
            // what this handler did before (minus the companion sweep,
            // which used to leak subtitles).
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
                Ok(RecycleOutcome::Recycled { entry_id }) => Some(entry_id),
                Ok(RecycleOutcome::DirectDeleted) => None,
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

            // Every episode the file held (issue #246): the file is gone
            // for all of them.
            let held: Vec<i32> = file.episodes().collect();
            let mut imported_grabs: Vec<grabbed_torrents::GrabbedTorrent> = Vec::new();
            for ep in &held {
                // With another grab of the episode still under way (an
                // upgrade), the tag row and the newest live history row
                // are that download's, not the deleted file's. Clearing
                // them made the episode read as missing while it
                // downloaded and left the file's own row `completed`.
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
                    // `clear_episode_tag` only touches `episode_quality_tags`.
                    // The latest history entry flips from `completed` (or
                    // `grabbed` if post-processing hadn't landed yet) to
                    // `removed`, so the episode dialog shows the deletion.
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
            // Nothing under a download folder is unlinked below unless
            // `sources_to_unlink` can show it is the file that was
            // imported.
            let sources = grabbed_torrents::import_sources_for_series(&state.db, tracked.id)
                .await
                .unwrap_or_default();

            // No grab claims this episode. Wide-walk SAB imports from
            // before the `canonical_job_path` fix swept in files of
            // sibling jobs and stamped them onto whichever grab was
            // importing, whose `episode_numbers` cover only its own
            // release. Look through every grab's stamped paths for the
            // deleted file's other hard link. Only the inode counts
            // here: a file of the same size proves nothing about a grab
            // that never claimed the episode.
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
                    let removed = remove_stamped_source_paths(&targets).await;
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
            if !imported_grabs.is_empty() {
                // Per-grab client routing via `resolve_grab_client`:
                // prefers the stamped `download_client_id`, falls back
                // through a SAB-nzo_id-shape heuristic for legacy
                // grabs (NULL stamp from before grab-time stamping
                // was wired), then to the torrent default. Without
                // the heuristic an old SAB grab routes to qBit's
                // delete, qBit 200s on the unknown hash, and the SAB
                // job survives.
                for grab in &imported_grabs {
                    if grab.is_batch {
                        continue;
                    }
                    if grab.hash.is_empty() {
                        continue;
                    }
                    // Issue #28 — skip the client-side
                    // delete for grabs from a PT indexer with
                    // seed rules in effect; the client owns
                    // when seeding ends. The grab row still
                    // gets `mark_removed` so the upgrade sweep
                    // doesn't re-grab.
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
                    let Some(client) = state
                        .resolve_grab_client(grab.download_client_id, &grab.hash)
                        .await
                    else {
                        continue;
                    };
                    // A download Ryokan saw leave its client is not
                    // asked for again: what sits there under its hash
                    // by now was added by someone else, and a delete by
                    // hash would take it with its data.
                    let left_client = grabbed_torrents::client_removed_at(&state.db, grab.id)
                        .await
                        .is_some();
                    let delete_result = if left_client {
                        Ok(())
                    } else {
                        client.delete(&grab.hash, true).await
                    };

                    // Source-side cleanup for a usenet job. The client's
                    // own `delete(hash, true)` is unreliable for SAB (its
                    // `del_files=1` no-ops when its history `storage`
                    // field is the parent complete dir), so the file the
                    // import read from can be left behind:
                    //
                    //   1. **Stamped source paths**: `import_torrent`
                    //      records the exact paths it imported from. One
                    //      is unlinked only when `sources_to_unlink` can
                    //      show it still holds the file that was
                    //      imported.
                    //   2. **Inode walk**: for grabs imported before
                    //      stamping (NULL `imported_source_paths`), the
                    //      deleted file's other hard link under the
                    //      job's folder.
                    //
                    // A torrent's files are its client's to delete, and
                    // nothing is looked for once the item has left the
                    // client or was imported by a move: the path can
                    // belong to another download by then. Every stamped
                    // path used to be unlinked for torrents too, in any
                    // of those states.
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
                        let removed = remove_stamped_source_paths(&safe).await;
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
                        // Live-query the client for this hash's
                        // canonical content_path. The stamped
                        // `client_content_path` on legacy grabs
                        // pre-dates our title-matching narrowing
                        // (`canonical_job_path` in
                        // `services::download_client::sabnzbd`)
                        // and may still be the parent complete dir.
                        // `list_scoped` runs the narrowing fresh, so
                        // its `content_path` is the per-job folder.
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
                            let local = crate::services::download_client::translate_client_path(
                                &content_path,
                                &content_path,
                                crate::services::download_client::per_client_download_path(&cfg),
                            );
                            let candidate = if local.is_empty() {
                                content_path
                            } else {
                                local
                            };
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

                    // Mark the grab removed regardless of the
                    // client's delete result. The user explicitly
                    // asked for deletion, the media file IS gone,
                    // and the source-side cleanup above already
                    // ran. Gating `mark_removed` on `client.delete`
                    // returning `Ok` left the row stuck in
                    // 'imported' state any time SAB returned a
                    // non-success on housekeeping (e.g. the nzo_id
                    // had already been purged from history by SAB's
                    // own retention policy, or a stale-state grab
                    // from a prior aborted session). The UI then
                    // showed the episode as still imported even
                    // though it was actually deleted on disk.
                    match delete_result {
                        Ok(()) if left_client => {}
                        Ok(()) => {
                            qbit_removed.push(grab.torrent_name.clone());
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
                // The toast uses this as its body under a title that already
                // names the episode, so say what's actionable rather than
                // repeating the title.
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
                episode_delete_trigger(
                    axum::http::StatusCode::OK,
                    episode_number,
                    &held,
                    true,
                    &msg,
                    recycle_entry_id.as_deref(),
                )
            } else {
                (
                    axum::http::StatusCode::OK,
                    Json(serde_json::json!({
                        "ok": true,
                        "deleted": file.filename,
                        "episode_numbers": held,
                        "qbit_removed": qbit_removed,
                        "recycle_entry_id": recycle_entry_id,
                    })),
                )
                    .into_response()
            }
        }
    }
}

/// Build the HTMX response for `delete_episode_file`. Mirrors the
/// `indexer_test_trigger` / `dc_test_result_response` shape: an empty
/// body (so the modal-footer button row doesn't reflow to fit the
/// message) plus an `HX-Trigger` header carrying a JSON payload. The
/// frontend listener in `static/js/series.js` (`ryokan-episode-deleted`)
/// reads `event.detail` and runs the row update plus the toast.
///
/// **The header is ASCII, the message is not cut down to it.** HTTP
/// headers carry no charset, so a non-ASCII byte reaches htmx as
/// Latin-1: mojibake in the toast, or a header htmx cannot parse as
/// JSON, in which case the `CustomEvent` never fires (the file is
/// deleted with no row stamp and no toast). The payload therefore goes
/// out through `responses::hx_trigger_value`, which escapes it to ASCII
/// and gives the listener the text as written. Errors from the recycle
/// bin name paths, which used to arrive with every kana and kanji
/// turned into `?`. We still **do not echo torrent names back**: the
/// count is enough for the toast wording.
/// `recycle_entry_id` is the 8-hex recycle bin entry when the file was
/// recycled (#123); the page's toast turns it into a one-click Undo.
/// `episode_numbers` lists every episode the deleted file held (issue
/// #246), so the page can stamp each row; it is the requested episode
/// alone on an error.
fn episode_delete_trigger(
    status: axum::http::StatusCode,
    episode_number: i32,
    episode_numbers: &[i32],
    ok: bool,
    message: &str,
    recycle_entry_id: Option<&str>,
) -> Response {
    let payload = serde_json::json!({
        "ryokan-episode-deleted": {
            "ok": ok,
            "episode_number": episode_number,
            "episode_numbers": episode_numbers,
            "message": crate::handlers::responses::trigger_message(message),
            "recycle_entry_id": recycle_entry_id,
        }
    });
    let mut resp = Response::new(axum::body::Body::empty());
    *resp.status_mut() = status;
    // Never a bare event name as a fallback: that gave the listener
    // `event.detail = "ryokan-episode-deleted"`, a string, and it landed
    // in its error branch with "Unknown error". The escaped payload is
    // a header value whatever the message holds (a file name with a
    // DEL in it used to panic the parse that stood here).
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

/// Cancel the downloads under way for an episode: each is removed from
/// its client with its data and marked `removed`, and the rows it wrote
/// are undone (`episode_tags::clear_grab_rows_for_removal`), so an
/// episode with a file goes back to that file's tag and one without
/// goes back to missing.
///
/// **Only `pending` grabs.** An imported download of the episode (the
/// file in the library, still seeding; a pack with files yet to
/// import) is never touched: the handler used to fold those in
/// whenever the tag read `grabbed`, which every upgrade in flight
/// makes it read.
///
/// **A pack is removed whole or not at all.** A download holds several
/// episodes, maybe of several series, and the client is asked to delete
/// all of it. Named by one episode it used to go without a word, the
/// other episodes left `grabbed` for good. Now such a cancel is refused
/// with 409 and the list of what the download holds, until
/// `whole_download` says the caller has seen it; every episode's rows
/// are then cleared. Deselecting the one file was the alternative:
/// SABnzbd cannot, the other clients need a file list that is not there
/// before the metadata is, and it has to map an episode to a file the
/// way the import will.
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
        // Nothing is downloading. A tag still saying `grabbed` is
        // drift, and only the tag is put right: `completed` when the
        // release it names was imported (an import that did not get to
        // its tag), otherwise that release's rows for this episode are
        // undone. No download is removed.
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

    // Everything these downloads hold, by series: the grab's own
    // episodes and, for a pack that feeds sibling series, its routes.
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
    for grab in &pending {
        // The row first, and only while it is still `pending`: an
        // import that finished since the lookup has made it `imported`,
        // and that download is no longer this handler's to delete. Nor
        // is one the import is putting in place at this moment
        // (`end_unless_filing`): marked removed under it, the release
        // went on to replace the file on disk all the same.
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
        // The answer says the download was removed only when a client
        // was asked for this very download and took the delete. A grab
        // with no hash, or one whose client is switched off, used to be
        // marked removed with no client asked and reported as removed,
        // while it went on downloading with nothing following it.
        let removed = match download_to_remove(&state, grab).await {
            Ok((client, hash)) => client.delete(&hash, true).await,
            Err(why) => Err(why.to_string()),
        };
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
    });
    if being_imported && removed_count == 0 {
        body["note"] = serde_json::json!("The download has finished and is being imported.");
    }
    (axum::http::StatusCode::OK, Json(body))
}

/// The download a cancelled grab is, and the client that holds it, or
/// why Ryokan cannot say. `Err` means nothing was asked of any client,
/// and the download, if there is one, is still there.
///
/// * The client is the one the grab was sent to. One that is switched
///   off still holds the download, so no other client is asked in its
///   place (the torrent default answers a delete of a hash it does not
///   hold with success). Only a grab with no client on record, or whose
///   client's row is gone, is looked for as `resolve_grab_client` does.
/// * A grab with no hash is found as post-processing finds it
///   (`post_processing::hashless_download`): the one download with its
///   name that is no other grab's, or the one its magnet names. Two that
///   could be it, or none, leave it open.
async fn download_to_remove(
    state: &AppState,
    grab: &grabbed_torrents::GrabbedTorrent,
) -> Result<
    (
        std::sync::Arc<dyn crate::services::download_client::DownloadClient>,
        String,
    ),
    &'static str,
> {
    const NO_CLIENT: &str = "no download client is set up to ask";
    let pool = state.download_clients.read().await.clone();
    let its_client = match grab.download_client_id {
        Some(id) => match pool.clients.get(&id) {
            Some(client) => Some(client.clone()),
            None => match crate::models::download_clients::get_by_id(&state.db, id).await {
                Ok(None) => None,
                _ => return Err("its download client is turned off"),
            },
        },
        None => None,
    };
    if !grab.hash.is_empty() {
        let client = match its_client {
            Some(client) => client,
            None => state
                .resolve_grab_client(None, &grab.hash)
                .await
                .ok_or(NO_CLIENT)?,
        };
        return Ok((client, grab.hash.clone()));
    }
    let candidates: Vec<std::sync::Arc<dyn crate::services::download_client::DownloadClient>> =
        match its_client {
            Some(client) => vec![client],
            None => pool.clients.values().cloned().collect(),
        };
    if candidates.is_empty() {
        return Err(NO_CLIENT);
    }
    let mut listed: Vec<(usize, crate::services::download_client::DownloadItem)> = Vec::new();
    for (at, client) in candidates.iter().enumerate() {
        let items = tokio::time::timeout(
            crate::handlers::downloads::QUEUE_LIST_TIMEOUT,
            client.list_scoped(),
        )
        .await
        .map_err(|_| "its download client did not answer")?
        .map_err(|_| "its download client did not answer")?;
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
    Ok((candidates[at].clone(), found.hash.clone()))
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

    let series_id = tracked_row
        .ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "Series not in library".to_string(),
        ))?
        .id;

    let failed = fail_chosen_grab(&state, series_id, episode_number, form.history_id).await?;

    let target = auto_search::SearchTarget::for_episode(&detail, episode_number);
    let state_clone = state.clone();
    let blocklist = form.blocklist;
    // The search and what follows it run in a task of their own: a
    // request dropped mid-search (the tab closed) must still take an
    // unticked release off the blocklist.
    let handle = tokio::spawn(async move {
        let report = run_auto_search_targets(
            &state_clone,
            request_id,
            vec![target],
            false,
            Some(series_id),
            // One episode, and the person waits on the answer: it goes
            // out during a Nyaa cooldown, like the episode's Auto search.
            crate::services::nyaa::Asked::by_person(),
        )
        .await;
        if let Ok(report) = &report {
            let titles: Vec<&str> = report
                .grabbed
                .iter()
                .map(|h| h.release_title.as_str())
                .collect();
            mark_replacement_automatic(&state_clone.db, series_id, episode_number, &titles).await;
        }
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
    /// Its `pending` rows, now `failed`: the release is on the
    /// blocklist while the search for another one runs.
    pub grab_ids: Vec<i64>,
}

/// Mark failed, the part before the search: give up on the grab whose
/// history row was chosen, and on nothing else.
///
/// * The row has to be this episode's and still `grabbed` (409
///   otherwise): a dialog left open kept the button after the import.
/// * The release's `pending` grab becomes `failed`, with the box ticked
///   or not. Left `pending` it was imported when it finished after all,
///   over whatever had replaced it, and the search that follows found
///   the same release again and "re-grabbed" the dead download. After
///   the search an unticked box lets it go again
///   ([`settle_failed_grab`]).
/// * Every row the release wrote is failed, for each series it feeds
///   (`episode_tags::end_rows_of_grab`): a pack is given up on whole, and
///   its other episodes used to stay `grabbed` with nothing behind
///   them. An episode with a file gets that file's tag back.
/// * No download is removed, the chosen one included (the dialog says
///   so). It used to delete every imported grab of the episode from the
///   client with its data.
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
        // Not a grab the import is putting in place at this moment:
        // failed under it, its file landed all the same.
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

/// The person asked for another release, but which one is Ryokan's pick:
/// when the failed grab was an upgrade, the import may replace the file
/// on disk with it only as an upgrade (`grabbed_torrents::is_automatic`).
async fn mark_replacement_automatic(
    db: &sqlx::SqlitePool,
    series_id: i64,
    episode_number: i32,
    titles: &[&str],
) {
    let pending = grabbed_torrents::find_pending_for_episode(db, series_id, episode_number)
        .await
        .unwrap_or_default();
    for grab in pending
        .iter()
        .filter(|g| titles.contains(&g.torrent_name.as_str()))
    {
        let _ = grabbed_torrents::mark_automatic(db, grab.id).await;
    }
}

/// Mark failed, the part after the search: with the blocklist box left
/// unticked the grab comes off the blocklist again, as `removed`, so it
/// is still not imported.
async fn settle_failed_grab(db: &sqlx::SqlitePool, failed: &FailedGrab, blocklist: bool) {
    if blocklist {
        return;
    }
    for id in &failed.grab_ids {
        let _ = grabbed_torrents::release_failed_to_removed(db, *id).await;
    }
}

/// Returns the download client's view of every episode of a series that
/// still has an item in a client: downloads in flight (progress, speed,
/// paused or stalled) and imported episodes whose torrent is still
/// seeding or sitting paused.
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
    // Imported grabs whose item Ryokan has not seen leave the client
    // (the #228 finished-seed sweep's own work list): the episode is in
    // the library, and the row describes what the client still holds,
    // so the series page can say "seeding" or "paused" next to the
    // quality tag. Filtered to this series below, like `pending`.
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

    // A grab's episodes on *this* series: its sibling routes when
    // auto-expand wrote any (a batch pack can span series), else its
    // own episode list when it belongs here, else nothing.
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

    // Only this series' grabs are reported or reconciled below, so the
    // other series' grabs never cost a client listing: the page polls
    // this on every view, and listing five clients for a series with
    // nothing downloading took over 100 ms.
    pending.retain(|g| !episodes_for(g).is_empty());
    seeding.retain(|g| !episodes_for(g).is_empty());
    if pending.is_empty() && seeding.is_empty() {
        return Ok(Json(Vec::new()));
    }

    // List the clients these grabs were sent to, all at once, and merge.
    // A grab with no stamped client, or one whose client row is gone,
    // could be in any of them, so it still has every client listed (and
    // waits for a fully clean poll before it is reconciled, below). The
    // merge doesn't collide because BT v1 infohashes (40-char hex) and
    // SAB nzo_ids (SABnzbd_nzo_*) share no namespace. Listing the
    // torrent default alone used to mark SAB grabs "Torrent removed in
    // download client" while the SAB job was completing.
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
    // Each client within `client_limit`: one that does not answer in
    // time is a failed listing, so its grabs are not reconciled below.
    let listings =
        futures_util::future::join_all(to_list.into_iter().map(|(id, client)| async move {
            let listing = tokio::time::timeout(client_limit, client.list_scoped())
                .await
                .unwrap_or_else(|_| Err("no answer in time".to_string()));
            (id, listing)
        }))
        .await;
    let mut all_torrents: Vec<crate::services::download_client::DownloadItem> = Vec::new();
    let mut failed_clients: HashSet<i64> = HashSet::new();
    for (client_id, listing) in listings {
        match listing {
            Ok(t) => all_torrents.extend(t),
            Err(err) => {
                // One client unreachable shouldn't blank the progress
                // surface for grabs on other clients. Log + continue.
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

    // Imported-and-still-in-client rows go first so that, when the
    // poller keys the list by episode, a newer pending grab for the
    // same episode (an upgrade in flight) is the one that wins. An
    // item that is gone from every client is simply skipped here; the
    // finished-seed sweep is the one that stamps `client_removed_at`.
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

        // A grab recorded with no hash (a `.torrent` link from an
        // indexer that gives none, a usenet job whose id never came
        // back) is looked for by name, as post-processing does.
        let torrent = if !grab.hash.is_empty() {
            by_hash.get(&grab.hash.to_lowercase()).copied()
        } else {
            all_torrents
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(&grab.torrent_name))
        };

        let Some(t) = torrent else {
            // And not found by name, it is not this poll's to judge:
            // the client names a torrent after its own metadata, not the
            // indexer's title. It was marked removed here after 30
            // seconds while it downloaded, and never imported.
            if grab.hash.is_empty() {
                continue;
            }
            // Missing only means removed when the listing it would be in
            // came back. A failed `list_scoped` (client restarting, auth
            // hiccup) used to read as "every grab on it is gone", and a
            // series page open through a qBittorrent restart marked them
            // all removed, so they finished downloading and were never
            // imported. Post-processing keeps a failed client's grabs
            // pending the same way. A grab whose client row is gone (or
            // a legacy grab with no stamp) waits for a fully clean poll.
            //
            // A grab stamped for a client that is only switched off is
            // not judged at all: its download is still in that client,
            // which nobody listed. Post-processing keeps such a grab
            // (and its stamp) for when the client is back, and this poll
            // used to mark it removed in the meantime.
            let listing_came_back = match grab.download_client_id {
                Some(id) if pool.clients.contains_key(&id) => !failed_clients.contains(&id),
                Some(id) => {
                    failed_clients.is_empty()
                        && matches!(
                            crate::models::download_clients::get_by_id(&state.db, id).await,
                            Ok(None)
                        )
                }
                None => failed_clients.is_empty(),
            };
            // The write lands only on a grab that is still pending:
            // post-processing may have imported it (and, in move mode
            // or for a usenet job, removed it from the client) since
            // this poll read it, and `removed` over `imported` took the
            // imported episode's tags with it.
            if listing_came_back
                && crate::services::post_processing::grab_is_stale(&grab.grabbed_at, 30)
                && crate::models::grabbed_torrents::mark_removed_if_pending(&state.db, grab.id)
                    .await
                    .unwrap_or(false)
            {
                logger::info(
                    &state.db,
                    LogCategory::DownloadClient,
                    &format!(
                        "Torrent removed in download client — reconciling '{}'",
                        grab.torrent_name
                    ),
                    &format!(
                        "series_id={} grab_id={} hash={}",
                        grab.series_id, grab.id, grab.hash
                    ),
                )
                .await;
                // Only the rows this grab wrote, for each series it feeds.
                let _ = episode_tags::end_rows_of_grab(
                    &state.db,
                    grab.id,
                    grab.series_id,
                    &grab.torrent_name,
                    episode_tags::GrabEnd::Removed,
                )
                .await;
            }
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
                imported: false,
                seeding_done: t.seeding_done,
            });
        }
    }

    Ok(Json(results))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct EpisodeProgress {
    pub episode: i32,
    pub progress: f64,
    pub speed: i64,
    /// Client-native state string (qBit: `stalledUP`, Deluge: `Seeding`,
    /// Transmission: numeric code, rtorrent: computed). Kept for debug
    /// tooling; UI code should drive off `state_kind` for cross-client
    /// consistency.
    pub state: String,
    /// Normalized state slug from [`DownloadItemState`]. See its
    /// rendered form in the Downloads page state badges.
    pub state_kind: crate::services::download_client::DownloadItemState,
    /// The client's hash for the item (lowercase), so the episode
    /// modal can match a grab-history row to it.
    #[serde(default)]
    pub hash: String,
    /// `true` when the episode's file is already in the library and this
    /// row describes what the download client still holds for it
    /// (seeding, stopped at a seeding limit, paused by hand). `false`
    /// for a download still in flight, where `progress` is the
    /// progress bar.
    #[serde(default)]
    pub imported: bool,
    /// The client itself stopped the item because its seeding rules
    /// (ratio, seeding time, inactivity) are met. See
    /// [`DownloadItem::seeding_done`](crate::services::download_client::DownloadItem::seeding_done).
    #[serde(default)]
    pub seeding_done: bool,
}

/// Returns the current episode state for a series as JSON.
///
/// Used by the series page's download-progress poller: when a torrent
/// disappears from the progress response (meaning the download completed and
/// the post-processing tick has moved the file into the library), the client
/// fetches this endpoint and patches the affected row in-place so the user
/// sees the new on-disk file without a full page refresh.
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
