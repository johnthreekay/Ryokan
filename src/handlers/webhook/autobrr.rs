//! Issue #28 — autobrr push webhook.
//!
//! `POST /api/webhook/autobrr` is a Ryokan-native webhook
//! receiver for autobrr's IRC-announce push integration. The
//! flow:
//!
//!   1. autobrr's filter step fires when a tracker's IRC announce
//!      matches user-configured rules (resolution, group, size).
//!   2. autobrr POSTs a JSON body to this endpoint with the
//!      release metadata + the indexer name.
//!   3. Ryokan authenticates via API key, looks up the matching
//!      indexer row to apply seed rules, dedups against
//!      `grabbed_torrents`, matches the release title to a
//!      tracked series and judges it as the RSS sync judges a feed
//!      item ([`crate::services::rss::judge_push`]), and adds the
//!      torrent to the active download client.
//!
//! ## Wire shape
//!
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
//! Required: `torrent_name`, one of (`magnet_uri` | `torrent_url`),
//! `indexer`. Everything else is best-effort. The user configures
//! their autobrr Webhook action with a JSON body template that
//! emits these fields — Ryokan documents the template in the
//! Settings → Connections → autobrr panel.
//!
//! ## Authentication
//!
//! `X-Api-Key` header OR `?apikey=` query param, constant-time
//! compared against `config.autobrr_api_key`. Missing key /
//! mismatch = 401. Empty configured key = 503 + Retry-After
//! ("autobrr webhook is disabled").
//!
//! ## Out of scope (future work)
//!
//! - autobrr's own filter trace (filter ID, matched rule). Their
//!   webhook macro set carries this; v1 logs it but doesn't act
//!   on it.
//! - Per-indexer-defaults overrides on push (e.g., "this autobrr
//!   filter for AB skips Ryokan's PT-upgrade gate"). The plan
//!   defers this to a follow-up.

use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::AppState;
use crate::handlers::auth::sanitize_for_log_capped;
use crate::models::log::LogCategory;
use crate::models::{config, grabbed_torrents};
use crate::services::download_client::{self, AddOutcome};
use crate::services::{logger, rss};

/// JSON body autobrr POSTs. Field names match the Ryokan-native
/// shape documented in the module header. Everything but
/// `torrent_name` + `indexer` + at least one download URL is
/// optional; `#[serde(default)]` covers tolerance to missing keys
/// from a user's hand-edited template.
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
/// has a row. Each push is judged against what stood when it arrived,
/// so two releases of one episode pushed together both passed: the
/// second now looks once the first's row is written.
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
    // Use 200 for "we successfully decided not to grab this"
    // outcomes (dedup hit, untracked series). autobrr treats
    // non-2xx as a delivery failure and retries; "no series
    // tracked yet" isn't a failure worth retrying.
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

