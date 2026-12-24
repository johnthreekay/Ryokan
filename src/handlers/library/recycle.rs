//! Recycle bin page and its JSON endpoints. `GET /library/recycle` lists
//! entries by date bucket with Restore, Delete now and Empty; the
//! filesystem work is `services::recycle`'s.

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
use crate::services::grab_commit::series_anchors;
use crate::services::recycle::{self, PurgeReport, RecycleEntry, RecycleKind, RestoreOutcome};
use crate::services::{library_root, logger, media};

#[derive(Template)]
#[template(path = "recycle.html")]
struct RecycleTemplate {
    page: String,
    title_language: String,
    /// `recycle_bin_path` is non-empty.
    enabled: bool,
    /// The bin is configured but not writable now, so deletes are refused
    /// (`services::recycle::check_unwritable`).
    unwritable: bool,
    bin_path: String,
    groups: Vec<DateGroup>,
    /// Of the entries the filter shows.
    total_entries: usize,
    total_size: String,
    /// Of the whole bin, which is what Empty deletes.
    bin_entries: usize,
    bin_bytes: u64,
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
    /// `S01E07` for an episode, or what kind of folder it is.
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
        RecycleKind::SeasonFolder => "Rest of a season folder".to_string(),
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
    // `purge_old` drops a bucket once `today - bucket > age_days`, so on
    // the first cleanup tick of `bucket + age_days + 1`. Counted in days,
    // not by date arithmetic, so a huge age from a restored database is
    // only a large count.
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
    let media_root = cfg
        .as_ref()
        .map(|c| c.media_root.clone())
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
            kind_is_folder: entry.manifest.kind != RecycleKind::Episode,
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
    // Newest bucket first; `list_entries` already orders each bucket.
    groups.sort_by(|a, b| b.date.cmp(&a.date));

