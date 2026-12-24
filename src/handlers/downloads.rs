use askama::Template;
use axum::{
    extract::Form,
    extract::Query,
    extract::State,
    http::StatusCode,
    response::{Html, IntoResponse, Json, Redirect, Response},
};
use axum_htmx::HxRequest;
use serde::Deserialize;

use std::sync::Arc;

use crate::AppState;
use crate::models::{config, grabbed_torrents, rss};
use crate::services::download_client::{DownloadClient, DownloadItemState};
use crate::services::post_processing::client_cleanup::{FilesLeft, delete_with_files};
use crate::services::post_processing::library_refuses;

/// The client a queue action (pause, resume, delete) goes to. `listed_by`,
/// the client whose queue listed the item (the row's `data-client`),
/// wins: an item with no grab row would otherwise fall to the torrent
/// default, which answers 200 to a hash it doesn't hold, so the action
/// silently does nothing. Without it (or once that client is gone), the
/// grab row's client through `resolve_grab_client`. `None` only when no
/// client is configured.
async fn resolve_client_for_hash(
    state: &AppState,
    hash: &str,
    listed_by: Option<i64>,
) -> Option<(i64, Arc<dyn DownloadClient>)> {
    if let Some(id) = listed_by
        && let Some(client) = state.client_by_id(id).await
    {
        return Some((id, client));
    }
    let dc_id = grabbed_torrents::client_id_for_hash(&state.db, hash).await;
    state.resolve_grab_client_with_id(dc_id, hash).await
}

struct QueueTorrentView {
    hash: String,
    /// The client whose queue listed it, 0 when unknown.
    client_id: i64,
    name: String,
    size_display: String,
    progress_pct: String,
    speed_display: String,
    eta_display: String,
    state_label: String,
    state_badge_class: String,
    is_paused: bool,
    /// Why its import waits for the library, empty when it doesn't.
    import_waits: String,
}

/// A size in 1024s, named that way (`GiB`, `MiB`), as elsewhere in the app.
fn format_size(bytes: i64) -> String {
    if bytes <= 0 {
        return "0 B".to_string();
    }
    crate::services::recycle::human_bytes(bytes as u64)
}

fn format_speed(bps: i64) -> String {
    if bps <= 0 {
        return String::new();
    }
    format!("{}/s", format_size(bps))
}

fn format_eta(seconds: i64) -> String {
    if seconds <= 0 || seconds >= 8640000 {
        return String::new();
    }
    let h = seconds / 3600;
    let m = (seconds % 3600) / 60;
    let s = seconds % 60;
    if h > 0 {
        format!("{}h {}m", h, m)
    } else if m > 0 {
        format!("{}m {}s", m, s)
    } else {
        format!("{}s", s)
    }
}

fn state_label(kind: DownloadItemState) -> &'static str {
    match kind {
        DownloadItemState::Downloading => "Downloading",
        DownloadItemState::DownloadingStalled => "Stalled",
        DownloadItemState::DownloadingQueued => "Queued",
        DownloadItemState::CheckingDownload => "Checking",
        DownloadItemState::Seeding | DownloadItemState::SeedingStalled => "Seeding",
        DownloadItemState::SeedingQueued => "Queued",
        DownloadItemState::CheckingSeed => "Checking",
        DownloadItemState::Paused | DownloadItemState::PausedComplete => "Paused",
        DownloadItemState::Warning => "Warning",
        DownloadItemState::NotFetched | DownloadItemState::Errored => "Error",
    }
}

fn state_badge_class(kind: DownloadItemState) -> &'static str {
    match kind {
        DownloadItemState::Downloading => "log-badge-debug",
        DownloadItemState::DownloadingStalled
        | DownloadItemState::DownloadingQueued
        | DownloadItemState::SeedingQueued
        | DownloadItemState::Paused
        | DownloadItemState::Warning => "log-badge-warn",
        DownloadItemState::Seeding
        | DownloadItemState::SeedingStalled
        | DownloadItemState::PausedComplete => "log-badge-info",
        DownloadItemState::NotFetched | DownloadItemState::Errored => "log-badge-error",
        DownloadItemState::CheckingDownload | DownloadItemState::CheckingSeed => "",
    }
}

fn torrent_to_view(
    t: &crate::services::download_client::DownloadItem,
    client_id: i64,
) -> QueueTorrentView {
    QueueTorrentView {
        hash: t.hash.clone(),
        client_id,
        name: t.name.clone(),
        size_display: format_size(t.size),
        progress_pct: format!("{:.1}", t.progress * 100.0),
        speed_display: format_speed(t.dlspeed),
        eta_display: format_eta(t.eta),
        state_label: state_label(t.state_kind).to_string(),
        state_badge_class: state_badge_class(t.state_kind).to_string(),
        is_paused: matches!(
            t.state_kind,
            DownloadItemState::Paused | DownloadItemState::PausedComplete
        ),
        import_waits: String::new(),
    }
}

#[derive(Template)]
#[template(path = "downloads.html")]
struct DownloadsTemplate {
    page: String,
    tab: String,
    queue: Vec<QueueTorrentView>,
    queue_error: String,
    queue_pointer: &'static str,
    queue_nothing_loaded: bool,
    history: Vec<grabbed_torrents::GrabbedTorrentWithSeries>,
    blocklist: Vec<grabbed_torrents::GrabbedTorrentWithSeries>,
    /// Misgrabs awaiting Restore or Dismiss. Loaded only on that tab.
    misgrab_entries: Vec<grabbed_torrents::MisgrabEntry>,
    /// The RSS tab. `None` on the others.
    rss: Option<RssView>,
    title_language: String,
}

/// The RSS tab: the last sync, and a page of what the feeds brought.
struct RssView {
    enabled: bool,
    last_run: Option<rss::RssRun>,
    recent: Vec<rss::RssDecision>,
    /// The cursor this page was asked for (drives the "Newest" link).
    before_id: Option<i64>,
    /// The next page's cursor, when there is older history.
    older_id: Option<i64>,
}

/// Decisions on a page of the RSS tab.
const RSS_PAGE_SIZE: usize = 200;

