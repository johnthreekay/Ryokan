use askama::Template;
use axum::{
    Form,
    extract::{Query, State},
    http::StatusCode,
    response::{Html, IntoResponse, Json, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::AppState;
use crate::handlers::library::reconcile::populate_series_cover_urls;
use crate::models::{
    config, episode_tags,
    log::{self, LogCategory, LogLevel},
    rss, scheduled_tasks,
};
use crate::services::{
    airing_refresh, logger, metadata_sync, post_processing, rss as rss_service, upgrade,
};

/// Run a handler body in a detached `tokio::spawn`, so a client that
/// navigates away doesn't cancel it and leave its `scheduled_task_runs`
/// row at `running`.
///
/// One layer only: a panicking body misses `mark_finished`, and the row
/// stays `running` until `scheduled_tasks::recover_stuck_running` at the
/// next boot. A body with a realistic panic site should use the
/// three-layer shape of `api_rebuild_cached_metadata`.
async fn detached_task<F, T>(future: F) -> Result<T, (StatusCode, String)>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    match tokio::spawn(future).await {
        Ok(t) => Ok(t),
        Err(e) => {
            // Otherwise a panic is silent until the next boot's
            // recovery pass, and the row shows `running` until then.
            if e.is_panic() {
                tracing::error!(
                    target: "ryokan::system",
                    "detached scheduled task panicked: {} \
                     (row will stay 'running' until the next process restart, \
                     where boot-time recover_stuck_running flips it to 'error')",
                    e
                );
            }
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("scheduled task failed to join: {}", e),
            ))
        }
    }
}

#[derive(Template)]
#[template(path = "system.html")]
struct SystemTemplate {
    page: String,
    tab: String,
    force_mal_fallback: bool,
    force_kitsu_fallback: bool,
    debug_message: Option<String>,
    debug_error: Option<String>,
    logs: Vec<log::LogEntry>,
    log_count: i64,
    filter_level: String,
    filter_category: String,
    filter_search: String,
    /// The time range's two ends as the page's `datetime-local` fields
    /// take them (`2026-12-09T19:30`), empty for an open end.
    filter_from: String,
    filter_to: String,
    /// Numbered Logs pages over the active filter: the current page
    /// (clamped to the last), the count, the Newer / Older neighbors, the
    /// page strip, and the filter as a query-string tail for every link.
    log_page: i64,
    log_pages: i64,
    log_prev_page: Option<i64>,
    log_next_page: Option<i64>,
    log_page_links: Vec<LogPageLink>,
    log_filter_qs: String,
    /// The RSS tab's current cursor (drives the "← Newest" link).
    rss_before_id: Option<i64>,
    /// The RSS tab's next-page cursor, when there is older history.
    rss_older_id: Option<i64>,
    categories: Vec<(&'static str, &'static str)>,
    rss_enabled: bool,
    rss_interval_minutes: i32,
    rss_last_run: Option<rss::RssRun>,
    rss_recent: Vec<rss::RssDecision>,
    scheduled_tasks: Vec<scheduled_tasks::ScheduledTaskStatus>,
    /// Episodes flagged `needs_review`. Loaded only on the review tab.
    review_entries: Vec<episode_tags::NeedsReviewEntry>,
    /// Misgrabs awaiting Restore or Dismiss. Loaded only on that tab.
    misgrab_entries: Vec<crate::models::grabbed_torrents::MisgrabEntry>,
    title_language: String,
    /// Notification providers, already projected out of `config_json`.
    /// Loaded only on the notifications tab.
    notification_providers: Vec<notifications::ProviderView>,
    /// The per-event toggles of a new provider's form, defaults on.
    notification_event_toggles: Vec<notifications::EventToggleView>,
    /// The recycle bin refused a delete because it isn't writable
    /// (`recycle::RECYCLE_UNWRITABLE`). A flag, not a probe: this page
    /// shouldn't wake a spun-down disk.
    /// Loaded only on the backup tab.
    backup: Option<backup::BackupTabView>,
}

#[derive(Deserialize)]
pub struct SystemQuery {
    tab: Option<String>,
    level: Option<String>,
    category: Option<String>,
    search: Option<String>,
    /// The Logs tab's time range (`log::time_bound`): a date, or a
    /// date and a time as a `datetime-local` field posts it. An end
    /// that does not read as one is no end.
    from: Option<String>,
    to: Option<String>,
    message: Option<String>,
    error: Option<String>,
    /// RSS tab "Older →" cursor: entries with `id < before_id`. Absent on
    /// the first page.
    before_id: Option<i64>,
    /// 1-based page of the Logs tab (numbered pages over the active
    /// filter). Missing or below 1 is the first page; past the last
    /// page lands on the last page.
    page: Option<i64>,
}

/// Rows per page on the Logs tab.
const LOG_PAGE_SIZE: i64 = 200;

/// One entry of the Logs tab's page strip: a page number, the current
/// page (rendered as the filled button), or a gap where the window
/// skips pages.
pub struct LogPageLink {
    number: i64,
    current: bool,
    gap: bool,
}

/// The page strip: the first and last page, the current page with two
/// neighbors on each side, and a gap wherever the sequence skips.
fn page_links(current: i64, total: i64) -> Vec<LogPageLink> {
    let mut pages: Vec<i64> = vec![1, total];
    pages.extend((current - 2..=current + 2).filter(|p| *p >= 1 && *p <= total));
    pages.sort_unstable();
    pages.dedup();
    let mut links = Vec::with_capacity(pages.len() * 2);
    let mut prev = 0;
    for p in pages {
        if prev > 0 && p - prev > 1 {
            links.push(LogPageLink {
                number: 0,
                current: false,
                gap: true,
            });
        }
        links.push(LogPageLink {
            number: p,
            current: p == current,
            gap: false,
        });
        prev = p;
    }
    links
}

/// The active filter as a query-string tail (`&level=…&category=…
/// &search=…&from=…&to=…`, values encoded) for the page links and the
/// jump box.
fn log_filter_query_string(
    level: &str,
    category: &str,
    search: &str,
    from: &str,
    to: &str,
) -> String {
    let mut qs = String::new();
    for (key, value) in [
        ("level", level),
        ("category", category),
        ("search", search),
        ("from", from),
        ("to", to),
    ] {
        if !value.is_empty() {
            qs.push_str(&format!("&{key}={}", urlencoding::encode(value)));
        }
    }
    qs
}

#[derive(Deserialize)]
pub struct DebugSettingsForm {
    force_mal_fallback: Option<String>,
    force_kitsu_fallback: Option<String>,
}