    let template = RecycleTemplate {
        page: "library_recycle".to_string(),
        title_language,
        enabled,
        unwritable: recycle::check_unwritable(&bin_path, &media_root).await,
        bin_path,
        groups,
        total_entries,
        total_size: recycle::human_bytes(total_bytes),
        bin_entries: all_entries.len(),
        bin_bytes: all_entries.iter().map(|e| e.manifest.size_bytes).sum(),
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

/// Undoes the delete's database side for a restored episode file: the tag
/// was cleared and the history marked `removed`. The history first gets the
/// row of the file's own `release` back, then the reclassify core re-tags
/// the file under it (every episode it holds). A pinned row only gets its
/// state and release back. A commentary that is back beside its episode
/// changes none of it: the rows are about the file the page shows for the
/// episode. Best-effort: the restore already succeeded, so failures only log.
async fn retag_restored_episode(
    state: &AppState,
    media_root: &str,
    series_id: i64,
    final_path: &std::path::Path,
    release: Option<&str>,
) {
    let name = final_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_lowercase();
    let read = match crate::models::series::get_by_id(&state.db, series_id).await {
        Ok(Some(row)) => media::library_span(&lower, &series_anchors(&row)),
        _ => media::parse_episode_span(&lower),
    };
    let Some(span) = read else {
        return;
    };
    // The number is the series' own as its folder is read (`- 55` can be
    // episode 7), the name's where the folder does not list the file.
    let held = match crate::models::series::get_by_id(&state.db, series_id).await {
        Ok(Some(row)) => {
            let folder = std::path::Path::new(media_root).join(&row.folder_name);
            let total = i64::from(row.episodes.unwrap_or(0));
            let files = media::scan_series_folder(media_root, &row.folder_name).await;
            let files =
                crate::services::own_season::read_files(&state.db, series_id, total, files).await;
            let is_it = |f: &&media::EpisodeFile| folder.join(&f.filename) == final_path;
            // A tag row would say the series has the episode.
            if files.another_entrys.iter().any(|f| is_it(&f)) {
                return;
            }
            let restored = files.held().find(is_it).cloned();
            if let Some(file) = &restored
                && files.is_commentary_beside(file)
            {
                // As Delete takes them. The other file can be one that says
                // less of the series than the commentary does.
                let files =
                    crate::services::own_season::surest_first(&state.db, series_id, files).await;
                let is_another_files = |episode: i32| {
                    let first = files.held().find(|f| f.holds(episode));
                    first.is_some_and(|f| f.filename != file.filename)
                };
                if file.episodes().any(is_another_files) {
                    return;
                }
            }
            restored
        }
        _ => None,
    };
    let held = held.map_or(span.episodes(), |f| f.episodes());
    let episode_number = *held.start();
    if let Some(release) = release {
        let size = tokio::fs::metadata(final_path)
            .await
            .map_or(0, |m| m.len() as i64);
        for episode in held.clone() {
            let _ = crate::models::episode_tags::record_restored_file(
                &state.db, series_id, episode, release, &name, size,
            )
            .await;
        }
    }
    match crate::handlers::library::crud::reclassify_on_disk_episode(
        state,
        series_id,
        episode_number,
    )
    .await
    {
        Ok(_) => {}
        Err((axum::http::StatusCode::CONFLICT, _)) => {
            // Pinned: the tag row survived the delete with a blank state.
            // Restore the state, keep the pin.
            let held: Vec<i32> = held.collect();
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

/// A file in the series folder that holds an episode of the entry being
/// restored. The restore only checks the old name is free, so an episode
/// re-filled under another name would end up with two files. `None` when
/// the series is gone, the name reads as no episode, or nothing holds it.
async fn file_holding_its_episode(
    state: &AppState,
    media_root: &str,
    entry: &RecycleEntry,
) -> Option<String> {
    use std::path::Path;
    let series_id = entry.manifest.series_id?;
    let row = crate::models::series::get_by_id(&state.db, series_id)
        .await
        .ok()
        .flatten()?;
    let original = Path::new(&entry.manifest.original_path);
    let below = original
        .strip_prefix(Path::new(media_root).join(&row.folder_name))
        .ok()
        .or_else(|| original.file_name().map(Path::new))?;
    let restored = media::EpisodeFile::at(below.to_str()?).filter(|f| !f.is_special)?;
    let mut files = media::scan_series_folder(media_root, &row.folder_name).await;
    if files.iter().any(|f| f.filename == restored.filename) {
        return Some(restored.filename);
    }
    // Where a name leaves the episode open, nothing says it has two files.
    let doubts = crate::services::own_season::Doubts::load(&state.db, &row).await;
    if doubts.about(&restored) {
        return None;
    }
    files.push(restored.clone());
    // Read together, so both go by the series' season: `S02E05` and
    // `S01E05` are one episode of a sequel kept under season 2, but two in
    // a first season's folder with the second merged in. No episode count,
    // so another season's files are in the answer too. And as one folder:
    // which episode a `- 55` is depends on the files named like it.
    let read = crate::services::own_season::read_files(&state.db, row.id, 0, files).await;
    // Another show's file is no second copy, whichever of the two is
    // restored, and Delete refuses it.
    if read.is_unplaced(&restored) {
        return None;
    }
    let beside = |files: &[media::EpisodeFile], by_season: bool| {
        let restored = files.iter().find(|f| f.filename == restored.filename)?;
        files
            .iter()
            .find(|f| {
                f.filename != restored.filename
                    && !read.is_unplaced(f)
                    && (!by_season || f.season_number == restored.season_number)
                    && f.episodes().any(|episode| restored.holds(episode))
                    // An episode and its commentary are no two copies.
                    && f.is_commentary() == restored.is_commentary()
                    && !doubts.about(f)
            })
            .map(|f| f.filename.clone())
    };
    beside(&read.own, false)
        .or_else(|| beside(&read.unclear, true))
        .or_else(|| beside(&read.another_entrys, true))
}

/// Best-effort media server rescan so a restore shows up right away.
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
    let restoring = restore_entry(state, entry_id);
    crate::services::shutdown::to_the_end("restoring from the recycle bin", restoring).await
}

async fn restore_entry(state: AppState, entry_id: String) -> Response {
    let (bin, media_root) = match bin_path(&state).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    // Read the manifest before the move, for the re-tag's series and release.
    let (series_id, release, restored_folder_of) = match recycle::find_entry(&bin, &entry_id).await
    {
        Ok(Some(entry)) if entry.manifest.kind == RecycleKind::Episode => {
            if let Some(holder) = file_holding_its_episode(&state, &media_root, &entry).await {
                return json_err(
                    axum::http::StatusCode::CONFLICT,
                    &format!(
                        "Another file holds this episode now: {holder}. Move or delete it first."
                    ),
                );
            }
            (entry.manifest.series_id, entry.manifest.release, None)
        }
        // A folder: its series, if still in the library ("Delete
        // files" keeps it), is scanned below.
        Ok(Some(entry)) => (None, None, entry.manifest.series_id),
        Ok(None) => (None, None, None),
        Err(e) => return json_err(status_for(&e), &e),
    };
    // Placement in the library belongs to the importers, under their
    // locks. A restore racing an import of the same episode could replace
    // the file just placed (a cross-device restore copies for a minute),
    // or have hardlink mode unlink the restored file. Same `try_lock` pair
    // as the temp sweep; busy means try again shortly.
    let (Ok(_post_proc), Ok(_manual_import)) = (
        crate::services::post_processing::POST_PROC_LOCK.try_lock(),
        crate::services::manual_import::import::IMPORT_LOCK.try_lock(),
    ) else {
        return json_err(
            axum::http::StatusCode::CONFLICT,
            "An import is running right now. Restore again in a moment.",
        );
    };
    // What goes back into an unmounted share's folder is on the wrong disk,
    // and makes the folder look like the library.
    if let Ok(Some(cfg)) = config::get_config(&state.db).await
        && !cfg.media_root.is_empty()
        && !library_root::media_root_is_there(&state.db, &cfg).await
    {
        return json_err(
            axum::http::StatusCode::CONFLICT,
            &library_root::describe_not_there(&cfg),
        );
    }
    match recycle::restore(&bin, &entry_id, &media_root).await {
        Ok(RestoreOutcome::Restored { final_path }) => {
            if let Some(series_id) = series_id {
                retag_restored_episode(
                    &state,
                    &media_root,
                    series_id,
                    &final_path,
                    release.as_deref(),
                )
                .await;
            }
            // A whole folder back under a series still in the library: its
            // tags went with the files, so scan it rather than wait for the
            // six-hourly sweep. The scan needs the import lock this restore
            // holds, so it is started, not awaited.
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
            // The .plexmatch lists the folder's files, so write it before
            // the server is asked to look.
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

async fn log_purged(state: &AppState, message: &str, detail: String, report: &PurgeReport) {
    match &report.left {
        None => logger::info(&state.db, LogCategory::Library, message, &detail).await,
        Some(left) => {
            logger::warn(
                &state.db,
                LogCategory::Library,
                &format!("{message}, but part of it could not be deleted"),
                &format!("{detail} left={left}"),
            )
            .await
        }
    }
}

/// The answer to a permanent delete. `left` names what could not go: the
/// page then says so and reads the bin again.
fn purged(message: String, report: PurgeReport) -> Response {
    let message = match &report.left {
        None => message,
        Some(left) => format!("{message}. Could not delete {left}"),
    };
    Json(serde_json::json!({
        "ok": true,
        "entries": report.entries,
        "bytes": report.bytes,
        "left": report.left,
        "message": message,
    }))
    .into_response()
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
        Ok(report) => {
            log_purged(
                &state,
                "Deleted recycle bin entry permanently",
                format!("entry={} bytes={}", entry_id, report.bytes),
                &report,
            )
            .await;
            purged(
                format!(
                    "Deleted permanently ({})",
                    recycle::human_bytes(report.bytes)
                ),
                report,
            )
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
            log_purged(
                &state,
                "Emptied recycle bin",
                format!(
                    "entries={} bytes={} date_dirs={}",
                    report.entries, report.bytes, report.date_dirs
                ),
                &report,
            )
            .await;
            let deleted = format!(
                "({} entr{}, {})",
                report.entries,
                if report.entries == 1 { "y" } else { "ies" },
                recycle::human_bytes(report.bytes)
            );
            match &report.left {
                None => purged(format!("Recycle bin emptied {deleted}"), report),
                Some(left) if report.entries == 0 => json_err(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("Could not delete {left}"),
                ),
                Some(_) => purged(format!("Deleted permanently {deleted}"), report),
            }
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

    /// End to end through the handlers: recycle a real file, render the
    /// page, restore via the endpoint, purge an unknown id. Guards the
    /// Askama render, which `unwrap_or_default` would turn into a blank
    /// page.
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

    /// The bin inside the media root, as the Settings placeholder has it,
    /// with the library share not mounted. Opening the page must not make
    /// the media root again on the local disk: an import takes a missing
    /// one for an unmounted share and waits.
    #[tokio::test]
    async fn opening_the_page_never_creates_a_missing_media_root() {
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let media_root = tmp.path().join("nas").join("anime");
        config::save_config(
            &db,
            &config::Config {
                media_root: media_root.display().to_string(),
                recycle_bin_path: media_root.join(".recycle").display().to_string(),
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        let html = page(State(state), Query(RecycleQuery::default())).await.0;
        assert!(html.contains("recycle"), "{html}");
        assert!(!tmp.path().join("nas").exists());
    }

    #[tokio::test]
    async fn a_restored_series_folder_is_tagged_again() {
        // "Delete files" for a series that stays clears its tags and
        // recycles the folder. Restoring the folder must re-tag it.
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

    /// A restore onto another disk copies for minutes, longer than a
    /// reverse proxy waits. The request goes with the connection, and the
    /// restore with its import locks has to go on without it.
    #[tokio::test]
    async fn a_restore_whose_request_is_cut_is_still_carried_out() {
        use futures_util::FutureExt;
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("recycle");
        let season = tmp.path().join("media").join("Show").join("Season 01");
        let file = season.join("[G] Show - 07 (BD 1080p).mkv");
        std::fs::create_dir_all(&season).unwrap();
        std::fs::write(&file, b"bytes").unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: tmp.path().join("media").display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let series_id = crate::test_support::seed_series(&db, 79, "Show").await;
        let recycle::RecycleOutcome::Recycled { entry_id } = recycle::recycle(
            &db,
            bin.to_str().unwrap(),
            RecycleKind::Episode,
            Some(series_id),
            "Show",
            &file,
        )
        .await
        .unwrap() else {
            panic!("expected Recycled");
        };
        let state = build_test_app_state(db.clone(), None);

        let answer = restore(State(state), Path(entry_id)).now_or_never();

        assert!(answer.is_none(), "cut before it answered");
        let mut tagged = false;
        for _ in 0..200 {
            let rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM episode_quality_tags \
                 WHERE series_id = ? AND episode_number = 7 AND state = 'completed'",
            )
            .bind(series_id)
            .fetch_one(&db)
            .await
            .unwrap();
            tagged = rows == 1;
            if tagged {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(tagged, "the file came back without its tag, or not at all");
        assert!(file.is_file());
    }

    #[tokio::test]
    async fn nothing_is_restored_into_an_unmounted_librarys_folder() {
        use crate::models::episode_tags;
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("recycle");
        let media = tmp.path().join("media");
        for show in ["Deleted", "Kept"] {
            std::fs::create_dir_all(media.join(show)).unwrap();
            std::fs::write(media.join(show).join("[G] Show - 01.mkv"), b"bytes").unwrap();
        }
        config::save_config(
            &db,
            &config::Config {
                media_root: media.display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let kept = crate::test_support::seed_series(&db, 78, "Kept").await;
        let name = "[G] Show - 01.mkv";
        let class = crate::services::source::classify_release_sync(name, None);
        episode_tags::record_grab(&db, kept, 1, &class, name, "", 5, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&db, kept, &[1]).await.unwrap();
        episode_tags::mark_grab_history_completed(&db, kept, 1, name, 5)
            .await
            .unwrap();
        let outcome = recycle::recycle(
            &db,
            bin.to_str().unwrap(),
            RecycleKind::SeriesFolder,
            None,
            "Deleted",
            &media.join("Deleted"),
        )
        .await
        .unwrap();
        let recycle::RecycleOutcome::Recycled { entry_id } = outcome else {
            panic!("expected Recycled");
        };
        let state = build_test_app_state(db.clone(), None);
        let away = tmp.path().join("nas");
        std::fs::rename(&media, &away).unwrap();
        std::fs::create_dir(&media).unwrap();

        let resp = restore(State(state.clone()), Path(entry_id.clone())).await;
        assert_eq!(resp.status(), axum::http::StatusCode::CONFLICT);
        assert_eq!(std::fs::read_dir(&media).unwrap().count(), 0);

        std::fs::remove_dir(&media).unwrap();
        std::fs::rename(&away, &media).unwrap();
        let resp = restore(State(state), Path(entry_id)).await;
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        assert!(media.join("Deleted").join(name).is_file());
    }

    #[tokio::test]
    async fn an_episode_is_not_restored_beside_another_file_for_it() {
        // Episode 7 was deleted, and a new file for it arrived under
        // another name. Restoring must not leave two files for it.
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

    /// Whether the restore finds its episode held goes by whose each file
    /// is, as everything else about the folder does.
    #[tokio::test]
    async fn a_restore_reads_a_season_s_folder_as_the_library_does() {
        const SECOND: &str = "UPDATE series SET anilist_id = 7791, title = 'K-ON!!', \
             title_romaji = 'K-ON!!', title_english = 'K-ON! Season 2', \
             folder_name = 'K-ON!', episodes = 26 WHERE id = ?";
        for (second_season, deleted, there, held) in [
            // K-ON!!'s own episode 1, filled again in its own folder.
            (
                true,
                "K-ON! Season 2 (2010)/[Trix] K-ON!! - 01.mkv",
                "K-ON! Season 2 (2010)/K-ON!! Ep 01 - Seniors!.mkv",
                true,
            ),
            // K-ON!'s episode 1 is back whatever the folder of K-ON!! holds.
            (
                false,
                "K-On!/K-ON! Ep 01 - Dissolution!.mkv",
                "K-On!!/K-ON!! Ep 01 - Seniors!.mkv",
                false,
            ),
            (
                false,
                "K-On!/K-ON! Ep 01 - Dissolution!.mkv",
                "K-ON! - S01E01.mkv",
                true,
            ),
        ] {
            let db = in_memory_pool().await;
            let tmp = tempfile::tempdir().unwrap();
            let bin = tmp.path().join("recycle");
            let folder = tmp.path().join("media").join("K-ON!");
            let (old, there) = (folder.join(deleted), folder.join(there));
            for path in [&old, &there] {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"an episode").unwrap();
            }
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
            let series_id = crate::test_support::seed_series(&db, 5680, "K-ON!").await;
            if second_season {
                sqlx::query(SECOND)
                    .bind(series_id)
                    .execute(&db)
                    .await
                    .unwrap();
            } else {
                crate::test_support::make_k_on(&db, series_id).await;
            }
            let recycle::RecycleOutcome::Recycled { entry_id } = recycle::recycle(
                &db,
                bin.to_str().unwrap(),
                RecycleKind::Episode,
                Some(series_id),
                "K-ON!",
                &old,
            )
            .await
            .unwrap() else {
                panic!("expected Recycled");
            };

            let resp = restore(State(build_test_app_state(db, None)), Path(entry_id)).await;

            let want = if held {
                axum::http::StatusCode::CONFLICT
            } else {
                axum::http::StatusCode::OK
            };
            assert_eq!(resp.status(), want, "{deleted}");
            assert_eq!(old.exists(), !held, "{deleted}");
        }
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
    async fn empty_is_told_the_whole_bin_whatever_the_filter_shows() {
        // Empty deletes everything, so a filtered page must not hand its
        // confirm the filtered count.
        let db = in_memory_pool().await;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("recycle");
        let media = tmp.path().join("media");
        config::save_config(
            &db,
            &config::Config {
                media_root: media.display().to_string(),
                recycle_bin_path: bin.display().to_string(),
                recycle_bin_age_days: 30,
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        for (series_id, show, episode, bytes) in [
            (27, "First Show", 2, 10),
            (27, "First Show", 3, 20),
            (50, "Second Show", 1, 3000),
        ] {
            let season = media.join(show).join("Season 01");
            std::fs::create_dir_all(&season).unwrap();
            let video = season.join(format!("{show} - S01E{episode:02}.mkv"));
            std::fs::write(&video, vec![0u8; bytes]).unwrap();
            recycle::recycle(
                &db,
                bin.to_str().unwrap(),
                RecycleKind::Episode,
                Some(series_id),
                show,
                &video,
            )
            .await
            .unwrap();
        }
        let state = build_test_app_state(db, None);
        let html = async |series: &str| {
            let query = RecycleQuery {
                series: series.into(),
                ..Default::default()
            };
            page(State(state.clone()), Query(query)).await.0
        };
        let whole_bin = "data-bin-entries=\"3\" data-bin-bytes=\"3030\" >";

        for (series, shown, size) in [("", 3, "3.0 KiB"), ("27", 2, "30 B"), ("999", 0, "0 B")] {
            let html = html(series).await;
            assert!(
                html.contains(&format!("id=\"recycle-total-entries\">{shown}<"))
                    && html.contains("id=\"recycle-total-noun\">items<")
                    && html.contains(&format!("id=\"recycle-total-size\">{size}<")),
                "filter {series:?}: the summary counts what is shown: {html}"
            );
            assert!(
                html.contains(whole_bin),
                "filter {series:?}: Empty is enabled and knows the whole bin: {html}"
            );
        }

        empty(State(state.clone())).await;
        let html = html("27").await;
        assert!(
            html.contains("data-bin-entries=\"0\" data-bin-bytes=\"0\" disabled>"),
            "{html}"
        );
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
                links: vec![],
                release: None,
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