async fn rss_view(state: &AppState, before_id: Option<i64>) -> RssView {
    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    // One extra row tells whether there is an older page.
    let mut recent =
        rss::recent_decisions_paginated(&state.db, RSS_PAGE_SIZE as i64 + 1, before_id)
            .await
            .unwrap_or_default();
    let older_id = (recent.len() > RSS_PAGE_SIZE).then(|| {
        recent.truncate(RSS_PAGE_SIZE);
        recent[RSS_PAGE_SIZE - 1].id
    });
    RssView {
        enabled: cfg.rss_master_enabled,
        last_run: rss::latest_run(&state.db).await.unwrap_or(None),
        recent,
        before_id,
        older_id,
    }
}

#[derive(Deserialize)]
pub struct DownloadsQuery {
    tab: Option<String>,
    /// RSS tab, the older page's cursor: entries with `id < before_id`.
    before_id: Option<i64>,
}

/// User-facing label for a `download_clients.kind`, as the Settings form
/// names it.
fn client_kind_display(kind: &str) -> &'static str {
    match kind {
        "qbittorrent" => "qBittorrent",
        "deluge" => "Deluge",
        "transmission" => "Transmission",
        "rtorrent" => "rTorrent",
        "sabnzbd" => "SABnzbd",
        _ => "download client",
    }
}

/// A tab's name as the sidebar lists it. `tab` is a normalized one.
pub fn section_name(tab: &str) -> &'static str {
    match tab {
        "history" => "History",
        "blocklist" => "Blocklist",
        "misgrabs" => "Misgrabs",
        "rss" => "RSS",
        _ => "Queue",
    }
}

fn normalize_tab(tab: Option<String>) -> String {
    match tab.as_deref() {
        Some("history") => "history".to_string(),
        Some("blocklist") => "blocklist".to_string(),
        Some("misgrabs") => "misgrabs".to_string(),
        Some("rss") => "rss".to_string(),
        _ => "queue".to_string(),
    }
}

/// The queue of every configured download client, and what to tell
/// the user about the ones that did not answer.
pub(crate) struct QueueLoad {
    /// Downloading first, then by progress; whatever answered.
    pub items: Vec<crate::services::download_client::DownloadItem>,
    /// The notice, empty when every client answered (and one is
    /// configured). The page adds where to go, as links (`pointer`).
    pub lead: String,
    /// The pointer the page adds after `lead`: `"add"` (no client
    /// configured), `"check"` (one failed or was unreachable), or none
    /// (a client that only ran out of time is working).
    pub pointer: &'static str,
    /// No client answered (or none is configured): `items` is empty
    /// because nothing could be read, not because nothing is queued.
    pub nothing_loaded: bool,
    /// The client whose queue listed each item, in `items`' order. Not
    /// by hash: one torrent can sit in two clients, and each row's
    /// actions go to its own.
    pub client_of: Vec<i64>,
}

/// Every enabled client's queue. One failing client doesn't blank the
/// queue: the others still list, and `lead` names it. The one loader
/// for the Downloads page and its poll, so they agree.
pub(crate) async fn load_queue(state: &AppState) -> QueueLoad {
    load_queue_within(state, QUEUE_LIST_TIMEOUT).await
}

/// How long one client gets to list its queue for the Queue page and the
/// series page's progress poll; the clients' own timeouts run 10 to 30
/// seconds. A slow but working client (a long SABnzbd history, Deluge on
/// a slow NAS) fits within it; one past it is named as slow, never as
/// down or empty. The shims use 5 seconds (`arr_queue`), set by Seerr's
/// 10-second limit.
pub(crate) const QUEUE_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// `limit` in words for the notice, whole seconds rounded up: "15
/// seconds", "1 second".
fn seconds_in_words(limit: std::time::Duration) -> String {
    let secs = limit.as_secs() + u64::from(limit.subsec_nanos() > 0);
    match secs.max(1) {
        1 => "1 second".to_string(),
        n => format!("{n} seconds"),
    }
}

