//! `POST /api/webhook/autobrr`: autobrr's Webhook action pushes a release
//! from an IRC announce that passed its filters. Ryokan checks the API
//! key, matches the indexer row (seed rules, client pin), dedups against
//! `grabbed_torrents`, matches the title to a tracked series, judges it
//! as the RSS sync judges a feed item ([`crate::services::rss::judge_push`])
//! and sends it to the download client.
//!
//! Wire shape:
//! ```json
//! {
//!   "torrent_name": "[Group] Show - 01 [BD 1080p]",
//!   "info_hash": "ec039a525a6feac4b15889323f4f443de381e7cc",
//!   "magnet_uri": "magnet:?xt=urn:btih:...",
//!   "torrent_url": "https://tracker.example/torrent/123",
//!   "indexer": "AnimeBytes",
//!   "filter": "Anime - 1080p",
//!   "size_bytes": 1234567890
//! }
//! ```
//!
//! Required: `torrent_name`, `magnet_uri` or `torrent_url`, and
//! `indexer`. The rest is optional. The body template for autobrr is
//! shown on Settings → Indexers. `filter` is logged, not acted on.
//!
//! Authentication:
//! `X-Api-Key` header or `?apikey=` query param (autobrr's Webhook action
//! sends no headers of its own, so the address on the settings page holds
//! the key), compared in constant time with `config.autobrr_api_key`.
//! Missing or wrong: 401. No key configured: 503 ("autobrr webhook is
//! disabled").

use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::AppState;
use crate::handlers::auth::sanitize_for_log_capped;
use crate::models::log::LogCategory;
use crate::models::{config, grabbed_torrents};
use crate::services::download_client::{self, AddOutcome};
use crate::services::{grab_narrowing, logger, rss};

/// The JSON body autobrr POSTs (see the module docs). Fields default, so
/// a hand-edited template that leaves one out still parses.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct AutobrrPayload {
    pub torrent_name: String,
    #[serde(default)]
    pub info_hash: String,
    #[serde(default)]
    pub magnet_uri: String,
    #[serde(default)]
    pub torrent_url: String,
    pub indexer: String,
    #[serde(default)]
    pub filter: String,
    #[serde(default)]
    pub size_bytes: u64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AutobrrResponse {
    pub status: &'static str,
    pub message: String,
}

/// Held from a push's last look at what is downloading until its grab
/// has a row, so of two releases of one episode pushed together the
/// second sees the first's row.
static PUSH_GRAB_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
    std::sync::LazyLock::new(Default::default);

fn ok(message: impl Into<String>) -> (StatusCode, Json<AutobrrResponse>) {
    (
        StatusCode::OK,
        Json(AutobrrResponse {
            status: "ok",
            message: message.into(),
        }),
    )
}

fn skipped(message: impl Into<String>) -> (StatusCode, Json<AutobrrResponse>) {
    // 200: autobrr retries any non-2xx, and a decision not to grab is
    // not a failure.
    (
        StatusCode::OK,
        Json(AutobrrResponse {
            status: "skipped",
            message: message.into(),
        }),
    )
}

fn err_json(code: StatusCode, message: impl Into<String>) -> (StatusCode, Json<AutobrrResponse>) {
    (
        code,
        Json(AutobrrResponse {
            status: "error",
            message: message.into(),
        }),
    )
}

/// autobrr's identifier for Nyaa, which Ryokan has built in rather than
/// as an indexer row.
fn is_builtin_nyaa(indexer: &str) -> bool {
    let name = indexer.trim();
    name.eq_ignore_ascii_case("nyaa") || name.eq_ignore_ascii_case("nyaa.si")
}

