//! Sweep for expired `pending_grabs` rows: previews whose browser died or
//! lost the network before it could cancel (a closed picker cancels itself
//! through `POST /api/grab/cancel`).
//!
//! The user did press Grab, so the walkaway commits: it applies the picker's
//! last posted selection (every file when none was posted), resumes the
//! torrent, and records the grab like Confirm would. Best effort: a failure is
//! logged and the row is deleted anyway, since a row left behind would match
//! the in-flight dedup on every re-grab of the release. Except when the
//! torrent runs and the database did not take its grab: the row stays, and the
//! next pass records it.

use std::time::Duration;

use crate::AppState;
use crate::models::pending_grabs;

/// Worst-case walkaway latency is `HEARTBEAT_TTL_SECS + SWEEP_INTERVAL`,
/// about three and a half minutes.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// One sweep pass. Returns how many rows it finished (committed or
/// dropped).
pub async fn sweep_once(state: &AppState) -> Result<usize, String> {
    let expired = pending_grabs::list_expired(&state.db).await?;
    let mut count = 0;
    for row in expired {
        if let Err(e) = auto_commit_row(state, &row).await {
            tracing::warn!(
                target: "ryokan::services::grab_sweep",
                preview_id = %row.preview_id,
                info_hash = %row.info_hash,
                error = %e,
                "the torrent runs but its grab could not be recorded; will retry on next tick"
            );
            continue;
        }
        count += 1;
        if let Err(e) = pending_grabs::delete(&state.db, &row.preview_id).await {
            tracing::warn!(
                target: "ryokan::services::grab_sweep",
                preview_id = %row.preview_id,
                info_hash = %row.info_hash,
                error = %e,
                "failed to delete expired pending grab; will retry on next tick"
            );
        }
    }
    Ok(count)
}

