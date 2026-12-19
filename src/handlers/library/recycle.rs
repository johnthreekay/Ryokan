//! Recycle bin page + JSON endpoints (#123).
//!
//! `GET /library/recycle` lists every entry grouped by date bucket with
//! Restore / Delete-now actions and an Empty button; the three `POST
//! /api/library/recycle/...` endpoints back those buttons. All filesystem
//! work lives in `services::recycle`; this module only shapes it for the
//! template and maps outcomes to HTTP.

use askama::Template;
use axum::{
    Json,
    extract::{Path, Query, State},
    response::{Html, IntoResponse, Response},
};
use serde::Deserialize;
use time::Date;

use crate::AppState;
use crate::models::{config, log::LogCategory};
use crate::services::recycle::{self, RecycleEntry, RecycleKind, RestoreOutcome};
use crate::services::{logger, media};

#[derive(Template)]
#[template(path = "recycle.html")]
struct RecycleTemplate {
    page: String,
    title_language: String,
    /// `recycle_bin_path` is non-empty.
    enabled: bool,
    /// The bin is configured but not writable right now, so deletes are
    /// being refused (live probe, see `services::recycle::check_unwritable`).
    unwritable: bool,
    bin_path: String,
    groups: Vec<DateGroup>,
    total_entries: usize,
    total_size: String,
    /// `(series_id, title)` pairs present in the bin, for the filter.
    series_options: Vec<(i64, String)>,
    filter_series: String,
    filter_from: String,
    filter_to: String,
    /// Non-empty when listing the bin failed (permission, IO).
    load_error: String,
}

struct DateGroup {
    date: String,
    entries: Vec<EntryView>,
}

struct EntryView {
    entry_id: String,
    series_title: String,
    /// `S01E07` for an episode, or "Entire series folder".
    label: String,
    kind_is_folder: bool,
    original_path: String,
    /// Unix seconds; rendered relative by base.js's `data-ts` hook.
    recycled_at: i64,
    size: String,
    size_bytes: u64,
    purge_in: String,
}

#[derive(Deserialize, Default)]
pub struct RecycleQuery {
    #[serde(default)]
    series: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    to: String,
}

