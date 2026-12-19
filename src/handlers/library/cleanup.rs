//! Shared per-series file/torrent cleanup. Both the per-row Remove
//! handler ([`crud::remove_series`]) and the bulk delete handler
//! ([`bulk::delete_one_series`]) call into [`cleanup_series_files`] so
//! the security-critical canonicalize-and-`starts_with` guard, the PT
//! seed-rule honor (issue #28), the SAB stamped-source-path
//! cleanup, and the Jellyfin refresh nudge all stay in lockstep.
//!
//! Before this lived in one place, the bulk path silently bypassed the
//! traversal guard and the seed-rule check — issue surfaced in PR #164
//! review. Whenever one path changes, the other has to change too;
//! keeping them in one helper is the only way that doesn't drift.
//!
//! [`crud::remove_series`]: super::crud::remove_series
//! [`bulk::delete_one_series`]: super::bulk

use crate::AppState;
use crate::models::{grabbed_torrents, series};
use crate::services::recycle::{self, RecycleKind, RecycleOutcome};

/// Outcome of a single series's filesystem + torrent cleanup pass. Each
/// field tracks one substage so callers can compose their own UX:
/// `crud::remove_series` serializes the whole report into its JSON
/// response, while `bulk::delete_one_series` checks
/// [`SeriesCleanupReport::is_clean`] to decide whether to count the
/// series as `succeeded` or fold the partial-failure signal into a
/// `BulkFailure.reason`.
#[derive(Debug)]
pub struct SeriesCleanupReport {
    /// Count of grabs whose torrent client accepted the delete (or
    /// whose seed rules say to keep seeding — counted as "handled" so
    /// the user sees the grab was processed even though the file
    /// stays on the seedbox).
    pub torrents_removed: u64,
    /// Per-grab error strings: `"Download client not configured"`,
    /// `"<hash>: <client error>"`, or `"clear grabbed_torrents: <db
    /// error>"`. Empty when every grab was handled cleanly.
    pub torrent_failures: Vec<String>,
    /// One of `"skipped"` (delete_files=false or empty media_root /
    /// folder_name), `"recycled"` (moved into the recycle bin, #123),
    /// `"removed"`, `"missing"` (canonicalize-NotFound;
    /// folder already gone), `"refused"` (canonicalized series dir
    /// resolves outside media_root — traversal guard tripped),
    /// `"shared"` (another series row has the same folder name, so the
    /// folder and its files are kept), or `"error"` (canonicalize /
    /// remove_dir_all error).
    pub folder_status: &'static str,
    /// Detail for `folder_status`: the canonical removed path, the
    /// outside-root resolution string, the other series' title for
    /// `"shared"`, the error message, etc.
    pub folder_detail: String,
    /// `"skipped"` (no Jellyfin client configured), `"refreshed"`, or
    /// `"error"`. Refresh runs whenever the cleanup actually does
    /// work (delete_files=true); `"skipped"` is the no-Jellyfin
    /// posture, distinct from "we didn't ask."
    pub jellyfin_status: &'static str,
}

impl SeriesCleanupReport {
    /// `true` when the cleanup completed without any partial-failure
    /// signal — every torrent client accepted the delete and the
    /// folder either removed cleanly, was already missing, or was
    /// skipped (delete_files=false). Used by the bulk path to decide
    /// whether to count the series as `succeeded` or fold the partial
    /// signal into `BulkFailure.reason`. The per-row path doesn't use
    /// this — its JSON response always reports the full breakdown.
    pub fn is_clean(&self) -> bool {
        self.torrent_failures.is_empty()
            && matches!(
                self.folder_status,
                "recycled" | "removed" | "missing" | "skipped"
            )
    }