/// A push whose indexer matches no Ryokan indexer and that can't be
/// shown to be a torrent. It may be a Usenet release, which only an
/// indexer row can route to a Usenet client, so it is skipped (200, so
/// autobrr doesn't retry) with a log line saying how to route it.
async fn skip_not_a_torrent(
    state: &AppState,
    safe_indexer: &str,
    safe_release: &str,
) -> (StatusCode, Json<AutobrrResponse>) {
    logger::warn(
        &state.db,
        LogCategory::Grab,
        &format!(
            "autobrr: skipping {safe_release}. '{safe_indexer}' matches no indexer in Ryokan and the push is not a torrent Ryokan could read. Give the Ryokan indexer the name autobrr uses ('{safe_indexer}') so its pushes go to that indexer's download client."
        ),
        safe_indexer,
    )
    .await;
    skipped("the indexer matches no indexer in Ryokan and the release is not a torrent")
}

/// Constant-time API-key check, as in the arr shims. `Err` is the
/// response to answer with.
async fn check_api_key(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    query: Option<&str>,
) -> Result<(), (StatusCode, Json<AutobrrResponse>)> {
    let cfg = match config::get_config(&state.db).await {
        Ok(Some(c)) => c,
        _ => {
            return Err(err_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "Ryokan config not yet available",
            ));
        }
    };
    let expected = cfg.autobrr_api_key.trim().to_string();
    // A placeholder from a restored sanitized backup is "no key".
    if expected.is_empty() || crate::services::sanitize::is_placeholder(&expected) {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "autobrr webhook is disabled — generate an API key in Settings → Indexers",
        ));
    }
    let provided = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            let q = query.unwrap_or("");
            q.split('&').find_map(|pair| {
                let (k, v) = pair.split_once('=')?;
                if k == "apikey" {
                    Some(urlencoding::decode(v).ok()?.into_owned())
                } else {
                    None
                }
            })
        });
    let valid = match &provided {
        Some(k) => bool::from(k.as_bytes().ct_eq(expected.as_bytes())),
        None => false,
    };
    if valid {
        Ok(())
    } else {
        Err(err_json(
            StatusCode::UNAUTHORIZED,
            "Invalid or missing API key",
        ))
    }
}

#[utoipa::path(
    post,
    path = "/api/webhook/autobrr",
    tag = "Webhook",
    summary = "autobrr push webhook",
    description = "Receives a release push from autobrr's Webhook action and dispatches it to the active download client. API key required via X-Api-Key header or ?apikey= query param. The release has to name a tracked series, and is then judged as an RSS item is: the series' group filter, the audio preference, monitoring, the file already on disk and what is already downloading. A release that is not taken is skipped (200 with status=skipped) so autobrr doesn't retry. Per-indexer seed rules from the matching `indexers` row apply automatically. A push whose indexer matches no configured indexer goes to the default torrent client when it is a torrent and is skipped otherwise.",
    request_body = AutobrrPayload,
    responses(
        (status = 200, description = "Push handled (grabbed, deduped, or skipped)", body = AutobrrResponse),
        (status = 401, description = "Missing or invalid API key", body = AutobrrResponse),
        (status = 503, description = "Webhook disabled (no API key configured)", body = AutobrrResponse),
        (status = 400, description = "Malformed payload (missing required fields)", body = AutobrrResponse),
    ),
)]
pub async fn webhook_autobrr(
    State(state): State<AppState>,
    req: axum::extract::Request,
) -> impl IntoResponse {
    let (parts, body) = req.into_parts();
    if let Err(resp) = check_api_key(&state, &parts.headers, parts.uri.query().or(Some(""))).await {
        return resp;
    }
    let bytes = match axum::body::to_bytes(body, 64 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return err_json(StatusCode::BAD_REQUEST, "body too large or unreadable");
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(payload) => take_push(&state, payload).await,
        Err(e) => err_json(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}")),
    }
}

