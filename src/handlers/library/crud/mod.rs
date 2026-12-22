//! Library CRUD handlers: add and remove series, set folder, monitoring and
//! upgrades, per-series search overrides, episode manual overrides,
//! reclassify, and refresh.

use askama::Template;
use axum::{
    Form,
    extract::{Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Json, Response},
};
use axum_htmx::HxRequest;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, grabbed_torrents, monitoring, series};
use crate::services::{
    future_seasons, library_add, logger, media, metadata_sync, monitoring as monitoring_service,
    own_season,
};

/// Per-episode monitor button: included in `templates/series.html`'s loop
/// and returned alone by `set_episode_monitoring`, so both use the field
/// names `ep.number` / `ep.monitored`. The page's click listener sends the
/// series id.
#[derive(Template)]
#[template(path = "partials/series/episode_monitor_button.html")]
struct EpisodeMonitorButtonPartial {
    ep: EpisodeMonitorButtonContext,
}

struct EpisodeMonitorButtonContext {
    number: i32,
    monitored: bool,
}

/// Inline save-status pill. `ok=true` fades out after 2 s (CSS);
/// `ok=false` keeps the message visible.
#[derive(Template)]
#[template(path = "partials/series/save_status_pill.html")]
struct SaveStatusPillPartial {
    ok: bool,
    message: String,
}

/// The Episode numbering hint, re-sent out of band after a save.
#[derive(Template)]
#[template(path = "partials/series/numbering_hint.html")]
struct NumberingHintPartial {
    hint: String,
    oob: bool,
}

use super::reconcile::reconcile_all_fallback_entries;
use super::search::{AutoSearchQuery, auto_search_series};
use super::{
    AddBody, AddSeriesForm, BulkManualOverrideForm, LibraryContains, LibraryContainsQuery,
    LibraryEntry, LibraryListQuery, ReclassifyEpisodeForm, RefreshSeriesForm, RemoveSeriesForm,
    SetAllowPtUpgradesForm, SetAllowUpgradesForm, SetEpisodeMonitoringForm, SetFolderForm,
    SetManualOverrideForm, SetMonitoringForm, SetSearchOverridesForm,
};

#[utoipa::path(
    post,
    path = "/api/library/add",
    tag = "Library",
    summary = "Add series to library",
    description = "Add an anime series to the tracked library. The body is either an id alone (`anilist_id`, `mal_id`, or both), which Ryokan looks up itself, or the series\' details as the Add New page sends them: `anilist_id` with `title`, `title_romaji`, `title_english`, `title_native`, `cover_url`, `format` and `status`, all seven or none. By id: with `anilist_id` the entry comes from AniList (`mal_id` beside it is used only while AniList cannot be reached); with `mal_id` alone it is the AniList entry of that MyAnimeList id, or a MyAnimeList series when AniList has none or cannot be reached. A series already in the library is answered with `created: false` and nothing is fetched. With details, an existing entry is updated. `monitor_mode` takes what a monitor picker sends (`all`, `future`, `missing`, `existing`, `sync`, `future_seasons`, `none`) and applies it to a series the request adds; left out, a new series gets the default for its airing status. A series already in the library keeps its mode either way. Besides the login session, this endpoint takes a key from Settings → API Keys with the `library:write` or `admin` scope, in the `X-Api-Key` header or as `?apikey=`.",
    request_body = AddSeriesForm,
    responses(
        (status = 200, description = "Series added/updated", body = serde_json::Value),
        (status = 400, description = "Unknown monitor mode, no id, or only some of the details"),
        (status = 401, description = "The API key is unknown or disabled"),
        (status = 403, description = "The API key lacks the `library:write` scope"),
        (status = 404, description = "No anime has that id"),
        (status = 409, description = "The MyAnimeList id is several AniList entries; the body names them"),
        (status = 500, description = "Database error"),
        (status = 502, description = "The series could not be looked up"),
        (status = 503, description = "AniList is rate-limiting Ryokan; try again shortly"),
    ),
)]
pub async fn add_series(
    State(state): State<AppState>,
    Json(form): Json<AddSeriesForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    // Check the choice before anything is written: an unknown mode is
    // refused, and so is "sync" with no account linked (it can be
    // unlinked after the page was drawn), which would leave the series at
    // `none` for good.
    if let Some(choice) = form
        .monitor_mode
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        if !monitoring::picker_choices(None)
            .iter()
            .any(|c| c.value == choice)
        {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                UNKNOWN_MONITOR_MODE.to_string(),
            ));
        }
        if choice == MONITOR_MODE_SYNC_SENTINEL
            && !crate::services::external_sync::has_linked_account(&state.db).await
        {
            return Err((
                axum::http::StatusCode::BAD_REQUEST,
                "Link an AniList or MyAnimeList account before choosing Sync.".to_string(),
            ));
        }
    }
    let write_failed = |e: String| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e);
    // An add by id that finds the series already there asks no provider
    // and writes nothing.
    let mut already_there = false;
    let added = match form
        .body()
        .map_err(|e| (axum::http::StatusCode::BAD_REQUEST, e))?
    {
        AddBody::Details(core) => library_add::upsert_row(&state, core)
            .await
            .map_err(write_failed)?,
        AddBody::ById { anilist_id, mal_id } => {
            match library_add::look_up(&state, anilist_id, mal_id)
                .await
                .map_err(lookup_refusal)?
            {
                library_add::LookedUp::Existing(row) => {
                    already_there = true;
                    library_add::Added {
                        id: row.id,
                        created: false,
                    }
                }
                library_add::LookedUp::Entry(entry) => {
                    library_add::upsert_row(&state, entry.core())
                        .await
                        .map_err(write_failed)?
                }
            }
        }
    };
    let id = added.id;
    // A series added back by hand is wanted again: drop any sync
    // exclusion recorded when it was removed.
    if let Ok(Some(row)) = series::get_by_id(&state.db, id).await {
        let _ =
            crate::models::sync_exclusions::delete_for_ids(&state.db, row.anilist_id, row.mal_id)
                .await;
    }

    // The Add New dialog's monitor choice, written before the hydration
    // starts because the metadata task reads the mode when it is done
    // (`library_add::start_hydration`). A failure is reported after the
    // hydration has started: the row exists either way.
    let choice = form
        .monitor_mode
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    //
    // Only for a series this request created: an add is not a mode
    // change. A script posting its whole list on every run would
    // otherwise re-pin each series and search it again.
    let chosen = match choice.filter(|_| added.created) {
        Some(choice) => {
            Some(apply_monitor_choice(&state, id, choice, ChoiceOrigin::NewSeries).await)
        }
        None => None,
    };

    let tracked = series::get_by_id(&state.db, id).await.ok().flatten();
    if let Some(tracked) = tracked.as_ref().filter(|_| !already_there) {
        let hydrated = library_add::start_hydration_tracked(&state, tracked);
        // The search (and the sync choice's list pass) waits for the
        // hydration: what is monitored depends on the count and air dates.
        if added.created && matches!(chosen, Some(Ok(_))) {
            follow_new_series(
                &state,
                id,
                choice == Some(MONITOR_MODE_SYNC_SENTINEL),
                hydrated,
            );
        }
    }

    // The row exists, so a mode that failed to save is a warning, not a
    // failed add.
    let mut warning: Option<String> = None;
    // With no choice written, a new series gets its default mode's rows.
    // An existing series keeps its rows, hand-set episodes included.
    let rows_as_they_stand = async {
        match tracked.as_ref() {
            Some(tracked) if !added.created => {
                monitoring_service::ensure_series_monitoring_rows(&state.db, tracked)
                    .await
                    .ok()
            }
            _ => monitoring_service::recompute_series_monitoring(&state.db, id)
                .await
                .ok(),
        }
    };
    let monitor = match chosen {
        Some(Ok(outcome)) => Some(outcome.summary),
        Some(Err((_, message))) => {
            warning = Some(format!("Its monitor mode could not be saved: {message}"));
            rows_as_they_stand.await
        }
        None => rows_as_they_stand.await,
    };

    Ok(Json(serde_json::json!({
        "ok": true,
        "id": id,
        "created": added.created,
        // For a caller that named only an id. A MAL-only series has none.
        "anilist_id": tracked.as_ref().map(|t| t.anilist_id).filter(|id| *id > 0),
        "mal_id": tracked.as_ref().and_then(|t| t.mal_id).filter(|id| *id > 0),
        "title": tracked.as_ref().map(|t| t.title.as_str()),
        "warning": warning,
        "monitor_mode": monitor.as_ref().map(|m| m.mode.as_str()).unwrap_or("future"),
        "monitored_count": monitor.as_ref().map(|m| m.monitored_count).unwrap_or(0),
        "total_count": monitor.as_ref().map(|m| m.total_count).unwrap_or(0),
        // False for an add by id that found the series already there.
        "hydrating": !already_there
    })))
}