fn normalize_system_tab(tab: Option<String>) -> String {
    match tab.as_deref() {
        Some("logs") => "logs".to_string(),
        Some("debug") => "debug".to_string(),
        Some("rss") => "rss".to_string(),
        Some("tasks") => "tasks".to_string(),
        Some("review") => "review".to_string(),
        Some("misgrabs") => "misgrabs".to_string(),
        Some("notifications") => "notifications".to_string(),
        Some("backup") => "backup".to_string(),
        _ => "health".to_string(),
    }
}

#[cfg(test)]
pub(crate) fn normalize_system_tab_for_test(tab: Option<String>) -> String {
    normalize_system_tab(tab)
}

/// `/system` as it is opened from the sidebar.
#[cfg(test)]
pub(crate) async fn health_page_for_test(state: &AppState) -> String {
    let uri: axum::http::Uri = "/system".parse().unwrap();
    let response = system_page(
        State(state.clone()),
        HxRequest(false),
        axum::http::HeaderMap::new(),
        Query::try_from_uri(&uri).unwrap(),
    )
    .await;
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    String::from_utf8(body.unwrap().to_vec()).unwrap()
}

/// A section's name as the sidebar lists it, for the page toolbar and
/// the browser tab's title. `tab` is a normalized section.
pub fn section_name(tab: &str) -> &'static str {
    match tab {
        "rss" => "RSS",
        "tasks" => "Scheduled Tasks",
        "backup" => "Backup",
        "review" => "Needs Review",
        "misgrabs" => "Misgrabs",
        "notifications" => "Notifications",
        "debug" => "Debug",
        "logs" => "Logs",
        _ => "Health",
    }
}

/// Cursor pagination over a `page_size + 1` fetch: drop the extra row and
/// return the last kept entry's id as the next cursor, `None` when there
/// is no older page.
///
/// The check is strict `> page_size`: `>=` would offer an "Older" link on
/// the last page that leads to an empty one.
fn truncate_to_page<T, F: Fn(&T) -> i64>(
    mut entries: Vec<T>,
    page_size: usize,
    id_of: F,
) -> (Vec<T>, Option<i64>) {
    let older_id = if entries.len() > page_size {
        entries.truncate(page_size);
        entries.last().map(&id_of)
    } else {
        None
    };
    (entries, older_id)
}

#[derive(Template)]
#[template(path = "partials/system/health_checked.html")]
struct HealthCheckedPartial;

/// `POST /system/health/check`: Check Now on the Health section.
pub async fn health_check_form(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
) -> Response {
    crate::services::health::look(&state, true).await;
    if is_htmx {
        return Html(HealthCheckedPartial.render().unwrap_or_default()).into_response();
    }
    crate::handlers::responses::htmx_aware_redirect(is_htmx, "/system?tab=health")
}