async fn load_queue_within(state: &AppState, client_limit: std::time::Duration) -> QueueLoad {
    let pool = state.download_clients.read().await.clone();
    if pool.clients.is_empty() {
        return QueueLoad {
            items: Vec::new(),
            lead: "No download client is configured.".to_string(),
            pointer: "add",
            nothing_loaded: true,
            client_of: Vec::new(),
        };
    }
    let mut listed: Vec<(i64, crate::services::download_client::DownloadItem)> = Vec::new();
    // Clients that answered with an error (or could not be reached),
    // and clients that had not answered when `client_limit` ran out.
    let mut errors: Vec<(i64, String)> = Vec::new();
    let mut slow: Vec<i64> = Vec::new();
    // All at once, each within `client_limit`, so a dead client costs
    // that limit rather than its own timeout.
    let mut lists = futures_util::future::join_all(pool.clients.iter().map(|(id, c)| async move {
        (
            *id,
            tokio::time::timeout(client_limit, c.list_scoped()).await,
        )
    }))
    .await;
    // By id, so the notice names them in the same order every poll.
    lists.sort_by_key(|(id, _)| *id);
    for (id, list) in lists {
        match list {
            Ok(Ok(items)) => listed.extend(items.into_iter().map(|item| (id, item))),
            Ok(Err(e)) => errors.push((id, e)),
            Err(_) => slow.push(id),
        }
    }
    let is_downloading = |k: DownloadItemState| {
        matches!(
            k,
            DownloadItemState::Downloading
                | DownloadItemState::DownloadingStalled
                | DownloadItemState::DownloadingQueued
                | DownloadItemState::CheckingDownload
        )
    };
    listed.sort_by(|(_, a), (_, b)| {
        let a_down = if is_downloading(a.state_kind) { 0 } else { 1 };
        let b_down = if is_downloading(b.state_kind) { 0 } else { 1 };
        a_down.cmp(&b_down).then(
            b.progress
                .partial_cmp(&a.progress)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    let (client_of, torrents): (Vec<i64>, Vec<_>) = listed.into_iter().unzip();
    if errors.is_empty() && slow.is_empty() {
        return QueueLoad {
            items: torrents,
            lead: String::new(),
            pointer: "",
            nothing_loaded: false,
            client_of,
        };
    }
    // Name failing clients by name and kind (a bare "qbit" is ambiguous
    // in a pool), the kind once when the name is it. The raw transport
    // error goes to the log, not the page.
    let rows = crate::models::download_clients::list_all(&state.db)
        .await
        .unwrap_or_default();
    let describe = |id: i64| {
        rows.iter()
            .find(|r| r.id == id)
            .map(|r| {
                let kind = client_kind_display(&r.kind);
                if r.name.trim().eq_ignore_ascii_case(kind) {
                    format!("\"{}\"", r.name)
                } else {
                    format!("\"{}\" ({})", r.name, kind)
                }
            })
            .unwrap_or_else(|| format!("download client #{}", id))
    };
    let names_of = |ids: &[i64]| {
        ids.iter()
            .map(|id| describe(*id))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let error_ids: Vec<i64> = errors.iter().map(|(id, _)| *id).collect();
    let error_names = names_of(&error_ids);
    let slow_names = names_of(&slow);
    let within = seconds_in_words(client_limit);
    // The page's poll comes through here every five seconds: one log
    // row a minute per set of failing clients, not one per poll.
    if crate::services::logger::first_in_window(
        &format!("queue-load-failed:{error_names}|{slow_names}"),
        std::time::Duration::from_secs(60),
    ) {
        let detail = errors
            .iter()
            .map(|(id, e)| format!("{}: {}", describe(*id), e))
            .chain(
                slow.iter()
                    .map(|id| format!("{}: no answer within {}", describe(*id), within)),
            )
            .collect::<Vec<_>>()
            .join("; ");
        crate::services::logger::warn(
            &state.db,
            crate::models::log::LogCategory::DownloadClient,
            "Queue load failed for one or more download clients",
            &detail,
        )
        .await;
    }
    // An error gets the pointer to its connection settings. A client
    // that only ran out of time is named as slow, with no pointer.
    let mut sentences: Vec<String> = Vec::new();
    match errors.len() {
        0 => {}
        1 => sentences.push(format!("Can't reach the download client {error_names}.")),
        n => sentences.push(format!("Can't reach {n} download clients: {error_names}.")),
    }
    match slow.len() {
        0 => {}
        1 => sentences.push(format!(
            "The download client {slow_names} did not answer within {within}."
        )),
        n => sentences.push(format!(
            "{n} download clients did not answer within {within}: {slow_names}."
        )),
    }
    let nothing_loaded = errors.len() + slow.len() == pool.clients.len();
    if !nothing_loaded {
        sentences.push("Queues from the other clients are still shown.".to_string());
    }
    QueueLoad {
        items: torrents,
        lead: sentences.join(" "),
        pointer: if errors.is_empty() { "" } else { "check" },
        nothing_loaded,
        client_of,
    }
}

/// `loaded`'s items as the page's rows, each with the client that
/// listed it.
fn views_of(loaded: &QueueLoad) -> Vec<QueueTorrentView> {
    loaded
        .items
        .iter()
        .zip(&loaded.client_of)
        .map(|(t, client_id)| torrent_to_view(t, *client_id))
        .collect()
}

/// The queue as the page shows it: a row per item, the notice about the
/// clients that did not answer (empty when all did), and whether no
/// client answered at all.
async fn queue_views(state: &AppState) -> (Vec<QueueTorrentView>, String, &'static str, bool) {
    let loaded = load_queue(state).await;
    let mut rows = views_of(&loaded);
    for waiting in library_refuses::waiting(&state.db).await {
        for row in rows.iter_mut().filter(|row| {
            row.hash.eq_ignore_ascii_case(&waiting.hash)
                && waiting.client_id.is_none_or(|id| id == row.client_id)
        }) {
            row.import_waits = waiting.why.clone();
        }
    }
    (
        rows,
        loaded.lead.clone(),
        loaded.pointer,
        loaded.nothing_loaded,
    )
}

/// The queue's own part of the Downloads page, which the page includes
/// and its poll fetches again.
#[derive(Template)]
#[template(path = "partials/downloads/queue.html")]
struct QueuePartial {
    queue: Vec<QueueTorrentView>,
    queue_error: String,
    /// `QueueLoad::pointer`.
    queue_pointer: &'static str,
    /// `QueueLoad::nothing_loaded`: with no client answering, an empty
    /// list is not "nothing is downloading".
    queue_nothing_loaded: bool,
}

/// `GET /downloads/queue`: the queue partial the Downloads page polls
/// every five seconds. Always 200: a client that did not answer is the
/// notice inside the markup. The page renders the rows only from this
/// template; don't add a second copy in script.
pub async fn downloads_queue(State(state): State<AppState>) -> Html<String> {
    let (queue, queue_error, queue_pointer, queue_nothing_loaded) = queue_views(&state).await;
    Html(
        QueuePartial {
            queue,
            queue_error,
            queue_pointer,
            queue_nothing_loaded,
        }
        .render()
        .unwrap_or_default(),
    )
}

pub async fn downloads_page(
    State(state): State<AppState>,
    Query(params): Query<DownloadsQuery>,
) -> Html<String> {
    let tab = normalize_tab(params.tab);

    // For the history and blocklist tabs; the queue shows release names.
    let title_language = crate::models::config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .map(|c| c.title_language)
        .unwrap_or_else(|| "english".to_string());

    let (queue, queue_error, queue_pointer, queue_nothing_loaded) = if tab == "queue" {
        queue_views(&state).await
    } else {
        (Vec::new(), String::new(), "", false)
    };

    let history = if tab == "history" {
        grabbed_torrents::get_all_with_series(&state.db, 500, &title_language)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let blocklist = if tab == "blocklist" {
        grabbed_torrents::get_blocked(&state.db, &title_language)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let misgrab_entries = if tab == "misgrabs" {
        grabbed_torrents::list_misgrabs(&state.db, &title_language)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let rss = if tab == "rss" {
        Some(rss_view(&state, params.before_id).await)
    } else {
        None
    };

    let template = DownloadsTemplate {
        page: "downloads".to_string(),
        tab,
        misgrab_entries,
        rss,
        queue,
        queue_error,
        queue_pointer,
        queue_nothing_loaded,
        history,
        blocklist,
        title_language: title_language.clone(),
    };
    Html(template.render().unwrap_or_default())
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct TorrentActionForm {
    hash: String,
    /// The client whose queue listed the item (the row's
    /// `data-client`). Absent, the grab table decides.
    #[serde(default)]
    client_id: Option<i64>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct TorrentDeleteForm {
    hash: String,
    #[serde(default)]
    delete_files: bool,
    /// As in [`TorrentActionForm`].
    #[serde(default)]
    client_id: Option<i64>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct BlocklistRemoveForm {
    pub id: i64,
}

#[utoipa::path(
    post,
    path = "/api/downloads/pause",
    tag = "Downloads",
    summary = "Pause a torrent",
    description = "Pause an active torrent download in the configured download client.",
    request_body = TorrentActionForm,
    responses(
        (status = 200, description = "Torrent paused", body = serde_json::Value),
        (status = 400, description = "Download client not configured"),
    ),
)]
pub async fn api_pause_torrent(
    State(state): State<AppState>,
    Json(form): Json<TorrentActionForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let (_, client) = resolve_client_for_hash(&state, &form.hash, form.client_id)
        .await
        .ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "Download client not configured".to_string(),
        ))?;
    client
        .pause(&form.hash)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

#[utoipa::path(
    post,
    path = "/api/downloads/resume",
    tag = "Downloads",
    summary = "Resume a torrent",
    description = "Resume a paused torrent download in the configured download client.",
    request_body = TorrentActionForm,
    responses(
        (status = 200, description = "Torrent resumed", body = serde_json::Value),
        (status = 400, description = "Download client not configured"),
    ),
)]
pub async fn api_resume_torrent(
    State(state): State<AppState>,
    Json(form): Json<TorrentActionForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let (_, client) = resolve_client_for_hash(&state, &form.hash, form.client_id)
        .await
        .ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "Download client not configured".to_string(),
        ))?;
    client
        .resume(&form.hash)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(serde_json::json!({"ok": true})))
}

#[utoipa::path(
    post,
    path = "/api/downloads/delete",
    tag = "Downloads",
    summary = "Delete a torrent",
    description = "Remove a torrent from the configured download client. Optionally delete downloaded files. `files_left` in the answer is the path of files that were not deleted, `files_not_found` the path where they were looked for in vain.",
    request_body = TorrentDeleteForm,
    responses(
        (status = 200, description = "Torrent deleted", body = serde_json::Value),
        (status = 400, description = "Download client not configured"),
    ),
)]
pub async fn api_delete_torrent(
    State(state): State<AppState>,
    Json(form): Json<TorrentDeleteForm>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let (client_id, client) = resolve_client_for_hash(&state, &form.hash, form.client_id)
        .await
        .ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "Download client not configured".to_string(),
        ))?;
    let left = if form.delete_files {
        delete_with_files(&state, client_id, &client, &form.hash).await
    } else {
        client.delete(&form.hash, false).await.map(|()| None)
    }
    .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    end_grab_removed_from(&state, client_id, &form.hash).await;
    let mut body = serde_json::json!({"ok": true});
    match left {
        Some(FilesLeft::At(path)) => {
            body["files_left"] = serde_json::json!(path.display().to_string());
        }
        Some(FilesLeft::NotFoundAt(path)) => {
            body["files_not_found"] = serde_json::json!(path.display().to_string());
        }
        None => {}
    }
    Ok(Json(body))
}