#[utoipa::path(
    get,
    path = "/api/library/contains",
    tag = "Library",
    summary = "Check whether a series is in the library",
    description = "Looks a series up by `anilist_id`, `mal_id`, or both, by the rule an add goes by: the AniList id decides, and a MyAnimeList id beside it also finds the series when the library holds it under MyAnimeList alone. A MyAnimeList id by itself finds any series of that MyAnimeList entry. Answers 200 whether or not it is there; read `in_library`. Besides the login session, this endpoint takes a key from Settings → API Keys with the `library:read` or `admin` scope, in the `X-Api-Key` header or as `?apikey=`.",
    params(LibraryContainsQuery),
    responses(
        (status = 200, description = "Whether the series is in the library", body = LibraryContains),
        (status = 400, description = "No id, or one that is not a number above 0"),
        (status = 401, description = "The API key is unknown or disabled"),
        (status = 403, description = "The API key lacks the `library:read` scope"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn library_contains(
    State(state): State<AppState>,
    Query(query): Query<LibraryContainsQuery>,
) -> Result<Json<LibraryContains>, (StatusCode, String)> {
    let bad_request = |message: &str| (StatusCode::BAD_REQUEST, message.to_string());
    if query.anilist_id.is_none() && query.mal_id.is_none() {
        return Err(bad_request("Send anilist_id or mal_id."));
    }
    // A negative AniList id is Ryokan's own sentinel for a MAL-only
    // series; callers ask by `mal_id` instead.
    if query.anilist_id.is_some_and(|id| id <= 0) || query.mal_id.is_some_and(|id| id <= 0) {
        return Err(bad_request("An id is a number above 0."));
    }
    let found = library_add::find_by_ids(&state.db, query.anilist_id, query.mal_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(match found {
        Some(row) => LibraryContains {
            in_library: true,
            id: Some(row.id),
            anilist_id: Some(row.anilist_id).filter(|id| *id > 0),
            mal_id: row.mal_id.filter(|id| *id > 0),
            title: Some(row.title),
        },
        None => LibraryContains {
            in_library: false,
            id: None,
            anilist_id: query.anilist_id,
            mal_id: query.mal_id,
            title: None,
        },
    }))
}

#[utoipa::path(
    get,
    path = "/api/library",
    tag = "Library",
    summary = "List the library",
    description = "Every series in the library, newest first, with its ids, what is monitored and how many of its episodes are downloaded. `search` keeps the series with that text in one of their titles. Besides the login session, this endpoint takes a key from Settings → API Keys with the `library:read` or `admin` scope, in the `X-Api-Key` header or as `?apikey=`.",
    params(LibraryListQuery),
    responses(
        (status = 200, description = "The series; an empty list when none matches", body = Vec<LibraryEntry>),
        (status = 401, description = "The API key is unknown or disabled"),
        (status = 403, description = "The API key lacks the `library:read` scope"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn library_list(
    State(state): State<AppState>,
    Query(query): Query<LibraryListQuery>,
) -> Result<Json<Vec<LibraryEntry>>, (StatusCode, String)> {
    // A failed read is an error, never an empty library: a script that
    // fills the library would take that at its word.
    let failed = |e: sqlx::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let mut library = series::get_all(&state.db).await.map_err(failed)?;
    let media_root = config::get_config(&state.db)
        .await
        .map_err(failed)?
        .map(|c| c.media_root)
        .unwrap_or_default();
    let needle = query.search.unwrap_or_default().trim().to_lowercase();
    if !needle.is_empty() {
        library.retain(|s| super::shell::title_matches(s, &needle));
    }
    let counts = super::counts::LibraryCounts::load(&state.db, &media_root, &library).await;
    Ok(Json(
        library
            .into_iter()
            .map(|s| {
                let has = counts.of(&s);
                LibraryEntry {
                    id: s.id,
                    // Below zero is the MAL-only sentinel.
                    anilist_id: Some(s.anilist_id).filter(|id| *id > 0),
                    mal_id: s.mal_id.filter(|id| *id > 0),
                    title: s.title,
                    title_romaji: s.title_romaji,
                    title_english: s.title_english,
                    title_native: s.title_native,
                    format: s.format,
                    status: s.status,
                    year: s.season_year,
                    monitored: s.monitor_mode != "none",
                    monitor_mode: s.monitor_mode,
                    episodes: s.episodes.filter(|n| *n > 0),
                    episodes_aired: has.aired,
                    episodes_downloaded: has.downloaded,
                    episodes_missing: has.missing,
                    downloading: has.downloading,
                }
            })
            .collect(),
    ))
}

/// The status for an add by id that found nothing to add.
fn lookup_refusal(e: library_add::LookupError) -> (StatusCode, String) {
    use library_add::LookupError;
    match e {
        LookupError::Invalid(message) => (StatusCode::BAD_REQUEST, message),
        LookupError::NotFound(message) => (StatusCode::NOT_FOUND, message),
        LookupError::Ambiguous(message) => (StatusCode::CONFLICT, message),
        LookupError::RateLimited(message) => (StatusCode::SERVICE_UNAVAILABLE, message),
        LookupError::Unavailable(message) => (StatusCode::BAD_GATEWAY, message),
    }
}

#[utoipa::path(
    post,
    path = "/api/library/reconcile-fallbacks",
    tag = "Library",
    summary = "Reconcile fallback entries",
    description = "Attempt to upgrade MAL/Jikan-sourced library entries to AniList IDs.",
    responses(
        (status = 200, description = "Reconciliation report", body = serde_json::Value),
    ),
)]
pub async fn reconcile_fallbacks(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let report = reconcile_all_fallback_entries(&state.db).await;
    logger::info(
        &state.db,
        LogCategory::AniList,
        "Fallback reconciliation complete",
        &format!(
            "checked={}, upgraded={}, failed={}",
            report.checked, report.upgraded, report.failed
        ),
    )
    .await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "checked": report.checked,
        "upgraded": report.upgraded,
        "failed": report.failed,
        "message": format!("Checked {}, upgraded {}, failed {}", report.checked, report.upgraded, report.failed),
    })))
}

