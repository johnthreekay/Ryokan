//! Bulk library operations (issue #125).
//!
//! Per-series actions Ryokan supports today are "click a thing per row,"
//! which scales poorly past two series. This module ships the JSON-API
//! surface for bulk changes, starting with bulk monitor; subsequent PRs
//! layer bulk re-search, bulk delete, bulk finished-mode, and bulk
//! upgrades on top of the same `BulkOutcome` shape.
//!
//! ## Per-series failure isolation
//!
//! Every endpoint returns a structured outcome:
//!
//! ```json
//! { "succeeded": [1, 2, 5, 7], "failed": [{ "series_id": 9, "reason": "..." }] }
//! ```
//!
//! A per-series failure (DB error on series 9, missing folder, download
//! client unreachable) is captured and the loop continues. All-or-nothing
//! semantics would be wrong here — a single broken-folder series shouldn't
//! block 49 valid operations from succeeding. The frontend renders a
//! partial-failure toast + click-for-detail modal so the user sees which
//! IDs failed and why.
//!
//! ## Empty selection is a 200 no-op
//!
//! Defense-in-depth: a request with an empty `series_ids` array returns
//! 200 with empty `succeeded` / `failed` arrays. The toolbar UI is
//! supposed to be hidden when nothing's selected, but a race-during-
//! deselect or a JS bug could still send `{ "series_ids": [] }`. Don't
//! 400 — a benign no-op is the right shape, and validates only that the
//! request body deserialized.
//!
//! ## Audit logging
//!
//! After the per-series loop completes, each endpoint writes one
//! batch-summary `LogCategory::Library` entry: succeeded / failed counts
//! plus the failed IDs inline. Per-series log lines would flood System
//! → Logs at 200-item bulk re-search; the single summary is the
//! auditable "did the bulk action I did yesterday touch series X?"
//! answer without drowning the filter.

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, series};
use crate::services::logger;

/// Per-series outcome envelope returned from synchronous bulk endpoints.
/// Async endpoints (bulk re-search) return a `ProgressRegistry` job ID
/// instead and surface this same shape on the progress-completion event.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkOutcome {
    pub succeeded: Vec<i64>,
    pub failed: Vec<BulkFailure>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkFailure {
    pub series_id: i64,
    pub reason: String,
    /// Bulk delete only: the series row is gone although the cleanup
    /// was partial (folder kept, refused or not deletable, a download
    /// the client would not drop). `reason` then says what was left
    /// behind, and there is nothing to retry: the page removes the
    /// card instead of keeping it selected as a failure.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct BulkMonitorRequest {
    pub series_ids: Vec<i64>,
    /// Monitor mode value (`all` / `future` / `missing` / `existing` /
    /// `future_seasons` / `none`) or the [`MONITOR_MODE_SYNC_SENTINEL`]
    /// string `"sync"`. Picking the sentinel clears the per-series
    /// manual-override flag and starts one watch-list pass for the
    /// whole selection, which computes the modes; any other value pins
    /// the mode and sets the manual-override flag.
    ///
    /// [`MONITOR_MODE_SYNC_SENTINEL`]: super::crud::MONITOR_MODE_SYNC_SENTINEL
    pub mode: String,
}

