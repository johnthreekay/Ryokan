//! Library CRUD handlers: add/remove series, set folder/monitoring/upgrades,
//! per-series search overrides, episode manual-override, list media folders,
//! and the MAL-fallback reconciliation endpoint.
//!
//! Split out of `handlers::library::mod` — these handlers all mutate the
//! `series`/`episode_tags` tables (or inspect the media root) and share the
//! same request flow shape: form-extract → validate → DB write → log → JSON
//! response.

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

/// Per-episode monitor button — used as both an in-loop include in
/// `templates/series.html` (the parent loop provides `ep`) and as the
/// standalone HTMX swap response from `set_episode_monitoring`. The two
/// contexts share field names (`ep.number` / `ep.monitored`) so the
/// same partial template compiles in both call sites without
/// divergence. The button names no series: the page's click listener
/// sends the series id.
#[derive(Template)]
#[template(path = "partials/series/episode_monitor_button.html")]
struct EpisodeMonitorButtonPartial {
    ep: EpisodeMonitorButtonContext,
}

struct EpisodeMonitorButtonContext {
    number: i32,
    monitored: bool,
}

/// Inline save-status pill returned by `set_search_overrides` and any
/// future series-page "POST a value, show a status pill" handler that
/// fits the same shape. Issue #166 — replaces the JS-driven status
/// label that lived at `static/js/series_config.js::saveSeriesSearchOverrides`.
/// `ok=true` renders the success variant (CSS auto-fades after 2s);
/// `ok=false` renders the message inline so the failure stays visible.
#[derive(Template)]
#[template(path = "partials/series/save_status_pill.html")]
struct SaveStatusPillPartial {
    ok: bool,
    message: String,
}