#[utoipa::path(
    post,
    path = "/api/library/remove",
    tag = "Library",
    summary = "Remove series from library",
    description = "Remove a tracked series from the library by its internal database ID.",
    request_body = RemoveSeriesForm,
    responses(
        (status = 200, description = "Series removed", body = serde_json::Value),
        (status = 409, description = "An import or another delete of the series is running; nothing was removed"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn remove_series(
    State(state): State<AppState>,
    Json(form): Json<RemoveSeriesForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, Json<serde_json::Value>)> {
    crate::services::shutdown::to_the_end("removing a series", remove_one(state, form)).await
}

async fn remove_one(
    state: AppState,
    form: RemoveSeriesForm,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, Json<serde_json::Value>)> {
    let series_id = form.id;
    let delete_files = form.delete_files.unwrap_or(true);
    // Read now, written only once the row is gone.
    let exclusion = if form.add_exclusion.unwrap_or(false) {
        sync_exclusion_snapshot(&state.db, series_id).await
    } else {
        None
    };

    // Every failure is logged and answered as JSON
    // `{ok:false, stage, message}` the page can show.
    async fn fail_with(
        db: &sqlx::SqlitePool,
        series_id: i64,
        stage: &'static str,
        err: String,
    ) -> (axum::http::StatusCode, Json<serde_json::Value>) {
        logger::error(
            db,
            LogCategory::Library,
            &format!("Remove from library failed at {} (id={})", stage, series_id),
            &err,
        )
        .await;
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "ok": false,
                "stage": stage,
                "message": err,
            })),
        )
    }

    // For the folder and the log's title. A missing row is not an error
    // (the delete is idempotent); there is just nothing to clean up.
    let tracked = match series::get_by_id(&state.db, series_id).await {
        Ok(t) => t,
        Err(e) => return Err(fail_with(&state.db, series_id, "lookup", e.to_string()).await),
    };

    // Shared with bulk delete (`cleanup_series_files`).
    let cleanup_report: Option<super::cleanup::SeriesCleanupReport> = if delete_files
        && let Some(ref tracked) = tracked
    {
        let (media_root, recycle_bin_path): (Option<String>, String) =
            match config::get_config(&state.db).await.ok().flatten() {
                Some(c) => (Some(c.media_root), c.recycle_bin_path),
                None => (None, String::new()),
            };
        match super::cleanup::cleanup_series_files(
            &state,
            series_id,
            &tracked.folder_name,
            &tracked.title,
            media_root.as_deref(),
            &recycle_bin_path,
        )
        .await
        {
            Ok(r) => Some(r),
            Err(e) if e == super::cleanup::IMPORT_RUNNING => {
                return Err((
                    axum::http::StatusCode::CONFLICT,
                    Json(serde_json::json!({ "ok": false, "message": e })),
                ));
            }
            Err(e) => return Err(fail_with(&state.db, series_id, "list_grabbed_torrents", e).await),
        }
    } else {
        None
    };

    let torrents_removed = cleanup_report
        .as_ref()
        .map(|r| r.torrents_removed)
        .unwrap_or(0);
    let torrent_failures = cleanup_report
        .as_ref()
        .map(|r| r.torrent_failures.clone())
        .unwrap_or_default();
    let folder_status = cleanup_report
        .as_ref()
        .map(|r| r.folder_status)
        .unwrap_or("skipped");
    let folder_detail = cleanup_report
        .as_ref()
        .map(|r| r.folder_detail.clone())
        .unwrap_or_default();
    let jellyfin_status = cleanup_report
        .as_ref()
        .map(|r| r.jellyfin_status)
        .unwrap_or("skipped");

    // The irreversible step, last.
    if let Err(e) = super::cleanup::remove_series_row(&state, series_id, delete_files).await {
        return Err(fail_with(&state.db, series_id, "delete_series", e.to_string()).await);
    }
    if let Some(snapshot) = exclusion {
        record_sync_exclusion(&state.db, snapshot).await;
    }

    let series_label = tracked
        .as_ref()
        .map(|t| crate::handlers::auth::sanitize_for_log(&t.title))
        .unwrap_or_else(|| format!("id={}", series_id));
    let safe_folder_detail = crate::handlers::auth::sanitize_for_log(&folder_detail);
    let safe_torrent_failures: Vec<String> = torrent_failures
        .iter()
        .map(|e| crate::handlers::auth::sanitize_for_log(e))
        .collect();
    let detail = format!(
        "id={}, delete_files={}, torrents_removed={}, folder={}{}{}, jellyfin={}",
        series_id,
        delete_files,
        torrents_removed,
        folder_status,
        if safe_folder_detail.is_empty() {
            String::new()
        } else {
            format!(" ({})", safe_folder_detail)
        },
        if safe_torrent_failures.is_empty() {
            String::new()
        } else {
            format!(", torrent_errors=[{}]", safe_torrent_failures.join("; "))
        },
        jellyfin_status,
    );
    // The row goes even after a partial cleanup, so log what stayed
    // behind (the page's toast reads the fields below).
    if matches!(
        folder_status,
        "error" | "refused" | "recycled_partly" | "removed_partly"
    ) || !torrent_failures.is_empty()
    {
        logger::warn(
            &state.db,
            LogCategory::Library,
            &format!(
                "Removed from library, with files or downloads left behind: {}",
                series_label
            ),
            &detail,
        )
        .await;
    } else {
        logger::info(
            &state.db,
            LogCategory::Library,
            &format!("Removed from library: {}", series_label),
            &detail,
        )
        .await;
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "torrents_removed": torrents_removed,
        "torrent_errors": torrent_failures,
        "folder": folder_status,
        "folder_detail": folder_detail,
        "jellyfin": jellyfin_status,
    })))
}

#[utoipa::path(
    post,
    path = "/api/library/folder",
    tag = "Library",
    summary = "Set series folder name",
    description = "Set the media library folder name for a tracked series.",
    request_body = SetFolderForm,
    responses(
        (status = 200, description = "Folder updated", body = serde_json::Value),
        (status = 400, description = "Not a usable folder name"),
        (status = 404, description = "No such series"),
        (status = 409, description = "Another series uses that folder"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn set_folder(
    State(state): State<AppState>,
    Json(form): Json<SetFolderForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let sanitized = crate::services::media::sanitize_folder_name(&form.folder_name);
    if sanitized.is_empty() || sanitized != form.folder_name {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "Invalid folder name".to_string(),
        ));
    }

    let db_error = |e: sqlx::Error| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let Some(row) = series::get_by_id(&state.db, form.series_id)
        .await
        .map_err(db_error)?
    else {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            "Series not found".to_string(),
        ));
    };
    // Two series in one folder read each other's files, and deleting or
    // upgrading one recycles the other's episodes.
    if let Some(other) = series::other_series_in_folder(&state.db, form.series_id, &sanitized)
        .await
        .map_err(db_error)?
    {
        return Err((
            axum::http::StatusCode::CONFLICT,
            format!("{other} already uses that folder."),
        ));
    }

    // Not a mode change: only episodes on disk in one folder and not the
    // other are decided again (`monitoring::folder_changed`).
    let before = monitoring_service::episodes_on_disk(&state.db, &row).await;
    series::update_folder(&state.db, form.series_id, &sanitized)
        .await
        .map_err(db_error)?;
    let _ = monitoring_service::folder_changed(&state.db, form.series_id, &before).await;
    // `.plexmatch` lists the folder's episode files.
    crate::services::plexmatch::sync_series(&state.db, form.series_id).await;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// Refresh and scan (Sonarr's "Refresh & Scan"): fetch the series'
/// metadata again, stamp its air dates, and classify untagged files.
///
/// The classify scan is started, not awaited: it queues behind
/// `POST_PROC_LOCK`, held for a whole import, and waiting would outlast a
/// reverse proxy's timeout. The metadata and air dates run in their own
/// awaited task, so a closed tab doesn't cut the write. A failed fetch is
/// a 502 with the providers' message.
#[utoipa::path(
    post,
    path = "/api/library/refresh",
    tag = "Library",
    summary = "Refresh and scan one series",
    description = "Fetch a tracked series' metadata and air dates again, and start classifying any untagged file in its folder (that part finishes in the background).",
    request_body = RefreshSeriesForm,
    responses(
        (status = 200, description = "Refreshed", body = serde_json::Value),
        (status = 404, description = "Series not found"),
        (status = 502, description = "Metadata providers could not be reached"),
    ),
)]
pub async fn refresh_series(
    State(state): State<AppState>,
    Form(form): Form<RefreshSeriesForm>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let tracked = series::get_by_id(&state.db, form.series_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))?;

    refresh_one_series(&state, tracked).await?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