fn entry_label(entry: &RecycleEntry) -> String {
    match entry.manifest.kind {
        RecycleKind::SeriesFolder => "Entire series folder".to_string(),
        RecycleKind::Episode => {
            let name = std::path::Path::new(&entry.manifest.original_path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match media::parse_episode_span(&name.to_lowercase()) {
                Some(span) => format!("S{:02}{}", span.season.unwrap_or(1), span.label()),
                None => name,
            }
        }
    }
}

fn purge_in(date: &str, age_days: i64, today: Date) -> String {
    if age_days <= 0 {
        return "never (manual only)".to_string();
    }
    let Some(bucket) = crate::services::datetime::parse_date(date) else {
        return String::new();
    };
    // `purge_old` drops a bucket once `today - bucket > age_days`, i.e.
    // on the first cleanup tick of `bucket + age_days + 1`. Counted in
    // days rather than by adding to the date, so an age no calendar
    // holds (a restored database can carry any number) is only a large
    // count.
    let left = age_days
        .saturating_add(1)
        .saturating_sub((today - bucket).whole_days());
    if left <= 0 {
        "next cleanup".to_string()
    } else if left == 1 {
        "in 1 day".to_string()
    } else {
        format!("in {left} days")
    }
}

pub async fn page(State(state): State<AppState>, Query(q): Query<RecycleQuery>) -> Html<String> {
    let cfg = config::get_config(&state.db).await.ok().flatten();
    let title_language = cfg
        .as_ref()
        .map(|c| c.title_language.clone())
        .unwrap_or_else(|| "english".to_string());
    let bin_path = cfg
        .as_ref()
        .map(|c| c.recycle_bin_path.clone())
        .unwrap_or_default();
    let age_days = cfg.as_ref().map(|c| c.recycle_bin_age_days).unwrap_or(14);
    let enabled = !bin_path.trim().is_empty();

    let (all_entries, load_error) = if enabled {
        match recycle::list_entries(&bin_path).await {
            Ok(v) => (v, String::new()),
            Err(e) => (Vec::new(), e),
        }
    } else {
        (Vec::new(), String::new())
    };

    let mut series_options: Vec<(i64, String)> = all_entries
        .iter()
        .filter_map(|e| {
            e.manifest
                .series_id
                .map(|id| (id, e.manifest.series_title.clone()))
        })
        .collect();
    series_options.sort_by_key(|(_, title)| title.to_lowercase());
    series_options.dedup_by_key(|(id, _)| *id);

    let filter_series_id: Option<i64> = q.series.trim().parse().ok();
    let from = q.from.trim().to_string();
    let to = q.to.trim().to_string();
    let today = crate::services::datetime::today();

    let mut groups: Vec<DateGroup> = Vec::new();
    let mut total_entries = 0usize;
    let mut total_bytes = 0u64;
    for entry in &all_entries {
        if let Some(sid) = filter_series_id
            && entry.manifest.series_id != Some(sid)
        {
            continue;
        }
        if !from.is_empty() && entry.date.as_str() < from.as_str() {
            continue;
        }
        if !to.is_empty() && entry.date.as_str() > to.as_str() {
            continue;
        }
        total_entries += 1;
        total_bytes += entry.manifest.size_bytes;
        let view = EntryView {
            entry_id: entry.entry_id.clone(),
            series_title: if entry.manifest.series_title.is_empty() {
                "(unknown series)".to_string()
            } else {
                entry.manifest.series_title.clone()
            },
            label: entry_label(entry),
            kind_is_folder: entry.manifest.kind == RecycleKind::SeriesFolder,
            original_path: entry.manifest.original_path.clone(),
            recycled_at: entry.manifest.recycled_at,
            size: recycle::human_bytes(entry.manifest.size_bytes),
            size_bytes: entry.manifest.size_bytes,
            purge_in: purge_in(&entry.date, age_days, today),
        };
        match groups.last_mut() {
            Some(g) if g.date == entry.date => g.entries.push(view),
            _ => groups.push(DateGroup {
                date: entry.date.clone(),
                entries: vec![view],
            }),
        }
    }
    // Newest bucket first; entries inside a bucket are already newest
    // first from `list_entries`.
    groups.sort_by(|a, b| b.date.cmp(&a.date));

    let template = RecycleTemplate {
        page: "library_recycle".to_string(),
        title_language,
        enabled,
        unwritable: recycle::check_unwritable(&bin_path).await,
        bin_path,
        groups,
        total_entries,
        total_size: recycle::human_bytes(total_bytes),
        series_options,
        filter_series: q.series.trim().to_string(),
        filter_from: from,
        filter_to: to,
        load_error,
    };
    Html(template.render().unwrap_or_default())
}

fn json_err(status: axum::http::StatusCode, msg: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "ok": false, "message": msg })),
    )
        .into_response()
}