    /// One-line summary for the bulk failure-modal copy. Only called
    /// when `is_clean()` is false; assembles the partial-failure
    /// reason out of the substage signals so the user sees what
    /// didn't get cleaned. The reason rides back to the frontend as
    /// JSON via [`BulkOutcome`](super::bulk::BulkOutcome) — no
    /// HX-Trigger involvement — so any UTF-8 the filesystem can
    /// produce in `folder_detail` is fine to interpolate as-is.
    ///
    /// [`BulkOutcome`]: super::bulk::BulkOutcome
    pub fn partial_failure_reason(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match self.folder_status {
            "refused" => parts.push("folder refused (resolves outside media root)".to_string()),
            "shared" => parts.push(format!(
                "files kept because {} uses the same folder",
                self.folder_detail
            )),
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

/// What the cleanup answers, with nothing touched, while a download is
/// being imported into the series.
pub const IMPORT_RUNNING: &str =
    "A download of this series is being imported right now. Try again when it has finished.";

/// Per-series cleanup pass shared by [`crud::remove_series`] and
/// [`bulk::delete_one_series`]. Runs whenever the user asked for
/// `delete_files=true`; callers that don't want filesystem cleanup
/// shouldn't call this at all.
///
/// Order of operations matters and is the same as the original per-row
/// implementation:
///
/// 1. List grabs for the series; for each non-empty hash that doesn't
///    respect a still-active PT seed rule, resolve its download client
///    and call `client.delete(hash, with_files=true)`. After the client
///    delete, unlink the import-time-stamped source paths of a usenet
///    job whose `storage` field is the parent complete-dir (the client's
///    own delete is unreliable for those), each only when
///    `episodes::sources_to_unlink` can show it still holds a file of
///    the series folder.
/// 2. Drop the `grabbed_torrents` rows for the series so the table
///    doesn't accumulate stale references to hashes the client just
///    forgot.
/// 3. Canonicalize `media_root`, canonicalize `media_root/<folder_name>`,
///    assert the resolved series dir starts with the resolved media
///    root, and only then hand it to `services::recycle::recycle`
///    (move into the recycle bin; `remove_dir_all` only when no bin is
///    configured, since an unwritable bin refuses the delete). The
///    `starts_with` guard is
///    the security-critical step — without it a corrupted `folder_name`
///    (`"../escape"`) lets the user wipe arbitrary directories.
///    Pinned by the `refuses_traversal_when_resolved_path_escapes_media_root`
///    test in `crud/tests.rs` for per-row and the
///    `bulk_delete_refuses_traversal_when_resolved_path_escapes_media_root`
///    test in `bulk.rs` for bulk.
/// 4. Nudge Jellyfin to rescan so the user's library doesn't show
///    ghost entries until the next refresh tick. Best-effort; logged
///    on failure but doesn't gate cleanup success.
///
/// The DB cascade (`series::remove`) is **not** part of this helper —
/// callers run it after this returns, ordered last because it's the
/// irreversible step.
///
/// [`crud::remove_series`]: super::crud::remove_series
/// [`bulk::delete_one_series`]: super::bulk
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

/// The same cleanup for a series that stays in the library (the bulk
/// delete's "Delete files" without "Remove from Ryokan"): its downloads
/// and its folder go, its grab rows are kept and marked `removed`
/// (`grabbed_torrents::mark_live_removed_for_series`), so the series
/// keeps its history and its blocklist. The caller clears the episode
/// tags afterwards.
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
        GrabRows::MarkRemoved,
    )
    .await
}

/// The removal's last step, after [`cleanup_series_files`] when the
/// files go too: the series' row, through
/// `series::remove_listing_live_grabs`, and what the row's cascade
/// would otherwise leave behind in a download client.
///
/// * A grab recorded after the cleanup listed the series' downloads (a
///   search that was still running, a click in another tab) is live at
///   this point. With `downloads_too` it is taken out of its client by
///   the cleanup's own rules (seed rules honored, a hash another series
///   downloads left alone). Without, the downloads were the user's to
///   keep, and they stay.
/// * An open file picker for the series (`pending_grabs`) is closed the
///   way its own cancel closes it: the paused torrent goes when the
///   preview added it and it is not a recorded grab, and the row is
///   dropped. Left open, its Confirm resumed the torrent, could not
///   record a grab for a series that was gone, and answered OK.
///
/// Callers use this in place of `series::remove`.
pub async fn remove_series_row(
    state: &AppState,
    series_id: i64,
    downloads_too: bool,
) -> Result<(), sqlx::Error> {
    let departed = series::remove_listing_live_grabs(&state.db, series_id).await?;
    if downloads_too {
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
            let Some(client) = state
                .resolve_grab_client(grab.download_client_id, &grab.hash)
                .await
            else {
                continue;
            };
            if let Err(err) = client.delete(&grab.hash, true).await {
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

/// What step 2 of the cleanup does with the series' `grabbed_torrents`
/// rows once their downloads are out of the client.
#[derive(Clone, Copy)]
enum GrabRows {
    /// The series is being removed: drop them, nothing is left to own
    /// them.
    Delete,
    /// The series stays: keep them as history, the live ones marked
    /// `removed`.
    MarkRemoved,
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
        jellyfin_status: "skipped",
    };

    // An import under way files into the folder this would take from
    // under it, and none begins until this is done.
    let _deleting = crate::services::post_processing::deletes_files_of(series_id)
        .ok_or_else(|| IMPORT_RUNNING.to_string())?;

    // 1. Per-grab download client cleanup. List-grabs failure is the
    //    one preflight DB error that bubbles to the caller; everything
    //    after this point folds errors into the report. Per-row's
    //    handler turns the bubble into a 500 + log row; bulk turns it
    //    into a BulkFailure entry. Letting one failed-DB-list silently
    //    skip cleanup would leave the user wondering why "Delete with
    //    files" left their on-disk folder intact.
    let hashes = grabbed_torrents::get_all_for_series(&state.db, series_id)
        .await
        .map_err(|e| format!("list_grabbed_torrents: {e}"))?;

    // What each grab imported from, and the files now in the series
    // folder, read before the folder goes: a stamped source path is
    // unlinked only when `sources_to_unlink` can show it still holds
    // one of those files.
    let sources = grabbed_torrents::import_sources_for_series(&state.db, series_id)
        .await
        .unwrap_or_default();
    let library = match media_root {
        Some(root)
            if !sources.is_empty()
                && !root.trim().is_empty()
                && crate::services::media::usable_folder_name(folder_name) =>
        {
            super::episodes::library_files(std::path::Path::new(root).join(folder_name)).await
        }
        _ => Vec::new(),
    };

    for &(grab_id, ref hash, dc_id) in &hashes {
        if hash.is_empty() {
            continue;
        }
        // Issue #28 — preserve PT seed rules across removal. A
        // user wiping a series typically wants ratio policies
        // honored; the `grabbed_torrents` row gets dropped below
        // either way (delete_all_for_series), so the upgrade sweep
        // can't re-grab the same hash.
        if grabbed_torrents::respects_seed_rules(&state.db, hash).await {
            report.torrents_removed += 1;
            continue;
        }
        // Every hash the series ever had used to be deleted with its
        // data, including one another series now downloads (a cancelled
        // grab here, re-grabbed there) or a batch that also feeds a
        // sibling. That download is the other series' to remove.
        if grabbed_torrents::hash_in_use_elsewhere(&state.db, hash, series_id, grab_id).await {
            tracing::info!(
                grab_id,
                "series delete: leaving torrent {hash} in the client, another series uses it"
            );
            continue;
        }
        let Some(client) = state.resolve_grab_client(dc_id, hash).await else {
            report
                .torrent_failures
                .push("Download client not configured".to_string());
            continue;
        };
        match client.delete(hash, true).await {
            Ok(()) => report.torrents_removed += 1,
            Err(err) => report.torrent_failures.push(format!("{}: {}", hash, err)),
        }

        // SAB stamped-source-path cleanup. Same rationale as
        // `delete_episode_file`: the client's delete is unreliable
        // for SAB jobs whose history `storage` field is the parent
        // complete dir. Every stamped path of every grab the series
        // ever had used to be unlinked here, a torrent's and a long
        // removed grab's included, whatever the path held by then.
        if let Some(stamped) = sources.iter().find(|s| s.grab_id == grab_id) {
            let safe = super::episodes::sources_to_unlink(state, stamped, &library).await;
            if !safe.is_empty() {
                super::episodes::remove_stamped_source_paths(&safe).await;
            }
        }
    }

    // 2. Drop grabbed_torrents rows so they don't dangle, or, for a
    //    series that stays, mark the live ones removed. A pack that
    //    also feeds a sibling series was left in the client above; its
    //    row goes to the sibling first, or the sibling's share of the
    //    pack would have nothing left to import it. When that fails
    //    the rows are left as they are.
    let cleared = match grabbed_torrents::hand_shared_grabs_to_siblings(&state.db, series_id).await
    {
        Ok(_) => match grab_rows {
            GrabRows::Delete => grabbed_torrents::delete_all_for_series(&state.db, series_id).await,
            GrabRows::MarkRemoved => {
                grabbed_torrents::mark_live_removed_for_series(&state.db, series_id).await
            }
        },
        Err(err) => Err(err),
    };
    if let Err(err) = cleared {
        report
            .torrent_failures
            .push(format!("clear grabbed_torrents: {}", err));
    }

    // 3. Canonicalize+starts_with-gated folder removal. media_root is
    //    None when the caller decided to skip filesystem cleanup
    //    (config not loadable, or empty media_root). folder_name
    //    being empty also short-circuits — we have no folder to
    //    delete.
    //
    //    A folder another series row also names is kept: new rows get
    //    their own folder, but two rows written before that rule can
    //    share one, and recycling it would take the other series'
    //    episodes. A failed lookup keeps it too.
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
        match tokio::fs::canonicalize(root).await {
            Ok(media_root_canon) => match tokio::fs::canonicalize(&series_dir).await {
                // Strictly inside the media root: a folder that resolves
                // to the root itself (a `.` folder name, a symlink to the
                // root) would take every series with it.
                Ok(series_canon)
                    if series_canon.starts_with(&media_root_canon)
                        && series_canon != media_root_canon =>
                {
                    // Recycle bin (#123): the folder moves into the bin
                    // when one is configured; with no bin `recycle` does
                    // the permanent `remove_dir_all` this branch used to
                    // call directly, and an unwritable bin refuses (Err).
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
                            report.folder_detail =
                                format!("{} (recycle entry {})", series_canon.display(), entry_id);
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
                            report.folder_detail = format!("{}: {}", series_canon.display(), err);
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

    // 4. Nudge Jellyfin. Best-effort.
    let jellyfin_opt = state.jellyfin.read().await.clone();
    if let Some(jelly) = jellyfin_opt {
        report.jellyfin_status = match jelly.refresh_library().await {
            Ok(()) => "refreshed",
            Err(_) => "error",
        };
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::super::RemoveSeriesForm;
    use super::super::crud::remove_series;
    use crate::models::{grabbed_torrents, pending_grabs};
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use crate::test_support::{
        build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series,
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
        fn deletes(&self) -> Vec<String> {
            self.deletes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl DownloadClient for HoldingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("mock".into())
        }
        async fn add_torrent(&self, _url: &str, hash: &str) -> Result<AddOutcome, String> {
            self.held.lock().unwrap().insert(hash.to_string());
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
            Ok(vec![])
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
            self.held.lock().unwrap().remove(hash);
            self.deletes.lock().unwrap().push(hash.to_string());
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
            "torrent"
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

    /// A pack grabbed for series A that auto-expand also routes to
    /// sibling B. Removing A deleted the one grab row, which was A's,
    /// and B's route with it: the pack stayed in the client (B uses
    /// it) with nothing left to import it for B.
    #[tokio::test]
    async fn removing_a_packs_parent_series_keeps_the_siblings_share() {
        for delete_files in [true, false] {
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

            let _ = remove_series(State(state), AxumJson(form(a, delete_files)))
                .await
                .expect("handler ok");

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
                !client.deletes().contains(&"hash-pack".to_string()),
                "the pack the sibling uses was deleted from the client"
            );
            assert!(
                grabbed_torrents::get_by_id(&db, own)
                    .await
                    .unwrap()
                    .is_none(),
                "the removed series' own grab stays behind"
            );
        }
    }

    /// Mark failed with its blocklist box unticked leaves the grab
    /// `removed` and its torrent in the client. Removing the series with
    /// its files asks for the downloads that can still be there, and
    /// took `removed` for gone.
    #[tokio::test]
    async fn a_download_given_up_with_mark_failed_goes_with_the_series() {
        let db = in_memory_pool().await;
        let series = seed_series(&db, 2103, "Given Up").await;
        let given_up = async |hash: &str, episode: i32| {
            let title = format!("[G] Given Up - {episode:02}");
            let id = seed_grabbed_torrent(&db, series, hash, &title, &[episode]).await;
            grabbed_torrents::mark_failed_if_pending(&db, id, "")
                .await
                .unwrap();
            grabbed_torrents::release_failed_to_removed(&db, id)
                .await
                .unwrap();
        };
        given_up("hash-given-up", 1).await;
        // This one was grabbed again and cancelled, which took the
        // download out: what has the hash by now is not Ryokan's.
        given_up("hash-cancelled-since", 2).await;
        let again =
            seed_grabbed_torrent(&db, series, "hash-cancelled-since", "[G] Again", &[2]).await;
        grabbed_torrents::mark_removed(&db, again).await.unwrap();
        let (state, client) = state_with(&db);

        let _ = remove_series(State(state), AxumJson(form(series, true)))
            .await
            .expect("handler ok");

        assert_eq!(client.deletes(), vec!["hash-given-up".to_string()]);
    }

    /// The other half of the hand-over: the files that were the
    /// removed series' are nobody's now, and the import must not file
    /// them under the sibling.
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

    /// A grab between its row and its client's answer when the series
    /// is removed with its files. The removal listed the series'
    /// downloads, deleted its rows, and the release then arrived in
    /// the client with no row and no series: never imported, never
    /// cleaned up.
    #[tokio::test]
    async fn a_grab_being_sent_while_its_series_is_removed_is_not_left_in_the_client() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 2121, "Removed Mid Grab").await;
        let (state, client) = state_with(&db);
        let hash = "0123456789abcdef0123456789abcdef01234567";

        let ahead = grabbed_torrents::AheadGrab::write(
            &db,
            grabbed_torrents::GrabAhead {
                hash,
                torrent_name: "[G] Removed Mid Grab - 01",
                series_id,
                is_batch: false,
                download_client_id: None,
                source_url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
                automatic: false,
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

    /// The picker was open for a release of the series (a paused
    /// preview torrent, a `pending_grabs` row). The removal knew
    /// neither; Confirm then resumed the torrent, could not record the
    /// grab, and answered OK.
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