/// One series refreshed, for [`refresh_series`] and the library's Refresh
/// selected: the scan started, metadata and air dates awaited, then the
/// media-server files rewritten where they changed
/// (`post_processing::refresh_series_sidecars`, which the 12-hour sweep
/// doesn't do).
pub(super) async fn refresh_one_series(
    state: &AppState,
    tracked: series::Series,
) -> Result<(), (StatusCode, String)> {
    let series_id = tracked.id;
    let title = tracked.title.clone();
    // Not awaited (see `refresh_series`).
    let scan_state = state.clone();
    let scan_series_id = tracked.id;
    let scan_title = tracked.title.clone();
    tokio::spawn(async move {
        let report = crate::services::post_processing::scan_series_for_unclassified(
            &scan_state,
            scan_series_id,
        )
        .await;
        if report.files_scanned > 0 {
            logger::info(
                &scan_state.db,
                LogCategory::Library,
                &format!("Classify scan for {scan_title}"),
                &format!(
                    "files_scanned={}, classified={}, needs_review={}",
                    report.files_scanned, report.files_classified, report.files_needing_review,
                ),
            )
            .await;
        }
    });

    let task_state = state.clone();
    let metadata = tokio::spawn(async move {
        let db = &task_state.db;
        let force_fallback = super::reconcile::force_mal_fallback_enabled(db).await;
        let metadata = metadata_sync::refresh_series_metadata(db, &tracked, force_fallback).await;
        match &metadata {
            Ok(detail) => {
                // Logged under the provider that answered.
                logger::info(
                    db,
                    metadata_sync::provider_category_for_detail(&tracked, detail),
                    &format!("Refreshed metadata for {}", tracked.title),
                    &format!(
                        "provider_id={}, mal_id={:?}, episodes={:?}",
                        detail.id, detail.id_mal, detail.episodes
                    ),
                )
                .await;
                // Fresh relations may list a sequel for a Future
                // Seasons series (a no-op for other modes). Not awaited:
                // the check takes `CHAIN_REFRESH_LOCK`, which the 12-hour
                // sweep can hold for minutes.
                let check_state = task_state.clone();
                let checked_id = tracked.id;
                tokio::spawn(async move {
                    future_seasons::check_series(&check_state, checked_id).await;
                });
            }
            Err(err) => {
                logger::warn(
                    db,
                    LogCategory::AniList,
                    &format!("Failed to refresh metadata for {}", tracked.title),
                    err,
                )
                .await;
            }
        }
        // Air dates are AniList's alone; a failure only delays the
        // calendar until the next `airing_refresh`. Skipped during an
        // AniList cooldown, where a request would extend the pause for
        // every caller.
        if crate::services::anilist::anilist_cooldown_active() {
            return metadata.map(|_| ());
        }
        if let Err(err) = crate::services::airing_refresh::refresh_for_series(db, tracked.id).await
        {
            logger::warn(
                db,
                LogCategory::AniList,
                &format!("Failed to stamp airings for {}", tracked.title),
                &err,
            )
            .await;
        }
        metadata.map(|_| ())
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Refresh task failed: {e}"),
        )
    })?;

    // Rewritten whether or not the providers answered, or a series keeps
    // what an older version wrote until its next import. A failure here
    // doesn't fail the refresh.
    if let Err(e) =
        crate::services::post_processing::refresh_series_sidecars(state, series_id).await
    {
        logger::warn(
            &state.db,
            LogCategory::Library,
            &format!("Could not write the media server files for {title}"),
            &e,
        )
        .await;
    }

    if let Err(err) = metadata {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("Metadata refresh failed: {err}"),
        ));
    }
    Ok(())
}

/// The value a monitor picker sends for "Sync from AL/MAL". Clears the
/// manual override and leaves `monitor_mode` for the background
/// watch-list pass (`external_sync::sync_after_choice`) to set, since the
/// status is only known once the list is fetched.
pub(crate) const MONITOR_MODE_SYNC_SENTINEL: &str = monitoring::SYNC_CHOICE;

/// The answer to a monitor choice that is none of the pickers'.
const UNKNOWN_MONITOR_MODE: &str = "Unknown monitor mode.";

/// Where a monitor choice came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChoiceOrigin {
    /// A picker on a series already in the library. `auto_grab` asks for
    /// a search of the monitored episodes afterwards.
    Change { auto_grab: bool },
    /// The Add New dialog, for a row this request created.
    NewSeries,
}

/// What `apply_monitor_choice` left behind.
pub(crate) struct ChoiceOutcome {
    pub summary: monitoring_service::MonitoringSummary,
    /// `series.monitor_mode_manual_override` after the write: false
    /// for the sync choice, true for a mode.
    pub manual_override: bool,
}

/// True when a search may follow a monitor choice: what it finds has a
/// download client to go to, of either protocol, and either the caller
/// asked for one and "auto-grab on add" is on, or "search on monitoring
/// change" is.
async fn search_follows_choice(state: &AppState, auto_grab: bool) -> bool {
    let cfg = config::get_config(&state.db).await.ok().flatten();
    if crate::services::upgrade::grab_routes(state, &cfg.clone().unwrap_or_default())
        .await
        .is_err()
    {
        return false;
    }
    let auto_grab_on_add = cfg.as_ref().map(|c| c.auto_grab_on_add).unwrap_or(true);
    let search_on_change = cfg
        .as_ref()
        .map(|c| c.search_on_monitoring_change)
        .unwrap_or(false);
    (auto_grab && auto_grab_on_add) || search_on_change
}