/// `POST /api/library/bulk/monitor` — apply the same monitor-mode change
/// to a list of series. Reuses `crud::apply_monitor_mode` per-series so
/// the sentinel-clear and pin-mode branches stay in lockstep with the
/// per-series handler.
#[utoipa::path(
    post,
    path = "/api/library/bulk/monitor",
    tag = "Library",
    summary = "Bulk-set monitor mode",
    request_body = BulkMonitorRequest,
    responses(
        (status = 200, description = "Outcome envelope; check `failed` for per-series errors", body = BulkOutcome),
    ),
)]
pub async fn bulk_monitor(
    State(state): State<AppState>,
    Json(req): Json<BulkMonitorRequest>,
) -> Json<BulkOutcome> {
    if req.series_ids.is_empty() {
        return Json(BulkOutcome {
            succeeded: vec![],
            failed: vec![],
        });
    }

    let mut succeeded = Vec::with_capacity(req.series_ids.len());
    let mut failed = Vec::new();
    for series_id in &req.series_ids {
        match super::crud::apply_monitor_mode(&state.db, *series_id, &req.mode).await {
            Ok(()) => succeeded.push(*series_id),
            Err(reason) => failed.push(BulkFailure {
                series_id: *series_id,
                reason,
                removed: false,
            }),
        }
    }

    let failed_ids: Vec<i64> = failed.iter().map(|f| f.series_id).collect();
    // Log the canonical mode so the trail matches per-row's
    // `set_monitoring` log line — that handler logs
    // `MonitorMode::from_str(...).as_str()` (lowercase known value).
    // Without this both `mode=ALL` and `mode=all` could land in the
    // log depending on which path the user took, which makes the
    // System → Logs filter brittle. Sentinel passes through verbatim
    // because `MonitorMode::from_str` would coerce it to `future`.
    let canonical_mode: &str = if req.mode == super::crud::MONITOR_MODE_SYNC_SENTINEL {
        super::crud::MONITOR_MODE_SYNC_SENTINEL
    } else {
        crate::models::monitoring::MonitorMode::from_str(&req.mode).as_str()
    };
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "Bulk monitor change: {} succeeded, {} failed",
            succeeded.len(),
            failed.len()
        ),
        &format!(
            "action=monitor_set mode={} failed_ids={:?}",
            canonical_mode, failed_ids
        ),
    )
    .await;

    // What follows from the choice, once for the whole selection and
    // not waited for: the list's statuses for a sync choice, the
    // sequel check for Future Seasons (`crud::apply_monitor_choice`
    // does the same for one series).
    if !succeeded.is_empty() {
        if req.mode == super::crud::MONITOR_MODE_SYNC_SENTINEL {
            let sync_state = state.clone();
            tokio::spawn(async move {
                crate::services::external_sync::sync_after_choice(&sync_state).await;
            });
        } else if canonical_mode == crate::models::monitoring::MonitorMode::FutureSeasons.as_str() {
            let check_state = state.clone();
            let ids = succeeded.clone();
            tokio::spawn(async move {
                for id in ids {
                    crate::services::future_seasons::check_series(&check_state, id).await;
                }
            });
        }
    }

    Json(BulkOutcome { succeeded, failed })
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct BulkRefreshRequest {
    pub series_ids: Vec<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct BulkRefreshQuery {
    /// The id the page follows the job with on `/api/progress/{id}`.
    #[serde(default)]
    pub progress_id: Option<String>,
}

/// One Refresh selected at a time: a second one while the first runs
/// is answered 409, as a second wanted search is
/// (`handlers::wanted::WANTED_SEARCH_LOCK`). The guard moves into the
/// detached task, so it is held until the last series is done.
pub static BULK_REFRESH_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// `POST /api/library/bulk/refresh?progress_id=<id>`: Refresh and scan
/// for a list of series, the library toolbar's "Refresh selected".
/// Each series gets what the series page's Refresh and scan does
/// (`crud::refresh_one_series`: metadata and air dates fetched again,
/// the classify scan started), one after another, since the providers
/// pace requests anyway.
///
/// A background job. The answer is 202 at once, and the work runs in a
/// detached task that reports on the progress id: a line per series,
/// then one terminal line with how many were refreshed and, if any
/// failed, the first reason. It used to run inside the request, which
/// for a long selection is many minutes: a reverse proxy cut the
/// request off, the page said the refresh had failed, and it carried
/// on unseen. The same line goes to the log.
#[utoipa::path(
    post,
    path = "/api/library/bulk/refresh",
    tag = "Library",
    summary = "Refresh and scan a list of series",
    description = "Starts a background refresh of the listed series, one after another. Pass ?progress_id= to follow it on /api/progress/{id}. 409 while another is running.",
    request_body = BulkRefreshRequest,
    responses(
        (status = 202, description = "Started", body = serde_json::Value),
        (status = 400, description = "No series listed", body = serde_json::Value),
        (status = 409, description = "A refresh of selected series is already running", body = serde_json::Value),
    ),
)]
pub async fn bulk_refresh(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<BulkRefreshQuery>,
    Json(req): Json<BulkRefreshRequest>,
) -> axum::response::Response {
    use crate::services::progress;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let mut seen = std::collections::HashSet::new();
    let series_ids: Vec<i64> = req
        .series_ids
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect();
    if series_ids.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "message": "No series to refresh."})),
        )
            .into_response();
    }
    let Ok(guard) = BULK_REFRESH_LOCK.try_lock() else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "ok": false,
                "message": "A refresh of selected series is already running. Wait for it to finish."
            })),
        )
            .into_response();
    };
    let handle = match progress::sanitize_progress_id(q.progress_id.as_deref()) {
        Some(id) => Some(state.progress.register(id).await),
        None => None,
    };

    let queued = series_ids.len();
    let task_state = state.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let state = task_state;
        let total = series_ids.len();
        let loop_state = state.clone();
        let loop_handle = handle.clone();
        // The loop runs in its own task so a panic inside one refresh
        // still ends with a terminal event: a toast with no end would
        // spin for good.
        let loop_task = tokio::spawn(async move {
            let state = loop_state;
            let mut refreshed = 0usize;
            let mut failures: Vec<(i64, String)> = Vec::new();
            for (i, series_id) in series_ids.into_iter().enumerate() {
                let result = match series::get_by_id(&state.db, series_id).await {
                    Ok(Some(tracked)) => {
                        if let Some(h) = &loop_handle {
                            h.emit(
                                "refresh",
                                "info",
                                format!("Refreshing {}", tracked.title),
                                Some(format!("{} of {total}", i + 1)),
                                false,
                            )
                            .await;
                        }
                        super::crud::refresh_one_series(&state, tracked)
                            .await
                            .map_err(|(_, message)| message)
                    }
                    Ok(None) => Err("Series not found".to_string()),
                    Err(e) => Err(format!("lookup: {e}")),
                };
                match result {
                    Ok(()) => refreshed += 1,
                    Err(reason) => failures.push((series_id, reason)),
                }
            }
            (refreshed, failures)
        });
        // The ids go to the log only; the toast is for a person.
        let mut failed_ids: Vec<i64> = Vec::new();
        let (summary, detail, kind) = match loop_task.await {
            Ok((refreshed, failures)) if failures.is_empty() => (
                format!("{refreshed} series refreshed"),
                String::new(),
                "success",
            ),
            Ok((refreshed, failures)) => {
                failed_ids = failures.iter().map(|(id, _)| *id).collect();
                (
                    format!("{refreshed} refreshed, {} failed", failures.len()),
                    format!("First failure: {}", failures[0].1),
                    if refreshed > 0 { "warn" } else { "error" },
                )
            }
            Err(join_error) => (
                format!("Refresh of selected series stopped early: {join_error}"),
                String::new(),
                "error",
            ),
        };
        let title = format!("Refresh selected: {summary}");
        let logged = if failed_ids.is_empty() {
            detail.clone()
        } else {
            format!("{detail} failed_ids={failed_ids:?}")
        };
        if kind == "error" {
            logger::error(&state.db, LogCategory::Library, &title, &logged).await;
        } else {
            logger::info(&state.db, LogCategory::Library, &title, &logged).await;
        }
        if let Some(h) = &handle {
            let body = (!detail.is_empty()).then_some(detail);
            h.emit("done", kind, summary, body, true).await;
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"ok": true, "queued": queued})),
    )
        .into_response()
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct BulkDeleteRequest {
    pub series_ids: Vec<i64>,
    /// When true, also walks `grabbed_torrents` for each series and
    /// asks the resolved download client to drop the torrent + its
    /// files, then recursively removes the on-disk folder under
    /// `media_root/<folder_name>`. When false, only the database
    /// rows for the series are removed (cascade + `rss_seen`
    /// NULL-out via [`series::remove`]); files stay on disk and
    /// active torrents stay in their download clients.
    pub delete_files: bool,
    /// Take each series out of the library. Default true, which is
    /// what this endpoint always did. False with `delete_files: true`
    /// deletes a series' files and downloads and keeps the series: its
    /// episodes go back to missing, and its grab history and blocklist
    /// stay. False with `delete_files: false` asks for nothing and
    /// does nothing.
    #[serde(default = "default_true")]
    pub remove_series: bool,
    /// Keep each series off the AniList / MAL watch-list sync after
    /// the removal (Sonarr's "add list exclusion"). Default false.
    /// Only for a series that is removed.
    #[serde(default)]
    pub add_exclusion: bool,
}