/// End the grab whose download was just removed from `client_id`, without
/// waiting for the reconcile. Until its row ends, the same release picked
/// again goes to that client, and not to the one chosen since.
///
/// The same release in another client is another download, so its grab
/// stays. A held misgrab is the misgrab sweep's to end.
async fn end_grab_removed_from(state: &AppState, client_id: i64, hash: &str) {
    let Ok(Some(grab)) = grabbed_torrents::get_pending_by_hash(&state.db, hash).await else {
        return;
    };
    if grab.download_client_id == Some(client_id) && grab.verification.as_deref() != Some("misgrab")
    {
        crate::services::grab_end::end_lost(&state.db, &grab, "removed on the Downloads page")
            .await;
    }
}

#[utoipa::path(
    post,
    path = "/api/downloads/blocklist/remove",
    tag = "Downloads",
    summary = "Remove from blocklist",
    description = "Remove a grabbed torrent entry from the blocklist by its database ID. \
                   HTMX requests get an empty 200 (so `hx-swap=outerHTML` removes the row); \
                   non-HTMX requests get a 303 redirect back to the blocklist tab. \
                   Form-encoded body (was JSON pre-issue-#129; the JSON path had no API \
                   consumer beyond the JS that this handler's HTMX form replaces).",
    request_body = BlocklistRemoveForm,
    responses(
        (status = 200, description = "Entry removed (HTMX)"),
        (status = 303, description = "Entry removed (form-POST fallback) — redirects to /downloads?tab=blocklist"),
        (status = 500, description = "Database error"),
    ),
)]
pub async fn api_blocklist_remove(
    State(state): State<AppState>,
    HxRequest(is_htmx): HxRequest,
    Form(form): Form<BlocklistRemoveForm>,
) -> Result<Response, (StatusCode, String)> {
    grabbed_torrents::remove(&state.db, form.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if is_htmx {
        // Empty 200: the row's `hx-swap=outerHTML` removes it.
        Ok(StatusCode::OK.into_response())
    } else {
        Ok(Redirect::to("/downloads?tab=blocklist&msg=Entry+removed").into_response())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::download_client::{DownloadClient, DownloadItem};
    use crate::test_support::{build_test_app_state, in_memory_pool};
    use async_trait::async_trait;
    use std::sync::Arc;

    /// A client whose queue either lists one item or fails.
    struct QueueClient {
        item: Option<&'static str>,
        /// Never answers, like a client that hangs.
        hang: bool,
    }

    #[async_trait]
    impl crate::test_support::FakeClient for QueueClient {
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            if self.hang {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
            match self.item {
                None => Err("SAB returned HTTP 500 Internal Server Error".into()),
                // A client that answers with nothing queued.
                Some("") => Ok(Vec::new()),
                Some(name) => Ok(vec![DownloadItem {
                    hash: "aabbccddeeff00112233445566778899aabbccdd".into(),
                    name: name.into(),
                    size: 1000,
                    progress: 0.5,
                    dlspeed: 0,
                    state: "downloading".into(),
                    category: "anime".into(),
                    eta: 0,
                    save_path: String::new(),
                    content_path: String::new(),
                    state_kind: DownloadItemState::Downloading,
                    seeding_done: false,
                }]),
            }
        }
    }

    /// App state whose pool holds one client per entry: `Some(name)`
    /// lists that item, `None` fails.
    async fn state_with_clients(clients: &[Option<&'static str>]) -> AppState {
        let state = build_test_app_state(in_memory_pool().await, None);
        let mut pool = crate::DownloadClientPool {
            clients: std::collections::HashMap::new(),
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        for (i, item) in clients.iter().enumerate() {
            let client: Arc<dyn DownloadClient> = Arc::new(QueueClient {
                item: *item,
                hang: false,
            });
            pool.clients.insert(i as i64 + 1, client);
        }
        *state.download_clients.write().await = Arc::new(pool);
        state
    }

    async fn queue_page(state: &AppState) -> String {
        downloads_page(
            State(state.clone()),
            Query(DownloadsQuery {
                tab: None,
                before_id: None,
            }),
        )
        .await
        .0
    }

    // Rows and the notice together when one client fails, and never
    // "No active downloads" when all do.

    #[tokio::test]
    async fn one_failing_client_leaves_the_other_queue_on_the_page() {
        let state = state_with_clients(&[Some("[G] Show - 01.mkv"), None]).await;

        let html = queue_page(&state).await;
        assert!(
            html.contains("Can&#39;t reach the download client")
                || html.contains("Can't reach the download client"),
            "{html}"
        );
        assert!(html.contains("Queues from the other clients are still shown."));
        assert!(
            html.contains("[G] Show - 01.mkv"),
            "the client that answered is listed, as the notice says"
        );
    }

    /// One client answers with an empty queue and another is down: that
    /// is not "nothing could be read".
    #[tokio::test]
    async fn an_empty_queue_beside_a_client_that_is_down_still_says_it_is_empty() {
        let state = state_with_clients(&[Some(""), None]).await;
        let html = queue_page(&state).await;
        assert!(html.contains("Queues from the other clients are still shown."));
        assert!(html.contains("No active downloads."), "{html}");

        // With no client answering, nothing is known to be empty.
        let state = state_with_clients(&[None, None]).await;
        let html = queue_page(&state).await;
        assert!(!html.contains("No active downloads."), "{html}");
        assert!(!html.contains("are still shown"), "{html}");
    }

    /// A client that lists one item and remembers what it was asked to do.
    struct ActingClient {
        hash: Option<&'static str>,
        asked: std::sync::Mutex<Vec<String>>,
        delete_fails: bool,
    }

    impl ActingClient {
        fn holding(hash: Option<&'static str>) -> Arc<Self> {
            Arc::new(Self {
                hash,
                asked: std::sync::Mutex::new(Vec::new()),
                delete_fails: false,
            })
        }
        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }
        fn note(&self, what: &str, hash: &str) {
            self.asked.lock().unwrap().push(format!("{what} {hash}"));
        }
    }

    #[async_trait]
    impl crate::test_support::FakeClient for ActingClient {
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(self
                .hash
                .map(|hash| DownloadItem {
                    hash: hash.into(),
                    name: "Added by hand".into(),
                    size: 1000,
                    progress: 0.5,
                    dlspeed: 0,
                    state: "downloading".into(),
                    category: "anime".into(),
                    eta: 0,
                    save_path: String::new(),
                    content_path: String::new(),
                    state_kind: DownloadItemState::Downloading,
                    seeding_done: false,
                })
                .into_iter()
                .collect())
        }
        async fn pause(&self, hash: &str) -> Result<(), String> {
            self.note("pause", hash);
            Ok(())
        }
        async fn resume(&self, hash: &str) -> Result<(), String> {
            self.note("resume", hash);
            Ok(())
        }
        async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
            let what = ["delete, files stay:", "delete, files too:"][usize::from(delete_files)];
            self.note(what, hash);
            if self.delete_fails {
                return Err("connection refused".into());
            }
            Ok(())
        }
    }

    /// An item with no grab row: the action goes to the client the row
    /// names, not the torrent default (which answers 200 to an unknown
    /// hash and does nothing).
    #[tokio::test]
    async fn a_queue_rows_actions_go_to_the_client_that_listed_it() {
        const HASH: &str = "1234567890abcdef1234567890abcdef12345678";
        let state = build_test_app_state(in_memory_pool().await, None);
        let default_client = ActingClient::holding(None);
        let other = ActingClient::holding(Some(HASH));
        let mut pool = crate::DownloadClientPool {
            clients: std::collections::HashMap::new(),
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        pool.clients
            .insert(1, default_client.clone() as Arc<dyn DownloadClient>);
        pool.clients
            .insert(2, other.clone() as Arc<dyn DownloadClient>);
        *state.download_clients.write().await = Arc::new(pool);

        let html = queue_page(&state).await;
        assert!(
            html.contains(&format!(r#"data-hash="{HASH}" data-client="2""#)),
            "{html}"
        );

        let action = |client_id| TorrentActionForm {
            hash: HASH.to_string(),
            client_id,
        };
        let _ = api_pause_torrent(State(state.clone()), Json(action(Some(2))))
            .await
            .expect("pause");
        let _ = api_resume_torrent(State(state.clone()), Json(action(Some(2))))
            .await
            .expect("resume");
        for delete_files in [false, true] {
            let _ = api_delete_torrent(
                State(state.clone()),
                Json(TorrentDeleteForm {
                    hash: HASH.to_string(),
                    delete_files,
                    client_id: Some(2),
                }),
            )
            .await
            .expect("remove");
        }
        assert_eq!(
            other.asked(),
            vec![
                format!("pause {HASH}"),
                format!("resume {HASH}"),
                format!("delete, files stay: {HASH}"),
                format!("delete, files too: {HASH}"),
            ]
        );
        assert!(
            default_client.asked().is_empty(),
            "{:?}",
            default_client.asked()
        );

        // A caller that names no client is routed by the grab table.
        let _ = api_pause_torrent(State(state.clone()), Json(action(None)))
            .await
            .expect("pause");
        assert_eq!(default_client.asked(), vec![format!("pause {HASH}")]);
    }

    /// Remove ends the grab of the download it took out of the client, and
    /// no other: not when the client refused, not one of the same release in
    /// another client, and not a misgrab held for the user to judge.
    #[tokio::test]
    async fn remove_ends_only_the_grab_whose_download_it_removed() {
        const HASH: &str = "1234567890abcdef1234567890abcdef12345678";
        for (case, stamped, held, delete_fails, state_after) in [
            ("removed", 1, false, false, "removed"),
            ("the client refused", 1, false, true, "pending"),
            ("in another client", 2, false, false, "pending"),
            ("held misgrab", 1, true, false, "pending"),
        ] {
            let db = in_memory_pool().await;
            let series = crate::test_support::seed_series(&db, 1, "Show").await;
            let grab =
                grabbed_torrents::record_grab(&db, HASH, "[G] Show - 01", series, &[1], false)
                    .await
                    .unwrap()
                    .unwrap();
            grabbed_torrents::set_download_client(&db, grab, Some(stamped))
                .await
                .unwrap();
            if held {
                sqlx::query("UPDATE grabbed_torrents SET verification = 'misgrab'")
                    .execute(&db)
                    .await
                    .unwrap();
            }
            let client = Arc::new(ActingClient {
                hash: Some(HASH),
                asked: Default::default(),
                delete_fails,
            });
            let state = build_test_app_state(db.clone(), Some(client));

            // Clients differ in the case they list a hash in.
            let answer = api_delete_torrent(
                State(state),
                Json(TorrentDeleteForm {
                    hash: HASH.to_uppercase(),
                    delete_files: false,
                    client_id: Some(1),
                }),
            )
            .await;

            assert_eq!(answer.is_err(), delete_fails, "{case}");
            let after: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents")
                .fetch_one(&db)
                .await
                .unwrap();
            assert_eq!(after, state_after, "{case}");
        }
    }

    /// App state whose pool holds one client per entry, keyed 1, 2, ...
    async fn state_with_queue_clients(clients: Vec<QueueClient>) -> AppState {
        let state = build_test_app_state(in_memory_pool().await, None);
        let mut pool = crate::DownloadClientPool {
            clients: std::collections::HashMap::new(),
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        for (i, client) in clients.into_iter().enumerate() {
            let client: Arc<dyn DownloadClient> = Arc::new(client);
            pool.clients.insert(i as i64 + 1, client);
        }
        *state.download_clients.write().await = Arc::new(pool);
        state
    }

    /// The Queue notice as the page draws it from `loaded`.
    fn rendered_notice(loaded: &QueueLoad) -> String {
        QueuePartial {
            queue: views_of(loaded),
            queue_error: loaded.lead.clone(),
            queue_pointer: loaded.pointer,
            queue_nothing_loaded: loaded.nothing_loaded,
        }
        .render()
        .unwrap()
    }

    #[tokio::test]
    async fn a_client_past_the_time_limit_is_named_as_slow_not_unreachable() {
        // A hung client is cut off at the limit and said to be slow,
        // with no pointer to its settings.
        let state = state_with_queue_clients(vec![
            QueueClient {
                item: Some("[G] Show - 02.mkv"),
                hang: false,
            },
            QueueClient {
                item: Some("never listed"),
                hang: true,
            },
        ])
        .await;

        let started = std::time::Instant::now();
        let loaded = load_queue_within(&state, std::time::Duration::from_secs(1)).await;
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );

        let names: Vec<&str> = loaded.items.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["[G] Show - 02.mkv"]);
        assert!(!loaded.nothing_loaded);
        assert_eq!(
            loaded.lead,
            "The download client download client #2 did not answer within 1 second. \
             Queues from the other clients are still shown."
        );
        assert_eq!(loaded.pointer, "", "no pointer to the connection settings");
        assert!(!loaded.lead.contains("Can't reach"), "{}", loaded.lead);

        let html = rendered_notice(&loaded);
        assert!(html.contains("did not answer within 1 second."), "{html}");
        assert!(!html.contains("Check the connection details"), "{html}");
        assert!(html.contains("[G] Show - 02.mkv"), "{html}");
    }

    #[test]
    fn the_queue_gives_a_client_fifteen_seconds_and_says_so() {
        assert_eq!(QUEUE_LIST_TIMEOUT, std::time::Duration::from_secs(15));
        assert_eq!(seconds_in_words(QUEUE_LIST_TIMEOUT), "15 seconds");
        assert_eq!(
            seconds_in_words(std::time::Duration::from_secs(1)),
            "1 second"
        );
        assert_eq!(
            seconds_in_words(std::time::Duration::from_millis(1500)),
            "2 seconds"
        );
    }

    #[tokio::test]
    async fn a_slow_client_and_a_failing_one_are_each_named_for_what_happened() {
        let state = state_with_queue_clients(vec![
            QueueClient {
                item: Some("[G] Show - 03.mkv"),
                hang: false,
            },
            QueueClient {
                item: None,
                hang: false,
            },
            QueueClient {
                item: Some("never listed"),
                hang: true,
            },
        ])
        .await;

        let loaded = load_queue_within(&state, std::time::Duration::from_secs(1)).await;

        assert_eq!(
            loaded.lead,
            "Can't reach the download client download client #2. \
             The download client download client #3 did not answer within 1 second. \
             Queues from the other clients are still shown."
        );
        // The client that returned an error still gets the pointer.
        assert_eq!(loaded.pointer, "check");
        let html = rendered_notice(&loaded);
        assert!(html.contains("Check the connection details"), "{html}");
        assert!(html.contains("[G] Show - 03.mkv"), "{html}");
    }

    #[tokio::test]
    async fn only_slow_clients_say_so_and_show_no_rows() {
        let state = state_with_queue_clients(vec![
            QueueClient {
                item: Some("never listed"),
                hang: true,
            },
            QueueClient {
                item: Some("never listed either"),
                hang: true,
            },
        ])
        .await;

        let loaded = load_queue_within(&state, std::time::Duration::from_secs(1)).await;

        assert!(loaded.nothing_loaded);
        assert!(loaded.items.is_empty());
        assert_eq!(
            loaded.lead,
            "2 download clients did not answer within 1 second: \
             download client #1, download client #2."
        );
        assert_eq!(loaded.pointer, "");
        let html = rendered_notice(&loaded);
        assert!(!html.contains("No active downloads."), "{html}");
    }

    #[tokio::test]
    async fn no_client_answering_is_never_an_empty_queue() {
        let state = state_with_clients(&[None, None]).await;

        let html = queue_page(&state).await;
        assert!(html.contains("download clients"), "{html}");
        assert!(!html.contains("No active downloads."), "{html}");
    }

    /// What sits inside the page's `#queue-panel`.
    fn panel_of(page: &str) -> &str {
        let open = r#"<div id="queue-panel">"#;
        let start = page.find(open).expect("the page has the queue panel") + open.len();
        let end = page[start..]
            .find("</div>\n\n")
            .expect("the panel closes before the next block");
        &page[start..start + end]
    }

    #[tokio::test]
    async fn the_poll_fragment_is_the_page_s_own_queue_markup() {
        // One client answering, one not: rows and the notice at once.
        let state = state_with_clients(&[Some("[G] Show - 01.mkv"), None]).await;
        let page = queue_page(&state).await;
        let fragment = downloads_queue(State(state.clone())).await.0;

        assert!(fragment.contains("[G] Show - 01.mkv"), "{fragment}");
        assert!(
            fragment.contains("Queues from the other clients are still shown."),
            "{fragment}"
        );
        assert!(
            fragment.contains(r#"title="[G] Show - 01.mkv""#),
            "the name keeps its tooltip after a poll: {fragment}"
        );
        // The poll skips the swap when the answer is what is shown, so
        // the two must be the same text, not merely alike.
        assert_eq!(panel_of(&page).trim(), fragment.trim());
    }

    #[tokio::test]
    async fn the_poll_fragment_never_calls_an_unread_queue_empty() {
        let down = state_with_clients(&[None, None]).await;
        let fragment = downloads_queue(State(down)).await.0;
        assert!(fragment.contains("download clients"), "{fragment}");
        assert!(!fragment.contains("No active downloads."), "{fragment}");

        let idle = state_with_clients(&[]).await;
        let fragment = downloads_queue(State(idle)).await.0;
        assert!(
            fragment.contains("No download client is configured"),
            "{fragment}"
        );
        assert!(!fragment.contains("No active downloads."), "{fragment}");
    }

    // Exhaustive match: a new variant doesn't compile until it has a
    // label and a badge class here.
    fn all_variants_with_expected() -> Vec<(DownloadItemState, &'static str, &'static str, bool)> {
        // (variant, expected_label, expected_badge_class, expected_is_paused)
        use DownloadItemState::*;
        fn _exhaustive(v: DownloadItemState) {
            match v {
                Downloading | DownloadingStalled | DownloadingQueued | CheckingDownload => {}
                Seeding | SeedingStalled | SeedingQueued | CheckingSeed => {}
                Paused | PausedComplete => {}
                Warning | NotFetched | Errored => {}
            }
        }
        vec![
            (Downloading, "Downloading", "log-badge-debug", false),
            (DownloadingStalled, "Stalled", "log-badge-warn", false),
            (DownloadingQueued, "Queued", "log-badge-warn", false),
            (CheckingDownload, "Checking", "", false),
            (Seeding, "Seeding", "log-badge-info", false),
            (SeedingStalled, "Seeding", "log-badge-info", false),
            (SeedingQueued, "Queued", "log-badge-warn", false),
            (CheckingSeed, "Checking", "", false),
            (Paused, "Paused", "log-badge-warn", true),
            (PausedComplete, "Paused", "log-badge-info", true),
            (Warning, "Warning", "log-badge-warn", false),
            (NotFetched, "Error", "log-badge-error", false),
            (Errored, "Error", "log-badge-error", false),
        ]
    }

    #[test]
    fn state_label_covers_every_variant() {
        for (v, label, _, _) in all_variants_with_expected() {
            assert_eq!(state_label(v), label, "label mismatch for {v:?}");
        }
    }

    #[test]
    fn state_badge_class_covers_every_variant() {
        for (v, _, badge, _) in all_variants_with_expected() {
            assert_eq!(state_badge_class(v), badge, "badge mismatch for {v:?}");
        }
    }

    // ── format_size ───────────────────────────────────────────────────

    #[test]
    fn format_size_zero_or_negative_renders_zero_bytes() {
        // i64 lets a negative through; it reads "0 B", not an empty cell.
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(-1), "0 B");
    }

    #[test]
    fn format_size_under_1_kib_uses_b_with_no_decimals() {
        // Bytes have no decimal.
        assert_eq!(format_size(1), "1 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1023), "1023 B");
    }

    #[test]
    fn format_size_unit_boundaries_round_to_one_decimal() {
        // 1024 bytes is "1.0 KiB": the binary unit's name, decimal on.
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1024 * 1024), "1.0 MiB");
        assert_eq!(format_size(1024i64.pow(3)), "1.0 GiB");
        // The top unit: larger values stay in TiB.
        assert_eq!(format_size(1024i64.pow(4)), "1.0 TiB");
    }

    #[test]
    fn format_size_clamps_at_top_unit() {
        // Past TiB the unit stays TiB.
        let huge = 1024i64.pow(5);
        assert!(format_size(huge).ends_with(" TiB"), "{}", format_size(huge));
    }

    // ── format_speed ─────────────────────────────────────────────────

    #[test]
    fn format_speed_zero_renders_blank() {
        // No transfer: blank, not "0 B/s".
        assert_eq!(format_speed(0), "");
        assert_eq!(format_speed(-1), "");
    }

    #[test]
    fn format_speed_appends_per_second_to_size() {
        assert_eq!(format_speed(1024), "1.0 KiB/s");
        assert_eq!(format_speed(2 * 1024 * 1024), "2.0 MiB/s");
    }

    // ── format_eta ───────────────────────────────────────────────────

    #[test]
    fn format_eta_zero_or_sentinel_renders_blank() {
        assert_eq!(format_eta(0), "");
        assert_eq!(format_eta(-1), "");
        // qBittorrent's "no estimate" (100 days): blank.
        assert_eq!(format_eta(8_640_000), "");
        assert_eq!(format_eta(9_999_999), "");
    }

    #[test]
    fn format_eta_seconds_only_under_one_minute() {
        assert_eq!(format_eta(45), "45s");
        assert_eq!(format_eta(1), "1s");
    }

    #[test]
    fn format_eta_minutes_and_seconds_under_one_hour() {
        assert_eq!(format_eta(60), "1m 0s");
        assert_eq!(format_eta(125), "2m 5s");
    }

    #[test]
    fn format_eta_hours_and_minutes_at_or_above_one_hour() {
        // Seconds drop out once there are hours.
        assert_eq!(format_eta(3600), "1h 0m");
        assert_eq!(format_eta(3661), "1h 1m");
        assert_eq!(format_eta(7320), "2h 2m");
    }

    // ── normalize_tab ────────────────────────────────────────────────

    #[test]
    fn normalize_tab_known_tabs_pass_through() {
        assert_eq!(normalize_tab(Some("history".into())), "history");
        assert_eq!(normalize_tab(Some("blocklist".into())), "blocklist");
    }

    #[test]
    fn normalize_tab_unknown_or_missing_defaults_to_queue() {
        // No tab is the queue.
        assert_eq!(normalize_tab(None), "queue");
        assert_eq!(normalize_tab(Some("garbage".into())), "queue");
        assert_eq!(normalize_tab(Some("".into())), "queue");
    }

    #[test]
    fn torrent_view_is_paused_flag_matches_enum() {
        // Must come from `state_kind`: Transmission (numeric states) and
        // rTorrent (computed strings) have no "paused" prefix to read.
        for (v, _, _, expected_paused) in all_variants_with_expected() {
            let item = crate::services::download_client::DownloadItem {
                hash: "a".repeat(40),
                name: "Release".to_string(),
                size: 0,
                progress: 0.0,
                dlspeed: 0,
                state: String::new(),
                category: String::new(),
                eta: 0,
                save_path: String::new(),
                content_path: String::new(),
                state_kind: v,
                seeding_done: false,
            };
            let view = torrent_to_view(&item, 0);
            assert_eq!(view.is_paused, expected_paused, "is_paused for {v:?}");
        }
    }

    /// The same torrent in two clients (`QueueClient` lists one hash
    /// whatever its name). Each queue row names the client that listed
    /// it, since that is where the page sends Pause, Resume and Remove
    /// with "Also delete downloaded files".
    #[tokio::test]
    async fn one_hash_in_two_clients_each_row_names_its_own_client() {
        let state = state_with_clients(&[
            Some("[G] Show - 01 (in client one).mkv"),
            Some("[G] Show - 01 (in client two).mkv"),
        ])
        .await;
        let html = queue_page(&state).await;
        let client_of_row = |name: &str| -> String {
            let row = html
                .split("<tr ")
                .find(|row| row.contains(name))
                .unwrap_or_else(|| panic!("no row for {name}: {html}"));
            let at = row.find("data-client=\"").expect("the row names a client") + 13;
            row[at..].split('"').next().unwrap().to_string()
        };
        assert_eq!(client_of_row("(in client one)"), "1");
        assert_eq!(
            client_of_row("(in client two)"),
            "2",
            "client two's row carries client one's id, so its Remove deletes client one's copy"
        );
    }

    async fn activity_page(state: &AppState, address: &str) -> String {
        let query = Query::try_from_uri(&address.parse().unwrap()).unwrap();
        downloads_page(State(state.clone()), query).await.0
    }

    /// The RSS tab shows a page of decisions, newest first, and a way to
    /// the older ones only when there are any.
    #[tokio::test]
    async fn the_rss_tab_goes_through_the_decisions_a_page_at_a_time() {
        let state = build_test_app_state(in_memory_pool().await, None);
        let add = async |n: usize| {
            let decision = rss::DecisionRecord {
                item_key: &format!("item-{n}"),
                title: &format!("Release {n}."),
                link: "",
                series_id: None,
                series_title: "",
                group_name: "",
                is_batch: false,
                decision: "skipped",
                reason: "",
                source: "",
                source_id: None,
            };
            rss::record_decision(&state.db, decision).await.unwrap();
        };
        for n in 1..=RSS_PAGE_SIZE {
            add(n).await;
        }
        let page = activity_page(&state, "/downloads?tab=rss").await;
        assert_eq!(page.matches("data-state=").count(), RSS_PAGE_SIZE);
        assert!(!page.contains("before_id="), "a full page and no more");

        add(RSS_PAGE_SIZE + 1).await;
        let page = activity_page(&state, "/downloads?tab=rss").await;
        assert_eq!(page.matches("data-state=").count(), RSS_PAGE_SIZE);
        assert!(
            !page.contains(">Release 1.<"),
            "the oldest is over the page"
        );
        let (_, cursor) = page.split_once("/downloads?tab=rss&before_id=").unwrap();
        let (cursor, _) = cursor.split_once('"').unwrap();
        let older = format!("/downloads?tab=rss&before_id={cursor}");
        let page = activity_page(&state, &older).await;
        assert_eq!(page.matches("data-state=").count(), 1);
        assert!(page.contains(">Release 1.<"));
    }

    #[tokio::test]
    async fn the_rss_tab_says_when_the_sync_is_off() {
        let state = build_test_app_state(in_memory_pool().await, None);
        for on in [true, false] {
            let cfg = config::Config {
                rss_master_enabled: on,
                ..Default::default()
            };
            config::save_config(&state.db, &cfg).await.unwrap();
            let page = activity_page(&state, "/downloads?tab=rss").await;
            assert_eq!(page.contains("RSS sync is off."), !on);
        }
    }
}
