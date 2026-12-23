//! Grab handlers for a release picked from the interactive episode and
//! batch lists.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::Json,
};

use crate::AppState;
use crate::handlers::grab::outlive_request;
use crate::models::grabbed_torrents::{ChosenBy, UsenetPost};
use crate::models::log::LogCategory;
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};
use crate::services::grab_send::{About, Grab, NotBegun, Outcome};
use crate::services::source::{NyaaContext, SeriesContext, classify_release};
use crate::services::{auto_search, grab_narrowing, logger};

use super::super::reconcile::{resolve_error_status, resolve_series_context};

/// The answer for a release that was not sent.
pub(super) fn not_begun(why: NotBegun) -> (StatusCode, String) {
    match why {
        NotBegun::SeriesGone => (
            StatusCode::NOT_FOUND,
            "This series is no longer in the library.".to_string(),
        ),
        NotBegun::AnotherSeriesDownload => (
            StatusCode::CONFLICT,
            "This release is already downloading for another series.".to_string(),
        ),
    }
}

/// `Err` is the answer for a release the client took with no grab of the
/// series behind it: an OK always has one.
pub(super) fn grab_stands(outcome: &Outcome) -> Result<(), (StatusCode, String)> {
    match outcome {
        Outcome::Grabbed(_) | Outcome::Joined | Outcome::NoSeries => Ok(()),
        Outcome::AnotherSeriesDownload => Err(not_begun(NotBegun::AnotherSeriesDownload)),
        Outcome::NotSaved(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "This release is downloading, but Ryokan could not save the grab. Grab it again. ({e})"
            ),
        )),
    }
}

/// The URL a grab sends its client: the release's `.torrent` link when
/// the grab narrows the release to some of its files, since the file
/// carries its file list (a magnet waits on peers for it), else the URL
/// the page sent, which is the magnet first. Auto-search picks the same
/// way. Every other grab keeps the magnet, which works even when the
/// client cannot reach the download link.
fn grab_url(url: String, torrent: &str, narrows: bool) -> String {
    match torrent.trim() {
        t if narrows && !t.is_empty() => t.to_string(),
        _ => url,
    }
}

/// The list a release was picked from.
#[derive(Clone, Copy)]
enum Picked {
    Batch,
    Episode(i32),
}

#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/grab-batch",
    tag = "Library",
    summary = "Grab a specific batch release",
    description = "Send a specific batch torrent release (chosen from interactive batch search) to qBittorrent for download.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
    ),
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "Batch grabbed", body = serde_json::Value),
        (status = 400, description = "No URL provided or qBittorrent not configured"),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn grab_batch_result(
    State(state): State<AppState>,
    Path(request_id): Path<i64>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    outlive_request(send_pick(state, request_id, Picked::Batch, body)).await
}

