//! The steps that put a series into the library, shared by the Add New
//! page (`handlers::library::crud::add_series`) and the Future Seasons
//! check (`services::future_seasons`), which adds a sequel on its own.
//!
//! Two steps, so a caller can write the monitor mode in between:
//!
//! 1. [`upsert_row`] writes the row and names its folder.
//! 2. [`start_hydration`] starts what follows a new row and is not
//!    waited for: the metadata fetch (relations, the episode map with
//!    air dates, the absolute-numbering offset), the air dates for the
//!    calendar, and a classify scan of files already in the folder.
//!
//! The mode goes in between because the metadata task reads it when it
//! is done: it recomputes monitoring against the air dates it just
//! stored, and for a Future Seasons series it runs the sequel check,
//! which needs the relations the fetch cached.

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::monitoring::MonitorMode;
use crate::models::series;
use crate::services::{
    airing_refresh, future_seasons, logger, metadata_sync, monitoring, post_processing,
};

/// The row [`upsert_row`] wrote.
pub struct Added {
    pub id: i64,
    /// False when the entry was already in the library: the row was
    /// updated and keeps its monitor mode.
    pub created: bool,
}

/// Write the series row. A new row gets `series::default_monitor_mode`
/// until the caller says otherwise.
pub async fn upsert_row(state: &AppState, core: series::SeriesCore<'_>) -> Result<Added, String> {
    let title = core.title.to_string();
    let detail = format!(
        "anilist_id={}, mal_id={:?}, format={}, episodes={:?}",
        core.anilist_id, core.mal_id, core.format, core.episodes
    );
    let (id, created) = series::upsert(&state.db, core)
        .await
        .map_err(|e| e.to_string())?;
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "{} library entry: {}",
            if created { "Added" } else { "Updated" },
            title
        ),
        &format!("id={id}, {detail}"),
    )
    .await;
    Ok(Added { id, created })
}

/// Start the background work a series needs after it is added. Returns
/// at once; each part logs its own failure and none is load-bearing
/// (the periodic sweeps do the same work later).
pub fn start_hydration(state: &AppState, tracked: &series::Series) {
    drop(start_hydration_tracked(state, tracked));
}

/// The same, handing back the metadata task: it ends once the series'
/// metadata is cached and its monitoring recomputed from it, which is
/// what a caller that wants to search the monitored episodes has to
/// wait for (the Add New handler).
pub fn start_hydration_tracked(
    state: &AppState,
    tracked: &series::Series,
) -> tokio::task::JoinHandle<()> {
    let id = tracked.id;

    let meta_state = state.clone();
    let meta_row = tracked.clone();
    let metadata_task = tokio::spawn(async move {
        let db = &meta_state.db;
        let force_fallback = crate::models::config::get_config(db)
            .await
            .ok()
            .flatten()
            .map(|c| c.force_mal_fallback)
            .unwrap_or(false);
        match metadata_sync::refresh_series_metadata(db, &meta_row, force_fallback).await {
            Ok(detail) => {
                logger::info(
                    db,
                    LogCategory::AniList,
                    &format!("Hydrated local metadata for {}", meta_row.title),
                    &format!(
                        "provider_id={}, mal_id={:?}, episodes={:?}",
                        detail.id, detail.id_mal, detail.episodes
                    ),
                )
                .await;
                // Re-derive monitoring now that the episode map (with
                // aired dates) is populated. `load_episode_info` is
                // cache-only by design (no blocking Jikan walk inside
                // the request handlers), so the recompute the caller
                // ran against an empty map used the degraded heuristic
                // for the aired-date-aware modes (Missing / Future).
                // Quiet on failure; the next monitor-mode change or
                // series-page render recomputes.
                let _ = monitoring::recompute_series_monitoring(db, id).await;
                // The relations are cached now, which is what the
                // sequel check reads.
                let mode = series::get_by_id(db, id)
                    .await
                    .ok()
                    .flatten()
                    .map(|row| row.monitor_mode_enum());
                if mode == Some(MonitorMode::FutureSeasons) {
                    future_seasons::check_series(&meta_state, id).await;
                }
            }
            Err(err) => {
                logger::warn(
                    db,
                    LogCategory::AniList,
                    &format!("Failed to hydrate local metadata for {}", meta_row.title),
                    &err,
                )
                .await;
            }
        }
    });

    // Stamp upcoming episode air dates inline so the calendar's
    // local-DB read returns this series on the very next request
    // rather than waiting for the next 12h `airing_refresh` tick. One
    // AL roundtrip (single mediaId_in element), negligible against the
    // 30/min budget. Quiet on failure; the supervised task will pick
    // it up later.
    let airing_db = state.db.clone();
    let airing_title = tracked.title.clone();
    tokio::spawn(async move {
        if let Err(err) = airing_refresh::refresh_for_series(&airing_db, id).await {
            logger::warn(
                &airing_db,
                LogCategory::AniList,
                &format!("Failed to stamp airings for {}", airing_title),
                &err,
            )
            .await;
        }
    });

    // Issue #53: kick off a one-shot classification scan for just this
    // series. If the user's media root already has files for this show
    // (pre-existing rip, manual drop, migration from another PVR), they
    // otherwise sit as UNKNOWN until the next 6-hour `library_classify`
    // sweep. The per-series scan reuses the same enumeration + classify
    // pipeline as the periodic task, just scoped to the new id, and
    // `stamp_classification_attempted` ensures a row that classifies as
    // UNKNOWN doesn't get re-attempted on every future sweep.
    let scan_state = state.clone();
    let scan_title = tracked.title.clone();
    tokio::spawn(async move {
        let report = post_processing::scan_series_for_unclassified(&scan_state, id).await;
        // Only log when the scan actually did work: a typical add (no
        // pre-existing files) returns zeros and would just spam the
        // log with "Scanned 0 files for X" on every add.
        if report.files_scanned > 0 {
            logger::info(
                &scan_state.db,
                LogCategory::Library,
                &format!("Initial classify scan for {}", scan_title),
                &format!(
                    "files_scanned={}, classified={}, needs_review={}",
                    report.files_scanned, report.files_classified, report.files_needing_review,
                ),
            )
            .await;
        }
    });

    metadata_task
}
