//! Grab handlers for interactive episode and batch search results. A
//! batch grab runs the same auto-expand as the auto-search batch path.

use axum::{
    extract::{Path, State},
    response::Json,
};

use crate::AppState;
use crate::models::episode_tags;
use crate::models::log::LogCategory;
use crate::services::anilist::AnimeDetail;
use crate::services::download_client::DownloadClient;
use crate::services::grab_commit::{GrabFor, GrabSeries, grab_episode_list};
use crate::services::{auto_expand::AutoExpandGrabContext, auto_search, logger};

use super::super::reconcile::{resolve_error_status, resolve_series_context};
use super::auto_search::auto_expand_library_from_pack;

/// Whether a release picked by hand is this series' own download
/// already, asked before the client is. `Err` (409) when it is another
/// series' download: the client is then asked for nothing.
///
/// It must come before the add: a selective add of a torrent already
/// there sets every file its pick leaves out to skip, narrowing the
/// other series' pack. The series' own download is added plainly, so
/// what the first grab chose stays wanted.
///
/// A row written ahead (`ahead.id()`) is this request's own: no other
/// grab holds the release.
async fn joins_own_download(
    db: &sqlx::SqlitePool,
    ahead: &crate::models::grabbed_torrents::AheadGrab,
    info_hash: &str,
    series_id: Option<i64>,
) -> Result<bool, (axum::http::StatusCode, String)> {
    if ahead.id().is_some() {
        return Ok(false);
    }
    match crate::models::grabbed_torrents::pending_series_for_hash(db, info_hash).await {
        None => Ok(false),
        Some(holder) if Some(holder) == series_id => Ok(true),
        Some(_) => Err((
            axum::http::StatusCode::CONFLICT,
            "This release is already downloading for another series.".to_string(),
        )),
    }
}

/// Whether a grab narrows its release to this series' files. Only for a
/// torrent client: SABnzbd takes an NZB whole, and a filtered add returns
/// no id, so the grab's row would never match its job.
pub(super) fn narrows_to_series(
    client: &dyn DownloadClient,
    info_hash: &str,
    detail: &AnimeDetail,
) -> bool {
    client.protocol() == "torrent"
        && !info_hash.is_empty()
        && auto_search::has_selective_discriminator(detail)
}

/// The URL a grab sends its client: the release's `.torrent` link when
/// the grab narrows the release to some of its files, since the file
/// carries its file list (a magnet waits on peers for it, and the
/// narrowing gives up after 10 s), else the URL the page sent, which is
/// the magnet first. Auto-search picks the same way. Every other grab
/// keeps the magnet, which works even when the client cannot reach the
/// download link.
fn grab_url(url: String, torrent: &str, narrows: bool) -> String {
    match torrent.trim() {
        t if narrows && !t.is_empty() => t.to_string(),
        _ => url,
    }
}