fn default_true() -> bool {
    true
}

/// `POST /api/library/bulk/delete` — remove a list of series from the
/// library. Per-series cleanup runs in a loop; failures don't abort
/// the batch.
///
/// With a recycle bin configured (#123), `delete_files: true` moves
/// each series folder into its own recycle entry via
/// `cleanup_series_files`; with no bin it is a permanent unlink and
/// the confirmation modal says so.
#[utoipa::path(
    post,
    path = "/api/library/bulk/delete",
    tag = "Library",
    summary = "Bulk-remove series from library",
    request_body = BulkDeleteRequest,
    responses(
        (status = 200, description = "Outcome envelope; check `failed` for per-series errors", body = BulkOutcome),
    ),
)]
pub async fn bulk_delete(
    State(state): State<AppState>,
    Json(req): Json<BulkDeleteRequest>,
) -> Json<BulkOutcome> {
    if req.series_ids.is_empty() || !(req.remove_series || req.delete_files) {
        return Json(BulkOutcome {
            succeeded: vec![],
            failed: vec![],
        });
    }

    // Resolve media_root once at the top — bulk delete pays a single
    // config fetch instead of N when delete_files is true. Returns
    // None when config isn't loaded (shouldn't happen post-setup; we
    // guard rather than crash).
    let (media_root, recycle_bin_path): (Option<String>, String) = if req.delete_files {
        match config::get_config(&state.db).await.ok().flatten() {
            Some(c) => (Some(c.media_root), c.recycle_bin_path),
            None => (None, String::new()),
        }
    } else {
        (None, String::new())
    };

    // Each series once: the second pass over a repeated id found no
    // row and reported it removed beside the first pass's failure.
    let mut seen = std::collections::HashSet::new();
    let series_ids: Vec<i64> = req
        .series_ids
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect();

    let mut succeeded = Vec::with_capacity(series_ids.len());
    let mut failed = Vec::new();
    for series_id in &series_ids {
        // Read before the row goes, written only after it is gone.
        let exclusion = if req.add_exclusion && req.remove_series {
            super::crud::sync_exclusion_snapshot(&state.db, *series_id).await
        } else {
            None
        };
        let outcome = if req.remove_series {
            delete_one_series(
                &state,
                *series_id,
                req.delete_files,
                media_root.as_deref(),
                &recycle_bin_path,
            )
            .await
        } else {
            delete_one_series_files(&state, *series_id, media_root.as_deref(), &recycle_bin_path)
                .await
        };
        match outcome {
            Ok(()) => {
                if let Some(snapshot) = exclusion {
                    super::crud::record_sync_exclusion(&state.db, snapshot).await;
                }
                succeeded.push(*series_id)
            }
            Err(failure) => {
                // The row is gone, so the exclusion the user ticked
                // applies: without it the next watch-list sync added
                // the series straight back.
                if failure.removed
                    && let Some(snapshot) = exclusion
                {
                    super::crud::record_sync_exclusion(&state.db, snapshot).await;
                }
                failed.push(BulkFailure {
                    series_id: *series_id,
                    reason: failure.reason,
                    removed: failure.removed,
                })
            }
        }
    }

    let failed_ids: Vec<i64> = failed.iter().map(|f| f.series_id).collect();
    let leftovers = failed.iter().filter(|f| f.removed).count();
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "Bulk delete: {} succeeded, {} failed",
            succeeded.len(),
            failed.len()
        ),
        &format!(
            "action=delete remove_series={} delete_files={} failed_ids={:?} removed_with_leftovers={}",
            req.remove_series, req.delete_files, failed_ids, leftovers
        ),
    )
    .await;

    Json(BulkOutcome { succeeded, failed })
}