pub async fn system_page(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    headers: axum::http::HeaderMap,
    Query(mut params): Query<SystemQuery>,
) -> Response {
    let tab = normalize_system_tab(params.tab.clone());
    // An unknown or retired `?tab=` redirects to the section it would
    // show, as on Settings.
    if params.tab.as_deref().is_some_and(|asked| asked != tab) {
        return crate::handlers::responses::htmx_aware_redirect(
            is_htmx,
            &format!("/system?tab={tab}"),
        );
    }
    // Only Ryokan's own redirects may put text in the banner.
    if !crate::handlers::auth::flash_allowed(&headers) {
        params.message = None;
        params.error = None;
    }

    let filter_level = params.level.unwrap_or_else(|| "info".to_string());
    let filter_category = params.category.unwrap_or_default();
    let filter_search = params.search.unwrap_or_default();
    let log_from = params
        .from
        .as_deref()
        .and_then(|t| log::time_bound(t, false));
    let log_to = params.to.as_deref().and_then(|t| log::time_bound(t, true));
    // A bound is `YYYY-MM-DD HH:MM:SS` and the page links carry it whole
    // (with a `T`). Don't cut it to the minute: `time_bound` reads a
    // minute as its end, so later pages would cover up to 59 s more.
    let for_field = |bound: &Option<String>| {
        bound
            .as_deref()
            .map(|b| b.replace(' ', "T"))
            .unwrap_or_default()
    };
    let filter_from = for_field(&log_from);
    let filter_to = for_field(&log_to);

    // Independent lookups run in parallel under `tokio::join!`.
    let log_page_requested = params.page.unwrap_or(1).max(1);
    let log_query = log::LogQuery {
        level: Some(filter_level.clone()),
        category: (!filter_category.is_empty()).then(|| filter_category.clone()),
        search: (!filter_search.is_empty()).then(|| filter_search.clone()),
        from: log_from,
        to: log_to,
        limit: LOG_PAGE_SIZE,
        offset: (log_page_requested - 1).saturating_mul(LOG_PAGE_SIZE),
        before_id: None,
    };
    let logs_fut = async {
        if tab == "logs" {
            log::query(&state.db, &log_query).await.unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    // The count that sizes the page strip is over the same filter as
    // the rows; other tabs keep the plain total for the debug view.
    let log_count_fut = async {
        if tab == "logs" {
            log::count_filtered(&state.db, &log_query)
                .await
                .unwrap_or(0)
        } else {
            log::count(&state.db).await.unwrap_or(0)
        }
    };
    let rss_before_id = params.before_id;
    let rss_recent_fut = async {
        if tab == "rss" {
            // One extra row tells whether "Older →" renders
            // (`truncate_to_page` below).
            rss::recent_decisions_paginated(&state.db, 201, rss_before_id)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    let scheduled_tasks_fut = async {
        if tab == "tasks" {
            scheduled_tasks::list(&state.db).await.unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    let misgrab_entries_fut = async {
        if tab == "misgrabs" {
            let title_language = crate::models::config::get_config(&state.db)
                .await
                .ok()
                .flatten()
                .map(|c| c.title_language)
                .unwrap_or_else(|| "romaji".to_string());
            crate::models::grabbed_torrents::list_misgrabs(&state.db, &title_language)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    let review_entries_fut = async {
        if tab == "review" {
            let mut entries = episode_tags::get_needs_review(&state.db)
                .await
                .unwrap_or_default();
            populate_series_cover_urls(
                &state.db,
                &mut entries,
                |e| e.series_id,
                |entry, url| entry.cover_url = url,
            )
            .await;
            entries
        } else {
            Vec::new()
        }
    };
    // Notifications tab only: the provider list and the default toggles of
    // a new provider's form. Editing loads through
    // `GET /system/notifications/{id}/edit-form`.
    let notification_payload_fut = async {
        if tab == "notifications" {
            let providers = notifications::load_provider_views(&state.db).await;
            let toggles = notifications::matrix_view(&state.db, None).await;
            (providers, toggles)
        } else {
            (Vec::new(), Vec::new())
        }
    };

    let (
        logs,
        cfg_res,
        rss_last_run_res,
        rss_recent,
        scheduled_tasks,
        log_count_res,
        review_entries,
        misgrab_entries,
        (notification_providers, notification_event_toggles),
    ) = tokio::join!(
        logs_fut,
        config::get_config(&state.db),
        rss::latest_run(&state.db),
        rss_recent_fut,
        scheduled_tasks_fut,
        log_count_fut,
        review_entries_fut,
        misgrab_entries_fut,
        notification_payload_fut,
    );
    let cfg = cfg_res.ok().flatten();
    let rss_last_run = rss_last_run_res.unwrap_or(None);
    let log_count = log_count_res;

    let force_mal_fallback = cfg
        .as_ref()
        .map(|cfg| cfg.force_mal_fallback)
        .unwrap_or(false);
    let force_kitsu_fallback = cfg
        .as_ref()
        .map(|cfg| cfg.force_kitsu_fallback)
        .unwrap_or(false);
    let rss_enabled = cfg
        .as_ref()
        .map(|cfg| cfg.rss_master_enabled)
        .unwrap_or(false);
    let rss_interval_minutes = cfg
        .as_ref()
        .map(|cfg| cfg.rss_interval_minutes)
        .unwrap_or(5);

    let categories = vec![
        ("search", LogCategory::Search.label()),
        ("grab", LogCategory::Grab.label()),
        ("auto_search", LogCategory::AutoSearch.label()),
        ("nyaa", LogCategory::Nyaa.label()),
        ("rss", LogCategory::Rss.label()),
        ("anilist", LogCategory::AniList.label()),
        ("jikan", LogCategory::Jikan.label()),
        ("kitsu", LogCategory::Kitsu.label()),
        ("download_client", LogCategory::DownloadClient.label()),
        ("jellyfin", LogCategory::Jellyfin.label()),
        ("media", LogCategory::Media.label()),
        ("library", LogCategory::Library.label()),
        ("auth", LogCategory::Auth.label()),
        ("system", LogCategory::System.label()),
        ("post_process", LogCategory::PostProcess.label()),
        ("scoring", LogCategory::Scoring.label()),
        ("quality", LogCategory::Quality.label()),
        ("external_sync", LogCategory::ExternalSync.label()),
        ("notifications", LogCategory::Notifications.label()),
    ];

    let title_language = cfg
        .as_ref()
        .map(|c| c.title_language.clone())
        .unwrap_or_else(|| "english".to_string());
    // Numbered pages over the filtered count. A page past the end (a
    // stale link after entries were pruned) lands on the last page,
    // which means one more query for that rare case.
    let log_pages = (log_count.max(0) + LOG_PAGE_SIZE - 1) / LOG_PAGE_SIZE;
    let log_pages = log_pages.max(1);
    let log_page = log_page_requested.min(log_pages);
    let logs = if tab == "logs" && log_page != log_page_requested {
        log::query(
            &state.db,
            &log::LogQuery {
                offset: (log_page - 1) * LOG_PAGE_SIZE,
                ..log_query
            },
        )
        .await
        .unwrap_or_default()
    } else {
        logs
    };
    let log_prev_page = (log_page > 1).then(|| log_page - 1);
    let log_next_page = (log_page < log_pages).then(|| log_page + 1);
    let log_page_links = page_links(log_page, log_pages);
    let log_filter_qs = log_filter_query_string(
        &filter_level,
        &filter_category,
        &filter_search,
        &filter_from,
        &filter_to,
    );
    let (rss_recent, rss_older_id) = truncate_to_page(rss_recent, 200, |e| e.id);
    let backup_view = if tab == "backup" {
        Some(backup::backup_tab_view(&state).await)
    } else {
        None
    };
    let template = SystemTemplate {
        page: "system".to_string(),
        tab,
        force_mal_fallback,
        force_kitsu_fallback,
        backup: backup_view,
        debug_message: params.message,
        debug_error: params.error,
        logs,
        log_count,
        filter_level,
        filter_category,
        filter_search,
        filter_from,
        filter_to,
        log_page,
        log_pages,
        log_prev_page,
        log_next_page,
        log_page_links,
        log_filter_qs,
        rss_before_id,
        rss_older_id,
        categories,
        rss_enabled,
        rss_interval_minutes,
        rss_last_run,
        rss_recent,
        scheduled_tasks,
        review_entries,
        misgrab_entries,
        title_language,
        notification_providers,
        notification_event_toggles,
    };
    Html(template.render().unwrap_or_default()).into_response()
}

pub async fn debug_settings_submit(
    State(state): State<AppState>,
    Form(form): Form<DebugSettingsForm>,
) -> Html<String> {
    // Read-modify-write of the whole config row: under the same lock as
    // every other settings save, or a concurrent save of another tab
    // writes back its stale copy over this change.
    let _guard = crate::handlers::settings::CONFIG_WRITE_LOCK.lock().await;
    let (mut cfg, read_error) = match config::get_config(&state.db).await {
        Ok(cfg) => (cfg.unwrap_or_default(), None),
        Err(e) => (config::Config::default(), Some(e)),
    };

    cfg.force_mal_fallback = form.force_mal_fallback.is_some();
    cfg.force_kitsu_fallback = form.force_kitsu_fallback.is_some();

    // The save writes the whole row, so after a failed read it would
    // put defaults over every other setting.
    let result = match read_error {
        None => config::save_config(&state.db, &cfg)
            .await
            .map_err(|e| e.to_string()),
        Some(e) => Err(format!(
            "couldn't read the saved settings, so nothing was saved ({e})"
        )),
    };
    let (message, error) = match result {
        Ok(_) => {
            logger::info(
                &state.db,
                LogCategory::System,
                "Updated fallback debug settings",
                &format!(
                    "mal_jikan={}, kitsu={}",
                    if cfg.force_mal_fallback {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    if cfg.force_kitsu_fallback {
                        "enabled"
                    } else {
                        "disabled"
                    }
                ),
            )
            .await;
            (
                Some(format!(
                    "Fallback debug settings saved. MAL/Jikan: {}. Kitsu: {}.",
                    if cfg.force_mal_fallback {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    if cfg.force_kitsu_fallback {
                        "enabled"
                    } else {
                        "disabled"
                    }
                )),
                None,
            )
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::System,
                "Failed to update fallback debug settings",
                &e,
            )
            .await;
            (None, Some(format!("Failed to save debug settings: {}", e)))
        }
    };

    let template = SystemTemplate {
        page: "system".to_string(),
        tab: "debug".to_string(),
        force_mal_fallback: cfg.force_mal_fallback,
        force_kitsu_fallback: cfg.force_kitsu_fallback,
        backup: None,
        debug_message: message,
        debug_error: error,
        logs: Vec::new(),
        log_count: log::count(&state.db).await.unwrap_or(0),
        filter_level: "info".to_string(),
        filter_category: String::new(),
        filter_search: String::new(),
        filter_from: String::new(),
        filter_to: String::new(),
        log_page: 1,
        log_pages: 1,
        log_prev_page: None,
        log_next_page: None,
        log_page_links: Vec::new(),
        log_filter_qs: String::new(),
        rss_before_id: None,
        rss_older_id: None,
        categories: vec![
            ("search", LogCategory::Search.label()),
            ("grab", LogCategory::Grab.label()),
            ("auto_search", LogCategory::AutoSearch.label()),
            ("nyaa", LogCategory::Nyaa.label()),
            ("anilist", LogCategory::AniList.label()),
            ("jikan", LogCategory::Jikan.label()),
            ("kitsu", LogCategory::Kitsu.label()),
            ("download_client", LogCategory::DownloadClient.label()),
            ("jellyfin", LogCategory::Jellyfin.label()),
            ("media", LogCategory::Media.label()),
            ("library", LogCategory::Library.label()),
            ("auth", LogCategory::Auth.label()),
            ("system", LogCategory::System.label()),
            ("post_process", LogCategory::PostProcess.label()),
            ("scoring", LogCategory::Scoring.label()),
            ("quality", LogCategory::Quality.label()),
            ("external_sync", LogCategory::ExternalSync.label()),
            ("notifications", LogCategory::Notifications.label()),
        ],
        rss_enabled: cfg.rss_master_enabled,
        rss_interval_minutes: cfg.rss_interval_minutes,
        rss_last_run: rss::latest_run(&state.db).await.unwrap_or(None),
        rss_recent: Vec::new(),
        scheduled_tasks: scheduled_tasks::list(&state.db).await.unwrap_or_default(),
        review_entries: Vec::new(),
        misgrab_entries: Vec::new(),
        title_language: cfg.title_language.clone(),
        notification_providers: Vec::new(),
        notification_event_toggles: Vec::new(),
    };
    Html(template.render().unwrap_or_default())
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct LogPollQuery {
    after: Option<i64>,
    level: Option<String>,
    category: Option<String>,
    /// The page's message / detail substring filter, so a filtered
    /// page only receives rows it would show.
    search: Option<String>,
    /// The page's time range, as `/system` takes it.
    from: Option<String>,
    to: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/logs/poll",
    tag = "System",
    summary = "Poll log entries",
    description = "Retrieve recent log entries, optionally filtered by level, category, and a message search. Supports long-polling via the `after` parameter.",
    params(LogPollQuery),
    responses(
        (status = 200, description = "Log entries", body = Vec<log::LogEntry>),
    ),
)]
pub async fn api_logs_poll(
    State(state): State<AppState>,
    Query(params): Query<LogPollQuery>,
) -> Json<Vec<log::LogEntry>> {
    let after_id = params.after.unwrap_or(0);
    let from = params
        .from
        .as_deref()
        .and_then(|t| log::time_bound(t, false));
    let to = params.to.as_deref().and_then(|t| log::time_bound(t, true));
    // Filters are applied in SQL, so the 3 s poll reads only matching rows.
    let entries = log::entries_after(
        &state.db,
        after_id,
        100,
        params.level.as_deref(),
        params.category.as_deref(),
        params.search.as_deref(),
        (from.as_deref(), to.as_deref()),
    )
    .await
    .unwrap_or_default();

    Json(entries)
}

/// The Logs table's rows on their own, for the live poll.
#[derive(Template)]
#[template(path = "partials/system/log_rows.html")]
struct LogRowsPartial {
    logs: Vec<log::LogEntry>,
}

/// `GET /system/logs/rows`: the entries newer than `after` that match
/// the page's filters, as table rows, newest first. `/api/logs/poll` is
/// the same query as JSON. Rendered server-side so the row markup lives
/// only in the template.
pub async fn logs_rows(
    State(state): State<AppState>,
    Query(params): Query<LogPollQuery>,
) -> Html<String> {
    let Json(logs) = api_logs_poll(State(state), Query(params)).await;
    Html(LogRowsPartial { logs }.render().unwrap_or_default())
}

#[utoipa::path(
    post,
    path = "/api/system/rebuild-anilist-cache",
    tag = "System",
    summary = "Rebuild metadata cache",
    description = "Re-fetch and rebuild the cached AniList/MAL metadata for all tracked series.",
    responses(
        (status = 200, description = "Rebuild report", body = serde_json::Value),
    ),
)]
pub async fn api_rebuild_cached_metadata(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    // Detached, so a client that navigates away doesn't cancel the
    // rebuild partway. Three layers of `tokio::spawn`. The outer one owns
    // `mark_finished` and the response, and is kept trivial so the
    // `scheduled_task_runs` row always leaves `running`, even if the
    // middle layer panics. The middle one owns `mark_started` and runs the
    // inner task. The inner one is the sweep, and its panic is folded
    // into the middle's result.
    //
    // The task key is `metadata_rebuild`, not `metadata_refresh`, so the
    // rebuild and the scheduled refresh keep separate audit rows.
    //
    // The lock is probed before the `running` row is written, so a click
    // during a sweep answers "already running". The sweep takes the lock
    // itself. This only keeps the audit row and the toast honest.
    if metadata_sync::METADATA_SWEEP_LOCK.try_lock().is_err() {
        return Ok(Json(serde_json::json!({
            "ok": false,
            "message": "Metadata rebuild is already running",
        })));
    }

    let db = state.db.clone();
    let sweep_state = state.clone();
    let outer = tokio::spawn(async move {
        let middle_db = db.clone();
        let middle = tokio::spawn(async move {
            let _ = scheduled_tasks::mark_started(
                &middle_db,
                "metadata_rebuild",
                "Manual metadata cache rebuild started",
            )
            .await;

            let rebuild_db = middle_db.clone();
            let inner = tokio::spawn(async move {
                let result = metadata_sync::rebuild_cached_metadata_for_all(&rebuild_db).await;
                if result.is_ok() {
                    // As after the scheduled sweep (`main.rs`).
                    crate::services::future_seasons::check_all(&sweep_state).await;
                }
                result
            });
            inner.await // Result<Result<(usize, usize, usize), String>, JoinError>
        });

        type Outcome = Result<(usize, usize, usize), String>;
        let (status, detail, payload): (&str, String, Option<Outcome>) = match middle.await {
            Ok(Ok(Ok((rebuilt, skipped, failed)))) => {
                let st = if failed + skipped > 0 { "warn" } else { "ok" };
                (
                    st,
                    format!("{rebuilt} series rebuilt, {skipped} skipped, {failed} failed"),
                    Some(Ok((rebuilt, skipped, failed))),
                )
            }
            // Lost the lock race to a sweep that started between the
            // probe above and the spawn: nothing was rebuilt.
            Ok(Ok(Err(busy))) => ("warn", busy.clone(), Some(Err(busy))),
            Ok(Err(join_err)) => {
                // Inner panicked.
                let kind = if join_err.is_panic() {
                    "panicked"
                } else {
                    "join error"
                };
                ("error", format!("rebuild sweep {kind}: {join_err}"), None)
            }
            Err(join_err) => {
                // Middle panicked. Still mark the run finished.
                let kind = if join_err.is_panic() {
                    "panicked"
                } else {
                    "join error"
                };
                (
                    "error",
                    format!("rebuild orchestration task {kind}: {join_err}"),
                    None,
                )
            }
        };
        let _ = scheduled_tasks::mark_finished(&db, "metadata_rebuild", status, &detail).await;
        payload
    });

    let payload = outer.await.map_err(|e| {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("rebuild orchestration task failed to join: {}", e),
        )
    })?;

    let Some(outcome) = payload else {
        // A panic: the "error" row is written. Answer 500 so a client
        // still on the page doesn't read it as success.
        return Err((
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Rebuild task panicked; see scheduled tasks for details.".to_string(),
        ));
    };
    let (rebuilt, skipped, failed) = match outcome {
        Ok(counts) => counts,
        Err(busy) => {
            return Ok(Json(serde_json::json!({
                "ok": false,
                "message": busy,
            })));
        }
    };

    let message = format!(
        "Metadata cache rebuild complete. Rebuilt: {}. Skipped: {}. Failed: {}.",
        rebuilt, skipped, failed
    );

    Ok(Json(serde_json::json!({
        "ok": failed + skipped == 0,
        "rebuilt": rebuilt,
        "skipped": skipped,
        "failed": failed,
        "message": message,
    })))
}

#[utoipa::path(
    post,
    path = "/api/system/reload-anibridge",
    tag = "System",
    summary = "Reload Anibridge mappings",
    description = "Re-download the AniList-to-MAL ID mapping table from Anibridge.",
    responses(
        (status = 200, description = "Mappings reloaded", body = serde_json::Value),
        (status = 502, description = "Reload failed"),
    ),
)]
pub async fn api_anibridge_reload(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    detached_task(async move {
        logger::info(
            &state.db,
            LogCategory::System,
            "Anibridge mappings reload requested",
            "",
        )
        .await;
        let _ = scheduled_tasks::mark_started(
            &state.db,
            "anibridge_refresh",
            "Manual anibridge mappings refresh",
        )
        .await;

        if crate::services::anibridge::reload().await {
            let _ = scheduled_tasks::mark_finished(
                &state.db,
                "anibridge_refresh",
                "ok",
                "Mappings refreshed",
            )
            .await;
            Ok(Json(serde_json::json!({
                "ok": true,
                "message": "Anibridge mappings reloaded successfully",
            })))
        } else {
            let _ = scheduled_tasks::mark_finished(
                &state.db,
                "anibridge_refresh",
                "error",
                "Failed to download mappings",
            )
            .await;
            Err((
                axum::http::StatusCode::BAD_GATEWAY,
                "Failed to reload anibridge mappings".to_string(),
            ))
        }
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/logs/clear",
    tag = "System",
    summary = "Clear all logs",
    description = "Delete all log entries from the database.",
    responses(
        (status = 200, description = "Logs cleared", body = serde_json::Value),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn api_logs_clear(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    logger::info(&state.db, LogCategory::System, "Logs cleared by user", "").await;
    sqlx::query("DELETE FROM logs")
        .execute(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// Query for the log-export endpoint.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct LogExportQuery {
    /// `today` / `7d` / `30d` / `all`. Anything else coerces to `all`
    /// so a typo can't return an empty file.
    #[serde(default)]
    pub range: String,
}

#[utoipa::path(
    get,
    path = "/api/logs/export",
    tag = "System",
    summary = "Download logs as a tab-separated text file",
    description = "Returns the full log table (or a date-bounded subset) as a downloadable plain-text file. \
                   `range` selects a quick preset: `today` (since midnight UTC), `7d` (last 7 days), `30d` \
                   (last 30 days), or `all` (no date filter). Format: tab-separated columns \
                   `timestamp\\tlevel\\tcategory\\tmessage\\tdetail` with a header row, one entry per line. \
                   Suitable for grep / awk / pasting into a bug report.",
    params(
        ("range" = Option<String>, Query, description = "today / 7d / 30d / all"),
    ),
    responses(
        (status = 200, description = "Plain-text log dump (Content-Disposition: attachment)"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn api_logs_export(
    State(state): State<AppState>,
    Query(q): Query<LogExportQuery>,
) -> Result<axum::response::Response, (axum::http::StatusCode, String)> {
    use axum::http::{HeaderMap, HeaderValue, header};
    use axum::response::IntoResponse;

    // `datetime('now', '-N days')` lets the `timestamp` index do the work.
    let (since_clause, since_label): (&str, &str) = match q.range.as_str() {
        "today" => ("timestamp >= datetime('now', 'start of day')", "today"),
        "7d" => ("timestamp >= datetime('now', '-7 days')", "7d"),
        "30d" => ("timestamp >= datetime('now', '-30 days')", "30d"),
        // Unknown or empty: everything, rather than nothing on a typo.
        _ => ("1=1", "all"),
    };

    let sql = format!(
        "SELECT timestamp, level, category, message, detail \
         FROM logs WHERE {since_clause} ORDER BY id ASC"
    );
    let rows: Vec<(String, String, String, String, String)> =
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .fetch_all(&state.db)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    // Tab-separated with a header row. Tabs, newlines and CRs in a message
    // or detail become spaces so each entry stays on one line for grep and
    // awk (a bare \r reads as a record separator to some tools).
    let mut body = String::with_capacity(rows.len() * 128);
    body.push_str("timestamp\tlevel\tcategory\tmessage\tdetail\n");
    for (ts, level, category, message, detail) in &rows {
        let m = message.replace(['\t', '\n', '\r'], " ");
        let d = detail.replace(['\t', '\n', '\r'], " ");
        body.push_str(&format!("{ts}\t{level}\t{category}\t{m}\t{d}\n"));
    }

    // Dated so snapshots don't overwrite each other. UTC, like the
    // timestamps inside.
    let date = crate::services::datetime::format_date(crate::services::datetime::today());
    let filename = format!("ryokan-logs-{date}-{since_label}.tsv");

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/tab-separated-values; charset=utf-8"),
    );
    let disposition = format!("attachment; filename=\"{filename}\"");
    if let Ok(val) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, val);
    }
    Ok((headers, body).into_response())
}

/// A toast from `window.ryokanToast`, kept in the Logs tab after it fades.
/// `kind` `warn` and `error` map to those levels, anything else to Info.
/// An unknown or missing `category` is `System`.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct ClientLogForm {
    pub kind: String,
    pub category: Option<String>,
    pub title: String,
    pub body: Option<String>,
}

// Caps for `/api/logs/client`. It sits behind cookie auth and CSRF, so
// these guard against a runaway client flooding the logs table. One
// global window is enough for a single-user app.
const CLIENT_LOG_TITLE_MAX: usize = 512;
const CLIENT_LOG_BODY_MAX: usize = 4096;
const CLIENT_LOG_RATE_WINDOW: Duration = Duration::from_secs(60);
const CLIENT_LOG_RATE_MAX: usize = 30;

static CLIENT_LOG_HITS: LazyLock<Mutex<VecDeque<Instant>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(CLIENT_LOG_RATE_MAX)));

fn check_client_log_rate() -> bool {
    let mut hits = CLIENT_LOG_HITS.lock().unwrap();
    admit_log_event(
        &mut hits,
        Instant::now(),
        CLIENT_LOG_RATE_WINDOW,
        CLIENT_LOG_RATE_MAX,
    )
}

/// Sliding-window check behind `check_client_log_rate`, apart from the
/// static so it can be tested. Admits (and records `now`) when fewer than
/// `max` hits remain inside `window`.
fn admit_log_event(
    hits: &mut VecDeque<Instant>,
    now: Instant,
    window: Duration,
    max: usize,
) -> bool {
    while let Some(front) = hits.front() {
        if now.duration_since(*front) > window {
            hits.pop_front();
        } else {
            break;
        }
    }
    if hits.len() >= max {
        return false;
    }
    hits.push_back(now);
    true
}

#[utoipa::path(
    post,
    path = "/api/logs/client",
    tag = "System",
    summary = "Log a client-side toast notification",
    description = "Persists a transient in-app toast to the logs table so users can see recent notifications in the System → Logs tab after the toast has faded. Fired automatically by window.ryokanToast.",
    request_body = ClientLogForm,
    responses(
        (status = 200, description = "Toast logged", body = serde_json::Value),
        (status = 400, description = "Title or body exceeds size cap"),
        (status = 429, description = "Rate limit exceeded"),
    ),
)]
pub async fn api_logs_client(
    State(state): State<AppState>,
    Json(form): Json<ClientLogForm>,
) -> Response {
    if form.title.len() > CLIENT_LOG_TITLE_MAX
        || form.body.as_deref().map(str::len).unwrap_or(0) > CLIENT_LOG_BODY_MAX
    {
        return (StatusCode::BAD_REQUEST, "title or body too large").into_response();
    }
    if !check_client_log_rate() {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "client log rate limit exceeded",
        )
            .into_response();
    }
    let level = match form.kind.as_str() {
        "warn" => LogLevel::Warn,
        "error" => LogLevel::Error,
        _ => LogLevel::Info,
    };
    let category = form
        .category
        .as_deref()
        .and_then(LogCategory::from_str)
        .unwrap_or(LogCategory::System);
    let detail = form.body.as_deref().unwrap_or("");
    logger::log(&state.db, level, category, &form.title, detail).await;
    Json(serde_json::json!({"ok": true})).into_response()
}

#[utoipa::path(
    post,
    path = "/api/rss/sync",
    tag = "System",
    summary = "Trigger RSS sync",
    description = "Manually trigger an RSS feed sync to check for new episodes.",
    responses(
        (status = 200, description = "Sync completed", body = serde_json::Value),
        (status = 409, description = "A sync is already running"),
        (status = 500, description = "Sync failed"),
    ),
)]
pub async fn api_rss_sync(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    detached_task(async move {
        // Checked before the row is touched, or a Sync now during the
        // scheduled sync writes `error` over the running sync's row.
        if rss_service::is_running() {
            return Err((
                axum::http::StatusCode::CONFLICT,
                serde_json::json!({
                    "ok": false,
                    "message": "RSS sync is already running",
                })
                .to_string(),
            ));
        }
        let _ =
            scheduled_tasks::mark_started(&state.db, "rss_sync", "Manual RSS sync started").await;
        match rss_service::sync_once(&state, "manual").await {
            Ok(summary) => {
                let _ =
                    scheduled_tasks::mark_finished(&state.db, "rss_sync", "ok", &summary.detail)
                        .await;
                Ok(Json(serde_json::json!({
                    "ok": true,
                    "message": summary.detail,
                    "summary": summary,
                })))
            }
            Err(err) => {
                let _ = scheduled_tasks::mark_finished(&state.db, "rss_sync", "error", &err).await;
                Err((
                    axum::http::StatusCode::BAD_GATEWAY,
                    serde_json::json!({
                        "ok": false,
                        "message": err,
                    })
                    .to_string(),
                ))
            }
        }
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/rss/clear-history",
    tag = "System",
    summary = "Clear RSS grab history",
    description = "Clear the RSS grab history so previously grabbed episodes are re-evaluated on the next sync.",
    responses(
        (status = 200, description = "History cleared", body = serde_json::Value),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn api_rss_clear_history(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let deleted = rss::clear_grab_history(&state.db)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    logger::info(
        &state.db,
        LogCategory::System,
        "RSS grab history cleared",
        &format!("Removed {} grabbed entries", deleted),
    )
    .await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "message": format!("Cleared {} grab history entries. Previously grabbed episodes will be re-evaluated on next sync.", deleted),
    })))
}

