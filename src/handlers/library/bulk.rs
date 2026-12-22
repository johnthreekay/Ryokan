//! Bulk library operations (monitor, refresh, delete).
//!
//! Monitor and delete answer a `BulkOutcome`:
//!
//! ```json
//! { "succeeded": [1, 2, 5, 7], "failed": [{ "series_id": 9, "reason": "..." }] }
//! ```
//!
//! A per-series failure is recorded and the loop goes on: one broken
//! series must not block the rest. An empty selection is a 200 no-op, not
//! a 400. Each endpoint writes one summary `Library` log line with the
//! counts and failed ids, never a line per series.

use axum::{Json, extract::State};
use serde::{Deserialize, Serialize};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, series};
use crate::services::logger;
use crate::services::shutdown::{self, Shutdown};

/// Per-series outcome of a bulk monitor or delete.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkOutcome {
    pub succeeded: Vec<i64>,
    pub failed: Vec<BulkFailure>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BulkFailure {
    pub series_id: i64,
    pub reason: String,
    /// Bulk delete only: the row is gone though the cleanup was partial.
    /// `reason` says what was left behind; the page drops the card rather
    /// than keep it selected for a retry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub removed: bool,
    /// Bulk delete that keeps the series: its files went, all or in part,
    /// and `reason` says what was left behind.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files_deleted: bool,
}

#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct BulkMonitorRequest {
    pub series_ids: Vec<i64>,
    /// A monitor mode, which pins it (manual override), or the
    /// [`MONITOR_MODE_SYNC_SENTINEL`] `"sync"`, which clears the override
    /// and starts one watch-list pass for the whole selection.
    ///
    /// [`MONITOR_MODE_SYNC_SENTINEL`]: super::crud::MONITOR_MODE_SYNC_SENTINEL
    pub mode: String,
}

/// `POST /api/library/bulk/monitor`: one monitor-mode change for many
/// series, through the per-series `crud::apply_monitor_mode`.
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
                files_deleted: false,
            }),
        }
    }

    let failed_ids: Vec<i64> = failed.iter().map(|f| f.series_id).collect();
    // Log the canonical (lowercase) mode, as the per-series handler does,
    // so the log filter matches both. The sentinel and an unknown mode
    // pass through verbatim.
    let canonical_mode: &str = crate::models::monitoring::MonitorMode::known(&req.mode)
        .map_or(req.mode.as_str(), |mode| mode.as_str());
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

    // The choice's follow-up (the watch-list pass for sync, the sequel
    // check for Future Seasons), once for the selection and not waited
    // for, as `crud::apply_monitor_choice` does for one series.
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

/// One Refresh selected at a time (409 otherwise). The guard moves into
/// the detached task, so it is held until the last series is done.
pub static BULK_REFRESH_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

/// `POST /api/library/bulk/refresh?progress_id=<id>`: the library's
/// Refresh selected. Each series gets `crud::refresh_one_series`, one
/// after another (the providers pace requests anyway). An empty list is
/// a 400.
///
/// Answers 202 at once and runs detached, reporting on the progress id: a
/// line per series, then a terminal line with the count and the first
/// failure. A long selection takes minutes, longer than a reverse proxy
/// keeps a request open.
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
        // Its own task, so a panic still ends with a terminal event (or
        // the toast spins for good).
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
    /// Also drop each series' downloads from their clients and delete
    /// its folder (through the recycle bin when one is set). False
    /// leaves files and downloads alone.
    pub delete_files: bool,
    /// Take each series out of the library (default true). False with
    /// `delete_files` keeps the series: its episodes go back to missing,
    /// and its grab history and blocklist stay.
    #[serde(default = "default_true")]
    pub remove_series: bool,
    /// Keep each removed series off the watch-list sync (Sonarr's "add
    /// list exclusion").
    #[serde(default)]
    pub add_exclusion: bool,
}

fn default_true() -> bool {
    true
}

/// `POST /api/library/bulk/delete`: remove series from the library,
/// delete their files, or both.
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
    let deleting = delete_all(state, req, shutdown::global());
    Json(shutdown::to_the_end("deleting series", deleting).await)
}