/// Best effort: failures are logged and swallowed so the caller deletes
/// the row regardless. `Err` is the one it keeps the row for: the torrent
/// was started and its grab is still to be recorded.
async fn auto_commit_row(state: &AppState, row: &pending_grabs::PendingGrab) -> Result<(), String> {
    // A row that errored was already reported to the picker; the user decides
    // about that torrent on the Downloads page.
    if !row.error_message.is_empty() {
        tracing::debug!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            "evicted errored pending grab without auto-commit"
        );
        return Ok(());
    }

    // No metadata, no file list: leave the torrent as it is. Normal for a tab
    // closed on a dead magnet, hence debug.
    if row.file_list_json.is_empty() {
        tracing::debug!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            "evicted pending grab without file list; no auto-commit possible"
        );
        return Ok(());
    }

    // The client the preview added the torrent to (stamped id, else the
    // default), as the cancel handler does. The row is dropped after this, so a
    // call against the wrong client leaves the torrent paused for good.
    let client = match row.download_client_id {
        Some(id) => state.client_by_id(id).await,
        None => state.default_download_client().await,
    };
    let Some(client) = client else {
        tracing::warn!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            stamped_client_id = ?row.download_client_id,
            "download client not available; can't auto-commit expired pending grab"
        );
        return Ok(());
    };

    // An empty posted selection (the picker disables Confirm then) is a
    // cancel, by the picker's own rule (`handlers::grab::take_back_preview`):
    // the torrent is deleted only if this preview added it and no grab has
    // been recorded for it since.
    if pending_grabs::wanted_indices(row).is_some_and(|v| v.is_empty()) {
        if let Err(e) = crate::handlers::grab::take_back_preview(&state.db, &*client, row).await {
            tracing::warn!(
                target: "ryokan::services::grab_sweep",
                preview_id = %row.preview_id,
                info_hash = %row.info_hash,
                error = %e,
                "auto-cancel delete failed; the paused torrent stays in the client"
            );
        }
        tracing::info!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            we_added_torrent = %row.we_added_torrent,
            "cancelled abandoned pending grab; the picker's last selection was empty"
        );
        return Ok(());
    }

    let files: Vec<crate::handlers::grab::PreviewFile> =
        serde_json::from_str(&row.file_list_json).unwrap_or_default();
    let file_count = files.len();
    if file_count == 0 {
        tracing::warn!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            "pending grab had an empty file_list_json array; skipping auto-commit"
        );
        return Ok(());
    }

    // Ask whose download the release is by now
    // (`grabbed_torrents::pending_series_for_hash`), as Confirm does. Another
    // series' download, or one no series can be named for (a Search-page
    // preview), must not get this selection written into it: the preview ends
    // as a cancel does. This series' own is only added to, and the commit joins
    // it.
    let held_by =
        crate::models::grabbed_torrents::pending_series_for_hash(&state.db, &row.info_hash).await;
    if held_by.is_some_and(|holder| row.series_id != Some(holder)) {
        if let Err(e) = crate::handlers::grab::take_back_preview(&state.db, &*client, row).await {
            tracing::warn!(
                target: "ryokan::services::grab_sweep",
                preview_id = %row.preview_id,
                info_hash = %row.info_hash,
                error = %e,
                "could not start the torrent for the grab that holds it"
            );
        }
        tracing::info!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            "abandoned pending grab not committed; the release is downloading for another series"
        );
        return Ok(());
    }
    let joins = held_by.is_some();

    // The picker's last posted selection, as Confirm would commit it. None
    // posted (metadata arrived after the tab closed), or none in range, means
    // every file.
    let selection: Option<Vec<usize>> = pending_grabs::wanted_indices(row)
        .map(|v| {
            v.into_iter()
                .filter(|&i| i < file_count)
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty());
    let wanted: Vec<usize> = match &selection {
        Some(v) => v.clone(),
        None => (0..file_count).collect(),
    };
    // Started on an earlier pass that could not record it. The client is left
    // alone: the torrent may have been paused in it since, or other files
    // chosen.
    let started = pending_grabs::was_started(&row.preview_id, &wanted);
    if let Some(sel) = selection.as_ref().filter(|_| !joins && !started) {
        let chosen: std::collections::HashSet<usize> = sel.iter().copied().collect();
        let unwanted: Vec<usize> = (0..file_count).filter(|i| !chosen.contains(i)).collect();
        if !unwanted.is_empty()
            && let Err(e) = client
                .set_file_wanted(&row.info_hash, &unwanted, false)
                .await
        {
            tracing::warn!(
                target: "ryokan::services::grab_sweep",
                preview_id = %row.preview_id,
                info_hash = %row.info_hash,
                error = %e,
                "auto-commit set_file_wanted(selection, false) failed; the unticked files may download too"
            );
        }
    }
    if !started && let Err(e) = client.set_file_wanted(&row.info_hash, &wanted, true).await {
        // No resume. qBit's paused add leaves every file at priority 0, so
        // resuming after this failure would run a torrent that downloads nothing,
        // and the row is about to go, so nothing would retry. (Deluge, Transmission
        // and rTorrent default to wanted, but one path serves all.)
        tracing::warn!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            error = %e,
            "auto-commit set_file_wanted(all=true) failed; skipping resume — user can recover from the Downloads page"
        );
        return Ok(());
    }

    if !started && let Err(e) = client.resume(&row.info_hash).await {
        tracing::warn!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            error = %e,
            "auto-commit resume failed; torrent may remain paused"
        );
        return Ok(());
    }
    // As Confirm does, for a torrent the preview found in the client.
    if !started
        && !row.we_added_torrent
        && let Err(e) = client.take_over(&row.info_hash).await
    {
        tracing::warn!(
            target: "ryokan::services::grab_sweep",
            preview_id = %row.preview_id,
            info_hash = %row.info_hash,
            error = %e,
            "auto-commit could not take the torrent over; no grab is recorded for it"
        );
        return Ok(());
    }

    pending_grabs::note_started(&row.preview_id, &wanted);

    // Library attribution for the files taken, as on the confirm path
    // (`selected_file_names` keeps the list in the client's order).
    let release_title = crate::handlers::grab::extract_release_title(&row.release_metadata_json)
        .unwrap_or_else(|| row.info_hash.clone());
    // The search hit's batch flag wins; file count is the fallback for
    // payloads without one.
    let is_batch = crate::handlers::grab::extract_release_is_batch(&row.release_metadata_json)
        .unwrap_or(file_count > 1);
    let wanted_count = wanted.len();
    let filenames = crate::services::grab_commit::selected_file_names(
        files.iter().map(|f| f.name.as_str()),
        &wanted,
    );
    crate::services::grab_commit::commit_grab_and_expand(
        state,
        row,
        filenames,
        &release_title,
        is_batch,
    )
    .await?;

    tracing::info!(
        target: "ryokan::services::grab_sweep",
        preview_id = %row.preview_id,
        info_hash = %row.info_hash,
        file_count = %file_count,
        wanted_count = %wanted_count,
        "auto-committed abandoned pending grab; torrent is now downloading with the picker's selection"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::pending_grabs::HEARTBEAT_TTL_SECS;
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use async_trait::async_trait;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Records `set_file_wanted` and `resume` calls; the other methods are
    /// stubs.
    #[derive(Default)]
    struct RecordingClient {
        set_wanted_calls: Mutex<Vec<(String, Vec<usize>, bool)>>,
        resume_calls: Mutex<Vec<String>>,
        take_over_calls: Mutex<Vec<String>>,
        delete_calls: Mutex<Vec<(String, bool)>>,
        set_wanted_fails: bool,
    }

    #[async_trait]
    impl DownloadClient for RecordingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("mock".into())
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
            Ok(vec![])
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, hash: &str) -> Result<(), String> {
            self.resume_calls.lock().unwrap().push(hash.to_string());
            Ok(())
        }
        async fn take_over(&self, hash: &str) -> Result<(), String> {
            self.take_over_calls.lock().unwrap().push(hash.to_string());
            Ok(())
        }
        async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
            self.delete_calls
                .lock()
                .unwrap()
                .push((hash.to_string(), delete_files));
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            hash: &str,
            files: &[usize],
            wanted: bool,
        ) -> Result<(), String> {
            self.set_wanted_calls
                .lock()
                .unwrap()
                .push((hash.to_string(), files.to_vec(), wanted));
            if self.set_wanted_fails {
                Err("simulated set_file_wanted failure".into())
            } else {
                Ok(())
            }
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    fn now_unix() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn sweep_drops_stale_rows_only() {
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "fresh",
            "h1",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::create(
            &db,
            "stale",
            "h2",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ? WHERE preview_id = 'stale'")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 1);
        assert!(pending_grabs::get(&db, "fresh").await.unwrap().is_some());
        assert!(pending_grabs::get(&db, "stale").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sweep_is_idempotent_on_empty() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn sweep_continues_after_individual_row_failure() {
        // A mix of stale and fresh rows: only the stale ones go.
        let db = in_memory_pool().await;
        for i in 0..3 {
            let id = format!("stale-{}", i);
            pending_grabs::create(&db, &id, "h", "qbittorrent", None, None, "{}", true, None)
                .await
                .unwrap();
        }
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 3);
        assert_eq!(pending_grabs::count(&db).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn sweep_without_download_client_still_drops_row_no_panic() {
        // With no client the row is still dropped, or it would match the in-flight
        // dedup forever.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "stale",
            "hash-one",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        // A file list is present, so only the missing client stops the commit.
        pending_grabs::set_file_list(&db, "stale", "[{\"name\":\"a.mkv\",\"size\":1}]")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 1);
        assert!(pending_grabs::get(&db, "stale").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn sweep_auto_commits_happy_path_marks_all_wanted_and_resumes() {
        // A stale row with a file list and a client gets `set_file_wanted` then
        // `resume`, both on its info hash: the row is deleted after, so a missing
        // call leaves the torrent paused for good.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "stale",
            "hash-happy",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(
            &db,
            "stale",
            "[{\"name\":\"a.mkv\",\"size\":1},{\"name\":\"b.mkv\",\"size\":2},{\"name\":\"c.mkv\",\"size\":3}]",
        )
        .await
        .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();

        let client = Arc::new(RecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 1);
        assert!(pending_grabs::get(&db, "stale").await.unwrap().is_none());

        let wanted = client.set_wanted_calls.lock().unwrap().clone();
        assert_eq!(
            wanted,
            vec![("hash-happy".to_string(), vec![0, 1, 2], true)],
            "expected one set_file_wanted call marking every file wanted"
        );
        let resumed = client.resume_calls.lock().unwrap().clone();
        assert_eq!(
            resumed,
            vec!["hash-happy".to_string()],
            "expected one resume call on the row's info_hash"
        );
    }

    #[tokio::test]
    async fn sweep_auto_commits_the_pickers_last_selection() {
        // The posted selection is committed, the rest marked unwanted, as
        // Confirm would.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "picked",
            "hash-picked",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(
            &db,
            "picked",
            "[{\"name\":\"a.mkv\",\"size\":1},{\"name\":\"b.mkv\",\"size\":2},{\"name\":\"c.mkv\",\"size\":3}]",
        )
        .await
        .unwrap();
        // Index 7 is out of range and dropped; nothing else changes.
        pending_grabs::set_wanted_indices(&db, "picked", "[1,7]")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();

        let client = Arc::new(RecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        assert_eq!(sweep_once(&state).await.unwrap(), 1);
        let wanted = client.set_wanted_calls.lock().unwrap().clone();
        assert_eq!(
            wanted,
            vec![
                ("hash-picked".to_string(), vec![0, 2], false),
                ("hash-picked".to_string(), vec![1], true),
            ],
            "the unticked files go unwanted, the ticked one wanted"
        );
        assert_eq!(
            client.resume_calls.lock().unwrap().clone(),
            vec!["hash-picked".to_string()]
        );
    }

    /// The walkaway takes over a torrent that was in the client before the
    /// picker opened, as Confirm does, and not one whose selection was empty.
    #[tokio::test]
    async fn sweep_takes_over_a_torrent_the_preview_did_not_add() {
        for (we_added, selection, taken) in [(false, "[0]", 1), (true, "[0]", 0), (false, "[]", 0)]
        {
            let db = in_memory_pool().await;
            pending_grabs::create(
                &db,
                "held",
                "hash-held",
                "rtorrent",
                None,
                None,
                "{}",
                we_added,
                None,
            )
            .await
            .unwrap();
            pending_grabs::set_file_list(&db, "held", "[{\"name\":\"a.mkv\",\"size\":1}]")
                .await
                .unwrap();
            pending_grabs::set_wanted_indices(&db, "held", selection)
                .await
                .unwrap();
            sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
                .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
                .execute(&db)
                .await
                .unwrap();
            let client = Arc::new(RecordingClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));
            assert_eq!(sweep_once(&state).await.unwrap(), 1);
            assert_eq!(
                client.take_over_calls.lock().unwrap().len(),
                taken,
                "we_added={we_added} selection={selection}"
            );
        }
    }

    /// The release became a grab's download while the picker was open. The
    /// walkaway asks whose it is before asking the client, as Confirm does:
    /// another series' download is left exactly as it is, and this series' own
    /// is only added to, the pick joining the grab.
    #[tokio::test]
    async fn sweep_writes_no_selection_into_another_series_download() {
        for own in [false, true] {
            let db = in_memory_pool().await;
            let series = crate::test_support::seed_series(&db, 1, "Show").await;
            let other = crate::test_support::seed_series(&db, 2, "Other Show").await;
            let holder = if own { series } else { other };
            let grab = crate::models::grabbed_torrents::record_grab(
                &db,
                "hash-held",
                "[G] Show - 01-03",
                holder,
                &[1],
                true,
            )
            .await
            .unwrap()
            .unwrap();
            pending_grabs::create(
                &db,
                "picked-held",
                "hash-held",
                "qbittorrent",
                None,
                Some(series),
                "{\"title\":\"[G] Show - 01-03\"}",
                false,
                None,
            )
            .await
            .unwrap();
            pending_grabs::set_file_list(
                &db,
                "picked-held",
                "[{\"name\":\"a.mkv\",\"size\":1},{\"name\":\"b.mkv\",\"size\":2},{\"name\":\"c.mkv\",\"size\":3}]",
            )
            .await
            .unwrap();
            pending_grabs::set_wanted_indices(&db, "picked-held", "[1]")
                .await
                .unwrap();
            sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
                .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
                .execute(&db)
                .await
                .unwrap();
            let client = Arc::new(RecordingClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));

            assert_eq!(sweep_once(&state).await.unwrap(), 1);

            let wanted = client.set_wanted_calls.lock().unwrap().clone();
            let episodes: String =
                sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE id = ?")
                    .bind(grab)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            if own {
                assert_eq!(wanted, vec![("hash-held".to_string(), vec![1], true)]);
                assert_eq!(episodes, "[1,2,3]", "the pick joined the grab");
            } else {
                assert_eq!(wanted, vec![], "written into another series' download");
                assert!(client.resume_calls.lock().unwrap().is_empty());
                assert_eq!(episodes, "[1]");
            }
            assert!(client.delete_calls.lock().unwrap().is_empty());
            assert!(
                pending_grabs::get(&db, "picked-held")
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn sweep_cancels_an_abandoned_grab_whose_last_selection_was_empty() {
        // The picker posted `[]`: a cancel, which deletes the torrent this preview
        // added, leaves its files, and drops the row.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "empty",
            "hash-empty",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(&db, "empty", "[{\"name\":\"a.mkv\",\"size\":1}]")
            .await
            .unwrap();
        pending_grabs::set_wanted_indices(&db, "empty", "[]")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();

        let client = Arc::new(RecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        assert_eq!(sweep_once(&state).await.unwrap(), 1);
        assert_eq!(
            client.delete_calls.lock().unwrap().clone(),
            vec![("hash-empty".to_string(), false)],
            "the torrent this preview added goes, the download folder stays"
        );
        assert!(client.set_wanted_calls.lock().unwrap().is_empty());
        assert!(client.resume_calls.lock().unwrap().is_empty());
        assert!(
            pending_grabs::get(&db, "empty").await.unwrap().is_none(),
            "the row is dropped"
        );
    }

    #[tokio::test]
    async fn sweep_cancel_leaves_a_torrent_the_preview_did_not_add() {
        // `we_added_torrent = false`: the torrent was in the client
        // before the preview, so a cancel drops the row and touches
        // nothing else, as the Cancel button does.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "present",
            "hash-present",
            "qbittorrent",
            None,
            None,
            "{}",
            false,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(&db, "present", "[{\"name\":\"a.mkv\",\"size\":1}]")
            .await
            .unwrap();
        pending_grabs::set_wanted_indices(&db, "present", "[]")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();

        let client = Arc::new(RecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        assert_eq!(sweep_once(&state).await.unwrap(), 1);
        assert!(client.delete_calls.lock().unwrap().is_empty());
        assert!(client.set_wanted_calls.lock().unwrap().is_empty());
        assert!(client.resume_calls.lock().unwrap().is_empty());
        assert!(pending_grabs::get(&db, "present").await.unwrap().is_none());
    }

    /// The walkaway must reach the client the preview added the torrent to
    /// (`pending_grabs.download_client_id`), not the pool's default. Pool: id 1
    /// the default, id 2 the stamped one.
    #[tokio::test]
    async fn sweep_dispatches_to_pinned_client_not_default() {
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "pinned",
            "hash-pinned",
            "deluge",
            None,
            None,
            "{}",
            true,
            Some(2),
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(&db, "pinned", "[{\"name\":\"a.mkv\",\"size\":1}]")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();

        // Built by hand: `build_test_app_state` plants one client at id 1 as the
        // default, so `client_by_id(2)` would miss and a fall-through to the
        // default would go unnoticed.
        let default_client = Arc::new(RecordingClient::default());
        let pinned_client = Arc::new(RecordingClient::default());
        let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
            std::collections::HashMap::new();
        clients.insert(1, default_client.clone());
        clients.insert(2, pinned_client.clone());
        let pool = crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        let state = build_test_app_state(db.clone(), None);
        *state.download_clients.write().await = Arc::new(pool);

        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 1);

        let pinned_wanted = pinned_client.set_wanted_calls.lock().unwrap().clone();
        let pinned_resumed = pinned_client.resume_calls.lock().unwrap().clone();
        assert_eq!(
            pinned_wanted,
            vec![("hash-pinned".to_string(), vec![0], true)],
            "set_file_wanted must hit the PINNED client (id=2), not the default"
        );
        assert_eq!(
            pinned_resumed,
            vec!["hash-pinned".to_string()],
            "resume must hit the PINNED client (id=2), not the default"
        );

        // The default client must get nothing.
        let default_wanted = default_client.set_wanted_calls.lock().unwrap().clone();
        let default_resumed = default_client.resume_calls.lock().unwrap().clone();
        assert!(
            default_wanted.is_empty(),
            "default client must not see set_file_wanted; got {default_wanted:?}"
        );
        assert!(
            default_resumed.is_empty(),
            "default client must not see resume; got {default_resumed:?}"
        );
    }

    #[tokio::test]
    async fn sweep_skips_resume_when_set_file_wanted_fails() {
        // A failed `set_file_wanted` means no `resume`: on qBit every file would
        // still be at priority 0.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "stale",
            "hash-fail",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_file_list(&db, "stale", "[{\"name\":\"a.mkv\",\"size\":1}]")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();

        let client = Arc::new(RecordingClient {
            set_wanted_fails: true,
            ..Default::default()
        });
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 1);
        assert!(pending_grabs::get(&db, "stale").await.unwrap().is_none());

        assert_eq!(
            client.set_wanted_calls.lock().unwrap().len(),
            1,
            "set_file_wanted should have been attempted once"
        );
        assert!(
            client.resume_calls.lock().unwrap().is_empty(),
            "resume must NOT be called after set_file_wanted failure (qBit asymmetry)"
        );
    }

    #[tokio::test]
    async fn sweep_evicts_errored_rows_without_attempting_autocommit() {
        // A row with an `error_message` is never committed.
        let db = in_memory_pool().await;
        pending_grabs::create(
            &db,
            "errored",
            "hash-err",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        pending_grabs::set_error(&db, "errored", "metadata fetch timed out")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ?")
            .bind(now_unix() - HEARTBEAT_TTL_SECS - 5)
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let count = sweep_once(&state).await.unwrap();
        assert_eq!(count, 1);
        assert!(pending_grabs::get(&db, "errored").await.unwrap().is_none());
    }

    /// A database in a file, which one connection can lock for the others. A
    /// write waits only a moment for the lock.
    async fn lockable_pool() -> (sqlx::SqlitePool, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.path().join("ryokan.db"))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Off)
            .busy_timeout(Duration::from_millis(50));
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .unwrap();
        crate::models::migrate(&db).await.unwrap();
        (db, dir)
    }

    /// A walkaway from a three-file pack with two files ticked. Returns the
    /// series.
    async fn walkaway(db: &sqlx::SqlitePool, preview_id: &str) -> i64 {
        // A commit starts auto-expand, which asks the metadata providers.
        for base in [
            "RYOKAN_ANILIST_API_BASE",
            "JIKAN_API_BASE",
            "RYOKAN_KITSU_API_BASE",
        ] {
            unsafe { std::env::set_var(base, "http://127.0.0.1:9") };
        }
        let series = crate::test_support::seed_series(db, 305, "Pack Series").await;
        pending_grabs::create(
            db,
            preview_id,
            "hash-pack",
            "transmission",
            None,
            Some(series),
            r#"{"title":"[Group] Pack Series - 01-03 [1080p]","is_batch":true}"#,
            true,
            None,
        )
        .await
        .unwrap();
        let files = [1, 2, 3].map(|n| {
            let name = format!("[Group] Pack Series - {n:02} [1080p].mkv");
            serde_json::json!({"name": name, "size": 1})
        });
        pending_grabs::set_file_list(db, preview_id, &serde_json::json!(files).to_string())
            .await
            .unwrap();
        pending_grabs::set_wanted_indices(db, preview_id, "[0,1]")
            .await
            .unwrap();
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = 0")
            .execute(db)
            .await
            .unwrap();
        series
    }

    /// The database refuses every new grab, and only that.
    async fn refuse_grabs(db: &sqlx::SqlitePool) {
        sqlx::query(
            "CREATE TRIGGER busy BEFORE INSERT ON grabbed_torrents \
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
        )
        .execute(db)
        .await
        .unwrap();
    }

    async fn take_grabs(db: &sqlx::SqlitePool) {
        sqlx::query("DROP TRIGGER busy").execute(db).await.unwrap();
    }

    async fn grabs(db: &sqlx::SqlitePool) -> Vec<(i64, String, String)> {
        sqlx::query_as("SELECT series_id, state, episode_numbers FROM grabbed_torrents")
            .fetch_all(db)
            .await
            .unwrap()
    }

    /// The database was busy when the grab of a started torrent was to be
    /// recorded. The next pass records it, and asks nothing of the client: the
    /// torrent runs. Busy for that one write, and for the whole pass.
    #[tokio::test]
    async fn a_grab_a_busy_database_refused_is_recorded_on_the_next_pass() {
        for whole_pass in [false, true] {
            let id = format!("busy-{whole_pass}");
            let (db, _dir) = if whole_pass {
                let (db, dir) = lockable_pool().await;
                (db, Some(dir))
            } else {
                (in_memory_pool().await, None)
            };
            let series = walkaway(&db, &id).await;
            let client = Arc::new(RecordingClient::default());
            let state = build_test_app_state(db.clone(), Some(client.clone()));

            if whole_pass {
                let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
                assert_eq!(sweep_once(&state).await, Ok(0));
                writer.rollback().await.unwrap();
            } else {
                refuse_grabs(&db).await;
                assert_eq!(sweep_once(&state).await, Ok(0));
                take_grabs(&db).await;
            }
            assert_eq!(grabs(&db).await, [], "{id}");
            assert!(
                pending_grabs::get(&db, &id).await.unwrap().is_some(),
                "{id}: nothing else says that the running torrent is a grab"
            );
            assert_eq!(*client.resume_calls.lock().unwrap(), ["hash-pack"]);
            let chosen = client.set_wanted_calls.lock().unwrap().clone();

            assert_eq!(sweep_once(&state).await, Ok(1), "{id}");
            assert_eq!(
                grabs(&db).await,
                [(series, "pending".to_string(), "[1,2]".to_string())],
                "{id}"
            );
            assert!(pending_grabs::get(&db, &id).await.unwrap().is_none());
            assert_eq!(
                *client.resume_calls.lock().unwrap(),
                ["hash-pack"],
                "{id}: started once"
            );
            assert_eq!(*client.set_wanted_calls.lock().unwrap(), chosen, "{id}");
        }
    }

    /// The picker was opened on the release again in between and left with
    /// another file ticked: that one is what downloads and what is recorded.
    #[tokio::test]
    async fn a_selection_changed_since_the_refused_grab_reaches_the_client() {
        let db = in_memory_pool().await;
        let series = walkaway(&db, "repicked").await;
        let client = Arc::new(RecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client.clone()));
        refuse_grabs(&db).await;
        assert_eq!(sweep_once(&state).await, Ok(0));
        take_grabs(&db).await;
        client.set_wanted_calls.lock().unwrap().clear();

        pending_grabs::set_wanted_indices(&db, "repicked", "[2]")
            .await
            .unwrap();
        assert_eq!(sweep_once(&state).await, Ok(1));
        assert_eq!(
            *client.set_wanted_calls.lock().unwrap(),
            [
                ("hash-pack".to_string(), vec![0, 1], false),
                ("hash-pack".to_string(), vec![2], true),
            ]
        );
        assert_eq!(
            grabs(&db).await,
            [(series, "pending".to_string(), "[3]".to_string())]
        );
    }

    /// A grab that can never be recorded does not keep its preview, which
    /// would hold the release's next grab up.
    #[tokio::test]
    async fn a_grab_for_a_series_that_is_gone_is_not_tried_again() {
        let db = in_memory_pool().await;
        walkaway(&db, "orphan").await;
        sqlx::query("DELETE FROM series")
            .execute(&db)
            .await
            .unwrap();
        let client = Arc::new(RecordingClient::default());
        let state = build_test_app_state(db.clone(), Some(client));

        assert_eq!(sweep_once(&state).await, Ok(1));
        assert_eq!(grabs(&db).await, []);
        assert!(pending_grabs::get(&db, "orphan").await.unwrap().is_none());
    }
}