/// Why a series sits in `BulkOutcome.failed` after a bulk delete, and
/// whether its row went anyway (`BulkFailure.removed`).
struct DeleteFailure {
    reason: String,
    removed: bool,
}

impl DeleteFailure {
    /// Nothing was removed; the series is still in the library.
    fn kept(reason: String) -> Self {
        Self {
            reason,
            removed: false,
        }
    }
}

/// The worker for a series that stays ("Delete files" without "Remove
/// from Ryokan"): its downloads are removed from their clients, its
/// folder goes the way the recycle-bin setting says, its live grabs are
/// marked removed and its episode tags cleared, so every episode reads
/// as missing again. Monitoring is left as it is: a monitored episode
/// is wanted again, as it is after a single episode's file is deleted.
/// A cleanup that left something behind is a failure with its reason;
/// the tags are cleared all the same, since the folder is what decides
/// whether an episode is here.
async fn delete_one_series_files(
    state: &AppState,
    series_id: i64,
    media_root: Option<&str>,
    recycle_bin_path: &str,
) -> Result<(), DeleteFailure> {
    let tracked = series::get_by_id(&state.db, series_id)
        .await
        .map_err(|e| DeleteFailure::kept(format!("lookup: {e}")))?
        .ok_or_else(|| DeleteFailure::kept("Series not found".to_string()))?;
    let report = super::cleanup::cleanup_series_files_keeping_series(
        state,
        series_id,
        &tracked.folder_name,
        &tracked.title,
        media_root,
        recycle_bin_path,
    )
    .await
    .map_err(DeleteFailure::kept)?;

    // The tags go only when the folder did (recycled, removed, or
    // already missing). A folder that was kept (another series shares
    // it, the path guard refused it, the delete failed) still holds
    // the files, and their tags are what says so.
    if matches!(report.folder_status, "recycled" | "removed" | "missing") {
        let tagged: Vec<i32> = crate::models::episode_tags::get_for_series(&state.db, series_id)
            .await
            .map(|tags| tags.into_keys().collect())
            .map_err(|e| DeleteFailure::kept(format!("read episode tags: {e}")))?;
        // The grab history is marked removed and the unpinned tags go.
        if let Err(e) =
            crate::models::episode_tags::clear_tags_for_removal(&state.db, series_id, &tagged).await
        {
            return Err(DeleteFailure::kept(format!("clear episode tags: {e}")));
        }
        // That helper is for a download that went away, so it leaves a
        // pinned row's state alone: the file may still be on disk. Here
        // the file is gone, and a pinned episode left `completed` kept
        // reading as on disk. `clear_episode_tag` is what deleting one
        // episode's file uses, and it resets the pinned row too.
        for episode in tagged {
            if let Err(e) =
                crate::models::episode_tags::clear_episode_tag(&state.db, series_id, episode).await
            {
                return Err(DeleteFailure::kept(format!("clear episode tags: {e}")));
            }
        }
    }
    if report.is_clean() {
        Ok(())
    } else {
        Err(DeleteFailure::kept(report.partial_failure_reason()))
    }
}