/// Judge a pushed release and grab it. The Sonarr shim's `/release/push`
/// takes its releases here too.
pub(crate) async fn take_push(
    state: &AppState,
    payload: AutobrrPayload,
) -> (StatusCode, Json<AutobrrResponse>) {
    if payload.torrent_name.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "torrent_name is required");
    }
    if payload.torrent_name.len() > crate::services::media::MAX_RELEASE_TITLE_BYTES {
        return err_json(StatusCode::BAD_REQUEST, "torrent_name is too long");
    }
    if payload.indexer.trim().is_empty() {
        return err_json(StatusCode::BAD_REQUEST, "indexer is required");
    }
    let download_url = if !payload.magnet_uri.trim().is_empty() {
        payload.magnet_uri.trim().to_string()
    } else if !payload.torrent_url.trim().is_empty() {
        payload.torrent_url.trim().to_string()
    } else {
        return err_json(
            StatusCode::BAD_REQUEST,
            "either magnet_uri or torrent_url is required",
        );
    };
    // An empty hash is allowed (autobrr can't always know it); anything
    // else has to be a real one. See `download_client::normalize_info_hash`.
    let mut info_hash_lc = match payload.info_hash.trim() {
        "" => crate::services::torrent_file::magnet_info_hash(&download_url).unwrap_or_default(),
        raw => match crate::services::download_client::normalize_info_hash(raw) {
            Some(hash) => hash,
            None => {
                return err_json(
                    StatusCode::BAD_REQUEST,
                    "info_hash must be a 40- or 64-character hex info-hash",
                );
            }
        },
    };

    // Dedup by hash, as RSS does: a push can race torznab polling or a
    // grab made by hand. The blocklist is asked first so a hash that is
    // both blocklisted and known is logged as blocklisted.
    let safe_release = sanitize_for_log_capped(&payload.torrent_name, 256);
    if !info_hash_lc.is_empty()
        && grabbed_torrents::is_blocklisted(&state.db, &info_hash_lc)
            .await
            .unwrap_or(false)
    {
        logger::info(
            &state.db,
            LogCategory::Grab,
            &format!("autobrr: skipping {safe_release} — hash is blocklisted"),
            &info_hash_lc,
        )
        .await;
        return skipped("hash is blocklisted");
    }

    // A SAB grab's row holds its `nzo_id`, not this hash, so this misses
    // for a release already grabbed through SAB. SAB's own duplicate
    // check (`AlreadyPresent`) catches it instead.
    if !info_hash_lc.is_empty() && grabbed_torrents::is_known_hash(&state.db, &info_hash_lc).await {
        logger::info(
            &state.db,
            LogCategory::Grab,
            &format!("autobrr: skipping {safe_release} — hash already in grabbed_torrents"),
            &info_hash_lc,
        )
        .await;
        return skipped("duplicate hash already grabbed");
    }

    // Match the indexer by name (case-insensitive, from the cache) so its
    // seed rules and client pin apply. autobrr sends its own identifier
    // ("nyaa", "animebytes") while a Ryokan indexer is named by the user
    // ("Prowlarr Nyaa"), so a push often matches nothing. It is grabbed
    // anyway, as Sonarr's push API takes any release: "nyaa" follows the
    // built-in Nyaa's client, anything else goes to the torrent default
    // with no seed rules once it is known to be a torrent (a hash, a
    // magnet, or a body that reads as a .torrent). With no indexer row
    // there is no protocol, and a Usenet push's `torrent_url` is an NZB
    // the torrent client would never download.
    let indexer_id = {
        let snapshot = state.indexers.read().await.clone();
        snapshot
            .iter()
            .find(|i| i.name().trim().eq_ignore_ascii_case(payload.indexer.trim()))
            .map(|i| i.id())
    };
    let safe_indexer = sanitize_for_log_capped(&payload.indexer, 256);
    let as_builtin_nyaa = indexer_id.is_none() && is_builtin_nyaa(&payload.indexer);
    let unmatched = indexer_id.is_none() && !as_builtin_nyaa;
    let magnet = download_url.starts_with("magnet:");

    // A settings read that fails is answered with a 503 (autobrr retries)
    // rather than read as the defaults, which would grab a release the
    // user's own settings refuse.
    let cfg = match config::get_config(&state.db).await {
        Ok(cfg) => cfg.unwrap_or_default(),
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::Grab,
                "autobrr: could not read settings; push not handled",
                &e.to_string(),
            )
            .await;
            return err_json(StatusCode::SERVICE_UNAVAILABLE, "could not read settings");
        }
    };
    // Judge it as the RSS sync judges a feed item (`rss::judge_push`):
    // the title must name a tracked series, then the release filter
    // (group and audio), monitoring, the file on disk (only an upgrade
    // replaces it) and what is already downloading. All before any client
    // is asked, and with no .torrent fetched but a pack's whose name
    // doesn't say what it holds: autobrr's filters can't know what the
    // library holds. A refusal is logged and skipped.
    let judged = match rss::judge_push(
        state,
        &cfg,
        &payload.torrent_name,
        &info_hash_lc,
        payload.torrent_url.trim(),
        indexer_id,
    )
    .await
    {
        Ok(judged) => judged,
        Err(reason) => {
            logger::info(
                &state.db,
                LogCategory::Grab,
                &format!(
                    "autobrr: skipping {safe_release}: {}",
                    sanitize_for_log_capped(&reason, 256)
                ),
                &safe_indexer,
            )
            .await;
            return skipped(reason);
        }
    };
    let series = judged.series;
    let ep_nums = judged.episodes;
    let grabs_seen = judged.grabs_seen;
    // A pack by its title or by the episodes it names. A season pack that
    // names no episodes must still count, or its files are never routed
    // to sibling series at import.
    let is_batch = judged.is_batch || ep_nums.len() > 1;

    // The matched indexer's client, else the Nyaa client for a built-in
    // Nyaa push, else the torrent default.
    let resolved = if as_builtin_nyaa {
        state
            .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
            .await
    } else {
        state.client_for_indexer_with_id(indexer_id).await
    };
    let (client, dispatch_client_id) = match resolved {
        Ok(route) => route,
        // Unmatched, hashless and no torrent client: most likely a Usenet
        // push on a Usenet-only install, which a 503 would retry forever.
        Err(_) if unmatched && info_hash_lc.is_empty() && !magnet => {
            return skip_not_a_torrent(state, &safe_indexer, &safe_release).await;
        }
        Err(why) => {
            logger::error(
                &state.db,
                LogCategory::Grab,
                &format!("autobrr: cannot dispatch push: {why}"),
                &safe_release,
            )
            .await;
            return err_json(StatusCode::SERVICE_UNAVAILABLE, &why);
        }
    };
    // No hash in the push or the magnet: read it from the .torrent, so
    // post-processing finds the grab by hash (a single-file torrent named
    // after its file never matches by name). Torrent clients only:
    // fetching an NZB can count against an indexer's daily grab limit.
    // An unmatched push always lands here, and the fetch is what tells it
    // from a Usenet one: a body that isn't a .torrent is skipped.
    let derived_hash = info_hash_lc.is_empty() && client.protocol() == "torrent";
    if derived_hash {
        use crate::services::torrent_file::{ReleaseLink, read_release_link};
        match read_release_link(payload.torrent_url.trim()).await {
            ReleaseLink::Torrent(hash) => info_hash_lc = hash,
            _ if unmatched && !magnet => {
                return skip_not_a_torrent(state, &safe_indexer, &safe_release).await;
            }
            // Not a torrent: not sent, as in the RSS sync (the client
            // would answer Ok and add nothing). With a magnet the link
            // doesn't matter.
            link @ (ReleaseLink::NoRelease | ReleaseLink::Nzb) if !magnet => {
                let why = if link == ReleaseLink::Nzb {
                    "the link is an NZB, and its download client takes torrents"
                } else {
                    "the link is a web page, not a torrent"
                };
                logger::warn(
                    &state.db,
                    LogCategory::Grab,
                    &format!("autobrr: skipping {safe_release}: {why}"),
                    &safe_indexer,
                )
                .await;
                return skipped(why);
            }
            _ => {
                logger::warn(
                    &state.db,
                    LogCategory::Grab,
                    &format!(
                        "autobrr: no info_hash for {safe_release} and the .torrent couldn't be read; Ryokan will look for it in the client by name"
                    ),
                    "add info_hash to the autobrr webhook template",
                )
                .await;
            }
        }
    }
    // A push says little of its post: no guid, no date.
    let usenet_post = (client.protocol() == "usenet").then(|| grabbed_torrents::UsenetPost {
        indexer_id,
        size_bytes: i64::try_from(payload.size_bytes).unwrap_or(0),
        ..Default::default()
    });
    // The blocklist as the RSS sync reads it, once the series and final
    // hash are known: the hash (a misgrab blocks it only for its own
    // series), or the release's title for this series, so the same
    // release under another hash or none is refused too.
    if grabbed_torrents::is_blocklisted_release(
        &state.db,
        series.id,
        &info_hash_lc,
        &payload.torrent_name,
        usenet_post.as_ref(),
    )
    .await
    {
        logger::info(
            &state.db,
            LogCategory::Grab,
            &format!("autobrr: skipping {safe_release}: release is blocklisted"),
            &info_hash_lc,
        )
        .await;
        return skipped("release is blocklisted");
    }
    if derived_hash
        && !info_hash_lc.is_empty()
        && grabbed_torrents::is_known_hash(&state.db, &info_hash_lc).await
    {
        return skipped("duplicate hash already grabbed");
    }
    // What is downloading was read when the push was judged, before the
    // client was resolved and the .torrent fetched. Look again, as the
    // sweep does right before it sends (`GrabsSeen::taken_since`), with
    // the next push kept out until this one's grab has a row.
    let mut last_look = Some(PUSH_GRAB_LOCK.lock().await);
    if let Some(other) = grabs_seen.taken_since(&state.db, series.id, &ep_nums).await {
        logger::info(
            &state.db,
            LogCategory::Grab,
            &format!("autobrr: skipping {safe_release}: grabbed since the push arrived"),
            &sanitize_for_log_capped(&other, 256),
        )
        .await;
        return skipped("another release of this episode was grabbed since the push arrived");
    }
    // A pack that holds other series' films or seasons brings only this
    // one's. The `.torrent` link carries the file list that takes; a
    // magnet waits on peers for it.
    let narrow_by = grab_narrowing::detail_to_narrow_by(
        &state.db,
        &*client,
        &info_hash_lc,
        series.id,
        is_batch,
    )
    .await;
    let download_url = match payload.torrent_url.trim() {
        link if narrow_by.is_some() && !link.is_empty() => link.to_string(),
        _ => download_url,
    };
    // The row first, then the client (`AheadGrab`): a process that dies
    // between the two leaves a grab that is found again.
    let ahead = grabbed_torrents::AheadGrab::write(
        &state.db,
        grabbed_torrents::GrabAhead {
            hash: &info_hash_lc,
            torrent_name: &payload.torrent_name,
            series_id: series.id,
            is_batch,
            download_client_id: Some(dispatch_client_id),
            source_url: &download_url,
            // Ryokan's own pick: the import replaces a file with it
            // only as an upgrade.
            automatic: true,
            indexer_id,
            usenet_post: usenet_post.as_ref(),
        },
    )
    .await;
    // Removed since the push was matched: nothing could record the grab.
    if ahead.series_gone() {
        return skipped("series is no longer in the library");
    }
    // The row written ahead is what the next push's look finds. With no
    // hash there is none until the client has answered, so the next
    // push waits for that.
    if ahead.id().is_some() {
        last_look = None;
    }
    let narrow_by = if grab_narrowing::is_downloading(&state.db, &ahead, &info_hash_lc).await {
        None
    } else {
        narrow_by
    };
    let added = match grab_narrowing::add(
        &state.db,
        &*client,
        &ahead,
        &download_url,
        &info_hash_lc,
        &payload.torrent_name,
        narrow_by.as_ref(),
    )
    .await
    {
        Ok(added) => added,
        Err(e) => {
            ahead.refused().await;
            logger::error(
                &state.db,
                LogCategory::Grab,
                &format!("autobrr: client add_torrent failed for '{safe_release}'"),
                &e,
            )
            .await;
            return err_json(StatusCode::BAD_GATEWAY, format!("client add failed: {e}"));
        }
    };

    let recorded = rss::recorded_episodes(
        &state.db,
        &series,
        &payload.torrent_name,
        &ep_nums,
        is_batch,
    )
    .await;
    // Record the grab under the client's own id (the hash for BT, SAB's
    // `nzo_id`). With no row the release is already in
    // the client, so nothing is unwound: the stamps below are skipped.
    let grab_id = ahead
        .sent(
            &added.hash,
            &payload.torrent_name,
            series.id,
            &recorded,
            is_batch,
        )
        .await
        .ok()
        .flatten();
    if let Some(detail) = &narrow_by {
        added
            .recorded(&state.db, &client, grab_id, &payload.torrent_name, detail)
            .await;
    }
    drop(last_look);
    // The tag and history rows every grab path writes. Without them the
    // episode reads as missing while it downloads, and a search grabs it
    // again.
    if grab_id.is_some() {
        for ep in &recorded {
            let _ = crate::models::episode_tags::record_grab(
                &state.db,
                series.id,
                *ep,
                &judged.classification,
                &payload.torrent_name,
                &judged.group,
                i64::try_from(payload.size_bytes).unwrap_or(0),
                is_batch,
            )
            .await;
        }
    }
    // Misgrab guardrails: keep the URL so Restore can re-add a removed grab.
    if let Some(gid) = grab_id {
        let _ =
            crate::models::grabbed_torrents::set_source_url(&state.db, gid, &download_url).await;
    }
    if let Some(gid) = grab_id {
        download_client::stamp_seed_rules(&state.db, &*client, gid, &added.hash, indexer_id).await;
        // Post-processing routes by this stamp. NULL would fall back to
        // the default, wrong for a grab sent to another client.
        let _ =
            grabbed_torrents::set_download_client(&state.db, gid, Some(dispatch_client_id)).await;
        // `Grabbed` with no score: a push gets no scoring pass.
        let indexer = crate::services::notifications::resolve_indexer_name(state, indexer_id)
            .await
            .or_else(|| Some(safe_indexer.clone()).filter(|name| !name.is_empty()));
        crate::services::notifications::emit_grabbed(
            state,
            series.id,
            recorded.first().copied().unwrap_or(0),
            &payload.torrent_name,
            indexer,
            None,
            Some(client.sonarr_impl_name().to_string()),
        )
        .await;
    }

    let outcome_label = match added.outcome {
        AddOutcome::Added => "added",
        AddOutcome::AlreadyPresent => "already_present",
    };
    let safe_filter = sanitize_for_log_capped(&payload.filter, 256);
    let size_label = if payload.size_bytes > 0 {
        format!(", size_bytes={}", payload.size_bytes)
    } else {
        String::new()
    };
    let routing = if indexer_id.is_some() {
        String::new()
    } else if as_builtin_nyaa {
        " (built-in Nyaa)".to_string()
    } else {
        format!(" ('{safe_indexer}' matches no indexer in Ryokan: default client, no seed rules)")
    };
    logger::info(
        &state.db,
        LogCategory::Grab,
        &format!(
            "autobrr push: '{}' → series #{} ({}) [{}]{routing}",
            safe_release, series.id, series.title, outcome_label
        ),
        &format!(
            "indexer={safe_indexer}, filter={safe_filter}{size_label}{}",
            added.log_suffix()
        ),
    )
    .await;
    ok(format!(
        "grabbed for series '{}' ({})",
        series.title, outcome_label
    ))
}