/// One monitor picker choice applied to one series, with what follows
/// from it: the one write for `set_monitoring` and `add_series`. The bulk
/// dialog uses `apply_monitor_mode`, which writes the same rows and never
/// searches.
///
/// - `sync`: the override is cleared and a watch-list pass starts in the
///   background. An existing series keeps its mode until the list
///   answers; a new one starts at `none` (what a series off the list
///   ends up with) and is searched once the list leaves anything
///   monitored.
/// - a mode: written with the override in one UPDATE, so a partial
///   failure can't leave a mode without its pin for the next sync to
///   overwrite. Then the search, and for Future Seasons on an existing
///   series the sequel check (a new one gets it from its hydration).
pub(crate) async fn apply_monitor_choice(
    state: &AppState,
    series_id: i64,
    choice: &str,
    origin: ChoiceOrigin,
) -> Result<ChoiceOutcome, (StatusCode, String)> {
    let db_error = |e: sqlx::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let new_series = origin == ChoiceOrigin::NewSeries;

    let service_error = |e: String| (StatusCode::INTERNAL_SERVER_ERROR, e);
    if choice == MONITOR_MODE_SYNC_SENTINEL {
        let summary = if new_series {
            monitoring_service::set_mode(
                &state.db,
                series_id,
                monitoring::MonitorMode::None,
                Some(false),
            )
            .await
            .map_err(service_error)?
        } else {
            // Only the pin goes; mode and rows wait for the list.
            series::update_monitor_mode_manual_override(&state.db, series_id, false)
                .await
                .map_err(db_error)?;
            monitoring_service::summary(&state.db, series_id)
                .await
                .map_err(service_error)?
        };
        logger::info(
            &state.db,
            LogCategory::Library,
            &format!("Cleared monitor_mode override for series {}", series_id),
            "a watch-list sync is starting to apply the AL/MAL-derived monitor_mode",
        )
        .await;
        // A new series' list pass, and the search after it, belong to
        // `follow_new_series`, which waits for the hydration first.
        if !new_series {
            let sync_state = state.clone();
            tokio::spawn(async move {
                crate::services::external_sync::sync_after_choice(&sync_state).await;
            });
        }
        return Ok(ChoiceOutcome {
            summary,
            manual_override: false,
        });
    }

    let Some(mode) = monitoring::MonitorMode::known(choice) else {
        return Err((StatusCode::BAD_REQUEST, UNKNOWN_MONITOR_MODE.to_string()));
    };
    // Mode, pin and rows in one step, or two choices at once can leave
    // one's mode over the other's rows.
    let summary = monitoring_service::set_mode(&state.db, series_id, mode, Some(true))
        .await
        .map_err(service_error)?;

    logger::info(
        &state.db,
        LogCategory::Library,
        &format!("Updated monitoring for series {}", series_id),
        &format!(
            "mode={}, monitored={}/{}",
            summary.mode.as_str(),
            summary.monitored_count,
            summary.total_count
        ),
    )
    .await;

    // Search the monitored episodes when asked for (`auto_grab_on_add`)
    // or when `search_on_monitoring_change` is on; never with nothing
    // monitored or no download client. The search takes only monitored
    // missing episodes, so narrowing a mode searches nothing.
    //
    // Not for a new series: its count and air dates aren't known yet, so
    // `follow_new_series` searches after the hydration.
    let auto_grab = match origin {
        ChoiceOrigin::NewSeries => false,
        ChoiceOrigin::Change { auto_grab } => auto_grab,
    };
    if !new_series && summary.monitored_count > 0 && search_follows_choice(state, auto_grab).await {
        // Only an `auto_grab` caller may have a hydration in flight; a
        // plain monitoring change searches at once, without the 3 s delay.
        let needs_hydration_delay = auto_grab;
        let state_clone = state.clone();
        tokio::spawn(async move {
            if needs_hydration_delay {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
            let _ = auto_search_series(
                axum::extract::State(state_clone),
                axum::extract::Path(series_id),
                axum::extract::Query(AutoSearchQuery::default()),
            )
            .await;
        });
    }

    if mode == monitoring::MonitorMode::FutureSeasons && !new_series {
        let check_state = state.clone();
        tokio::spawn(async move {
            future_seasons::check_series(&check_state, series_id).await;
        });
    }

    Ok(ChoiceOutcome {
        summary,
        manual_override: true,
    })
}

/// What follows the Add New choice on a new series once `hydrated` (the
/// metadata task, which writes the monitor rows from the count and air
/// dates) is done: the sync choice's watch-list pass, then the search of
/// whatever is monitored. Decided earlier, an airing show was never
/// searched.
fn follow_new_series(
    state: &AppState,
    series_id: i64,
    sync: bool,
    hydrated: tokio::task::JoinHandle<()>,
) {
    let state = state.clone();
    tokio::spawn(async move {
        // A hydration that panicked or failed leaves the request-time
        // monitoring in place; the search still runs on that.
        let _ = hydrated.await;
        if sync {
            crate::services::external_sync::sync_after_choice(&state).await;
        }
        let wanted = monitoring::get_grabbable_episode_numbers(&state.db, series_id).await;
        if wanted.is_ok_and(|eps| !eps.is_empty()) && search_follows_choice(&state, true).await {
            let _ = auto_search_series(
                axum::extract::State(state),
                axum::extract::Path(series_id),
                axum::extract::Query(AutoSearchQuery::default()),
            )
            .await;
        }
    });
}

/// Apply a monitor mode (or the sync sentinel) to one series and its
/// rows, with no search. The bulk dialog's write. The error is shown to
/// the user as is.
pub(crate) async fn apply_monitor_mode(
    db: &sqlx::SqlitePool,
    series_id: i64,
    mode_str: &str,
) -> Result<(), String> {
    // An UPDATE of a missing id succeeds, so check first or a stale tab's
    // id reads as done.
    let exists = series::get_by_id(db, series_id)
        .await
        .map_err(|e| format!("Lookup failed: {e}"))?
        .is_some();
    if !exists {
        return Err(format!("Series {series_id} no longer exists"));
    }

    if mode_str == MONITOR_MODE_SYNC_SENTINEL {
        // Only the pin goes; mode and rows wait for the list.
        series::update_monitor_mode_manual_override(db, series_id, false)
            .await
            .map_err(|e| format!("Failed to clear monitor override: {e}"))?;
    } else {
        let mode = monitoring::MonitorMode::known(mode_str)
            .ok_or_else(|| UNKNOWN_MONITOR_MODE.to_string())?;
        monitoring_service::set_mode(db, series_id, mode, Some(true))
            .await
            .map_err(|e| format!("Failed to set monitor mode: {e}"))?;
    }
    Ok(())
}

#[utoipa::path(
    post,
    path = "/api/library/monitoring",
    tag = "Library",
    summary = "Set series monitoring mode",
    description = "Update the monitoring mode for a tracked series: `all`, `future`, `missing`, `existing`, `future_seasons` or `none`, or `sync` to follow the linked AniList / MyAnimeList list.",
    request_body = SetMonitoringForm,
    responses(
        (status = 200, description = "Monitoring updated", body = serde_json::Value),
        (status = 400, description = "Unknown monitoring mode"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn set_monitoring(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<SetMonitoringForm>,
) -> Result<Response, (StatusCode, String)> {
    let series_id = form.series_id;
    let outcome = apply_monitor_choice(
        &state,
        series_id,
        &form.monitor_mode,
        ChoiceOrigin::Change {
            auto_grab: form.auto_grab.unwrap_or(false),
        },
    )
    .await?;
    let summary = outcome.summary;

    let monitored_episodes = monitoring::get_monitored_episode_numbers(&state.db, series_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(monitoring_response(
        is_htmx,
        serde_json::json!({
            "ok": true,
            "monitor_mode": summary.mode.as_str(),
            "monitor_mode_label": summary.mode.label(),
            "monitor_mode_manual_override": outcome.manual_override,
            "monitored_count": summary.monitored_count,
            "total_count": summary.total_count,
            "all_monitored": summary.total_count > 0 && summary.monitored_count >= summary.total_count,
            "monitored_episodes": monitored_episodes,
        }),
    ))
}

/// Above this many monitored episodes the HTMX response reloads the page
/// instead of carrying the list in a header.
const MONITORING_EVENT_MAX_EPISODES: usize = 2000;

/// HTMX: an empty 200 with `HX-Trigger: ryokan-monitoring-changed` and
/// the monitored list, which `series_episode_actions.js` applies without a
/// reload. Numbers, booleans and the mode slug only, so the header is
/// ASCII. Other callers get the JSON summary.
fn monitoring_response(is_htmx: bool, body: serde_json::Value) -> Response {
    if !is_htmx {
        return Json(body).into_response();
    }
    let too_many = body["monitored_episodes"]
        .as_array()
        .map(|a| a.len() > MONITORING_EVENT_MAX_EPISODES)
        .unwrap_or(true);
    if too_many {
        return (
            [(
                axum::http::header::HeaderName::from_static("hx-refresh"),
                "true",
            )],
            StatusCode::OK,
        )
            .into_response();
    }
    let payload = serde_json::json!({
        "ryokan-monitoring-changed": {
            "monitor_mode": body["monitor_mode"],
            "monitor_mode_manual_override": body["monitor_mode_manual_override"],
            "monitored_count": body["monitored_count"],
            "total_count": body["total_count"],
            "all_monitored": body["all_monitored"],
            "monitored_episodes": body["monitored_episodes"],
        }
    });
    let mut resp = StatusCode::OK.into_response();
    resp.headers_mut().insert(
        "HX-Trigger",
        payload
            .to_string()
            .parse()
            .expect("numeric and slug-only JSON must parse as a HeaderValue"),
    );
    resp
}

#[utoipa::path(
    post,
    path = "/api/library/episode-monitoring",
    tag = "Library",
    summary = "Set episode monitoring",
    description = "Toggle monitoring on or off for a specific episode of a tracked series.",
    request_body = SetEpisodeMonitoringForm,
    responses(
        (status = 200, description = "Episode monitoring updated", body = serde_json::Value),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn set_episode_monitoring(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<SetEpisodeMonitoringForm>,
) -> Result<Response, (StatusCode, String)> {
    monitoring::set_episode_monitored(
        &state.db,
        form.series_id,
        form.episode_number,
        form.monitored,
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // Read back, never recomputed: `recompute_series_monitoring`
    // re-applies the mode and would undo this toggle. The total is the
    // series' episodes, not its rows (Missing Episodes has no row for an
    // unaired episode).
    let summary = monitoring_service::summary(&state.db, form.series_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let total_count = summary.total_count;
    let monitored_count = summary.monitored_count;
    let all_monitored = total_count > 0 && monitored_count >= total_count;
    // HTMX: the button's HTML, which the click listener swaps in
    // (`outerHTML`). Otherwise JSON.
    if is_htmx {
        let html = EpisodeMonitorButtonPartial {
            ep: EpisodeMonitorButtonContext {
                number: form.episode_number,
                monitored: form.monitored,
            },
        }
        .render()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        // The rest of the page learns the new totals from this event.
        // Numbers and booleans only, so the header is ASCII.
        let payload = serde_json::json!({
            "ryokan-monitoring-changed": {
                "monitored_count": monitored_count,
                "total_count": total_count,
                "all_monitored": all_monitored,
            }
        });
        let mut resp = Html(html).into_response();
        resp.headers_mut().insert(
            "HX-Trigger",
            payload
                .to_string()
                .parse()
                .expect("numeric JSON must parse as a HeaderValue"),
        );
        Ok(resp)
    } else {
        Ok(Json(serde_json::json!({
            "ok": true,
            "episode_number": form.episode_number,
            "monitored": form.monitored,
            "monitored_count": monitored_count,
            "total_count": total_count,
            "all_monitored": all_monitored,
        }))
        .into_response())
    }
}

/// Toggle the per-series upgrade opt-in. Off, the upgrade sweep skips the
/// series.
#[utoipa::path(
    post,
    path = "/api/library/allow-upgrades",
    tag = "Library",
    summary = "Toggle series upgrade opt-in",
    description = "Enable or disable automated upgrades for a single tracked series.",
    request_body = SetAllowUpgradesForm,
    responses(
        (status = 200, description = "Allow-upgrades toggled", body = serde_json::Value),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn set_allow_upgrades(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<SetAllowUpgradesForm>,
) -> Result<Response, (StatusCode, String)> {
    series::update_allow_upgrades(&state.db, form.series_id, form.allow)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "Upgrade opt-in for series {} set to {}",
            form.series_id, form.allow
        ),
        "",
    )
    .await;
    // HTMX: an empty 200 (the checkbox already shows the state).
    // Otherwise JSON; the body is form-encoded either way.
    if is_htmx {
        Ok(StatusCode::OK.into_response())
    } else {
        Ok(Json(serde_json::json!({
            "ok": true,
            "series_id": form.series_id,
            "allow_upgrades": form.allow,
        }))
        .into_response())
    }
}

/// Toggle the per-series private-tracker upgrade opt-in (default off).
/// Off, the upgrade sweep never picks a private-tracker release for the
/// series. First grabs and manual searches aren't gated.
#[utoipa::path(
    post,
    path = "/api/library/allow-pt-upgrades",
    tag = "Library",
    summary = "Toggle series PT upgrade opt-in",
    description = "Enable or disable private-tracker-sourced upgrades for a single tracked series. Default off — when off, the upgrade sweep skips upgrade candidates whose source indexer is marked private (`indexers.is_private_tracker = 1`). Initial grabs and manual searches aren't affected.",
    request_body = SetAllowPtUpgradesForm,
    responses(
        (status = 200, description = "PT upgrade opt-in toggled", body = serde_json::Value),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn set_allow_pt_upgrades(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<SetAllowPtUpgradesForm>,
) -> Result<Response, (StatusCode, String)> {
    series::update_allow_pt_upgrades(&state.db, form.series_id, form.allow)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "PT upgrade opt-in for series {} set to {}",
            form.series_id, form.allow
        ),
        "",
    )
    .await;
    if is_htmx {
        Ok(StatusCode::OK.into_response())
    } else {
        Ok(Json(serde_json::json!({
            "ok": true,
            "series_id": form.series_id,
            "allow_pt_upgrades": form.allow,
        }))
        .into_response())
    }
}

/// Save the series Edit dialog: search overrides, aliases, group list,
/// numbering and the upgrade boxes. An empty string clears an override back to the
/// global default.
#[utoipa::path(
    post,
    path = "/api/library/search-overrides",
    tag = "Library",
    summary = "Update series search overrides",
    description = "Set or clear the per-series Nyaa uploader restriction, custom query tokens, alternate titles and release group filter. Empty strings clear the override. With `upgrades` present, also saves the two upgrade flags.",
    request_body = SetSearchOverridesForm,
    responses(
        (status = 200, description = "Search overrides updated", body = serde_json::Value),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn set_search_overrides(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<SetSearchOverridesForm>,
) -> Result<Response, (StatusCode, String)> {
    let numbering = form
        .episode_numbering
        .as_deref()
        .map(crate::services::numbering::NumberingSetting::from_str);
    let mut result = series::update_search_overrides_and_numbering(
        &state.db,
        form.series_id,
        &form.custom_query_tokens,
        &form.restrict_to_uploader,
        &form.alternate_titles,
        form.only_groups.as_deref(),
        numbering,
    )
    .await;
    // The upgrade boxes save with the form, like every other field.
    let upgrades = form.upgrades.as_ref().map(|_| {
        (
            form.allow_upgrades.is_some(),
            form.allow_pt_upgrades.is_some(),
        )
    });
    if let (true, Some((allow, allow_pt))) = (result.is_ok(), upgrades) {
        result = series::update_allow_upgrades(&state.db, form.series_id, allow).await;
        if result.is_ok() {
            result = series::update_allow_pt_upgrades(&state.db, form.series_id, allow_pt).await;
        }
    }
    // The next interactive search reads the new aliases and numbering,
    // not five minutes of the old list.
    let saved_row = if result.is_ok() {
        series::get_by_id(&state.db, form.series_id)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    if result.is_ok() {
        crate::services::interactive_search_cache::forget_series(
            &state.interactive_search_cache,
            &[
                Some(form.series_id),
                saved_row.as_ref().map(|s| s.anilist_id),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
        );
    }
    let numbering_log = numbering.map(|n| n.as_str()).unwrap_or("unchanged");
    // What the row holds now: the posted list as stored, or the stored
    // one when the form left the field out.
    let only_groups_saved = match form.only_groups.as_deref() {
        Some(raw) => crate::services::group_filter::normalize_group_list(raw),
        None => saved_row
            .as_ref()
            .map(|s| s.only_groups.clone())
            .unwrap_or_default(),
    };

    // HTMX: always 200 so the pill is swapped on failure too (a dropped
    // swap leaves "Saving..." stuck).
    if is_htmx {
        if let Err(e) = result {
            let html = SaveStatusPillPartial {
                ok: false,
                message: format!("Failed to save overrides: {e}"),
            }
            .render()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            return Ok(Html(html).into_response());
        }
        logger::info(
            &state.db,
            LogCategory::Library,
            &format!("Search overrides updated for series {}", form.series_id),
            &format!(
                "tokens={:?} restrict_to={:?} only_groups={:?} episode_numbering={:?} upgrades={:?}",
                form.custom_query_tokens.trim(),
                form.restrict_to_uploader.trim(),
                only_groups_saved,
                numbering_log,
                upgrades,
            ),
        )
        .await;
        let mut html = SaveStatusPillPartial {
            ok: true,
            message: String::new(),
        }
        .render()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        // The line under the numbering select follows the saved choice.
        if let Some(row) = &saved_row {
            html.push_str(
                &NumberingHintPartial {
                    hint: crate::services::numbering::setting_hint(
                        row.cumulative_prior_episodes,
                        crate::services::numbering::OffsetSource::from_str(
                            &row.cumulative_offset_source,
                        ),
                        crate::services::numbering::NumberingSetting::from_str(
                            &row.episode_numbering,
                        ),
                        row.tag_season(),
                    ),
                    oob: true,
                }
                .render()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
            );
        }
        return Ok(Html(html).into_response());
    }

    result.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!("Search overrides updated for series {}", form.series_id),
        &format!(
            "tokens={:?} restrict_to={:?} only_groups={:?} episode_numbering={:?} upgrades={:?}",
            form.custom_query_tokens.trim(),
            form.restrict_to_uploader.trim(),
            only_groups_saved,
            numbering_log,
            upgrades,
        ),
    )
    .await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "series_id": form.series_id,
        "custom_query_tokens": form.custom_query_tokens.trim(),
        "alternate_titles": series::normalize_alternate_titles(&form.alternate_titles),
        "restrict_to_uploader": form.restrict_to_uploader.trim(),
        "only_groups": only_groups_saved,
        "episode_numbering": numbering_log,
    }))
    .into_response())
}

/// Pin (or clear) one episode's source and resolution so no reclassify
/// overwrites it. An empty `source` clears the pin.
#[utoipa::path(
    post,
    path = "/api/library/manual-override",
    tag = "Library",
    summary = "Set manual source override on an episode",
    description = "Force a specific source/resolution classification on an episode, or clear an existing override.",
    request_body = SetManualOverrideForm,
    responses(
        (status = 200, description = "Override applied", body = serde_json::Value),
        (status = 409, description = "The episode has no file and no download to tag"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn set_manual_override(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<SetManualOverrideForm>,
) -> Result<Response, (StatusCode, String)> {
    use crate::services::source::{Resolution, Source, WebKind};

    let (source_str, resolution_str, web_kind_str) = if form.source.is_empty() {
        (String::new(), String::new(), String::new())
    } else {
        let parsed_source = Source::from_str(&form.source);
        if parsed_source == Source::Unknown {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("invalid source: {:?}", form.source),
            ));
        }
        let parsed_resolution = Resolution::from_str(&form.resolution);
        if parsed_resolution == Resolution::Unknown {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("invalid resolution: {:?}", form.resolution),
            ));
        }
        let parsed_web_kind = WebKind::from_str(&form.web_kind);
        (
            parsed_source.as_str().to_string(),
            parsed_resolution.as_str().to_string(),
            parsed_web_kind.as_str().to_string(),
        )
    };

    if !source_str.is_empty() {
        require_something_to_tag(&state, form.series_id, form.episode_number).await?;
    }

    episode_tags::set_manual_override(
        &state.db,
        form.series_id,
        form.episode_number,
        &source_str,
        &resolution_str,
        form.is_remux,
        form.is_bdmv,
        &web_kind_str,
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let action = if source_str.is_empty() {
        "cleared".to_string()
    } else {
        format!("{} {}", source_str, resolution_str)
    };
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "Manual override {} for series {} ep {}",
            action, form.series_id, form.episode_number
        ),
        "",
    )
    .await;

    // HTMX: reload the page to redraw the quality tags.
    if is_htmx {
        return Ok((
            [(
                axum::http::header::HeaderName::from_static("hx-refresh"),
                "true",
            )],
            StatusCode::OK,
        )
            .into_response());
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "series_id": form.series_id,
        "episode_number": form.episode_number,
        "source": source_str,
        "resolution": resolution_str,
        "is_remux": form.is_remux,
    }))
    .into_response())
}