async fn delete_all(state: AppState, req: BulkDeleteRequest, stop: &Shutdown) -> BulkOutcome {
    if req.series_ids.is_empty() || !(req.remove_series || req.delete_files) {
        return BulkOutcome {
            succeeded: vec![],
            failed: vec![],
        };
    }

    let (media_root, recycle_bin_path): (Option<String>, String) = if req.delete_files {
        match config::get_config(&state.db).await.ok().flatten() {
            Some(c) => (Some(c.media_root), c.recycle_bin_path),
            None => (None, String::new()),
        }
    } else {
        (None, String::new())
    };

    // Each id once, or a repeat reports "removed" beside the first
    // pass's failure.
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
        // The series under way was finished. The rest stay as they are.
        if stop.requested() {
            failed.push(BulkFailure {
                series_id: *series_id,
                reason: "Ryokan is shutting down".to_string(),
                removed: false,
                files_deleted: false,
            });
            continue;
        }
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
                // The row is gone, so the exclusion applies, or the next
                // sync adds the series back.
                if failure.removed
                    && let Some(snapshot) = exclusion
                {
                    super::crud::record_sync_exclusion(&state.db, snapshot).await;
                }
                failed.push(BulkFailure {
                    series_id: *series_id,
                    reason: failure.reason,
                    removed: failure.removed,
                    files_deleted: failure.files_deleted,
                })
            }
        }
    }

    let failed_ids: Vec<i64> = failed.iter().map(|f| f.series_id).collect();
    let leftovers = failed
        .iter()
        .filter(|f| f.removed || f.files_deleted)
        .count();
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "Bulk delete: {} succeeded, {} failed",
            succeeded.len(),
            failed.len()
        ),
        &format!(
            "action=delete remove_series={} delete_files={} failed_ids={:?} deleted_with_leftovers={}",
            req.remove_series, req.delete_files, failed_ids, leftovers
        ),
    )
    .await;

    BulkOutcome { succeeded, failed }
}

/// Why a series sits in `BulkOutcome.failed` after a bulk delete, and
/// whether its row or its files went anyway (`BulkFailure`'s flags).
struct DeleteFailure {
    reason: String,
    removed: bool,
    files_deleted: bool,
}

impl DeleteFailure {
    /// Nothing was removed; the series is still in the library.
    fn kept(reason: String) -> Self {
        Self {
            reason,
            removed: false,
            files_deleted: false,
        }
    }
}

/// "Delete files" without "Remove from Ryokan": downloads and folder go,
/// live grabs are marked removed and episode tags cleared, so every
/// episode reads as missing. Monitoring is untouched, so a monitored
/// episode is wanted again. A partial cleanup is a failure with its
/// reason.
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
    let scan = || {
        crate::services::media::scan_series_folder(
            media_root.unwrap_or_default(),
            &tracked.folder_name,
        )
    };
    // Read while all of it is there: which episode an absolute number is
    // depends on the files beside it.
    let before = crate::services::own_season::read_files(
        &state.db,
        series_id,
        i64::from(tracked.episodes.unwrap_or(0)),
        scan().await,
    )
    .await;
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

    // The tags go only when the files did. A folder left alone (shared,
    // refused by the path guard, failed delete) still holds them, and one
    // that is gone in part can hold some.
    let partly = matches!(report.folder_status, "recycled_partly" | "removed_partly");
    let files_deleted = partly || report.own_files_gone();
    if files_deleted {
        // Tags are keyed by the series' own numbers, which a split part's
        // file names don't use, and a merged season's file is not its own.
        let still_there = if partly {
            before.episodes_left(&scan().await)
        } else {
            Default::default()
        };
        let tagged: Vec<i32> = crate::models::episode_tags::get_for_series(&state.db, series_id)
            .await
            .map(|tags| {
                tags.into_keys()
                    .filter(|episode| !still_there.contains(episode))
                    .collect()
            })
            .map_err(|e| DeleteFailure::kept(format!("read episode tags: {e}")))?;
        if let Err(e) =
            crate::models::episode_tags::clear_tags_for_removal(&state.db, series_id, &tagged).await
        {
            return Err(DeleteFailure::kept(format!("clear episode tags: {e}")));
        }
        // That helper leaves pinned rows alone (it is for a download that
        // went away, whose file may remain). Here the file is gone, so
        // `clear_episode_tag` resets pinned rows too.
        for episode in tagged {
            if let Err(e) =
                crate::models::episode_tags::clear_episode_tag(&state.db, series_id, episode).await
            {
                return Err(DeleteFailure::kept(format!("clear episode tags: {e}")));
            }
        }
    }
    // A folder kept for other seasons' videos is no failure here: the
    // series stays, and everything of its own is gone.
    if report.is_clean() || (report.torrent_failures.is_empty() && report.own_files_gone()) {
        Ok(())
    } else {
        Err(DeleteFailure {
            reason: report.partial_failure_reason(),
            removed: false,
            files_deleted,
        })
    }
}