/// Grab a specific release chosen from the interactive search.
#[utoipa::path(
    post,
    path = "/api/series/{anilist_id}/grab/{episode_number}",
    tag = "Library",
    summary = "Grab a specific release",
    description = "Send a specific torrent release (chosen from interactive search) to qBittorrent for download.",
    params(
        ("anilist_id" = i64, Path, description = "AniList ID or internal series ID"),
        ("episode_number" = i32, Path, description = "Episode number"),
    ),
    request_body = serde_json::Value,
    responses(
        (status = 200, description = "Release grabbed", body = serde_json::Value),
        (status = 400, description = "No URL provided or qBittorrent not configured"),
        (status = 502, description = "Metadata fetch failed"),
    ),
)]
pub async fn grab_interactive_result(
    State(state): State<AppState>,
    Path((request_id, episode_number)): Path<(i64, i32)>,
    Json(body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let picked = Picked::Episode(episode_number);
    outlive_request(send_pick(state, request_id, picked, body)).await
}

async fn send_pick(
    state: AppState,
    request_id: i64,
    picked: Picked,
    body: serde_json::Value,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let bad_request = |why: &str| (StatusCode::BAD_REQUEST, why.to_string());
    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let series_id = tracked_row.as_ref().map(|s| s.id);
    let text = |key: &str| body[key].as_str().unwrap_or("").to_string();
    let title = text("title");
    let group = text("group");
    let url = text("url");
    let info_hash = match body["info_hash"].as_str().unwrap_or("").trim() {
        "" => String::new(),
        raw => crate::services::download_client::normalize_info_hash(raw)
            .ok_or_else(|| bad_request("info_hash must be a 40- or 64-character hex info-hash"))?,
    };
    // `None` for a Nyaa result: routes to the Nyaa card's client.
    let indexer_id: Option<i64> = body["indexer_id"].as_i64();
    // `None` for a torrent.
    let usenet_post: Option<UsenetPost> = serde_json::from_value(body["usenet"].clone()).ok();
    // Absent or malformed, the grab still proceeds.
    let match_provenance: Option<auto_search::MatchProvenance> =
        serde_json::from_value(body["match_provenance"].clone()).ok();
    if url.is_empty() {
        return Err(bad_request("No URL provided"));
    }

    let (client, client_id) = state
        .client_for_pick(&info_hash, indexer_id)
        .await
        .map_err(|why| (StatusCode::BAD_REQUEST, why))?;

    let is_batch = matches!(picked, Picked::Batch);
    let classification = classify_release(
        &state.db,
        &title,
        Some(&text("resolution")),
        // With no page address its description is not read.
        Some(NyaaContext {
            info_hash: &info_hash,
            view_url: "",
            is_batch,
        }),
        Some(SeriesContext {
            status: &detail.status,
            season_year: detail.season_year,
            end_year: detail.end_year,
        }),
    )
    .await;
    // The tag rows are written at grab time: with post-processing off
    // nothing else would write them.
    let episodes = match (series_id, picked) {
        (None, _) => Vec::new(),
        // A pack whose title names no episodes (`data-unnumbered`; it
        // comes here only when the picker could not open) records none: a
        // lone movie file must not be filed as the series.
        (Some(sid), Picked::Batch) => grab_episode_list(
            &title,
            &GrabSeries::load(&state.db, sid)
                .await
                .with_episode_count(detail.episodes),
            GrabFor::Whole,
            !body["unnumbered"].as_bool().unwrap_or(false),
        ),
        // A title naming a short run around the clicked episode (`- 05-06`)
        // is one file holding all of them, and the grab covers the run.
        (Some(sid), Picked::Episode(number)) => grab_episode_list(
            &title,
            &GrabSeries::load(&state.db, sid).await,
            GrabFor::Episode(number),
            false,
        ),
    };

    // A megapack gives a multi-part entry ("Kizumonogatari II") or a
    // subtitled season ("Stardust Crusaders") only its own files. A
    // franchise root (JoJo S1) has no such name and takes the whole pack,
    // whose other files then go to their own series.
    let narrows = grab_narrowing::narrows_to_series(&*client, &info_hash, &detail);
    let url = grab_url(url, body["torrent"].as_str().unwrap_or(""), narrows);
    let grab = Grab {
        client: &client,
        client_id,
        series_id,
        title: &title,
        info_hash: &info_hash,
        url: &url,
        is_batch,
        indexer_id,
        usenet_post: usenet_post.as_ref(),
        chosen_by: ChosenBy::Person,
        chosen_under: None,
    };
    let sent = grab
        .begin(&state.db)
        .await
        .map_err(not_begun)?
        .send(&state.db, narrows.then_some(&detail))
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    let recorded = sent.record(&state.db, &episodes).await;

    let (message, target) = match picked {
        Picked::Batch => (
            format!("Grabbed batch (interactive): {title}"),
            String::new(),
        ),
        Picked::Episode(number) => (
            format!("Interactive grab: {title}"),
            format!("episode={number}, "),
        ),
    };
    logger::info(
        &state.db,
        LogCategory::Grab,
        &message,
        &format!(
            "{target}group={group}, tier={}{}{}",
            classification.label(),
            recorded.added.log_suffix(),
            auto_search::MatchProvenance::log_suffix(match_provenance.as_ref())
        ),
    )
    .await;
    grab_stands(&recorded.outcome)?;
    recorded
        .finish(
            &state,
            About {
                classification: &classification,
                group: &group,
                size_bytes: body["size_bytes"].as_i64().unwrap_or(0),
                // The person picked the row, not the score.
                score: None,
                match_provenance: match_provenance.as_ref(),
                source_name: None,
                detail: Some(&detail),
            },
        )
        .await;
    // The client the release was downloading in already, for the toast.
    let already_in = match recorded.outcome {
        Outcome::Joined => state.client_name(client_id).await,
        _ => None,
    };

    Ok(Json(serde_json::json!({
        "ok": true,
        "title": title,
        "tier": classification.label(),
        "selective_files": recorded.added.kept(),
        "already_in": already_in,
    })))
}