fn status_for(err: &str) -> axum::http::StatusCode {
    if err.contains("not found") {
        axum::http::StatusCode::NOT_FOUND
    } else if err.contains("invalid recycle entry id") {
        axum::http::StatusCode::BAD_REQUEST
    } else {
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// `(recycle_bin_path, media_root)` or the 400 to return when no bin is
/// configured.
async fn bin_path(state: &AppState) -> Result<(String, String), Box<Response>> {
    let (bin, media_root) = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| (c.recycle_bin_path, c.media_root))
        .unwrap_or_default();
    if bin.trim().is_empty() {
        return Err(Box::new(json_err(
            axum::http::StatusCode::BAD_REQUEST,
            "Recycle bin is not configured",
        )));
    }
    Ok((bin, media_root))
}

/// After an episode file is back on disk, undo the delete's DB side:
/// the quality tag was cleared and the grab history flipped to
/// `removed`, so the row would keep reading "removed" with the file
/// sitting right there. Re-running the reclassify core re-tags the file
/// and records a fresh `completed` history row; a pinned (manual
/// override) row just gets its state back. Best-effort: the restore
/// itself already succeeded, so failures here only log.
async fn retag_restored_episode(state: &AppState, series_id: i64, final_path: &std::path::Path) {
    let name = final_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(span) = media::parse_episode_span(&name.to_lowercase()) else {
        return;
    };
    let episode_number = span.first;
    // The reclassify core finds the file by any episode it holds and
    // re-tags every one of them (issue #246).
    match crate::handlers::library::crud::reclassify_on_disk_episode(
        state,
        series_id,
        episode_number,
    )
    .await
    {
        Ok(_) => {}
        Err((axum::http::StatusCode::CONFLICT, _)) => {
            // Pinned via manual override: the tag row survived the delete
            // with a blank state. Restore the state without touching the
            // pin.
            let held: Vec<i32> = span.episodes().collect();
            let _ = crate::models::episode_tags::mark_completed(&state.db, series_id, &held).await;
        }
        Err((_, e)) => {
            logger::warn(
                &state.db,
                LogCategory::Library,
                &format!(
                    "Restored episode {} but could not re-tag it; run Reclassify on the episode",
                    episode_number
                ),
                &e,
            )
            .await;
        }
    }
}

/// The name of a file in the series folder that holds an episode of the
/// entry being restored, if there is one. The restore itself only
/// checks that nothing sits at the old name, so an episode deleted and
/// then filled again under another name (a re-grab after the episode
/// title changed, a file an upgrade put there) ended up with two files,
/// and the re-tag took whichever the scan found first. `None` when the
/// series is gone, the name reads as no episode, or nothing holds it.
async fn file_holding_its_episode(
    state: &AppState,
    media_root: &str,
    entry: &RecycleEntry,
) -> Option<String> {
    let series_id = entry.manifest.series_id?;
    let row = crate::models::series::get_by_id(&state.db, series_id)
        .await
        .ok()
        .flatten()?;
    let original = std::path::Path::new(&entry.manifest.original_path);
    let name = original.file_name()?.to_str()?;
    let span = media::parse_episode_span(&name.to_lowercase())?;
    // Both read by the series' season: `S02E05` and `S01E05` are one
    // episode of a sequel kept under season 2, and two in a first
    // season's folder with the second one merged in.
    use crate::services::own_season::{OwnSeason, Owner};
    let season = OwnSeason::load(&state.db, row.id).await;
    let episode = |span: &media::EpisodeSpan| match season.owner_of(span) {
        Owner::Series { first, last } => (None, first, last),
        Owner::OtherSeason | Owner::Unclear => (span.season, span.first, span.last),
    };
    let (of, first, last) = episode(&span);
    media::scan_series_folder(media_root, &row.folder_name)
        .await
        .into_iter()
        .find(|f| {
            let (held_of, held_first, held_last) = episode(&f.span());
            held_of == of && held_first <= last && first <= held_last
        })
        .map(|f| f.filename)
}

/// Best-effort Jellyfin rescan so a restored folder or file shows up
/// without waiting for the next library refresh.
async fn nudge_jellyfin(state: &AppState) {
    let jelly = state.jellyfin.read().await.clone();
    if let Some(j) = jelly {
        let _ = j.refresh_library().await;
    }
}

/// `POST /api/library/recycle/{entry_id}/restore`
#[utoipa::path(
    post,
    path = "/api/library/recycle/{entry_id}/restore",
    tag = "Library",
    summary = "Restore a recycle bin entry",
    description = "Moves the entry's files back to where they were deleted from and re-tags the episode. Fails if the original location is now occupied.",
    params(("entry_id" = String, Path, description = "Recycle bin entry id (8 hex chars)")),
    responses(
        (status = 200, description = "Restored", body = serde_json::Value),
        (status = 404, description = "No such entry"),
        (status = 409, description = "Destination already exists"),
    ),
)]
pub async fn restore(State(state): State<AppState>, Path(entry_id): Path<String>) -> Response {
    let (bin, media_root) = match bin_path(&state).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    // Read the manifest before the move so the re-tag step knows which
    // series the file belongs to once it's back.
    let (series_id, restored_folder_of) = match recycle::find_entry(&bin, &entry_id).await {
        Ok(Some(entry)) if entry.manifest.kind == RecycleKind::Episode => {
            if let Some(holder) = file_holding_its_episode(&state, &media_root, &entry).await {
                return json_err(
                    axum::http::StatusCode::CONFLICT,
                    &format!(
                        "Another file holds this episode now: {holder}. Move or delete it first."
                    ),
                );
            }
            (entry.manifest.series_id, None)
        }
        // A series folder: its series, when that is still in the
        // library ("Delete files" keeps the series), is scanned below.
        Ok(Some(entry)) => (None, entry.manifest.series_id),
        Ok(None) => (None, None),
        Err(e) => return json_err(status_for(&e), &e),
    };
    // Placement in the library is the importers' job, under their locks,
    // and each checks a destination is free before writing it. A restore
    // racing an import of the same episode could replace the file the
    // import just placed (a cross-device restore copies for a minute),
    // or have hardlink mode unlink the restored file. Same `try_lock`
    // pair as the temp sweep; busy means try again shortly.
    let (Ok(_post_proc), Ok(_manual_import)) = (
        crate::services::post_processing::POST_PROC_LOCK.try_lock(),
        crate::services::manual_import::import::IMPORT_LOCK.try_lock(),
    ) else {
        return json_err(
            axum::http::StatusCode::CONFLICT,
            "An import is running right now. Restore again in a moment.",
        );
    };
    match recycle::restore(&bin, &entry_id, &media_root).await {
        Ok(RestoreOutcome::Restored { final_path }) => {
            if let Some(series_id) = series_id {
                retag_restored_episode(&state, series_id, &final_path).await;
            }
            // A whole folder back under a series that is still there:
            // its tags were cleared with the files, so the episodes
            // read as on disk with no quality until the six-hourly
            // sweep. The scan waits for the import lock this restore
            // holds, so it is started and not waited for.
            if let Some(series_id) = restored_folder_of
                && matches!(
                    crate::models::series::get_by_id(&state.db, series_id).await,
                    Ok(Some(_))
                )
            {
                let scan_state = state.clone();
                tokio::spawn(async move {
                    crate::services::post_processing::scan_series_for_unclassified(
                        &scan_state,
                        series_id,
                    )
                    .await;
                });
            }
            logger::info(
                &state.db,
                LogCategory::Library,
                "Restored from recycle bin",
                &format!("entry={} to={}", entry_id, final_path.display()),
            )
            .await;
            // Plex's file lists the folder's episode files, and is in
            // place before the server is asked to look.
            if let Some(series_id) = series_id.or(restored_folder_of) {
                crate::services::plexmatch::sync_series(&state.db, series_id).await;
            }
            nudge_jellyfin(&state).await;
            let name = final_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| final_path.display().to_string());
            Json(serde_json::json!({
                "ok": true,
                "message": format!("Restored {}", name),
            }))
            .into_response()
        }
        Ok(RestoreOutcome::ConflictAtTarget) => json_err(
            axum::http::StatusCode::CONFLICT,
            "Something already exists at the original location. Move or delete it first.",
        ),
        Ok(RestoreOutcome::OriginalLocationMissing) => json_err(
            axum::http::StatusCode::CONFLICT,
            "The folder this was in no longer exists. Restore the series folder first, or create the folder by hand.",
        ),
        Ok(RestoreOutcome::OutsideMediaRoot) => json_err(
            axum::http::StatusCode::CONFLICT,
            "The original location is outside the current media root. Move it back by hand.",
        ),
        Err(e) => json_err(status_for(&e), &e),
    }
}