/// Per-series delete worker for [`bulk_delete`]. Returns a `Result`
/// so the loop can collect failures into `BulkOutcome.failed`
/// without aborting the batch.
///
/// Order of operations: torrent-client + folder cleanup via the
/// shared [`super::cleanup::cleanup_series_files`] helper (which the
/// per-row [`super::crud::remove_series`] handler also uses), then
/// `series::remove` for the DB cascade. If the DB cascade ran first,
/// the helper's `grabbed_torrents` lookup would return nothing (FK
/// cascade dropped the rows) and active torrents would orphan.
///
/// Partial cleanup failures (folder refused / error, per-grab client
/// errors) are surfaced as a `BulkFailure.reason` rather than counted
/// as success — user needs to know when their `delete_files=true`
/// request didn't actually remove the files. The row is removed all
/// the same, and `DeleteFailure.removed` says so.
async fn delete_one_series(
    state: &AppState,
    series_id: i64,
    delete_files: bool,
    media_root: Option<&str>,
    recycle_bin_path: &str,
) -> Result<(), DeleteFailure> {
    if delete_files {
        // Look up the series row for `folder_name` (and to detect
        // stale-tab IDs where the row no longer exists). Per-row's
        // handler does the same lookup; bulk has to do it too
        // because the helper takes `folder_name: &str`.
        let tracked = series::get_by_id(&state.db, series_id)
            .await
            .map_err(|e| DeleteFailure::kept(format!("lookup: {e}")))?;
        let folder_name = tracked
            .as_ref()
            .map(|t| t.folder_name.as_str())
            .unwrap_or("");
        let series_title = tracked.as_ref().map(|t| t.title.as_str()).unwrap_or("");

        let report = super::cleanup::cleanup_series_files(
            state,
            series_id,
            folder_name,
            series_title,
            media_root,
            recycle_bin_path,
        )
        .await
        .map_err(DeleteFailure::kept)?;
        if !report.is_clean() {
            // Don't `?` — DB cascade still runs even on partial
            // cleanup so the library entry disappears (matches
            // per-row behavior; user asked for delete and we
            // honor that). Surface the partial-failure detail so
            // the user sees what didn't get cleaned. If `series::remove`
            // *also* fails, concat both — the upstream
            // traversal-refused / seed-rule signal is more interesting
            // than the bare sqlx error and should land in the failure
            // modal regardless.
            let reason = report.partial_failure_reason();
            if let Err(e) = super::cleanup::remove_series_row(state, series_id, true).await {
                return Err(DeleteFailure::kept(format!(
                    "{reason}; db remove after partial cleanup: {e}"
                )));
            }
            return Err(DeleteFailure {
                reason,
                removed: true,
            });
        }
    }

    // DB cascade. `series::remove` is the canonical path; it does
    // the rss_seen NULL-out + every other FK-cascading delete.
    super::cleanup::remove_series_row(state, series_id, delete_files)
        .await
        .map_err(|e| DeleteFailure::kept(format!("db remove: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;
    use sqlx::SqlitePool;

    /// Insert a minimal series row sufficient for the monitor-mode
    /// write paths to succeed. Returns the inserted id.
    async fn insert_series(pool: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO series (anilist_id, title, monitor_mode, monitor_mode_manual_override)
             VALUES (?, ?, 'future', 0)
             RETURNING id",
        )
        .bind(anilist_id)
        .bind(title)
        .fetch_one(pool)
        .await
        .unwrap();
        row.0
    }

    /// Read back the (mode, override_flag) tuple for assertions.
    async fn read_monitor_state(pool: &SqlitePool, series_id: i64) -> (String, bool) {
        let row: (String, bool) = sqlx::query_as(
            "SELECT monitor_mode, monitor_mode_manual_override FROM series WHERE id = ?",
        )
        .bind(series_id)
        .fetch_one(pool)
        .await
        .unwrap();
        row
    }

    #[tokio::test]
    async fn bulk_monitor_applies_mode_to_every_id() {
        let pool = in_memory_pool().await;
        let a = insert_series(&pool, 1, "A").await;
        let b = insert_series(&pool, 2, "B").await;
        let c = insert_series(&pool, 3, "C").await;

        let req = BulkMonitorRequest {
            series_ids: vec![a, b, c],
            mode: "all".to_string(),
        };
        let state = crate::test_support::build_test_app_state(pool.clone(), None);
        let Json(outcome) = bulk_monitor(axum::extract::State(state), Json(req)).await;

        assert_eq!(outcome.succeeded.len(), 3);
        assert!(outcome.failed.is_empty());
        for id in [a, b, c] {
            let (mode, override_flag) = read_monitor_state(&pool, id).await;
            assert_eq!(mode, "all");
            assert!(
                override_flag,
                "explicit-mode bulk should set the manual-override flag"
            );
        }
    }

    #[tokio::test]
    async fn bulk_monitor_sync_sentinel_clears_override_without_touching_mode() {
        // Sentinel posture: clear `monitor_mode_manual_override`,
        // leave `monitor_mode` alone (next sync tick fixes it).
        // Tested separately because this branch silently drives
        // different behavior than an explicit mode change.
        let pool = in_memory_pool().await;
        let id = insert_series(&pool, 1, "A").await;
        // Pre-stamp it with an override so the sentinel has something
        // to clear.
        sqlx::query(
            "UPDATE series SET monitor_mode = 'all', monitor_mode_manual_override = 1 WHERE id = ?",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();

        let req = BulkMonitorRequest {
            series_ids: vec![id],
            mode: super::super::crud::MONITOR_MODE_SYNC_SENTINEL.to_string(),
        };
        let state = crate::test_support::build_test_app_state(pool.clone(), None);
        let Json(outcome) = bulk_monitor(axum::extract::State(state), Json(req)).await;

        assert_eq!(outcome.succeeded, vec![id]);
        assert!(outcome.failed.is_empty());
        let (mode, override_flag) = read_monitor_state(&pool, id).await;
        assert_eq!(mode, "all", "sentinel should NOT change the mode");
        assert!(!override_flag, "sentinel should clear the override flag");
    }

    #[tokio::test]
    async fn bulk_monitor_isolates_per_series_failures() {
        // Mix a real id with a non-existent one. After PR #164's
        // preflight existence check, the missing id lands in
        // `failed` (not silently swallowed), so the real id still
        // writes successfully and the loop-continues-on-error
        // contract is pinned in BOTH directions: real id in
        // succeeded, missing id in failed.
        let pool = in_memory_pool().await;
        let a = insert_series(&pool, 1, "A").await;
        let req = BulkMonitorRequest {
            series_ids: vec![a, 99999],
            mode: "missing".to_string(),
        };
        let state = crate::test_support::build_test_app_state(pool.clone(), None);
        let Json(outcome) = bulk_monitor(axum::extract::State(state), Json(req)).await;
        assert!(outcome.succeeded.contains(&a));
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].series_id, 99999);
        assert!(
            outcome.failed[0].reason.contains("no longer exists"),
            "expected stale-id failure reason, got: {}",
            outcome.failed[0].reason
        );
        // Real id wrote successfully.
        let (mode, _) = read_monitor_state(&pool, a).await;
        assert_eq!(mode, "missing");
    }

    #[tokio::test]
    async fn bulk_monitor_empty_selection_is_200_noop() {
        let pool = in_memory_pool().await;
        let req = BulkMonitorRequest {
            series_ids: vec![],
            mode: "all".to_string(),
        };
        let state = crate::test_support::build_test_app_state(pool, None);
        let Json(outcome) = bulk_monitor(axum::extract::State(state), Json(req)).await;
        assert!(outcome.succeeded.is_empty());
        assert!(outcome.failed.is_empty());
    }

    #[tokio::test]
    async fn bulk_delete_removes_db_rows_when_delete_files_false() {
        // Covers the "remove from library only" path: rows go from
        // `series` (and cascade across the FK graph), files stay
        // on disk. delete_files=false also skips the
        // grabbed_torrents walk, so this test doesn't need a
        // download client mock.
        let pool = in_memory_pool().await;
        let a = insert_series(&pool, 1, "A").await;
        let b = insert_series(&pool, 2, "B").await;

        let req = BulkDeleteRequest {
            series_ids: vec![a, b],
            delete_files: false,
            remove_series: true,
            add_exclusion: false,
        };
        let state = crate::test_support::build_test_app_state(pool.clone(), None);
        let Json(outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;

        assert_eq!(outcome.succeeded.len(), 2);
        assert!(outcome.failed.is_empty());
        for id in [a, b] {
            let exists: Option<(i64,)> = sqlx::query_as("SELECT id FROM series WHERE id = ?")
                .bind(id)
                .fetch_optional(&pool)
                .await
                .unwrap();
            assert!(exists.is_none(), "series {id} should be DB-removed");
        }
    }

    #[tokio::test]
    async fn bulk_delete_empty_selection_is_200_noop() {
        let pool = in_memory_pool().await;
        let req = BulkDeleteRequest {
            series_ids: vec![],
            delete_files: false,
            remove_series: true,
            add_exclusion: false,
        };
        let state = crate::test_support::build_test_app_state(pool, None);
        let Json(outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;
        assert!(outcome.succeeded.is_empty());
        assert!(outcome.failed.is_empty());
    }

    /// Persist a `Config` row with the given media_root for the
    /// path-traversal test. The bulk handler reads `cfg.media_root`
    /// once up front when `delete_files=true` and feeds it into
    /// `cleanup_series_files` for the canonicalize+starts_with guard.
    async fn save_media_root(db: &SqlitePool, media_root: &str) {
        let cfg = crate::models::config::Config {
            media_root: media_root.to_string(),
            ..Default::default()
        };
        crate::models::config::save_config(db, &cfg)
            .await
            .expect("save config");
    }

    /// "Delete files" without "Remove from Ryokan": the folder and the
    /// downloads go, the series stays, its episodes read as missing
    /// again, and its grab history is kept, the blocklist with it.
    #[tokio::test]
    async fn bulk_delete_files_only_keeps_the_series_and_its_blocklist() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let media_root = tmp.path().join("media");
        let folder = media_root.join("Show");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("Show - S01E01.mkv"), b"video").unwrap();

        let pool = in_memory_pool().await;
        let series_id = insert_series(&pool, 1001, "Show").await;
        sqlx::query("UPDATE series SET folder_name = 'Show' WHERE id = ?")
            .bind(series_id)
            .execute(&pool)
            .await
            .unwrap();
        // No hash on either grab (as for usenet), so no download client
        // has to be asked.
        for state in ["imported", "failed"] {
            sqlx::query(
                "INSERT INTO grabbed_torrents (series_id, hash, torrent_name, episode_numbers, state) \
                 VALUES (?, '', ?, '[1]', ?)",
            )
            .bind(series_id)
            .bind(format!("[Group] Show - 01 ({state})"))
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        crate::models::episode_tags::record_grab(
            &pool,
            series_id,
            1,
            &crate::services::source::ClassificationResult::unknown(),
            "[Group] Show - 01",
            "Group",
            0,
            false,
        )
        .await
        .unwrap();
        // A second episode whose quality is pinned. A download going
        // away leaves such a row alone; a file going away must not, or
        // the episode keeps reading as on disk.
        crate::models::episode_tags::record_grab(
            &pool,
            series_id,
            2,
            &crate::services::source::ClassificationResult::unknown(),
            "[Group] Show - 02",
            "Group",
            0,
            false,
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE episode_quality_tags SET manual_override = 1, state = 'completed' \
             WHERE series_id = ? AND episode_number = 2",
        )
        .bind(series_id)
        .execute(&pool)
        .await
        .unwrap();
        save_media_root(&pool, media_root.to_str().unwrap()).await;
        let state = crate::test_support::build_test_app_state(pool.clone(), None);

        let req = BulkDeleteRequest {
            series_ids: vec![series_id],
            delete_files: true,
            remove_series: false,
            // Asked for, and ignored: nothing is removed from the
            // library, so there is nothing to keep off the sync.
            add_exclusion: true,
        };
        let Json(outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;
        assert_eq!(
            outcome.succeeded,
            vec![series_id],
            "{:?}",
            outcome.failed.len()
        );
        assert!(outcome.failed.is_empty());

        assert!(!folder.exists(), "the series folder is gone");
        assert!(media_root.exists());
        let series_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(series_rows, 1, "the series stays in the library");
        let mut states: Vec<String> = sqlx::query_scalar(
            "SELECT state FROM grabbed_torrents WHERE series_id = ? ORDER BY id",
        )
        .bind(series_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        states.sort();
        assert_eq!(
            states,
            vec!["failed".to_string(), "removed".to_string()],
            "the imported grab is marked removed and the blocklist row is kept"
        );
        let rows: Vec<(i32, i64, String)> = sqlx::query_as(
            "SELECT episode_number, COALESCE(manual_override, 0), COALESCE(state, '') \
             FROM episode_quality_tags WHERE series_id = ?",
        )
        .bind(series_id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(2, 1, String::new())],
            "the unpinned tag is gone, and the pinned one keeps its pin and loses its \
             `completed`, so both episodes read as missing again"
        );
        let exclusions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM external_sync_exclusions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(exclusions, 0);
    }

    /// Refresh selected is a background job: the answer comes at once,
    /// and the outcome is the terminal event on the progress id. A
    /// series that is not there is a failure with a reason, never a
    /// silent success; an empty list is refused; and a second one
    /// while the first runs is turned away. (The fetch itself is
    /// `metadata_sync`'s, covered by tests/metadata_sync_e2e.rs.)
    #[tokio::test]
    async fn bulk_refresh_runs_in_the_background_and_reports_on_its_progress_id() {
        use axum::extract::Query;
        use axum::http::StatusCode;
        let pool = in_memory_pool().await;
        let state = crate::test_support::build_test_app_state(pool.clone(), None);
        let call = |ids: Vec<i64>, progress_id: Option<&str>| {
            bulk_refresh(
                axum::extract::State(state.clone()),
                Query(BulkRefreshQuery {
                    progress_id: progress_id.map(str::to_string),
                }),
                Json(BulkRefreshRequest { series_ids: ids }),
            )
        };

        assert_eq!(call(vec![], None).await.status(), StatusCode::BAD_REQUEST);
        {
            let _held = BULK_REFRESH_LOCK.lock().await;
            assert_eq!(call(vec![4242], None).await.status(), StatusCode::CONFLICT);
        }

        let resp = call(vec![4242, 4242], Some("bulkrefreshtest01")).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let mut terminal = None;
        for _ in 0..500 {
            if let Some(poll) = state.progress.poll("bulkrefreshtest01", 0).await
                && let Some(ev) = poll.events.iter().find(|e| e.terminal)
            {
                terminal = Some((ev.kind.clone(), ev.title.clone(), ev.body.clone()));
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (kind, title, body) = terminal.expect("the job ends with a terminal event");
        assert_eq!(kind, "error");
        assert_eq!(
            title, "0 refreshed, 1 failed",
            "a repeated id is handled once"
        );
        assert!(
            body.as_deref()
                .unwrap_or_default()
                .contains("Series not found"),
            "{body:?}"
        );
        // The job is over: the next one is taken.
        let _free = BULK_REFRESH_LOCK.lock().await;
    }

    /// Neither box ticked asks for nothing.
    #[tokio::test]
    async fn bulk_delete_with_nothing_chosen_does_nothing() {
        let pool = in_memory_pool().await;
        let series_id = insert_series(&pool, 1001, "Show").await;
        let state = crate::test_support::build_test_app_state(pool.clone(), None);
        let req = BulkDeleteRequest {
            series_ids: vec![series_id],
            delete_files: false,
            remove_series: false,
            add_exclusion: false,
        };
        let Json(outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;
        assert!(outcome.succeeded.is_empty() && outcome.failed.is_empty());
        let series_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(series_rows, 1);
    }

    /// CVE-shape: pin the `series_canon.starts_with(&media_root_canon)`
    /// guard for the bulk-delete path. PR #164 review flagged that the
    /// previous `bulk::delete_one_series` skipped canonicalization
    /// entirely — a corrupted `folder_name = "../escape"` would have
    /// `remove_dir_all`'d an arbitrary directory. The shared
    /// `cleanup_series_files` helper restores the guard; this test
    /// pins it for bulk so a future regression on either the helper
    /// or the bulk caller surfaces immediately.
    #[tokio::test]
    async fn bulk_delete_refuses_traversal_when_resolved_path_escapes_media_root() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let media_root = tmp.path().join("media");
        let escape = tmp.path().join("escape");
        std::fs::create_dir(&media_root).unwrap();
        std::fs::create_dir(&escape).unwrap();
        let sentinel = escape.join("sentinel.txt");
        std::fs::write(&sentinel, b"do not delete").unwrap();

        let pool = in_memory_pool().await;
        let series_id = insert_series(&pool, 1001, "Show").await;
        // Override folder_name to the traversal payload — bypassing
        // `set_folder`'s `sanitize_folder_name` validator that would
        // normally reject this. Models a row predating the validator
        // or one written by a manual SQL edit.
        sqlx::query("UPDATE series SET folder_name = ? WHERE id = ?")
            .bind("../escape")
            .bind(series_id)
            .execute(&pool)
            .await
            .unwrap();
        save_media_root(&pool, media_root.to_str().unwrap()).await;
        let state = crate::test_support::build_test_app_state(pool.clone(), None);

        let req = BulkDeleteRequest {
            series_ids: vec![series_id],
            delete_files: true,
            remove_series: true,
            add_exclusion: false,
        };
        let Json(outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;

        // Series is still removed from the library DB (user asked to
        // delete; we honor that), but the partial-cleanup signal
        // surfaces as a BulkFailure so the user knows files weren't
        // touched.
        assert_eq!(outcome.succeeded.len(), 0);
        assert_eq!(outcome.failed.len(), 1);
        let failure = &outcome.failed[0];
        assert_eq!(failure.series_id, series_id);
        assert!(
            failure.reason.contains("refused") || failure.reason.contains("outside media root"),
            "expected traversal-refused reason, got: {}",
            failure.reason
        );
        assert!(
            failure.removed,
            "the row went, and the outcome says so: the card must not stay"
        );

        // Critical: the escape target survived. If the traversal guard
        // ever flips, this assertion catches it.
        assert!(sentinel.exists(), "escape target sentinel must survive");
        assert!(escape.exists(), "escape dir must survive");
        assert!(media_root.exists(), "media_root must survive");

        // DB row is gone (delete still proceeds despite the partial
        // cleanup; matches per-row's behavior of going through with
        // the irreversible step).
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    /// Dogfood a2 #2. A series removed with its files left behind is
    /// still removed: the exclusion the user ticked has to be written,
    /// or the next watch-list sync adds the series back.
    #[tokio::test]
    async fn bulk_delete_records_the_exclusion_for_a_series_removed_with_leftovers() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let media_root = tmp.path().join("media");
        std::fs::create_dir(&media_root).unwrap();
        std::fs::create_dir(tmp.path().join("escape")).unwrap();

        let pool = in_memory_pool().await;
        let series_id = insert_series(&pool, 1002, "Leftover Show").await;
        sqlx::query("UPDATE series SET folder_name = ? WHERE id = ?")
            .bind("../escape")
            .bind(series_id)
            .execute(&pool)
            .await
            .unwrap();
        save_media_root(&pool, media_root.to_str().unwrap()).await;
        let state = crate::test_support::build_test_app_state(pool.clone(), None);

        let req = BulkDeleteRequest {
            series_ids: vec![series_id],
            delete_files: true,
            remove_series: true,
            add_exclusion: true,
        };
        let Json(outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;

        assert_eq!(outcome.failed.len(), 1);
        assert!(outcome.failed[0].removed);
        let excluded: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM external_sync_exclusions WHERE anilist_id = 1002",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(excluded, 1, "the removed series is excluded from sync");
    }

    #[tokio::test]
    async fn bulk_delete_handles_a_repeated_id_once() {
        // The same id twice used to come back failed (the first pass,
        // files left behind) and succeeded (the second, no row).
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let media_root = tmp.path().join("media");
        std::fs::create_dir(&media_root).unwrap();
        std::fs::create_dir(tmp.path().join("escape")).unwrap();

        let pool = in_memory_pool().await;
        let series_id = insert_series(&pool, 1003, "Twice").await;
        sqlx::query("UPDATE series SET folder_name = ? WHERE id = ?")
            .bind("../escape")
            .bind(series_id)
            .execute(&pool)
            .await
            .unwrap();
        save_media_root(&pool, media_root.to_str().unwrap()).await;
        let state = crate::test_support::build_test_app_state(pool.clone(), None);

        let req = BulkDeleteRequest {
            series_ids: vec![series_id, series_id],
            delete_files: true,
            remove_series: true,
            add_exclusion: false,
        };
        let Json(outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;

        assert!(outcome.succeeded.is_empty(), "{:?}", outcome.succeeded);
        assert_eq!(outcome.failed.len(), 1);
    }

    /// Issue #28 — pin the `respects_seed_rules` skip-client-delete
    /// branch for the bulk path. Previously `bulk::delete_one_series`
    /// unconditionally called `client.delete(hash, true)`, which would
    /// silently violate PT ratio policy for every grab on a 50-series
    /// bulk delete. The shared helper now honors the flag; this test
    /// pins it.
    #[tokio::test]
    async fn bulk_delete_honors_seed_rules() {
        use crate::services::download_client::{
            AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
        };
        use async_trait::async_trait;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct RecordingClient {
            deletes: Mutex<Vec<String>>,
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
            async fn resume(&self, _hash: &str) -> Result<(), String> {
                Ok(())
            }
            async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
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

        let pool = in_memory_pool().await;
        let series_id = insert_series(&pool, 2001, "Show").await;
        // Two grabs: one with the seed-rule flag set, one without. The
        // flagged hash must NOT reach client.delete; the unflagged
        // hash must.
        let kept_hash = "kept-hash-aaa";
        let removed_hash = "removed-hash-bbb";
        crate::test_support::seed_grabbed_torrent(
            &pool,
            series_id,
            kept_hash,
            "kept.torrent",
            &[1],
        )
        .await;
        crate::test_support::seed_grabbed_torrent(
            &pool,
            series_id,
            removed_hash,
            "removed.torrent",
            &[2],
        )
        .await;
        sqlx::query("UPDATE grabbed_torrents SET respect_seed_rules = 1 WHERE hash = ?")
            .bind(kept_hash)
            .execute(&pool)
            .await
            .unwrap();

        let recorder = Arc::new(RecordingClient::default());
        let client: Arc<dyn DownloadClient> = recorder.clone();
        let state = crate::test_support::build_test_app_state(pool.clone(), Some(client));

        let req = BulkDeleteRequest {
            series_ids: vec![series_id],
            delete_files: true,
            remove_series: true,
            add_exclusion: false,
        };
        let Json(_outcome) = bulk_delete(axum::extract::State(state), Json(req)).await;

        let observed = recorder.deletes.lock().unwrap();
        assert_eq!(
            observed.len(),
            1,
            "exactly one client.delete expected; got {:?}",
            observed
        );
        assert_eq!(
            observed[0], removed_hash,
            "non-seed-rule hash should be the only one deleted"
        );
        assert!(
            !observed.contains(&kept_hash.to_string()),
            "seed-rule-flagged hash must NOT reach client.delete"
        );
    }
}