/// 409 unless the episode has a tag row or an untagged file on disk.
/// `episode_tags::set_manual_override` inserts a missing row as
/// `completed`, which would make a missing episode read as downloaded.
async fn require_something_to_tag(
    state: &AppState,
    series_id: i64,
    episode_number: i32,
) -> Result<(), (StatusCode, String)> {
    let internal = |e: sqlx::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let has_row = episode_tags::get_for_series(&state.db, series_id)
        .await
        .map_err(internal)?
        .contains_key(&episode_number);
    if has_row {
        return Ok(());
    }
    let series_row = series::get_by_id(&state.db, series_id)
        .await
        .map_err(internal)?;
    let media_root = config::get_config(&state.db)
        .await
        .map_err(internal)?
        .map(|cfg| cfg.media_root)
        .unwrap_or_default();
    let on_disk = match series_row {
        Some(row) if !row.folder_name.is_empty() && !media_root.is_empty() => {
            let files = media::scan_series_folder(&media_root, &row.folder_name).await;
            let total = i64::from(row.episodes.unwrap_or(0));
            own_season::read_files(&state.db, row.id, total, files)
                .await
                .shown()
                .any(|f| f.holds(episode_number))
        }
        _ => false,
    };
    if on_disk {
        return Ok(());
    }
    Err((
        StatusCode::CONFLICT,
        format!("Episode {episode_number} has no file or download to tag."),
    ))
}