/// API-key auth using the same constant-time-compare shape as
/// the arr-shim middleware. Returns `Ok(())` when authorized,
/// `Err(response)` to short-circuit the handler.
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
    description = "Receives a release push from autobrr's Webhook action and dispatches it to the active download client. API key required via X-Api-Key header or ?apikey= query param. The release has to name a tracked series, and is then judged as an RSS item is: the series' group filter, monitoring, the file already on disk and what is already downloading. A release that is not taken is skipped (200 with status=skipped) so autobrr doesn't retry. Per-indexer seed rules from the matching `indexers` row apply automatically. A push whose indexer matches no configured indexer goes to the default torrent client when it is a torrent and is skipped otherwise.",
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
    let payload: AutobrrPayload = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(e) => {
            return err_json(StatusCode::BAD_REQUEST, format!("invalid JSON: {e}"));
        }
    };

    // Validate the minimum field set.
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

    // Dedup: skip if Ryokan already has this hash in flight or
    // imported. Same shape as the RSS dedup — autobrr can race
    // against torznab polling (and against the user manually
    // adding via the UI).
    let safe_release = sanitize_for_log_capped(&payload.torrent_name, 256);
    // PR #108 review round 2 #4 — check blocklist BEFORE the
    // pending/imported dedup. When both rows exist (rare: user
    // blocklists a release the post-proc is still cleaning up,
    // then autobrr re-pushes), the blocklist hit is the more-
    // actionable telemetry. Both branches return skipped, but
    // the operator wants to see "blocklisted" not "duplicate."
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

    // PR 112 review #4 — `info_hash_lc` is the autobrr-supplied
    // BT-style infohash. For SAB grabs, `grabbed_torrents.hash`
    // stores the `nzo_id` (per the PR 112 trait extension), so
    // this lookup misses for previously-grabbed-via-SAB releases
    // and the second push proceeds to `add_torrent_returning_id`.
    // SAB's own pre-queue dedup catches it via the
    // `AlreadyPresent` fallback, so behavior isn't broken — but
    // the dedup-before-wire-call intent is silently bypassed for
    // SAB. Acceptable for v1; a follow-up could record the BT-
    // style hash on a separate column for SAB rows so the lookup
    // matches either id.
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

    // Match the indexer name (case-insensitive) so its seed rules and
    // client pin apply at grab time. autobrr sends its own identifier
    // ("nyaa", "animebytes") while a Ryokan indexer is named by the
    // user ("Prowlarr Nyaa"), so a push often matches nothing. It is
    // grabbed anyway, the way Sonarr's push API takes any release:
    // "nyaa" follows the built-in Nyaa's client setting, anything else
    // goes to the default torrent client with no seed rules, once it is
    // known to be a torrent (a hash, a magnet, or a body that reads as
    // a .torrent). With no indexer row there is no protocol to go on,
    // and a Usenet push's `torrent_url` is an NZB the torrent client
    // would be handed and never download.
    //
    // Reads the cached `Vec<Arc<dyn Indexer>>` rather than
    // hitting the DB so a high-rate autobrr push doesn't
    // re-query `indexers` per call. The cache is rebuilt on
    // Settings → Indexers edits.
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
    // rather than read as "no group filter", which would grab a group
    // the user filtered out.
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
    // Match the release to a tracked series and judge it as the RSS
    // sync judges a feed item (`rss::judge_push`): the title has to name
    // the series, then the series' group filter (#330), monitoring, the
    // file already on disk (only an upgrade replaces it) and what is
    // already downloading. All before any client is asked or any
    // .torrent fetched. autobrr's filters can't know what the library
    // holds: a push that named a library series used to be grabbed
    // whatever its episode's state, and its import replaced a better
    // file. A push that maps to no tracked series is a configuration
    // mismatch. Each is logged and skipped.
    let judged = match rss::judge_push(
        &state,
        &cfg,
        &payload.torrent_name,
        &info_hash_lc,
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
    // A pack by its title, or by the episodes it names. The title alone
    // used to be ignored, so a season pack that names no episodes was
    // recorded as a single release and its files were never routed to
    // sibling series at import.
    let is_batch = judged.is_batch || ep_nums.len() > 1;

    // Hand off to the download client. Multi-client routing: the
    // matched indexer's pin, else the Nyaa client for a built-in Nyaa
    // push, else the default.
    let resolved = if as_builtin_nyaa {
        state
            .client_for_nyaa_with_id(cfg.nyaa_download_client_id)
            .await
    } else {
        state.client_for_indexer_with_id(indexer_id).await
    };
    let (client, dispatch_client_id) = match resolved {
        Some(t) => t,
        // Unmatched and hashless with no torrent client: most likely a
        // Usenet push on a Usenet-only install, and a 503 would have
        // autobrr retry it forever.
        None if unmatched && info_hash_lc.is_empty() && !magnet => {
            return skip_not_a_torrent(&state, &safe_indexer, &safe_release).await;
        }
        None => {
            logger::error(
                &state.db,
                LogCategory::Grab,
                "autobrr: no download client configured — cannot dispatch push",
                &safe_release,
            )
            .await;
            return err_json(
                StatusCode::SERVICE_UNAVAILABLE,
                "no download client configured",
            );
        }
    };
    // No hash in the push or the magnet: read it from the .torrent, so
    // post-processing can find the grab in the client by hash rather
    // than by name (a single-file torrent named after its file never
    // matched, and the grab was marked removed while downloading).
    // Torrent clients only: fetching an NZB can count against an
    // indexer's daily grab limit. An unmatched push always lands here
    // (its client is the torrent default), and the fetch is how it is
    // told apart from a Usenet one: one that doesn't read as a
    // .torrent is skipped rather than handed to the torrent client.
    let derived_hash = info_hash_lc.is_empty() && client.protocol() == "torrent";
    if derived_hash {
        use crate::services::torrent_file::{ReleaseLink, read_release_link};
        match read_release_link(payload.torrent_url.trim()).await {
            ReleaseLink::Torrent(hash) => info_hash_lc = hash,
            _ if unmatched && !magnet => {
                return skip_not_a_torrent(&state, &safe_indexer, &safe_release).await;
            }
            // Read whole, and no torrent: not sent, as in the RSS sync.
            // The client answers Ok and adds nothing, and autobrr was
            // told the release was grabbed. With a magnet the client is
            // given that, so the link doesn't matter.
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
    // The blocklist as the RSS sync reads it, once the series and the
    // final hash are known: the hash (a misgrab blocks it for the series
    // it was misgrabbed for only, so that part waits for the match), or
    // the release's title for this series. Mark failed blocks a release
    // by its title too, and a push of the same release under another
    // hash, or with none, was grabbed again.
    if grabbed_torrents::is_blocklisted_release(
        &state.db,
        series.id,
        &info_hash_lc,
        &payload.torrent_name,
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
    // `add_torrent_returning_id` returns the canonical client-
    // side id alongside the outcome. For BT clients the returned id
    // equals the input info_hash; for SAB it's the `nzo_id` SAB
    // hands back from `mode=addurl`. Either way, persist the
    // returned value so post-processing's `list_scoped` matching
    // works for both protocols.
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
    let (add_outcome, canonical_id) = match client
        .add_torrent_returning_id(&download_url, &info_hash_lc)
        .await
    {
        Ok(t) => t,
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

    // Record the grab + apply per-indexer seed rules + stamp
    // attribution. Same flow as the auto_search inner loop's
    // post-grab block.
    //
    // `record_grab` returns `None` when the row couldn't be
    // persisted (DB error, or the empty-hash + FK-violation
    // anomaly path documented on the model). The torrent is
    // already in the client at this point, so we don't unwind —
    // we just skip the seed-rule + attribution stamp. The user
    // sees the grab via `client.list_scoped()`; the missing
    // grab row gets caught by the next reconcile pass.
    let grab_id = ahead
        .sent(
            &canonical_id,
            &payload.torrent_name,
            series.id,
            &ep_nums,
            is_batch,
        )
        .await
        .ok()
        .flatten();
    drop(last_look);
    // The tag and history rows every other grab path writes: without
    // them the episode read as missing while the push downloaded, so
    // Wanted listed it and a search grabbed it again.
    if grab_id.is_some() {
        for ep in &ep_nums {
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
        download_client::stamp_seed_rules(&state.db, &*client, gid, &canonical_id, indexer_id)
            .await;
        // Stamp the client this grab landed on so post-processing
        // routes `list_scoped` / `get_files` to the same place. NULL
        // would force fall-through to the current default — wrong
        // when the grab actually went to a non-default client.
        let _ =
            grabbed_torrents::set_download_client(&state.db, gid, Some(dispatch_client_id)).await;
        // Issue #118 — fire `Grabbed` on the autobrr push path. No
        // scoring pass runs (autobrr already filtered upstream), so
        // `score = None`. Indexer resolves from the autobrr-supplied
        // tracker → `indexers` row mapping in `indexer_id`.
        let indexer = crate::services::notifications::resolve_indexer_name(&state, indexer_id)
            .await
            .or_else(|| Some(safe_indexer.clone()).filter(|name| !name.is_empty()));
        crate::services::notifications::emit_grabbed(
            &state,
            series.id,
            ep_nums.first().copied().unwrap_or(0),
            &payload.torrent_name,
            indexer,
            None,
            Some(client.sonarr_impl_name().to_string()),
        )
        .await;
    }

    let outcome_label = match add_outcome {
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
        &format!("indexer={safe_indexer}, filter={safe_filter}{size_label}"),
    )
    .await;
    ok(format!(
        "grabbed for series '{}' ({})",
        series.title, outcome_label
    ))
}