/// #303 — The Episode numbering hint, re-sent out of band after a save.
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
    // The monitor choice is checked before anything is written. A
    // misspelled mode used to be read as Future Episodes and pinned,
    // and "sync" with no account linked (the pickers disable that row,
    // but the account can be unlinked after the page was drawn) left a
    // new series at `none` for good with nothing said.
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
    // An add that names only an id finds the series already there
    // without asking a provider, and then nothing about it is new: no
    // row to write and no metadata to fetch again.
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

    // The Add New dialog's monitor choice, in the request that adds
    // the series: the page used to add first and ask afterwards, which
    // left a series in the library, in a mode nobody chose, whenever
    // the dialog was abandoned. It is written before the hydration
    // starts, because the metadata task reads the mode when it is done
    // (`library_add::start_hydration`). A failure here is reported
    // after the hydration has started: the row exists either way.
    let choice = form
        .monitor_mode
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    //
    // Only for a series this request created. One that was already
    // here keeps its mode: an add is not a mode change (that is
    // `POST /api/library/monitoring`). Applied to an existing series,
    // a script posting its whole list with a mode on every run reset
    // each series' mode, pinned it, and with "auto-grab on add" started
    // a search of the whole series each time.
    let chosen = match choice.filter(|_| added.created) {
        Some(choice) => {
            Some(apply_monitor_choice(&state, id, choice, ChoiceOrigin::NewSeries).await)
        }
        None => None,
    };

    let tracked = series::get_by_id(&state.db, id).await.ok().flatten();
    if let Some(tracked) = tracked.as_ref().filter(|_| !already_there) {
        let hydrated = library_add::start_hydration_tracked(&state, tracked);
        // The add's search (and for the sync choice the list pass
        // before it) waits for the hydration: what is monitored is
        // only known once the episode count and the air dates are.
        if added.created && matches!(chosen, Some(Ok(_))) {
            follow_new_series(
                &state,
                id,
                choice == Some(MONITOR_MODE_SYNC_SENTINEL),
                hydrated,
            );
        }
    }

    // The row exists by now, so a mode that could not be saved is a
    // warning on an add that happened, not a failed add: answered as
    // an error it read "Series not added" over a series that was.
    let mut warning: Option<String> = None;
    // With no choice written, a new series gets its default mode's
    // rows. A series that was already here keeps the rows it has: an
    // add is not a mode change, and rebuilding them undid every
    // episode the user had set by hand.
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
        // What the row is, for a caller that named only an id. A series
        // held under MyAnimeList alone has no AniList id to show.
        "anilist_id": tracked.as_ref().map(|t| t.anilist_id).filter(|id| *id > 0),
        "mal_id": tracked.as_ref().and_then(|t| t.mal_id).filter(|id| *id > 0),
        "title": tracked.as_ref().map(|t| t.title.as_str()),
        "warning": warning,
        "monitor_mode": monitor.as_ref().map(|m| m.mode.as_str()).unwrap_or("future"),
        "monitored_count": monitor.as_ref().map(|m| m.monitored_count).unwrap_or(0),
        "total_count": monitor.as_ref().map(|m| m.total_count).unwrap_or(0),
        // False only for an add by id that found the series there:
        // nothing was fetched for it.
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
    // The stored AniList id of a series held under MyAnimeList alone is
    // a negative number of Ryokan's own. A caller asks by `mal_id`.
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
                    // Below zero is Ryokan's own number for a series
                    // AniList doesn't have.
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
        (status = 409, description = "A download of the series is being imported; nothing was removed"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn remove_series(
    State(state): State<AppState>,
    Json(form): Json<RemoveSeriesForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, Json<serde_json::Value>)> {
    let series_id = form.id;
    let delete_files = form.delete_files.unwrap_or(true);
    // Captured now, written only after the row is gone: an exclusion
    // for a series that stayed in the library would be wrong.
    let exclusion = if form.add_exclusion.unwrap_or(false) {
        sync_exclusion_snapshot(&state.db, series_id).await
    } else {
        None
    };

    // Centralised error exit for this handler. Before the rss_seen fix,
    // any failure here (FK violations, stale grabbed_torrents, qBit
    // misconfiguration) returned a plain-text 500 body that the JS in
    // series.html silently swallowed, leaving the user staring at a
    // generic "Error" on the button with nothing in the logs tab. This
    // helper:
    //   1. Writes a LogCategory::Library error row so the failure shows
    //      up in the app's own logs view, not just the devtools network
    //      tab.
    //   2. Returns a JSON body `{ok:false, stage, message}` so the
    //      frontend can display the real reason without having to
    //      special-case content types.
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

    // Look up the series row up front so we have folder_name to delete on
    // disk and a useful title for the log line. A missing row isn't fatal
    // — the DB delete below is idempotent — but we have no folder/torrent
    // cleanup work to do in that case.
    let tracked = match series::get_by_id(&state.db, series_id).await {
        Ok(t) => t,
        Err(e) => return Err(fail_with(&state.db, series_id, "lookup", e.to_string()).await),
    };

    // Filesystem + torrent cleanup is shared with `bulk::delete_one_series`
    // via the `cleanup_series_files` helper. Both paths went out of sync
    // before — bulk silently bypassed the canonicalize+starts_with
    // traversal guard and the issue-#28 PT seed-rule check (PR #164
    // review). Single-helper keeps them in lockstep.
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

    // Pull report fields back out for the response/log shape; using
    // defaults when delete_files=false or `tracked` was None.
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

    // Remove the DB tracking rows. This is the irreversible step, so
    // do it last — if filesystem cleanup blew up the operator can
    // still inspect the half-cleaned state via the Library page.
    if let Err(e) = super::cleanup::remove_series_row(&state, series_id, delete_files).await {
        return Err(fail_with(&state.db, series_id, "delete_series", e.to_string()).await);
    }
    if let Some(snapshot) = exclusion {
        record_sync_exclusion(&state.db, snapshot).await;
    }

    // Scrub user-controlled strings for the log line.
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
    // The row goes even when the cleanup did not finish (the user asked
    // for the removal), so what stayed behind has to be findable: a
    // warn line here, and the page's toast from the fields below.
    if matches!(folder_status, "error" | "refused") || !torrent_failures.is_empty() {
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
    // Validate the folder name before touching the DB or the filesystem.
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
    // Two series naming one folder read each other's files, and a
    // delete or an upgrade of one then recycles the other's episodes:
    // what `series::upsert` picks a unique folder to prevent.
    if let Some(other) = series::other_series_in_folder(&state.db, form.series_id, &sanitized)
        .await
        .map_err(db_error)?
    {
        return Err((
            axum::http::StatusCode::CONFLICT,
            format!("{other} already uses that folder."),
        ));
    }

    // Another folder is not another mode: only the episodes that are in
    // one folder and not in the other are decided again
    // (`monitoring::folder_changed`).
    let before = monitoring_service::episodes_on_disk(&state.db, &row).await;
    series::update_folder(&state.db, form.series_id, &sanitized)
        .await
        .map_err(db_error)?;
    let _ = monitoring_service::folder_changed(&state.db, form.series_id, &before).await;
    // Plex's file lists the folder's episode files: the new folder's now.
    crate::services::plexmatch::sync_series(&state.db, form.series_id).await;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// Refresh and scan, from the series page's toolbar (Sonarr's "Refresh &
/// Scan"): everything the periodic tasks would do for this one series,
/// now. Its metadata is fetched again instead of waiting for the 12-hour
/// sweep, its upcoming air dates are stamped, and any file in its folder
/// with no quality tag yet is classified. The page reloads afterwards,
/// and that reload is what reads the folder itself again.
///
/// The answer covers the metadata and the air dates, which is what the
/// reload shows. The classify scan is started and left to finish by
/// itself: it waits its turn behind post-processing (`POST_PROC_LOCK`,
/// held for a whole import, multi-gigabyte copies and all), and a
/// request that waited with it outlasted a reverse proxy's read timeout,
/// so a refresh that had worked reached the browser as a 504.
///
/// The metadata and air dates run in their own task that the handler
/// waits for, so a tab closed mid-refresh does not cut the metadata
/// write between its steps. A failed metadata fetch is the answer's
/// error (502, the providers' own message); the scan runs either way,
/// since the two halves do not depend on each other.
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

/// One series refreshed, for [`refresh_series`] and for the library's
/// Refresh selected (`bulk::bulk_refresh`): the classify scan started,
/// the metadata and air dates fetched and waited for, then the files the
/// media server reads written again where they changed
/// (`post_processing::refresh_series_sidecars`; the 12-hour sweep and
/// the library's Refresh all do not). The error is the status and
/// message `refresh_series` answers with.
pub(super) async fn refresh_one_series(
    state: &AppState,
    tracked: series::Series,
) -> Result<(), (StatusCode, String)> {
    let series_id = tracked.id;
    let title = tracked.title.clone();
    // The scan, on its own: see the doc comment.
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
                // Filed under the provider that answered, as the
                // periodic sweep files it: a refresh served by the MAL
                // fallback is not an AniList line.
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
                // The relations were just read again: a Future Seasons
                // series may have a sequel listed now. A no-op for
                // every other mode. Not waited for: the check takes
                // `CHAIN_REFRESH_LOCK` and asks AniList about each
                // stale chain entry, and while the 12-hour sweep holds
                // that lock for every series this request sat behind
                // it for minutes (the classify scan below is started
                // and not awaited for the same reason).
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
        // Air dates are AniList's alone; a series added through the MAL
        // fallback has none to stamp, and a failure here only delays
        // the calendar until the next `airing_refresh` tick. Not while
        // AniList has asked for a pause: the metadata step above then
        // sent nothing, and a request here would be the one that
        // extends the pause for every other caller.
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

    // The files the media server reads the series by, written again
    // from what is known now, whether or not the providers answered:
    // a show already in the library otherwise keeps what an older
    // version wrote until its next import. Never the refresh's failure.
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

/// Sentinel value a monitor picker sends for "Sync from AL/MAL"
/// (`models::monitoring::SYNC_CHOICE`). Clears the manual-override
/// flag without touching `monitor_mode`, then a full watch-list pass
/// is started in the background (`external_sync::sync_after_choice`)
/// and writes the mode the list's status maps to. The mode is not
/// flipped here because the status is only known once the list has
/// been fetched.
pub(crate) const MONITOR_MODE_SYNC_SENTINEL: &str = monitoring::SYNC_CHOICE;

/// The answer to a monitor choice that is none of the pickers'. It used
/// to be saved as Future Episodes, pinned.
const UNKNOWN_MONITOR_MODE: &str = "Unknown monitor mode.";

/// Where a monitor choice came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChoiceOrigin {
    /// A picker on a series that was already in the library.
    /// `auto_grab` asks for a search of the monitored episodes
    /// afterwards (`SetMonitoringForm.auto_grab`).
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

/// True when a search may follow a monitor choice: a download client
/// exists, and either the caller asked for one and "auto-grab on add"
/// is on, or "search on monitoring change" is.
async fn search_follows_choice(state: &AppState, auto_grab: bool) -> bool {
    if state.default_download_client().await.is_none() {
        return false;
    }
    let cfg = config::get_config(&state.db).await.ok().flatten();
    let auto_grab_on_add = cfg.as_ref().map(|c| c.auto_grab_on_add).unwrap_or(true);
    let search_on_change = cfg
        .as_ref()
        .map(|c| c.search_on_monitoring_change)
        .unwrap_or(false);
    (auto_grab && auto_grab_on_add) || search_on_change
}

/// One monitor picker choice applied to one series, with everything
/// that follows from it. Shared by `set_monitoring` (the series page's
/// menu) and `add_series` (the Add New dialog), so the two cannot
/// drift. The bulk dialog goes through `apply_monitor_mode` below,
/// which writes the same rows and never searches.
///
/// - `sync`: the override is cleared and a full watch-list pass
///   starts in the background. On a series already in the library the
///   mode stays what it was until the list answers. On a new series it
///   starts at `none` (the mode a series that is not on the list ends
///   up with, as `detect_removals` leaves one that left it), and once
///   the list has been applied a search runs if it left anything
///   monitored.
/// - a mode: written with the override set in one UPDATE, so a
///   partial failure can't leave "new mode without pin", which the
///   next sync tick would overwrite. Then the search (see below), and
///   for Future Seasons on a series that was already here the sequel
///   check. A new series gets that check from its hydration task,
///   once its relations are cached.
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
            // The mode stays what it was until the list answers, so
            // the rows stay too: only the pin goes.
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
    // The mode, the pin and the rows in one step: two choices made at
    // once used to leave one's mode over the other's rows.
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

    // Auto-grab monitored episodes when either:
    //   1. The caller asked for it (the add flow does this once to
    //      seed the library), gated on `config.auto_grab_on_add`; or
    //   2. `config.search_on_monitoring_change` is on (v1.3.0 opt-in
    //      flag). This fires on every monitoring change so users who
    //      flip `none → all` get an immediate delta-search without
    //      needing to click an extra button.
    //
    // Either trigger bails when nothing is monitored (`none`, Future
    // Seasons) or when no download client is configured.
    // `auto_search_series` internally walks only monitored-and-missing
    // episodes, so narrowing transitions (`all → missing`) are a
    // natural no-op.
    //
    // Not for a new series: its count and air dates are not here yet
    // (this runs before the hydration starts), so `monitored_count`
    // is whatever the search result's card happened to carry. An
    // airing show's card has no episode count, and Missing Episodes
    // needs air dates: both came to zero and the add's search never
    // ran. `follow_new_series` runs it once the hydration is done.
    let auto_grab = match origin {
        ChoiceOrigin::NewSeries => false,
        ChoiceOrigin::Change { auto_grab } => auto_grab,
    };
    if !new_series && summary.monitored_count > 0 && search_follows_choice(state, auto_grab).await {
        // Only the add flow has metadata hydration in flight, and it
        // is the caller that passes `auto_grab`. A pure monitoring
        // toggle on a series already tracked has nothing to wait for,
        // so it skips the 3s delay and searches at once. Reduces the
        // "user flips monitoring then closes the tab" race window and
        // makes the interactive case feel instant.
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

/// What follows the Add New dialog's choice on a series the request
/// created, once its hydration has finished (`hydrated` is the
/// metadata task, which ends once the monitor rows are written with the
/// episode count and air dates in hand): for the sync choice the
/// watch-list pass that gives the series its mode, then the add's
/// search of whatever is monitored. It used to be decided at request
/// time, before any of that was known, which for an airing show under
/// All Episodes or Missing Episodes meant no search at all. On `dev`
/// the choice was a second request made seconds after the add, so the
/// hydration had usually finished first.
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
        let monitored = monitoring::get_monitored_episode_numbers(&state.db, series_id).await;
        if monitored.is_ok_and(|eps| !eps.is_empty()) && search_follows_choice(&state, true).await {
            let _ = auto_search_series(
                axum::extract::State(state),
                axum::extract::Path(series_id),
                axum::extract::Query(AutoSearchQuery::default()),
            )
            .await;
        }
    });
}

/// Apply a monitor-mode change to one series + recompute the per-episode
/// monitoring rows that depend on it. Extracted from `set_monitoring`
/// (the per-series handler) so `handlers::library::bulk` can reuse the
/// same write path without duplicating the sentinel-vs-explicit branch.
///
/// Returns `Result<(), String>` to fit the bulk-handler aggregation
/// shape (per-series failures collected into `BulkOutcome.failed`
/// rather than aborting the batch). The string is user-displayable;
/// callers may surface it directly in toasts / failure modals.
pub(crate) async fn apply_monitor_mode(
    db: &sqlx::SqlitePool,
    series_id: i64,
    mode_str: &str,
) -> Result<(), String> {
    // Preflight existence check. Without this, both the sentinel-
    // clear and explicit-pin SQL UPDATE paths return Ok(()) for a
    // non-existent id (sqlite UPDATE-affects-0-rows is not an
    // error). A stale-tab id from a slow-tab race would silently
    // land in `BulkOutcome.succeeded` and the user would never see
    // anything went wrong. Reported by PR #164 review.
    let exists = series::get_by_id(db, series_id)
        .await
        .map_err(|e| format!("Lookup failed: {e}"))?
        .is_some();
    if !exists {
        return Err(format!("Series {series_id} no longer exists"));
    }

    if mode_str == MONITOR_MODE_SYNC_SENTINEL {
        // The pin goes and the mode stays until the list answers, so
        // the rows are left as they are.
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

/// Above this many monitored episodes the HTMX response falls back to
/// a full refresh rather than carrying the list in a header: browsers
/// take multi-kilobyte headers fine, but a list that long is unusual
/// enough that the reload is the honest answer.
const MONITORING_EVENT_MAX_EPISODES: usize = 2000;

/// The HTMX path used to answer with `HX-Refresh: true`, a leftover of
/// the pre-HTMX `location.reload()`. Nothing about a mode change needs
/// the reload: what changes on the page is every episode's Yes / No
/// pill, the "(N monitored)" note, the bookmark button, and the
/// dropdown, so the response is now an empty 200 with the same
/// `HX-Trigger: ryokan-monitoring-changed` event the per-episode pill
/// sends, plus the monitored list (`series_episode_actions.js` applies
/// it). Numbers, booleans, and the mode slug only, so the header is
/// ASCII by construction. Non-HTMX callers (`toggleMonitorAll`, which
/// updates the DOM itself) keep getting the JSON summary.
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
    // The series' new totals, read back rather than recomputed:
    // `recompute_series_monitoring` re-applies the mode and would undo
    // the very toggle that was just made. The page's "(N monitored)"
    // note and its Monitor-all button follow these without a reload.
    // The total is the series' episodes, not its rows: under Missing
    // Episodes an episode has no row until it has aired.
    let summary = monitoring_service::summary(&state.db, form.series_id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let total_count = summary.total_count;
    let monitored_count = summary.monitored_count;
    let all_monitored = total_count > 0 && monitored_count >= total_count;
    // HTMX migration (issue #129) — the per-episode monitor button on
    // the series detail page is swapped out whole (`outerHTML`, by the
    // click listener in series_episode_actions.js), so the response
    // body must be the swapped button HTML. The partial shares the same
    // template file as the in-loop include so both call sites stay in
    // sync. JSON-on-non-HTMX path preserves the existing API contract
    // for any future programmatic caller.
    if is_htmx {
        let html = EpisodeMonitorButtonPartial {
            ep: EpisodeMonitorButtonContext {
                number: form.episode_number,
                monitored: form.monitored,
            },
        }
        .render()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        // The swap only replaces the button; the rest of the page learns
        // the new totals from this event (`series_episode_actions.js`).
        // Numbers and booleans only, so the header is ASCII by
        // construction (see `episode_delete_trigger` for why).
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

/// Toggle the per-series upgrade opt-in. Phase 4 feature — when the user
/// turns this off for a series, the upgrade scanner skips it entirely.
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
    // HTMX checkboxes (#166): the visual state is already what the
    // user clicked; just acknowledge with empty 200 + `hx-swap="none"`
    // on the input. The non-HTMX branch returns JSON; note the request
    // body is form-encoded either way (this is `Form<T>`, so an
    // `application/json` POST would 415, not reach the JSON branch).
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

/// Issue #28 — toggle the per-series PT upgrade opt-in.
/// Default off; the upgrade sweep won't grab a private-tracker
/// release as the chosen upgrade for this series unless the
/// flag is on. Initial grabs and manual searches aren't gated.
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

/// #23 — Update the per-series search overrides (custom Nyaa tokens +
/// uploader restriction). Empty strings clear the overrides, which
/// makes the series fall back to the global `config` defaults.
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
    // The Edit dialog's two upgrade boxes come with the same form. They
    // were switches that saved as they were flipped, beside fields that
    // waited for Save: one dialog, two ways of saving.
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

    // HTMX inline-result swap — per templates/CLAUDE.md, always-200
    // so the partial replaces the status-pill slot regardless of
    // success/failure. Error pill renders the message instead of
    // dropping the swap (which would leave a stuck "Saving…" string).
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

/// Apply (or clear) a user's manual source/resolution override for a single
/// episode. Phase 4 feature — pins the classification so future re-classifies
/// (post-download or library scan) won't overwrite it. Passing an empty
/// `source` clears the override and re-enables automatic re-classification.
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

    // Validate + canonicalize the form fields *before* writing.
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

    // HTMX path returns empty 200 + `HX-Refresh: true` so htmx triggers
    // a full `window.location.reload()`. Matches the prior JS behavior
    // (location.reload() on success in `series_config.js`) without the
    // imperative fetch wrapper. The override modal is decorative once
    // the override lands — the row's quality tag re-renders from the
    // refreshed page state.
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

/// An override describes a file or a download: the episode needs a tag
/// row (a grab under way, a file already classified, an earlier pin) or
/// a file on disk with none yet. With neither the answer is 409.
/// `episode_tags::set_manual_override` inserts a missing row as
/// `completed`, which is right for a file the classifier never saw and
/// made a Missing episode read as downloaded on the series page, the
/// library card and Wanted. The file is looked for the way
/// `reclassify_episode_inner` does.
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

/// Batch apply manual overrides. The bulk-actions UI on `/library/review`
/// posts an array of the same shape `set_manual_override` accepts, lets
/// each row succeed or fail independently, and returns a per-item result
/// summary so the caller can toast "N of M applied" accurately.
///
/// Validation errors on any one item return `ok: false` for that item
/// without aborting the batch — partial success is the desired semantic
/// here. For a rollback-on-any-failure semantic, the caller should
/// check `failed.is_empty()` before treating it as fully applied.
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
        // Surface the per-item errors through the logs table so a
        // partial failure is observable on System → Logs, not only
        // through the HTTP response body.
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

/// Re-run the full-pipeline classifier against a single episode on demand.
///
/// Useful when the user has just edited `group_source_map` or changed a
/// custom format and wants to see the new verdict without waiting up to
/// 6 hours for the next `library_classify` sweep. Runs the same
/// `classify_post_download` + persist path as the sweep, but scoped to
/// one (series, episode) pair. Respects `manual_override` — returns
/// 409 if the row is pinned so the caller can decide whether to clear
/// the override first.
/// Classify one on-disk episode and persist the tag, the shared core of
/// the per-episode Reclassify button and the recycle-bin restore path
/// (a restored file needs its quality tag back; the delete had cleared
/// it). Errors carry the HTTP status the reclassify endpoint returns.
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

    // Honor user-pinned rows — a re-classify would silently be a no-op
    // against `manual_override = 1` thanks to the COALESCE guard in
    // `update_classification`, and that's more confusing than a hard
    // 409. Caller clears the override first if they want to reclassify.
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

    // Same title as `scan_library_for_unclassified`: the release the
    // history says this file came from, so the tags stripped from the
    // library name still feed the filename layer, else the file's own
    // name. Never another episode's grab (`ReleaseNames::release_of`).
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

    // Persist via the same branching as the post-download / scan paths:
    // UPDATE when a row exists, UPSERT via record_grab otherwise. One
    // row per episode the file holds (issue #246); a pinned sibling
    // episode keeps its override (the requested episode's pin was
    // refused above).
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
            // Issue #118 — fire `ClassifierNeedsReview` for the manual
            // reclassify path (per-episode Reclassify button on the
            // series page). Same event shape as the sweep + post-
            // download paths.
            if result.needs_review {
                let verdict = result.label();
                crate::services::notifications::emit_classifier_needs_review(
                    state,
                    series_id,
                    ep,
                    result.confidence as i32,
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
            // `record_grab` hardcodes state='grabbed' for both the tag and
            // history rows. The file is already on disk (checked above), so
            // flip both rows to 'completed' the same way the scan path does
            // in `services/post_processing.rs::scan_for_unclassified`.
            // Without this the UI renders a freshly-reclassified
            // externally-imported episode as download-in-progress until
            // the next 6h sweep corrects the state.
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
        // Render the verdict into the save-status pill so the user sees
        // the new tag + confidence before the page reloads. The 600ms
        // delay before reload (set in the template's hx-on::after-request)
        // gives them time to read it. Pill copy mirrors the prior JS
        // text at series_config.js::reclassifyEpisode.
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