/// Apply many manual overrides, each succeeding or failing on its own,
/// with a per-item result.
#[utoipa::path(
    post,
    path = "/api/library/bulk-manual-override",
    tag = "Library",
    summary = "Batch-apply manual source overrides",
    description = "Apply (or clear) manual overrides for multiple episodes in one call. Each item is validated independently — per-item failures are reported in `failed[]` without aborting the batch.",
    request_body = BulkManualOverrideForm,
    responses(
        (status = 200, description = "Batch processed (see per-item results)", body = serde_json::Value),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn bulk_manual_override(
    State(state): State<AppState>,
    Json(form): Json<BulkManualOverrideForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    use crate::services::source::{Resolution, Source, WebKind};

    let mut applied = 0_usize;
    let mut failed: Vec<serde_json::Value> = Vec::new();

    for item in &form.items {
        let (source_str, resolution_str, web_kind_str) = if item.source.is_empty() {
            (String::new(), String::new(), String::new())
        } else {
            let parsed_source = Source::from_str(&item.source);
            if parsed_source == Source::Unknown {
                failed.push(serde_json::json!({
                    "series_id": item.series_id,
                    "episode_number": item.episode_number,
                    "error": format!("invalid source: {:?}", item.source),
                }));
                continue;
            }
            let parsed_resolution = Resolution::from_str(&item.resolution);
            if parsed_resolution == Resolution::Unknown {
                failed.push(serde_json::json!({
                    "series_id": item.series_id,
                    "episode_number": item.episode_number,
                    "error": format!("invalid resolution: {:?}", item.resolution),
                }));
                continue;
            }
            let parsed_web_kind = WebKind::from_str(&item.web_kind);
            (
                parsed_source.as_str().to_string(),
                parsed_resolution.as_str().to_string(),
                parsed_web_kind.as_str().to_string(),
            )
        };

        if !source_str.is_empty()
            && let Err((_, reason)) =
                require_something_to_tag(&state, item.series_id, item.episode_number).await
        {
            failed.push(serde_json::json!({
                "series_id": item.series_id,
                "episode_number": item.episode_number,
                "error": reason,
            }));
            continue;
        }

        let write_result = episode_tags::set_manual_override(
            &state.db,
            item.series_id,
            item.episode_number,
            &source_str,
            &resolution_str,
            item.is_remux,
            item.is_bdmv,
            &web_kind_str,
        )
        .await;

        match write_result {
            Ok(_) => applied += 1,
            Err(e) => failed.push(serde_json::json!({
                "series_id": item.series_id,
                "episode_number": item.episode_number,
                "error": e.to_string(),
            })),
        }
    }

    if failed.is_empty() {
        logger::info(
            &state.db,
            LogCategory::Library,
            &format!(
                "Bulk manual override: {} of {} applied",
                applied,
                form.items.len()
            ),
            "",
        )
        .await;
    } else {
        let detail = serde_json::to_string(&failed).unwrap_or_default();
        logger::warn(
            &state.db,
            LogCategory::Library,
            &format!(
                "Bulk manual override: {} of {} applied, {} failed",
                applied,
                form.items.len(),
                failed.len()
            ),
            &detail,
        )
        .await;
    }

    Ok(Json(serde_json::json!({
        "ok": failed.is_empty(),
        "applied": applied,
        "requested": form.items.len(),
        "failed": failed,
    })))
}

/// Classify one on-disk episode and persist the tag, as the classify
/// sweep does: the Reclassify button and the recycle-bin restore. A
/// pinned episode is a 409. Errors carry the endpoint's HTTP status.
pub(crate) async fn reclassify_on_disk_episode(
    state: &AppState,
    series_id: i64,
    episode_number: i32,
) -> Result<crate::services::source::ClassificationResult, (axum::http::StatusCode, String)> {
    use crate::services::source::{self, SeriesContext};
    use std::path::Path;

    let series_row = series::get_by_id(&state.db, series_id)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((
            axum::http::StatusCode::NOT_FOUND,
            format!("series {} not found", series_id),
        ))?;

    // A pinned row would silently ignore the write (`update_classification`
    // keeps the override), so refuse it.
    let existing_tags = episode_tags::get_for_series(&state.db, series_id)
        .await
        .unwrap_or_default();
    if existing_tags
        .get(&episode_number)
        .map(|t| t.manual_override)
        .unwrap_or(false)
    {
        return Err((
            axum::http::StatusCode::CONFLICT,
            "This episode has a manual override. Clear it to classify the file again.".to_string(),
        ));
    }

    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "config not initialized".to_string(),
        ))?;

    if series_row.folder_name.is_empty() || cfg.media_root.is_empty() {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            "series has no on-disk folder yet".to_string(),
        ));
    }

    // The file the series page shows for the episode.
    let files = own_season::read_files(
        &state.db,
        series_row.id,
        i64::from(series_row.episodes.unwrap_or(0)),
        media::scan_series_folder(&cfg.media_root, &series_row.folder_name).await,
    )
    .await;
    let file = files.shown().find(|f| f.holds(episode_number)).ok_or((
        axum::http::StatusCode::NOT_FOUND,
        format!(
            "No file on disk for episode {}. Import or download it first.",
            episode_number
        ),
    ))?;

    let series_root = Path::new(&cfg.media_root).join(&series_row.folder_name);
    let file_path = series_root.join(&file.filename);
    if !file_path.exists() {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            format!("file disappeared before classify: {}", file_path.display()),
        ));
    }

    // As the scan does: the release this file came from, so the tags
    // stripped from the library name still count, else the file's name.
    // Never another episode's grab (`ReleaseNames::release_of`).
    let classify_title = crate::services::post_processing::ReleaseNames::load(&state.db, series_id)
        .await
        .release_of(file)
        .map(str::to_string)
        .unwrap_or_else(|| file.filename.clone());

    let is_batch = grabbed_torrents::get_is_batch_by_name(&state.db, series_id, &classify_title)
        .await
        .unwrap_or(false);

    let result = source::classify_post_download(
        &state.db,
        &file_path,
        Some(&series_root),
        &classify_title,
        Some(SeriesContext {
            status: &series_row.status,
            season_year: series_row.season_year,
            end_year: series_row.end_year,
        }),
        is_batch,
    )
    .await;

    // UPDATE when a row exists, `record_grab` otherwise. One row per
    // episode the file holds; a pinned sibling episode keeps its pin.
    let file_size = tokio::fs::metadata(&file_path)
        .await
        .map(|m| m.len() as i64)
        .unwrap_or(0);
    let imported_basename = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&classify_title)
        .to_string();
    for ep in file.episodes() {
        if ep != episode_number && existing_tags.get(&ep).is_some_and(|t| t.manual_override) {
            continue;
        }
        let row_exists = existing_tags.contains_key(&ep);
        if row_exists {
            episode_tags::update_classification(&state.db, series_id, ep, &result)
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            if result.needs_review {
                let verdict = result.label();
                crate::services::notifications::emit_classifier_needs_review(
                    state,
                    series_id,
                    ep,
                    result.confidence,
                    &verdict,
                )
                .await;
            }
        } else {
            episode_tags::record_grab(
                &state.db,
                series_id,
                ep,
                &result,
                &classify_title,
                "",
                file_size,
                is_batch,
            )
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            episode_tags::stamp_classification_attempted(&state.db, series_id, ep)
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            // `record_grab` writes `grabbed`, but the file is on disk:
            // mark it completed, as the scan does.
            episode_tags::mark_completed(&state.db, series_id, &[ep])
                .await
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            episode_tags::mark_grab_history_completed(
                &state.db,
                series_id,
                ep,
                &imported_basename,
                file_size,
            )
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
    }

    let label = result.label();
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "Manual re-classify for series {} {}: {}",
            series_id,
            file.span().label(),
            label
        ),
        &format!(
            "confidence={:.2}, needs_review={}",
            result.confidence, result.needs_review
        ),
    )
    .await;

    Ok(result)
}