/// Grab a batch release chosen from interactive batch search. The episode
/// list comes from the release title ([`grab_episode_list`]), so the tag
/// rows are written at grab time rather than at import.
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
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let series_id = tracked_row.as_ref().map(|s| s.id);
    let url = body["url"].as_str().unwrap_or("").to_string();
    let title = body["title"].as_str().unwrap_or("").to_string();
    let group = body["group"].as_str().unwrap_or("").to_string();
    let resolution = body["resolution"].as_str().unwrap_or("").to_string();
    let info_hash = match body["info_hash"].as_str().unwrap_or("").trim() {
        "" => String::new(),
        raw => crate::services::download_client::normalize_info_hash(raw).ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "info_hash must be a 40- or 64-character hex info-hash".to_string(),
        ))?,
    };
    let size_bytes = body["size_bytes"].as_i64().unwrap_or(0);
    // A pack whose title names no episodes (`data-unnumbered`; it reaches
    // this endpoint only when the picker could not open). No episodes are
    // recorded: a lone movie file must not be filed as the series.
    let unnumbered = body["unnumbered"].as_bool().unwrap_or(false);
    // `None` for a Nyaa result: routes to the Nyaa card's client.
    let indexer_id: Option<i64> = body["indexer_id"].as_i64();

    if url.is_empty() {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "No URL provided".to_string(),
        ));
    }

    let resolved_client = if indexer_id.is_some() {
        state.client_for_indexer_with_id(indexer_id).await
    } else {
        let cfg = crate::models::config::get_config(&state.db)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        state
            .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
            .await
    };
    let (qbit, dispatch_client_id) = resolved_client.ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))?;

    // Narrow a megapack to the target when it has its own subtitle or part
    // number. A franchise root (JoJo S1) has none and falls through to
    // the auto-expand below, which routes each sibling's files.
    let wants_selective = narrows_to_series(&*qbit, &info_hash, &detail);
    let url = grab_url(url, body["torrent"].as_str().unwrap_or(""), wants_selective);
    // `effective_hash` (below) is the id stored on the grab row: the info
    // hash for a BT client, SABnzbd's `nzo_id` (the only id its queue and
    // history take). Without it a SAB grab is stored with an empty hash and
    // reconciled away as removed.
    // The row first, then the client (`AheadGrab`). Every way the client
    // call can fail ends in one place, where the row is taken back.
    let ahead = match series_id {
        Some(sid) => {
            crate::models::grabbed_torrents::AheadGrab::write(
                &state.db,
                crate::models::grabbed_torrents::GrabAhead {
                    hash: &info_hash,
                    torrent_name: &title,
                    series_id: sid,
                    is_batch: true,
                    download_client_id: Some(dispatch_client_id),
                    source_url: &url,
                    automatic: false,
                    indexer_id,
                },
            )
            .await
        }
        None => crate::models::grabbed_torrents::AheadGrab::none(&state.db),
    };
    // Removed since the list was opened: nothing could record the grab.
    if ahead.series_gone() {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            "This series is no longer in the library.".to_string(),
        ));
    }
    let wants_selective =
        wants_selective && !joins_own_download(&state.db, &ahead, &info_hash, series_id).await?;
    type Added = (Option<Vec<usize>>, String);
    let added: Result<Added, (axum::http::StatusCode, String)> = async {
        Ok(if wants_selective {
            let detail_clone = detail.clone();
            let mut pick =
                move |files: &[String]| auto_search::pick_wanted_file_indices(files, &detail_clone);
            match qbit
                .add_torrent_with_file_filter(&url, &info_hash, &mut pick)
                .await
            {
                // No id comes back from a filtered add; the info hash
                // stands (`narrows_to_series`: a torrent client's).
                Ok(crate::services::download_client::SelectiveOutcome::Filtered(kept)) => {
                    (Some(kept), info_hash.clone())
                }
                Ok(crate::services::download_client::SelectiveOutcome::FullDownload) => {
                    (None, info_hash.clone())
                }
                Err(e) => {
                    logger::warn(
                        &state.db,
                        LogCategory::Grab,
                        &format!(
                            "Selective batch download failed, falling back to full grab: {}",
                            title
                        ),
                        &e,
                    )
                    .await;
                    let (_, hash) = qbit
                        .add_torrent_returning_id(&url, &info_hash)
                        .await
                        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
                    (None, hash)
                }
            }
        } else {
            let (_, hash) = qbit
                .add_torrent_returning_id(&url, &info_hash)
                .await
                .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
            (None, hash)
        })
    }
    .await;
    let (selective_outcome, effective_hash) = match added {
        Ok(added) => added,
        Err(e) => {
            ahead.refused().await;
            return Err(e);
        }
    };

    // Classified as a batch: the finished-series BluRay rule reads it.
    let classification = crate::services::source::classify_release(
        &state.db,
        &title,
        Some(&resolution),
        Some(crate::services::source::NyaaContext {
            info_hash: &info_hash,
            view_url: "",
            is_batch: true,
        }),
        Some(crate::services::source::SeriesContext {
            status: &detail.status,
            season_year: detail.season_year,
            end_year: detail.end_year,
        }),
    )
    .await;

    let selective_suffix = match (&selective_outcome, wants_selective) {
        (Some(kept), _) => format!(", selective={}", kept.len()),
        (None, true) => ", selective=full(timeout)".to_string(),
        (None, false) => String::new(),
    };
    logger::info(
        &state.db,
        LogCategory::Grab,
        &format!("Grabbed batch (interactive): {}", title),
        &format!(
            "group={}, tier={}{}",
            group,
            classification.label(),
            selective_suffix
        ),
    )
    .await;

    if let Some(sid) = series_id {
        // Every covered episode gets its tag row at grab time; with
        // post-processing off nothing else would write them.
        let ep_nums = grab_episode_list(
            &title,
            &GrabSeries::load(&state.db, sid)
                .await
                .with_episode_count(detail.episodes),
            GrabFor::Whole,
            !unnumbered,
        );
        let grab_id = ahead
            .sent(&effective_hash, &title, sid, &ep_nums, true)
            .await
            .ok()
            .flatten();
        // No row of its own: the release is already downloading. For
        // this series its grab takes these episodes on; for another
        // series nothing stands behind an OK, and none is given.
        if grab_id.is_none()
            && crate::models::grabbed_torrents::join_pending_grab(
                &state.db,
                &effective_hash,
                sid,
                &ep_nums,
                true,
            )
            .await
            .is_none()
        {
            return Err((
                axum::http::StatusCode::CONFLICT,
                "This release is already downloading for another series.".to_string(),
            ));
        }
        // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
        if let Some(gid) = grab_id {
            let _ = crate::models::grabbed_torrents::set_source_url(&state.db, gid, &url).await;
        }
        if let Some(gid) = grab_id {
            let _ = crate::models::grabbed_torrents::set_download_client(
                &state.db,
                gid,
                Some(dispatch_client_id),
            )
            .await;
            // The source indexer's seed rules, as on every grab path.
            crate::services::download_client::stamp_seed_rules(
                &state.db,
                &*qbit,
                gid,
                &effective_hash,
                indexer_id,
            )
            .await;
            // The event carries one episode: the lowest of the range.
            let indexer =
                crate::services::notifications::resolve_indexer_name(&state, indexer_id).await;
            crate::services::notifications::emit_grabbed(
                &state,
                sid,
                ep_nums.first().copied().unwrap_or(0),
                &title,
                indexer,
                None,
                Some(qbit.sonarr_impl_name().to_string()),
            )
            .await;
        }
        for ep_num in &ep_nums {
            let _ = episode_tags::record_grab(
                &state.db,
                sid,
                *ep_num,
                &classification,
                &title,
                &group,
                size_bytes,
                true,
            )
            .await;
        }
        // Auto-expand to sibling series, but not after a selective add
        // narrowed the pack: the siblings' files are skipped and would
        // leave library rows with no files. A selective add that fell
        // back to the full pack still expands.
        let selective_narrowed = wants_selective && selective_outcome.is_some();
        if !selective_narrowed && let Some(grab_id) = grab_id {
            // Spawned: the metadata wait can take minutes.
            let db_task = state.db.clone();
            let qbit_task = qbit.clone();
            // The client's id, not `info_hash`, which is empty for SAB.
            let info_hash_task = effective_hash.clone();
            let detail_task = detail.clone();
            let title_task = title.clone();
            let ep_nums_task = ep_nums.clone();
            let grab_ctx_task = AutoExpandGrabContext {
                classification: classification.clone(),
                release_group: group.clone(),
                size_bytes,
            };
            tokio::spawn(async move {
                auto_expand_library_from_pack(
                    &db_task,
                    qbit_task,
                    &info_hash_task,
                    &detail_task,
                    sid,
                    &ep_nums_task,
                    grab_id,
                    &title_task,
                    &grab_ctx_task,
                )
                .await;
            });
        }
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "title": title,
        "tier": classification.label(),
        "selective_files": selective_outcome,
    })))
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
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let (tracked_row, _, detail) = resolve_series_context(&state.db, request_id)
        .await
        .map_err(|e| (resolve_error_status(&e), e))?;

    let series_id = tracked_row.as_ref().map(|s| s.id);
    let url = body["url"].as_str().unwrap_or("").to_string();
    let title = body["title"].as_str().unwrap_or("").to_string();
    let group = body["group"].as_str().unwrap_or("").to_string();
    let resolution = body["resolution"].as_str().unwrap_or("").to_string();
    let info_hash = match body["info_hash"].as_str().unwrap_or("").trim() {
        "" => String::new(),
        raw => crate::services::download_client::normalize_info_hash(raw).ok_or((
            axum::http::StatusCode::BAD_REQUEST,
            "info_hash must be a 40- or 64-character hex info-hash".to_string(),
        ))?,
    };
    let size_bytes = body["size_bytes"].as_i64().unwrap_or(0);
    // `None` for a Nyaa result: routes to the Nyaa card's client.
    let indexer_id: Option<i64> = body["indexer_id"].as_i64();
    // The match provenance the search stamped on the row, for the grab
    // history and the log. Absent or malformed, the grab still proceeds.
    let match_provenance: Option<auto_search::MatchProvenance> =
        serde_json::from_value(body["match_provenance"].clone()).ok();

    if url.is_empty() {
        return Err((
            axum::http::StatusCode::BAD_REQUEST,
            "No URL provided".to_string(),
        ));
    }

    let resolved_client = if indexer_id.is_some() {
        state.client_for_indexer_with_id(indexer_id).await
    } else {
        let cfg = crate::models::config::get_config(&state.db)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        state
            .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
            .await
    };
    let (qbit, dispatch_client_id) = resolved_client.ok_or((
        axum::http::StatusCode::BAD_REQUEST,
        "Download client not configured".to_string(),
    ))?;

    // A multi-part entry ("Kizumonogatari II") or a subtitled season
    // ("Stardust Crusaders") takes only its files from a megapack. A
    // single-episode grab never auto-expands.
    let wants_selective = narrows_to_series(&*qbit, &info_hash, &detail);
    let url = grab_url(url, body["torrent"].as_str().unwrap_or(""), wants_selective);
    // The row first, then the client (`AheadGrab`), as in
    // `grab_batch_result`.
    let ahead = match series_id {
        Some(sid) => {
            crate::models::grabbed_torrents::AheadGrab::write(
                &state.db,
                crate::models::grabbed_torrents::GrabAhead {
                    hash: &info_hash,
                    torrent_name: &title,
                    series_id: sid,
                    is_batch: false,
                    download_client_id: Some(dispatch_client_id),
                    source_url: &url,
                    automatic: false,
                    indexer_id,
                },
            )
            .await
        }
        None => crate::models::grabbed_torrents::AheadGrab::none(&state.db),
    };
    // Removed since the list was opened: nothing could record the grab.
    if ahead.series_gone() {
        return Err((
            axum::http::StatusCode::NOT_FOUND,
            "This series is no longer in the library.".to_string(),
        ));
    }
    let wants_selective =
        wants_selective && !joins_own_download(&state.db, &ahead, &info_hash, series_id).await?;
    type Added = (Option<Vec<usize>>, String);
    let added: Result<Added, (axum::http::StatusCode, String)> = async {
        Ok(if wants_selective {
            let detail_clone = detail.clone();
            let mut pick =
                move |files: &[String]| auto_search::pick_wanted_file_indices(files, &detail_clone);
            match qbit
                .add_torrent_with_file_filter(&url, &info_hash, &mut pick)
                .await
            {
                Ok(crate::services::download_client::SelectiveOutcome::Filtered(kept)) => {
                    (Some(kept), info_hash.clone())
                }
                Ok(crate::services::download_client::SelectiveOutcome::FullDownload) => {
                    (None, info_hash.clone())
                }
                Err(e) => {
                    logger::warn(
                        &state.db,
                        LogCategory::Grab,
                        &format!(
                            "Selective download failed, falling back to full grab: {}",
                            title
                        ),
                        &e,
                    )
                    .await;
                    let (_, hash) = qbit
                        .add_torrent_returning_id(&url, &info_hash)
                        .await
                        .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
                    (None, hash)
                }
            }
        } else {
            let (_, hash) = qbit
                .add_torrent_returning_id(&url, &info_hash)
                .await
                .map_err(|e| (axum::http::StatusCode::BAD_GATEWAY, e))?;
            (None, hash)
        })
    }
    .await;
    let (selective_outcome, effective_hash) = match added {
        Ok(added) => added,
        Err(e) => {
            ahead.refused().await;
            return Err(e);
        }
    };

    // No Nyaa view URL comes with the request, so the description layer
    // is skipped; the series layer runs for a library series.
    let series_ctx = tracked_row
        .as_ref()
        .map(|s| crate::services::source::SeriesContext {
            status: &s.status,
            season_year: s.season_year,
            end_year: s.end_year,
        });
    let classification = crate::services::source::classify_release(
        &state.db,
        &title,
        Some(&resolution),
        None,
        series_ctx,
    )
    .await;
    let selective_suffix = match (&selective_outcome, wants_selective) {
        (Some(kept), _) => format!(", selective={}", kept.len()),
        (None, true) => ", selective=full(timeout)".to_string(),
        (None, false) => String::new(),
    };
    logger::info(
        &state.db,
        LogCategory::Grab,
        &format!("Interactive grab: {}", title),
        &format!(
            "episode={}, group={}, tier={}{}{}",
            episode_number,
            group,
            classification.label(),
            selective_suffix,
            auto_search::MatchProvenance::log_suffix(match_provenance.as_ref())
        ),
    )
    .await;

    if let Some(sid) = series_id {
        // Not a batch, but a title naming a short run around the clicked
        // episode (`- 05-06`) is one file holding all of them: the grab
        // covers the run. The import writes the final rows from the file.
        let held = grab_episode_list(
            &title,
            &GrabSeries::load(&state.db, sid).await,
            GrabFor::Episode(episode_number),
            false,
        );
        let grab_id = ahead
            .sent(&effective_hash, &title, sid, &held, false)
            .await
            .ok()
            .flatten();
        // As in `grab_batch_result`: an OK has a grab behind it.
        if grab_id.is_none()
            && crate::models::grabbed_torrents::join_pending_grab(
                &state.db,
                &effective_hash,
                sid,
                &held,
                true,
            )
            .await
            .is_none()
        {
            return Err((
                axum::http::StatusCode::CONFLICT,
                "This release is already downloading for another series.".to_string(),
            ));
        }
        // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
        if let Some(gid) = grab_id {
            let _ = crate::models::grabbed_torrents::set_source_url(&state.db, gid, &url).await;
        }
        if let Some(gid) = grab_id {
            let _ = crate::models::grabbed_torrents::set_download_client(
                &state.db,
                gid,
                Some(dispatch_client_id),
            )
            .await;
            // The source indexer's seed rules, as on every grab path.
            crate::services::download_client::stamp_seed_rules(
                &state.db,
                &*qbit,
                gid,
                &effective_hash,
                indexer_id,
            )
            .await;
            // No score: the person picked the row, not the score.
            let indexer =
                crate::services::notifications::resolve_indexer_name(&state, indexer_id).await;
            crate::services::notifications::emit_grabbed(
                &state,
                sid,
                episode_number,
                &title,
                indexer,
                None,
                Some(qbit.sonarr_impl_name().to_string()),
            )
            .await;
        }
        for ep in &held {
            let _ = episode_tags::record_grab_with_match(
                &state.db,
                sid,
                *ep,
                &classification,
                &title,
                &group,
                size_bytes,
                false,
                match_provenance.as_ref(),
            )
            .await;
        }
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "selective_files": selective_outcome,
    })))
}