#[utoipa::path(
    post,
    path = "/api/tasks/metadata-refresh",
    tag = "System",
    summary = "Trigger metadata refresh",
    description = "Manually trigger a metadata refresh for all tracked series.",
    responses(
        (status = 200, description = "Refresh report", body = serde_json::Value),
    ),
)]
pub async fn api_force_metadata_refresh(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    detached_task(async move {
        // As in the rebuild: answer "already running" instead of queuing.
        if metadata_sync::METADATA_SWEEP_LOCK.try_lock().is_err() {
            return Ok::<_, (StatusCode, String)>(Json(serde_json::json!({
                "ok": false,
                "message": "Metadata refresh is already running",
            })));
        }
        let _ = scheduled_tasks::mark_started(
            &state.db,
            "metadata_refresh",
            "Manual metadata refresh started",
        )
        .await;
        let (refreshed, failed) =
            match metadata_sync::refresh_all_series_metadata(&state.db).await {
                Ok(counts) => counts,
                Err(busy) => {
                    let _ = scheduled_tasks::mark_finished(
                        &state.db,
                        "metadata_refresh",
                        "warn",
                        &busy,
                    )
                    .await;
                    return Ok(Json(serde_json::json!({
                        "ok": false,
                        "message": busy,
                    })));
                }
            };
        let status = if failed > 0 { "warn" } else { "ok" };
        let detail = format!("{refreshed} series refreshed, {failed} failed");
        let _ =
            scheduled_tasks::mark_finished(&state.db, "metadata_refresh", status, &detail).await;
        // As after the scheduled sweep (`main.rs`).
        crate::services::future_seasons::check_all(&state).await;
        Ok(Json(serde_json::json!({
            "ok": failed == 0,
            "message": format!("Metadata refresh complete. Refreshed: {}. Failed: {}.", refreshed, failed),
        })))
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/tasks/airing-refresh",
    tag = "System",
    summary = "Trigger airing-schedule refresh",
    description = "Manually re-stamp the local `episode_airings` cache used by the calendar. Skips with `already running` if the supervised task is currently in flight.",
    responses(
        (status = 200, description = "Refresh report", body = serde_json::Value),
    ),
)]
pub async fn api_force_airing_refresh(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    detached_task(async move {
        // try_lock: a click during the scheduled tick answers "already
        // running" rather than queuing.
        let Ok(_guard) = airing_refresh::AIRING_REFRESH_LOCK.try_lock() else {
            return Ok::<_, (StatusCode, String)>(Json(serde_json::json!({
                "ok": false,
                "message": "Airing refresh is already running",
            })));
        };
        let _ = scheduled_tasks::mark_started(
            &state.db,
            "airing_refresh",
            "Manual airing refresh started",
        )
        .await;
        let (status, message, detail) = match airing_refresh::refresh_all(&state.db).await {
            Ok(summary) => {
                let s = if summary.al_failures > 0 {
                    "warn"
                } else {
                    "ok"
                };
                let msg = format!(
                    "Airing refresh complete. Series: {}. Upserted: {}. Pruned: {}.",
                    summary.series_scanned, summary.airings_upserted, summary.airings_pruned,
                );
                (s, msg, summary.detail())
            }
            Err(err) => ("error", format!("Airing refresh failed: {err}"), err),
        };
        let _ = scheduled_tasks::mark_finished(&state.db, "airing_refresh", status, &detail).await;
        Ok::<_, (StatusCode, String)>(Json(serde_json::json!({
            "ok": status != "error",
            "message": message,
        })))
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/tasks/cleanup",
    tag = "System",
    summary = "Trigger cleanup",
    description = "Manually trigger cleanup of old log entries and RSS decisions (older than 30 days).",
    responses(
        (status = 200, description = "Cleanup report", body = serde_json::Value),
    ),
)]
pub async fn api_force_cleanup(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    detached_task(async move {
        let _ = scheduled_tasks::mark_started(&state.db, "cleanup", "Manual cleanup started").await;
        let mut errors = Vec::new();
        if let Err(e) = crate::models::log::cleanup(&state.db, 30).await {
            errors.push(format!("logs: {}", e));
        }
        if let Err(e) = rss::cleanup_old_decisions(&state.db, 30).await {
            errors.push(format!("rss: {}", e));
        }
        let status = if errors.is_empty() { "ok" } else { "warn" };
        let detail = if errors.is_empty() {
            "Cleanup completed".to_string()
        } else {
            errors.join("; ")
        };
        let _ = scheduled_tasks::mark_finished(&state.db, "cleanup", status, &detail).await;
        Ok::<_, (StatusCode, String)>(Json(serde_json::json!({
            "ok": errors.is_empty(),
            "message": detail,
        })))
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/tasks/external-sync",
    tag = "System",
    summary = "Trigger external watch-list sync",
    description = "Manually trigger a watch-list sync against the linked AL/MAL account. Wraps `external_sync::tick_once_or_busy` so a click while a supervised tick is in flight returns 409 instead of queueing. Returns the success path's summary (`series_added` / `series_updated` / `series_removed`) when the sync completes synchronously. Used by the System → Scheduled Tasks page's Run-now button — the OAuth-flow sync-now path at `/settings/oauth/sync-now` is a different shape (background-spawned with progress polling) and is not interchangeable.",
    responses(
        (status = 200, description = "Sync completed", body = serde_json::Value),
        (status = 400, description = "No external account is linked"),
        (status = 409, description = "Sync is already running"),
    ),
)]
pub async fn api_force_external_sync(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    use crate::services::external_sync;

    // With no linked account `tick_once_or_busy` returns an empty Ok,
    // which would toast a misleading success.
    let has_linked = external_sync::has_linked_account(&state.db).await;
    if !has_linked {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            serde_json::json!({
                "ok": false,
                "message": "No external account is linked. Connect AL or MAL in Settings → Connections first.",
            })
            .to_string(),
        ));
    }

    // Detached: a sync of a large list can take 30 s or more. The row is
    // stamped only once a tick has run, so a click refused as busy doesn't
    // overwrite the running tick's `last_started_at`.
    detached_task(async move {
        match external_sync::tick_once_or_busy(&state).await {
            Ok(summary) => {
                let _ = scheduled_tasks::mark_started(
                    &state.db,
                    "external_sync",
                    "Manual watch-list sync started",
                )
                .await;
                let _ = scheduled_tasks::mark_finished(
                    &state.db,
                    "external_sync",
                    "ok",
                    "Sync complete",
                )
                .await;
                Ok(Json(serde_json::json!({
                    "ok": true,
                    "message": format!("Sync complete: {summary}"),
                })))
            }
            Err(err) => Err((
                axum::http::StatusCode::CONFLICT,
                serde_json::json!({
                    "ok": false,
                    "message": err,
                })
                .to_string(),
            )),
        }
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/tasks/post-processing",
    tag = "System",
    summary = "Trigger post-processing",
    description = "Manually trigger post-processing to move/rename completed downloads into the media library.",
    responses(
        (status = 200, description = "Post-processing completed", body = serde_json::Value),
    ),
)]
pub async fn api_force_post_processing(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    detached_task(async move {
        // Checked before the row is touched: `run_once` returns at once
        // when a pass holds the lock, which would read as "run completed"
        // with nothing run.
        if post_processing::POST_PROC_LOCK.try_lock().is_err() {
            return Ok::<_, (StatusCode, String)>(Json(serde_json::json!({
                "ok": false,
                "message": "Post-processing is already running",
            })));
        }
        let _ = scheduled_tasks::mark_started(
            &state.db,
            "post_processing",
            "Manual post-processing run",
        )
        .await;
        post_processing::run_once(&state).await;
        let _ = scheduled_tasks::mark_finished(
            &state.db,
            "post_processing",
            "ok",
            "Manual run completed",
        )
        .await;
        Ok::<_, (StatusCode, String)>(Json(serde_json::json!({
            "ok": true,
            "message": "Post-processing run completed",
        })))
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/tasks/library-classify",
    tag = "System",
    summary = "Classify externally-imported files",
    description = "Walk every tracked series' media folder and run the source/resolution classifier on files that don't yet have a structured classification row. Useful after importing pre-existing media from another PVR or a manual drop.",
    responses(
        (status = 200, description = "Library classify report", body = serde_json::Value),
    ),
)]
pub async fn api_force_library_classify(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    detached_task(async move {
        // try_lock: a click during the scheduled tick answers busy
        // instead of two writers flipping the task row's status.
        let _guard = match post_processing::LIBRARY_CLASSIFY_LOCK.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return Err((
                    StatusCode::CONFLICT,
                    serde_json::json!({
                        "ok": false,
                        "message": "Library classify is already running.",
                    })
                    .to_string(),
                ));
            }
        };
        let _ = scheduled_tasks::mark_started(
            &state.db,
            "library_classify",
            "Manual library classify run",
        )
        .await;
        let report = post_processing::scan_library_for_unclassified(&state).await;
        let message = format!(
            "Library classify scan complete. Series scanned: {}. Files scanned: {}. Classified: {}. Needs review: {}.",
            report.series_scanned,
            report.files_scanned,
            report.files_classified,
            report.files_needing_review,
        );
        let _ = scheduled_tasks::mark_finished(
            &state.db,
            "library_classify",
            "ok",
            &report.summary(),
        )
        .await;
        Ok(Json(serde_json::json!({
            "ok": true,
            "message": message,
            "series_scanned": report.series_scanned,
            "files_scanned": report.files_scanned,
            "files_classified": report.files_classified,
            "files_needing_review": report.files_needing_review,
        })))
    })
    .await?
}

#[utoipa::path(
    post,
    path = "/api/tasks/upgrade-search",
    tag = "System",
    summary = "Trigger quality upgrade search",
    description = "Manually trigger a search for quality upgrades across all monitored episodes.",
    responses(
        (status = 200, description = "Upgrade search report", body = serde_json::Value),
        (status = 500, description = "Search failed"),
    ),
)]
pub async fn api_force_upgrade_search(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    detached_task(async move {
        // Checked before the row is touched, or a click during the
        // scheduled search writes `error` over the running search's row.
        if upgrade::is_running() {
            return Ok(Json(serde_json::json!({
                "ok": false,
                "message": "Upgrade search is already running",
            })));
        }
        let _ = scheduled_tasks::mark_started(
            &state.db,
            "upgrade_search",
            "Manual upgrade search started",
        )
        .await;
        match upgrade::run_once(&state).await {
            Ok(summary) => {
                let _ = scheduled_tasks::mark_finished(
                    &state.db,
                    "upgrade_search",
                    summary.status,
                    &summary.detail,
                )
                .await;
                Ok(Json(serde_json::json!({
                    "ok": summary.status == "ok",
                    "message": summary.detail,
                    "series_checked": summary.series_checked,
                    "episodes_checked": summary.episodes_checked,
                    "upgrades_grabbed": summary.upgrades_grabbed,
                })))
            }
            Err(err) => {
                let _ = scheduled_tasks::mark_finished(&state.db, "upgrade_search", "error", &err)
                    .await;
                Err((axum::http::StatusCode::BAD_GATEWAY, err))
            }
        }
    })
    .await?
}