#[utoipa::path(
    post,
    path = "/api/library/reclassify-episode",
    tag = "Library",
    summary = "Re-classify a single episode",
    description = "Run the full-pipeline classifier against the on-disk file for one episode, bypassing the six-hour sweep cadence and the #53 attempted-at skip rule. Will not overwrite a manually-pinned row — clear the override first if you want to force a re-classify.",
    request_body = ReclassifyEpisodeForm,
    responses(
        (status = 200, description = "Classification applied", body = serde_json::Value),
        (status = 404, description = "Series or on-disk file not found"),
        (status = 409, description = "Episode is pinned via manual_override"),
        (status = 500, description = "Database or classifier error"),
    ),
)]
pub async fn reclassify_episode(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<ReclassifyEpisodeForm>,
) -> Result<Response, (StatusCode, String)> {
    let result = reclassify_on_disk_episode(&state, form.series_id, form.episode_number).await?;
    let label = result.label();

    if is_htmx {
        // The verdict in the pill; the template reloads 600 ms later.
        let pill_message = format!(
            "→ {} (conf {:.2}{})",
            label,
            result.confidence,
            if result.needs_review {
                ", needs review"
            } else {
                ""
            }
        );
        let html = SaveStatusPillPartial {
            ok: true,
            message: pill_message,
        }
        .render()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        return Ok(Html(html).into_response());
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "series_id": form.series_id,
        "episode_number": form.episode_number,
        "quality_tag": label,
        "source": result.source.as_str(),
        "resolution": result.resolution.as_str(),
        "is_remux": result.is_remux,
        "is_bdmv": result.is_bdmv,
        "web_kind": result.web_kind.as_str(),
        "confidence": result.confidence,
        "needs_review": result.needs_review,
    }))
    .into_response())
}

#[utoipa::path(
    get,
    path = "/api/library/folders",
    tag = "Library",
    summary = "List media folders",
    description = "List existing folder names under the configured media root directory.",
    responses(
        (status = 200, description = "Folder list", body = Vec<String>),
    ),
)]
pub async fn list_folders(
    State(state): State<AppState>,
) -> Result<Json<Vec<String>>, (axum::http::StatusCode, String)> {
    let cfg = config::get_config(&state.db).await.ok().flatten();
    let media_root = cfg.map(|c| c.media_root).unwrap_or_default();
    let folders = media::list_media_folders(&media_root);
    Ok(Json(folders))
}

#[cfg(test)]
mod tests;

/// The ids and title a sync exclusion needs, read while the series
/// row still exists.
pub(crate) type SyncExclusionSnapshot = (i64, Option<i64>, String);

pub(crate) async fn sync_exclusion_snapshot(
    db: &sqlx::SqlitePool,
    series_id: i64,
) -> Option<SyncExclusionSnapshot> {
    series::get_by_id(db, series_id)
        .await
        .ok()
        .flatten()
        .map(|row| (row.anilist_id, row.mal_id, row.title))
}

/// Write the sync exclusion for a series that has just been removed.
/// Best-effort: a failure here is logged and nothing else.
pub(crate) async fn record_sync_exclusion(db: &sqlx::SqlitePool, snapshot: SyncExclusionSnapshot) {
    let (anilist_id, mal_id, title) = snapshot;
    let row = SnapshotRow {
        anilist_id,
        mal_id,
        title,
    };
    match crate::models::sync_exclusions::add(db, row.anilist_id, row.mal_id, &row.title).await {
        Ok(true) => {
            logger::info(
                db,
                LogCategory::ExternalSync,
                &format!("Sync exclusion added for '{}'", row.title),
                &format!("anilist_id={} mal_id={:?}", row.anilist_id, row.mal_id),
            )
            .await;
        }
        Ok(false) => {}
        Err(e) => {
            logger::warn(
                db,
                LogCategory::ExternalSync,
                &format!("Could not add a sync exclusion for '{}'", row.title),
                &e.to_string(),
            )
            .await;
        }
    }
}

struct SnapshotRow {
    anilist_id: i64,
    mal_id: Option<i64>,
    title: String,
}