/// Per-series worker for [`bulk_delete`]. Files and downloads first
/// ([`super::cleanup::cleanup_series_files`]), then the row: the cascade
/// would drop the `grabbed_torrents` rows the cleanup reads, orphaning
/// the downloads.
///
/// A partial cleanup is a failure with its reason, not a success. The row
/// is removed all the same (`DeleteFailure.removed`).
async fn delete_one_series(
    state: &AppState,
    series_id: i64,
    delete_files: bool,
    media_root: Option<&str>,
    recycle_bin_path: &str,
) -> Result<(), DeleteFailure> {
    if delete_files {
        // For `folder_name`, and to catch a stale tab's id.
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
            // No `?`: the row goes even after a partial cleanup, as in
            // the per-row handler. If the removal also fails, report both.
            let reason = report.partial_failure_reason();
            if let Err(e) = super::cleanup::remove_series_row(state, series_id, true).await {
                return Err(DeleteFailure::kept(format!(
                    "{reason}; db remove after partial cleanup: {e}"
                )));
            }
            return Err(DeleteFailure {
                reason,
                removed: true,
                files_deleted: false,
            });
        }
    }

    super::cleanup::remove_series_row(state, series_id, delete_files)
        .await
        .map_err(|e| DeleteFailure::kept(format!("db remove: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;
    use sqlx::SqlitePool;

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

    /// (mode, override flag).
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
        // The sentinel clears the override and leaves `monitor_mode` for
        // the next sync to set.
        let pool = in_memory_pool().await;
        let id = insert_series(&pool, 1, "A").await;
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
        // A missing id lands in `failed` and the real one still writes.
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
        // Library only: no download client is asked.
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

    async fn save_media_root(db: &SqlitePool, media_root: &str) {
        let cfg = crate::models::config::Config {
            media_root: media_root.to_string(),
            ..Default::default()
        };
        crate::models::config::save_config(db, &cfg)
            .await
            .expect("save config");
    }

    /// "Delete files" without "Remove from Ryokan": the series and its
    /// grab history (the blocklist with it) stay, its episodes read as
    /// missing.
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
        // No hash (as for usenet), so no client is asked.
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
        // A pinned episode must be cleared too, or it reads as on disk.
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
            // Ignored: nothing is removed from the library.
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

    /// A files-only bulk delete of a series folder whose `stuck` file sits in
    /// a folder that can't be changed, with the bin on another mount: `went`
    /// goes to the bin and `stuck` stays. Every episode in `tagged` has a
    /// tag and a history row that says imported.
    struct PartialDelete {
        folder: &'static str,
        /// `SET` list for the series row.
        series: &'static str,
        went: &'static str,
        stuck: &'static str,
        tagged: &'static [i32],
    }

    impl PartialDelete {
        /// The reason shown, the episodes still tagged, and the ones whose
        /// history still says imported. `None` where the machine has no
        /// second filesystem or the test runs as root.
        async fn run(self) -> Option<(String, Vec<i32>, Vec<i32>)> {
            use std::os::unix::fs::MetadataExt;
            let tmp = tempfile::TempDir::new().unwrap();
            let bin = tempfile::TempDir::new_in("/dev/shm").ok()?;
            let device = |dir: &tempfile::TempDir| std::fs::metadata(dir.path()).unwrap().dev();
            if device(&bin) == device(&tmp) {
                return None;
            }
            let media_root = tmp.path().join("media");
            let went = media_root.join(self.folder).join(self.went);
            let stuck = media_root.join(self.folder).join(self.stuck);
            for file in [&went, &stuck] {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, b"video").unwrap();
            }
            let _locked = crate::test_support::LockedFolders::new(&[stuck.parent().unwrap()])?;

            let pool = in_memory_pool().await;
            let id = crate::test_support::seed_series(&pool, 1001, self.folder).await;
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "UPDATE series SET {} WHERE id = {id}",
                self.series
            )))
            .execute(&pool)
            .await
            .unwrap();
            for episode in self.tagged {
                for sql in [
                    "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, state) \
                     VALUES (?, ?, 'WEB-1080p', 'completed')",
                    "INSERT INTO episode_grab_history (series_id, episode_number, quality_tag, state) \
                     VALUES (?, ?, 'WEB-1080p', 'completed')",
                ] {
                    sqlx::query(sql)
                        .bind(id)
                        .bind(episode)
                        .execute(&pool)
                        .await
                        .unwrap();
                }
            }
            let cfg = crate::models::config::Config {
                media_root: media_root.to_str().unwrap().to_string(),
                recycle_bin_path: bin.path().to_str().unwrap().to_string(),
                ..Default::default()
            };
            crate::models::config::save_config(&pool, &cfg)
                .await
                .unwrap();
            let state = crate::test_support::build_test_app_state(pool.clone(), None);

            let Json(outcome) = bulk_delete(
                axum::extract::State(state),
                Json(BulkDeleteRequest {
                    series_ids: vec![id],
                    delete_files: true,
                    remove_series: false,
                    add_exclusion: false,
                }),
            )
            .await;

            assert!(outcome.succeeded.is_empty());
            assert!(outcome.failed[0].files_deleted);
            assert!(!went.exists());
            assert!(stuck.is_file());
            let episodes = async |sql: &'static str| -> Vec<i32> {
                sqlx::query_scalar(sql)
                    .bind(id)
                    .fetch_all(&pool)
                    .await
                    .unwrap()
            };
            Some((
                outcome.failed[0].reason.clone(),
                episodes("SELECT episode_number FROM episode_quality_tags WHERE series_id = ?")
                    .await,
                episodes(
                    "SELECT episode_number FROM episode_grab_history \
                     WHERE series_id = ? AND state = 'completed'",
                )
                .await,
            ))
        }
    }

    /// The episodes that went read as missing, and one that could not be
    /// deleted is still on disk and keeps its tag.
    #[tokio::test]
    async fn bulk_delete_files_only_keeps_the_tags_of_files_that_stayed() {
        let Some((reason, tagged, imported)) = (PartialDelete {
            folder: "Show",
            series: "episodes = 12",
            went: "Show - S01E01.mkv",
            stuck: "Season 01/Show - S01E02.mkv",
            tagged: &[1, 2],
        })
        .run()
        .await
        else {
            return;
        };
        assert!(reason.contains("in the recycle bin"), "{reason}");
        assert!(reason.contains("Show - S01E02.mkv"), "{reason}");
        assert_eq!(tagged, vec![2]);
        assert_eq!(imported, vec![2]);
    }

    /// A stop waits for the series being deleted, not for the whole
    /// selection.
    #[tokio::test]
    async fn a_bulk_delete_takes_no_further_series_once_ryokan_stops() {
        let pool = in_memory_pool().await;
        let id = insert_series(&pool, 1001, "Show").await;
        let state = crate::test_support::build_test_app_state(pool.clone(), None);
        let stop = Shutdown::new();
        stop.request();
        let req = BulkDeleteRequest {
            series_ids: vec![id],
            delete_files: false,
            remove_series: true,
            add_exclusion: false,
        };

        let outcome = delete_all(state, req, &stop).await;

        assert!(outcome.succeeded.is_empty());
        assert_eq!(outcome.failed[0].reason, "Ryokan is shutting down");
        assert!(series::get_by_id(&pool, id).await.unwrap().is_some());
    }

    /// The second part of a season counts on in its file names: `S06E07` is
    /// its episode 6, the number its tag is under.
    #[tokio::test]
    async fn bulk_delete_files_only_reads_a_split_parts_files_by_its_own_numbers() {
        let Some((_, tagged, imported)) = (PartialDelete {
            folder: "Steel Ball Run 2nd - 3rd STAGE",
            series: "episodes = 12, cumulative_prior_episodes = 1, \
                     cumulative_offset_source = 'split', cumulative_offset_season = 6",
            went: "Steel Ball Run - S06E08.mkv",
            stuck: "Season 06/Steel Ball Run - S06E07.mkv",
            tagged: &[6, 7],
        })
        .run()
        .await
        else {
            return;
        };
        assert_eq!(tagged, vec![6]);
        assert_eq!(imported, vec![6]);
    }

    /// The answer comes at once and the outcome is the terminal progress
    /// event. A missing series is a failure with a reason, an empty list
    /// is refused, and a second job while one runs is turned away.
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

    /// A corrupted `folder_name = "../escape"` must not delete a folder
    /// outside the media root.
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
        // Written by SQL, past `sanitize_folder_name` (an old row or a
        // hand edit).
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

        // The row goes, and the refused folder is reported as a failure.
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

        assert!(sentinel.exists(), "escape target sentinel must survive");
        assert!(escape.exists(), "escape dir must survive");
        assert!(media_root.exists(), "media_root must survive");

        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series WHERE id = ?")
            .bind(series_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
    }

    /// A series removed with its files left behind is still removed, so
    /// the exclusion is written.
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
        // Not "failed" from the first pass and "succeeded" from the second.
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

    /// A grab with `respects_seed_rules` is not deleted from its client
    /// (a private tracker's ratio rules).
    #[tokio::test]
    async fn bulk_delete_honors_seed_rules() {
        use crate::services::download_client::{
            AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
        };
        use async_trait::async_trait;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct RecordingClient {
            held: Vec<&'static str>,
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
                let item = |hash: &&str| crate::test_support::seeding_item(hash);
                Ok(self.held.iter().map(item).collect())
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

        let recorder = Arc::new(RecordingClient {
            held: vec![kept_hash, removed_hash],
            ..Default::default()
        });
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