/// The `/api/system/tasks` response, typed so the OpenAPI spec shows its
/// fields.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct SystemTasksResponse {
    pub tasks: Vec<crate::services::task_registry::TaskSnapshot>,
}

#[utoipa::path(
    get,
    path = "/api/system/tasks",
    tag = "System",
    summary = "Snapshot every supervised background task's lifecycle state",
    description = "Returns one entry per task registered with the supervisor — name, current status (running / backoff), unix-seconds start of the current iteration, last exit (timestamp + cause: panic / join_error / normal), iteration exit count, and the configured backoff duration in milliseconds. Read-only snapshot; no side effects. The System page polls this for the task-status table; ops can also curl it for a quick health check (`curl /api/system/tasks | jq '.tasks[] | select(.status == \"backoff\")'` surfaces every task that's currently in a crash-loop respawn delay).",
    responses(
        (status = 200, description = "Snapshot of every registered task", body = SystemTasksResponse),
    ),
)]
pub async fn api_system_tasks(State(state): State<AppState>) -> Json<SystemTasksResponse> {
    let tasks = state.tasks.snapshot().await;
    Json(SystemTasksResponse { tasks })
}

pub mod backup;
pub mod manual_import;
pub mod notifications;

#[cfg(test)]
mod endpoint_tests;
#[cfg(test)]
mod tasks_endpoint_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod log_pages_tests {
    use super::*;

    fn render(links: &[LogPageLink]) -> String {
        links
            .iter()
            .map(|l| {
                if l.gap {
                    "…".to_string()
                } else if l.current {
                    format!("[{}]", l.number)
                } else {
                    l.number.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn page_strip_windows_around_the_current_page() {
        assert_eq!(render(&page_links(1, 1)), "[1]");
        assert_eq!(render(&page_links(2, 5)), "1 [2] 3 4 5");
        assert_eq!(render(&page_links(6, 42)), "1 … 4 5 [6] 7 8 … 42");
        assert_eq!(render(&page_links(42, 42)), "1 … 40 41 [42]");
        assert_eq!(render(&page_links(3, 42)), "1 2 [3] 4 5 … 42");
    }

    #[test]
    fn filter_tail_encodes_and_skips_empty_values() {
        assert_eq!(log_filter_query_string("", "", "", "", ""), "");
        assert_eq!(
            log_filter_query_string("info", "grab", "foo & bar", "", ""),
            "&level=info&category=grab&search=foo%20%26%20bar"
        );
    }
}