/// `POST /api/library/recycle/{entry_id}/purge`: permanently delete one
/// entry ("Delete now").
#[utoipa::path(
    post,
    path = "/api/library/recycle/{entry_id}/purge",
    tag = "Library",
    summary = "Permanently delete a recycle bin entry",
    params(("entry_id" = String, Path, description = "Recycle bin entry id (8 hex chars)")),
    responses(
        (status = 200, description = "Deleted; reports bytes freed", body = serde_json::Value),
        (status = 404, description = "No such entry"),
    ),
)]
pub async fn purge_entry(State(state): State<AppState>, Path(entry_id): Path<String>) -> Response {
    let (bin, _) = match bin_path(&state).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    match recycle::delete_entry(&bin, &entry_id).await {
        Ok(bytes) => {
            logger::info(
                &state.db,
                LogCategory::Library,
                "Deleted recycle bin entry permanently",
                &format!("entry={} bytes={}", entry_id, bytes),
            )
            .await;
            Json(serde_json::json!({
                "ok": true,
                "bytes": bytes,
                "message": format!("Deleted permanently ({})", recycle::human_bytes(bytes)),
            }))
            .into_response()
        }
        Err(e) => json_err(status_for(&e), &e),
    }
}

/// `POST /api/library/recycle/empty`: permanently delete every entry.
#[utoipa::path(
    post,
    path = "/api/library/recycle/empty",
    tag = "Library",
    summary = "Empty the recycle bin",
    responses(
        (status = 200, description = "Emptied; reports entries and bytes freed", body = serde_json::Value),
        (status = 400, description = "No recycle bin configured"),
    ),
)]
pub async fn empty(State(state): State<AppState>) -> Response {
    let (bin, _) = match bin_path(&state).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    match recycle::empty(&bin).await {
        Ok(report) => {
            logger::info(
                &state.db,
                LogCategory::Library,
                "Emptied recycle bin",
                &format!(
                    "entries={} bytes={} date_dirs={}",
                    report.entries, report.bytes, report.date_dirs
                ),
            )
            .await;
            Json(serde_json::json!({
                "ok": true,
                "entries": report.entries,
                "bytes": report.bytes,
                "message": format!(
                    "Recycle bin emptied ({} entr{}, {})",
                    report.entries,
                    if report.entries == 1 { "y" } else { "ies" },
                    recycle::human_bytes(report.bytes)
                ),
            }))
            .into_response()
        }
        Err(e) => json_err(status_for(&e), &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use axum::body::to_bytes;

    async fn body_string(resp: Response) -> String {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// End-to-end through the handlers: configure a bin, recycle a real
    /// file, render the page, restore via the endpoint, then purge an
    /// unknown id. Guards the Askama render path (`unwrap_or_default`
    /// would otherwise turn a runtime template failure into a silent
    /// blank page).
    #[tokio::test]
    async fn restore_waits_for_a_running_import() {
        // An import placing files holds POST_PROC_LOCK; a restore in the
        // middle of it could overwrite, or be unlinked by, that import.
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: tmp.path().join("media").display().to_string(),
                recycle_bin_path: tmp.path().join("recycle").display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        let _import = crate::services::post_processing::POST_PROC_LOCK
            .lock()
            .await;
        let resp = restore(State(state), Path("0123abcd".to_string())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::CONFLICT);
        assert!(body_string(resp).await.contains("import is running"));
    }

    #[tokio::test]
    async fn a_restored_series_folder_is_tagged_again() {
        // "Delete files" for a series that stays clears its tags and
        // recycles the folder. Restoring the folder put the files back
        // and left every episode with no quality until the next
        // six-hourly sweep: only an episode entry was re-tagged.
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("recycle");
        let folder = tmp.path().join("media").join("Show");
        std::fs::create_dir_all(folder.join("Season 01")).unwrap();
        std::fs::write(
            folder
                .join("Season 01")
                .join("[G] Show - 07 (BD 1080p).mkv"),
            b"bytes",
        )
        .unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: tmp.path().join("media").display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let series_id = crate::test_support::seed_series(&db, 77, "Show").await;
        let outcome = recycle::recycle(
            &db,
            bin.to_str().unwrap(),
            RecycleKind::SeriesFolder,
            Some(series_id),
            "Show",
            &folder,
        )
        .await
        .unwrap();
        let recycle::RecycleOutcome::Recycled { entry_id } = outcome else {
            panic!("expected Recycled");
        };
        let state = build_test_app_state(db.clone(), None);

        let resp = restore(State(state), Path(entry_id)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        // The scan runs once the restore has let go of the import lock.
        let mut tagged = false;
        for _ in 0..100 {
            let rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM episode_quality_tags \
                 WHERE series_id = ? AND episode_number = 7 AND state = 'completed'",
            )
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
            if rows == 1 {
                tagged = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(tagged, "the restored files were left untagged");
    }

    #[tokio::test]
    async fn an_episode_is_not_restored_beside_another_file_for_it() {
        // Episode 7 was deleted, and a new file for it arrived under
        // another name. The only check was "nothing at the old name",
        // so the restore left two files for the episode and re-tagged
        // it from whichever the scan found first.
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("recycle");
        let season = tmp.path().join("media").join("Show").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        let old = season.join("Show - S01E07.mkv");
        std::fs::write(&old, b"old").unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: tmp.path().join("media").display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let series_id = crate::test_support::seed_series(&db, 78, "Show").await;
        let recycle::RecycleOutcome::Recycled { entry_id } = recycle::recycle(
            &db,
            bin.to_str().unwrap(),
            RecycleKind::Episode,
            Some(series_id),
            "Show",
            &old,
        )
        .await
        .unwrap() else {
            panic!("expected Recycled");
        };
        let newer = season.join("Show - S01E07 - A New Title.mkv");
        std::fs::write(&newer, b"new").unwrap();
        let state = build_test_app_state(db.clone(), None);

        let resp = restore(State(state.clone()), Path(entry_id.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::CONFLICT);
        assert!(
            !old.exists(),
            "restored beside the file that holds the episode"
        );

        // With that file out of the way the restore goes through.
        std::fs::remove_file(&newer).unwrap();
        let resp = restore(State(state), Path(entry_id)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert!(old.exists());
    }

    #[tokio::test]
    async fn page_lists_entries_and_endpoints_round_trip() {
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("recycle");
        let season = tmp.path().join("media").join("Show").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        let video = season.join("Show - S01E07.mkv");
        std::fs::write(&video, b"bytes").unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: tmp.path().join("media").display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let outcome = recycle::recycle(
            &db,
            bin.to_str().unwrap(),
            RecycleKind::Episode,
            Some(9),
            "Show",
            &video,
        )
        .await
        .unwrap();
        let recycle::RecycleOutcome::Recycled { entry_id } = outcome else {
            panic!("expected Recycled");
        };

        let state = build_test_app_state(db.clone(), None);
        let html = page(State(state.clone()), Query(RecycleQuery::default()))
            .await
            .0;
        assert!(html.contains("<h2>Recycle Bin</h2>"), "page must render");
        assert!(
            html.contains(&format!("recycle-{entry_id}")),
            "entry row missing"
        );
        assert!(html.contains("S01E07"));
        assert!(html.contains("recycle-empty-btn"));
        assert!(!html.contains("Recycle bin is off"));
        // The sub-page shape: the name and the Empty button are in the
        // page toolbar, and the sidebar is the way back to the library.
        assert!(
            html.contains("<div class=\"page-toolbar\">\n    <h2>Recycle Bin</h2>"),
            "{html}"
        );
        assert!(html.contains("class=\"subpage subpage-narrow\""), "{html}");
        assert!(!html.contains("Back to Library"), "{html}");

        // Series filter that matches nothing hides the row but keeps the page.
        let html = page(
            State(state.clone()),
            Query(RecycleQuery {
                series: "12345".into(),
                ..Default::default()
            }),
        )
        .await
        .0;
        assert!(html.contains("Nothing matches these filters"));
        assert!(!html.contains(&format!("recycle-{entry_id}")));

        // Restore through the endpoint puts the file back.
        let resp = restore(State(state.clone()), Path(entry_id.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert!(video.is_file());
        let resp = restore(State(state.clone()), Path(entry_id.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
        let resp = purge_entry(State(state.clone()), Path("zz".into())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let resp = empty(State(state.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_string(resp).await;
        assert!(body.contains("\"ok\":true"));
    }

    #[tokio::test]
    async fn page_without_bin_shows_disabled_banner_and_endpoints_refuse() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let html = page(State(state.clone()), Query(RecycleQuery::default()))
            .await
            .0;
        assert!(html.contains("Recycle bin is off"));
        let resp = empty(State(state)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    #[test]
    fn purge_in_copy_matches_sweep_semantics() {
        let today = time::macros::date!(2026 - 08 - 28);
        assert_eq!(purge_in("2026-08-28", 30, today), "in 31 days");
        // An age past the calendar's last year is a count, not a panic.
        assert_eq!(
            purge_in("2026-08-28", i64::MAX, today),
            format!("in {} days", i64::MAX)
        );
        assert_eq!(purge_in("2026-07-29", 30, today), "in 1 day");
        // 31 days old: the next hourly sweep drops it.
        assert_eq!(purge_in("2026-07-28", 30, today), "next cleanup");
        assert_eq!(purge_in("2026-01-01", 30, today), "next cleanup");
        assert_eq!(purge_in("2026-08-28", 0, today), "never (manual only)");
        assert_eq!(purge_in("garbage", 30, today), "");
    }

    #[test]
    fn entry_label_parses_episode_from_filename() {
        let mk = |kind: RecycleKind, path: &str| RecycleEntry {
            entry_id: "aaaaaaaa".into(),
            date: "2026-08-28".into(),
            dir: std::path::PathBuf::from("/bin/2026-08-28/aaaaaaaa"),
            manifest: recycle::RecycleManifest {
                kind,
                series_id: Some(1),
                series_title: "Show".into(),
                original_path: path.into(),
                recycled_at: 0,
                size_bytes: 0,
                files: vec![],
            },
        };
        assert_eq!(
            entry_label(&mk(
                RecycleKind::Episode,
                "/m/Show/Season 01/Show - S01E07.mkv"
            )),
            "S01E07"
        );
        assert_eq!(
            entry_label(&mk(
                RecycleKind::Episode,
                "/m/Show/Season 01/unparseable.mkv"
            )),
            "unparseable.mkv"
        );
        assert_eq!(
            entry_label(&mk(RecycleKind::SeriesFolder, "/m/Show")),
            "Entire series folder"
        );
    }
}
