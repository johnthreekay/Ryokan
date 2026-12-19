//! Series-row resolution and metadata reconciliation.
//!
//! Split out of `handlers::library::mod` — these helpers translate a
//! request-time series id into (tracked row, provider id, AniList detail)
//! and handle the MAL→AniList reconciliation pass that upgrades
//! Jikan-sourced rows once the AniList ID becomes known.
//!
//! Exposes:
//! - `resolve_tracked_series` — cheap DB-only lookup for polling endpoints
//! - `resolve_series_context` — full path: cache + AniList + Jikan + Kitsu fallbacks
//! - `reconcile_all_fallback_entries` — bulk upgrade pass
//! - `populate_series_cover_urls` — shared cached-cover backfill for page lists
//! - `maybe_hydrate_cumulative_offset` — grab-time PREQUEL chain hydration
//! - `force_mal_fallback_enabled` / `force_kitsu_fallback_enabled` — config getters
//! - `ReconcileReport` — the handler return type for the bulk reconcile endpoint

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use sqlx::SqlitePool;

use crate::models::log::LogCategory;
use crate::models::{config, metadata_cache, series};
use crate::services::{anilist, anime_relations, jikan, kitsu, logger, metadata_sync};

#[derive(Debug, Clone, Serialize)]
pub struct ReconcileReport {
    pub checked: usize,
    pub upgraded: usize,
    pub failed: usize,
}

pub(super) async fn force_mal_fallback_enabled(db: &SqlitePool) -> bool {
    config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.force_mal_fallback)
        .unwrap_or(false)
}

pub(super) async fn force_kitsu_fallback_enabled(db: &SqlitePool) -> bool {
    config::get_config(db)
        .await
        .ok()
        .flatten()
        .map(|c| c.force_kitsu_fallback)
        .unwrap_or(false)
}

/// #26 — Process-local set of series IDs that have had grab-time
/// PREQUEL-chain hydration attempted this process lifetime. Stops
/// `maybe_hydrate_cumulative_offset` from re-running on every
/// auto-search when a previous hydration legitimately yielded a
/// cumulative of 0 (or failed due to a transient AL rate-limit). A
/// process restart or the periodic `metadata_refresh` sweep will
/// re-try naturally.
static HYDRATED_CUMULATIVE: LazyLock<Mutex<HashSet<i64>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// How long after a background refresh of a stale series started
/// before a view may start another. One that worked leaves the cache
/// fresh for 12 hours; one that failed (AniList down, say) is tried
/// again this often, not on every view.
const STALE_REFRESH_RETRY: Duration = Duration::from_secs(10 * 60);

/// The most series [`STALE_REFRESHES`] holds; past it the map is
/// cleared whole. Entries are pruned once finished and older than
/// [`STALE_REFRESH_RETRY`], so in practice it holds no more than the
/// library.
const STALE_REFRESH_CAP: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq)]
struct StaleRefresh {
    started_at: Instant,
    in_flight: bool,
}

/// The background refreshes `resolve_series_context_raw` starts for a
/// stale `series_metadata_cache` row, by series id. The series page,
/// the episode endpoints, searches and grabs all resolve a series, and
/// each used to spawn a refresh of its own: 30 views of a stale One
/// Piece queued 30 refreshes in the AniList pacer (2.2 s a turn), an
/// Add New search behind them took 69 s, and every queued task held
/// its memory until its turn. Now one runs at a time per series.
/// Bounded by [`STALE_REFRESH_CAP`] and the prune in `try_start`.
struct StaleRefreshGate {
    entries: Mutex<HashMap<i64, StaleRefresh>>,
}

static STALE_REFRESHES: LazyLock<StaleRefreshGate> = LazyLock::new(StaleRefreshGate::new);

impl StaleRefreshGate {
    fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Claims the refresh of `series_id` at `now`. `None` while one is
    /// running, or when the last one started under
    /// [`STALE_REFRESH_RETRY`] ago. Dropping the claim marks the
    /// refresh finished, so a refresh that panics is finished too.
    fn try_start(&self, series_id: i64, now: Instant) -> Option<StaleRefreshClaim<'_>> {
        let recent = |e: &StaleRefresh| {
            e.in_flight || now.saturating_duration_since(e.started_at) < STALE_REFRESH_RETRY
        };
        let mut entries = self.entries.lock().unwrap();
        if entries.get(&series_id).is_some_and(recent) {
            return None;
        }
        entries.retain(|_, e| recent(e));
        if entries.len() >= STALE_REFRESH_CAP {
            entries.clear();
        }
        entries.insert(
            series_id,
            StaleRefresh {
                started_at: now,
                in_flight: true,
            },
        );
        Some(StaleRefreshClaim {
            gate: self,
            series_id,
            started_at: now,
        })
    }
}

/// A running refresh's hold on its [`StaleRefreshGate`] entry.
struct StaleRefreshClaim<'a> {
    gate: &'a StaleRefreshGate,
    series_id: i64,
    started_at: Instant,
}

impl Drop for StaleRefreshClaim<'_> {
    fn drop(&mut self) {
        let mut entries = self.gate.entries.lock().unwrap();
        // The entry may be gone (the cap cleared the map) or belong to
        // a later refresh; leave either alone.
        if let Some(e) = entries.get_mut(&self.series_id)
            && e.started_at == self.started_at
        {
            e.in_flight = false;
        }
    }
}

/// Starts a background refresh of `tracked`'s stale cached metadata,
/// unless [`STALE_REFRESHES`] refuses it. Starts and records nothing
/// while a library sweep runs (it reaches every series) or while
/// AniList cools down after a 429 (the refresh would only wait).
fn spawn_stale_refresh(db: &SqlitePool, tracked: &series::Series, force_mal_fallback: bool) {
    if metadata_sync::METADATA_SWEEP_LOCK.try_lock().is_err() {
        return;
    }
    if tracked.anilist_id > 0 && !force_mal_fallback && anilist::anilist_cooldown_active() {
        return;
    }
    let Some(claim) = STALE_REFRESHES.try_start(tracked.id, Instant::now()) else {
        return;
    };
    let db = db.clone();
    let tracked = tracked.clone();
    tokio::spawn(async move {
        let _claim = claim;
        let _ = metadata_sync::refresh_series_metadata(&db, &tracked, force_mal_fallback).await;
    });
}

/// #26 — Grab-time lazy hydration of `cumulative_prior_episodes`.
///
/// The Seerr fan-out path in `sonarr_compat::add_series` seeds new
/// sibling Ryokan series without walking each one's PREQUEL chain,
/// because fanning that out inline would stall the Seerr response
/// behind N × the hydration cost. Instead we defer the walk until the
/// first auto-search actually runs for a series — at which point we
/// need the offset for absolute-numbered release routing anyway, and
/// the cost is amortized against work the user is explicitly asking
/// for.
///
/// Gate: fires only when the stored cumulative is 0 AND the cached
/// detail advertises a TV PREQUEL edge, or (#303) a PREQUEL that shares
/// the series' MAL id. First-cour series with no such prequel (Attack
/// on Titan S1, JJK S1 — whose only prequel is the movie JJK 0, which
/// the TV filter excludes) skip the walk since cumulative=0 is already
/// the correct answer.
///
/// Memoization: a process-local set ensures one hydration attempt per
/// series per process. Persistent AL rate-limit or a legitimately
/// zero-summing TV prequel chain (possible when an airing prequel
/// hasn't had its episode count confirmed yet) don't hammer this path
/// on every search.
pub(super) async fn maybe_hydrate_cumulative_offset(
    db: &SqlitePool,
    tracked: Option<series::Series>,
    detail: &anilist::AnimeDetail,
) -> Option<series::Series> {
    let t = tracked?;
    if t.cumulative_prior_episodes != 0 {
        return Some(t);
    }
    // #206 — A curated anime-relations rule answers without the
    // AniList walk, and it fires even when AniList lists no TV
    // prequel (that gap is what the rules are for). The rule's source
    // entry is cached so the search can read franchise aliases.
    if let Some(rule) = anime_relations::offset_for_entry(db, t.anilist_id, t.mal_id).await {
        return match series::update_cumulative_prior_episodes(
            db,
            t.id,
            rule.episodes,
            crate::services::numbering::OffsetSource::Rule,
            None,
            true,
        )
        .await
        {
            Ok(()) => {
                metadata_sync::log_rule_offset(db, &t, &rule).await;
                let force_kitsu = force_kitsu_fallback_enabled(db).await;
                metadata_sync::hydrate_rule_source(db, t.anilist_id, &rule, force_kitsu).await;
                series::get_by_id(db, t.id).await.ok().flatten().or(Some(t))
            }
            Err(e) => {
                tracing::warn!(
                    target: "ryokan::library",
                    series_id = t.id,
                    "failed to persist anime-relations offset: {e}"
                );
                Some(t)
            }
        };
    }
    // #303 — A prequel AniList split out of the same MAL entry (Steel
    // Ball Run 1st STAGE for 2nd - 3rd STAGE, both ONA) can set the
    // offset too; the refresh's decision point checks it.
    // A TV prequel that aired after the series (story order, not air
    // order) adds nothing, as in the walk.
    let has_offset_prequel = detail.relations.iter().any(|r| {
        r.relation_type == "PREQUEL"
            && r.media_type == "ANIME"
            && ((r.format == "TV"
                && !crate::models::local_metadata::aired_later(r.season_year, detail.season_year))
                || (r.id > 0
                    && r.id != t.anilist_id
                    && t.mal_id.is_some_and(|m| m > 0 && r.id_mal == Some(m))))
    });
    if !has_offset_prequel {
        return Some(t);
    }
    {
        let mut set = HYDRATED_CUMULATIVE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !set.insert(t.id) {
            return Some(t);
        }
    }
    let force_mal = force_mal_fallback_enabled(db).await;
    match metadata_sync::refresh_series_metadata(db, &t, force_mal).await {
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(
                target: "ryokan::library",
                series_id = t.id,
                "grab-time PREQUEL hydration failed: {e}"
            );
            return Some(t);
        }
    }
    let refreshed = series::get_by_id(db, t.id).await.ok().flatten();
    if let Some(ref r) = refreshed {
        logger::info(
            db,
            LogCategory::AniList,
            &format!(
                "Hydrated PREQUEL chain for {}: cumulative_prior_episodes={}",
                r.title, r.cumulative_prior_episodes
            ),
            &format!(
                "series_id={}, anilist_id={}, prior={}",
                r.id, r.anilist_id, t.cumulative_prior_episodes
            ),
        )
        .await;
    }
    refreshed.or(Some(t))
}

/// The series a `/series/{id}` request names. Library links carry the
/// internal id; a link to a series that may not be in the library
/// (a relation card) carries its AniList id and says so with
/// `?by=anilist`. Without that marker the id was tried as an internal
/// id first, so a search for Cowboy Bebop (AniList 1) opened whatever
/// series had internal id 1.
async fn resolve_series_request(
    db: &SqlitePool,
    request_id: i64,
    by_anilist: bool,
) -> Result<(Option<series::Series>, i64), sqlx::Error> {
    if by_anilist {
        let row = series::get_by_anilist_id(db, request_id).await?;
        return Ok((row, request_id));
    }
    if let Some(row) = series::get_by_id(db, request_id).await? {
        return Ok((Some(row.clone()), row.anilist_id));
    }
    // An unmarked id that is no library id is read as an AniList id,
    // for the calls an untracked series page makes without the marker.
    // Not when the library once gave that number to a series: see
    // `was_a_library_id`.
    if !was_a_library_id(db, request_id).await?
        && let Some(row) = series::get_by_anilist_id(db, request_id).await?
    {
        return Ok((Some(row.clone()), row.anilist_id));
    }
    Ok((None, request_id))
}

/// The resolver's error for the library id of a series that was removed
/// ([`was_a_library_id`]). Answer it with [`resolve_error_status`].
pub(super) const SERIES_GONE: &str = "This series is no longer in the library.";

/// The status for an error of [`resolve_series_context`] and its
/// siblings: 404 for a removed series, else 502, a provider's failure.
pub(super) fn resolve_error_status(error: &str) -> axum::http::StatusCode {
    if error == SERIES_GONE {
        axum::http::StatusCode::NOT_FOUND
    } else {
        axum::http::StatusCode::BAD_GATEWAY
    }
}

/// True when the library has given `id` to a series at some point: it
/// is at or below the highest id `series` ever issued (SQLite keeps
/// that for an AUTOINCREMENT table, removed rows included). Such an id
/// with no row is a series that was removed, and a request carrying it
/// comes from a page left open on that series. Read as an AniList id it
/// found whichever series had that number: library ids are small and so
/// are the AniList ids of the classics (One Piece is 21), so a grab or
/// a delete from the stale page landed on another series.
async fn was_a_library_id(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let highest: Option<i64> =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'series'")
            .fetch_optional(db)
            .await?;
    Ok(id > 0 && highest.is_some_and(|highest| id <= highest))
}

/// Lean version of [`resolve_series_context`] for polling endpoints that
/// only need the tracked series row, never metadata.
///
/// `resolve_series_context` is the correct call for page loads — it
/// resolves the series, pulls cached metadata, kicks off a background
/// refresh if stale, and falls back through AniList / Jikan / Kitsu when
/// the cache misses. All of that is wasted work for an endpoint like
/// `episode_download_progress` or any other `/api/series/<id>/...` call
/// that only consults `tracked.id`. On a series page with an open
/// download, the progress poller fires every 5 seconds — three or four
/// unnecessary DB round-trips per poll per open tab add up fast.
///
/// This path does exactly one or two `series::get_by_*` queries (by
/// internal ID first, then by AniList ID as a fallback, unless the id
/// is a removed series': `was_a_library_id`) and returns the row.
/// Callers that don't find a tracked row can treat it as "not in
/// library" without any further fallback.
pub(super) async fn resolve_tracked_series(
    db: &SqlitePool,
    request_id: i64,
) -> Result<Option<series::Series>, sqlx::Error> {
    if let Some(row) = series::get_by_id(db, request_id).await? {
        return Ok(Some(row));
    }
    if was_a_library_id(db, request_id).await? {
        return Ok(None);
    }
    series::get_by_anilist_id(db, request_id).await
}

async fn maybe_reconcile_mal_entry(
    db: &SqlitePool,
    db_series: Option<series::Series>,
) -> Option<(series::Series, anilist::AnimeDetail)> {
    let existing = db_series?;
    let mal_id = existing.mal_id?;
    if existing.anilist_id > 0 {
        return None;
    }

    // Single round-trip with full detail for every AniList entry on the
    // MAL id. More than one means AniList split the MAL entry (#292):
    // nothing here says which part the user's files are, so the row
    // stays a MAL series rather than become a guessed part.
    let mut found = anilist::find_anime_details_by_mal_id(mal_id).await.ok()?;
    if found.len() > 1 {
        if logger::first_in_window(
            &format!("mal-split:{}", existing.id),
            std::time::Duration::from_secs(24 * 3600),
        ) {
            let ids = found
                .iter()
                .map(|d| d.id.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            logger::warn(
                db,
                LogCategory::AniList,
                &format!(
                    "{} stays a MyAnimeList series. AniList splits it into {} entries.",
                    existing.title,
                    found.len()
                ),
                &format!(
                    "mal_id={mal_id}, anilist_ids={ids}. Remove the series and add the entry you want from search."
                ),
            )
            .await;
        }
        return None;
    }
    let detail = found.pop()?;

    let primary_title = if !detail.title_english.is_empty() {
        detail.title_english.clone()
    } else {
        detail.title_romaji.clone()
    };
    if series::upsert(
        db,
        series::SeriesCore {
            anilist_id: detail.id,
            mal_id: detail.id_mal,
            title: &primary_title,
            title_romaji: &detail.title_romaji,
            title_english: &detail.title_english,
            title_native: &detail.title_native,
            cover_url: &detail.cover_url,
            format: &detail.format,
            status: &detail.status,
            episodes: detail.episodes,
            season_year: detail.season_year,
            end_year: detail.end_year,
        },
    )
    .await
    .is_err()
    {
        return None;
    }

    // Not promoted when the AniList entry is already a library row of
    // its own: `upsert` updated that one and left this row alone.
    let refreshed = match series::get_by_id(db, existing.id).await {
        Ok(Some(row)) if row.anilist_id > 0 => row,
        _ => return None,
    };

    // The series row now has the positive AniList id, but the metadata
    // cache (`series_metadata_cache`) still holds the old MAL-sourced
    // detail with `id < 0`. The series-detail page reads the cache
    // first and uses `detail.id < 0` to decide whether to render a
    // MyAnimeList vs AniList external link, so without this overwrite
    // the page keeps showing the MAL link until the cache TTL expires
    // (METADATA_REFRESH_INTERVAL_HOURS) or a manual rebuild fires.
    // Best-effort: a write failure here just leaves the stale cache to
    // expire on its own — reconciliation already updated the source of
    // truth (series.anilist_id), so the next refresh sweep will fix it.
    if let Err(e) =
        metadata_cache::upsert(db, refreshed.id, detail.id, detail.id_mal, &detail).await
    {
        tracing::warn!(
            "reconcile: failed to refresh series_metadata_cache for series_id={}: {}",
            refreshed.id,
            e
        );
    }

    Some((refreshed, detail))
}

/// The series row (when tracked), the provider id, and the detail every
/// search path works from. The series' alternate titles are folded into
/// the detail's synonyms here, once, on every path the resolver takes
/// (cache hit, live AniList fetch, MAL, Kitsu), so a title the user
/// added a minute ago counts before the first metadata sync.
pub(super) async fn resolve_series_context(
    db: &SqlitePool,
    request_id: i64,
) -> Result<(Option<series::Series>, i64, anilist::AnimeDetail), String> {
    resolve_series_context_by(db, request_id, false).await
}

/// [`resolve_series_context`] for a request that says which kind of id
/// it carries: `by_anilist` (a `?by=anilist` link to a series that may
/// not be in the library) looks the id up as an AniList id only.
pub(super) async fn resolve_series_context_by(
    db: &SqlitePool,
    request_id: i64,
    by_anilist: bool,
) -> Result<(Option<series::Series>, i64, anilist::AnimeDetail), String> {
    let force_fallback = force_mal_fallback_enabled(db).await;
    let (row, provider_id, detail, _) =
        resolve_series_context_with(db, request_id, by_anilist, force_fallback).await?;
    Ok((row, provider_id, detail))
}

/// [`resolve_series_context_by`] for a caller that has read the config
/// already and passes its `force_mal_fallback`. The last value says the
/// detail is the series' `series_metadata_cache` row as stored (its
/// alternate titles aside), so the caller need not read that row again.
pub(super) async fn resolve_series_context_with(
    db: &SqlitePool,
    request_id: i64,
    by_anilist: bool,
    force_mal_fallback: bool,
) -> Result<(Option<series::Series>, i64, anilist::AnimeDetail, bool), String> {
    let (row, provider_id, detail, from_series_cache) =
        resolve_series_context_raw(db, request_id, by_anilist, force_mal_fallback).await?;
    let alt = row
        .as_ref()
        .map(|s| s.alternate_titles.as_str())
        .unwrap_or("");
    let detail = crate::services::auto_search::with_alternate_titles(detail, alt);
    Ok((row, provider_id, detail, from_series_cache))
}

async fn resolve_series_context_raw(
    db: &SqlitePool,
    request_id: i64,
    by_anilist: bool,
    force_fallback: bool,
) -> Result<(Option<series::Series>, i64, anilist::AnimeDetail, bool), String> {
    let (resolved_row, mut provider_id) = resolve_series_request(db, request_id, by_anilist)
        .await
        .map_err(|e| e.to_string())?;
    // A removed series' id names no anime. Going on, it would be read as
    // the AniList entry with that number, and a page still open on the
    // series searched for that entry and sent its releases to the
    // download client.
    if resolved_row.is_none()
        && !by_anilist
        && was_a_library_id(db, request_id)
            .await
            .map_err(|e| e.to_string())?
    {
        return Err(SERIES_GONE.to_string());
    }
    let mut db_series = resolved_row.clone();

    if let Some(ref tracked) = db_series {
        if let Ok(Some(cached)) = metadata_cache::get_by_series_id(db, tracked.id).await {
            if !cached.is_fresh {
                spawn_stale_refresh(db, tracked, force_fallback);
            }
            return Ok((db_series, cached.provider_id, cached.detail, true));
        }
        if tracked.anilist_id > 0 {
            if let Ok(Some(cached)) =
                metadata_cache::get_by_provider_id(db, tracked.anilist_id).await
            {
                return Ok((db_series, cached.provider_id, cached.detail, false));
            }
        } else if tracked.anilist_id < 0 {
            // MAL-sourced entry: check provider cache with the negative ID.
            if let Ok(Some(cached)) =
                metadata_cache::get_by_provider_id(db, tracked.anilist_id).await
            {
                return Ok((db_series, cached.provider_id, cached.detail, false));
            }
        }
    } else if provider_id != 0
        && let Ok(Some(cached)) = metadata_cache::get_by_provider_id(db, provider_id).await
    {
        return Ok((db_series, cached.provider_id, cached.detail, false));
    }

    let mal_hint = db_series.as_ref().and_then(|s| s.mal_id);
    let mut detail = match anilist::get_anime_detail_with_options(
        provider_id,
        mal_hint,
        force_fallback,
    )
    .await
    {
        Ok(d) => d,
        Err(e) => {
            if let Some((reconciled, upgraded_detail)) =
                maybe_reconcile_mal_entry(db, db_series.clone()).await
            {
                provider_id = reconciled.anilist_id;
                db_series = Some(reconciled);
                upgraded_detail
            } else {
                let fallback_mal_id =
                    mal_hint.or_else(|| db_series.as_ref().and_then(|s| s.mal_id));
                if let Some(mid) = fallback_mal_id {
                    let fallback_msg = format!(
                        "AniList detail failed for id={}; falling back to Jikan (mal_id={})",
                        provider_id, mid
                    );
                    logger::warn(db, LogCategory::AniList, &fallback_msg, &e).await;
                    if let Some(ref tracked) = db_series
                        && let Ok(Some(cached)) =
                            metadata_cache::get_by_series_id(db, tracked.id).await
                    {
                        logger::info(
                            db,
                            LogCategory::AniList,
                            &format!("Using cached metadata for {}", tracked.title),
                            &format!("cached_at={}", cached.cached_at),
                        )
                        .await;
                        return Ok((db_series, cached.provider_id, cached.detail, true));
                    }
                    match jikan::get_anime_detail_cached(mid).await {
                        Ok(detail) => detail,
                        Err(je) => {
                            if let Some(ref tracked) = db_series {
                                // Try Kitsu's MAL-mapping filter first (1 exact-match
                                // request) before falling back to the title-fuzz path
                                // (1–4 fuzzy requests).
                                if let Ok(Some(kitsu_detail)) =
                                    kitsu::get_anime_detail_by_mal_id(mid).await
                                {
                                    logger::warn(db, LogCategory::AniList, "AniList and MAL detail failed; using Kitsu fallback (mapping)", &tracked.title).await;
                                    return Ok((db_series, kitsu_detail.id, kitsu_detail, false));
                                }
                                let kitsu_titles = vec![
                                    tracked.title.clone(),
                                    tracked.title_romaji.clone(),
                                    tracked.title_english.clone(),
                                    tracked.title_native.clone(),
                                ];
                                if let Ok(kitsu_detail) = kitsu::get_anime_detail_by_titles(
                                    &kitsu_titles,
                                    None,
                                    tracked.episodes,
                                )
                                .await
                                {
                                    logger::warn(db, LogCategory::AniList, "AniList and MAL detail failed; using Kitsu fallback (titles)", &tracked.title).await;
                                    return Ok((db_series, kitsu_detail.id, kitsu_detail, false));
                                }
                            }
                            return Err(format!("{} (Jikan fallback also failed: {})", e, je));
                        }
                    }
                } else {
                    if let Some(ref tracked) = db_series {
                        if let Ok(Some(cached)) =
                            metadata_cache::get_by_series_id(db, tracked.id).await
                        {
                            logger::info(
                                db,
                                LogCategory::AniList,
                                &format!("Using cached metadata for {}", tracked.title),
                                &format!("cached_at={}", cached.cached_at),
                            )
                            .await;
                            return Ok((db_series, cached.provider_id, cached.detail, true));
                        }
                        // Prefer Kitsu's MAL-mapping filter when a MAL id is
                        // available — single exact-match request rather than the
                        // 1–4 fuzzy queries the title path issues.
                        if let Some(mid) = tracked.mal_id
                            && let Ok(Some(kitsu_detail)) =
                                kitsu::get_anime_detail_by_mal_id(mid).await
                        {
                            logger::warn(
                                db,
                                LogCategory::AniList,
                                "AniList and MAL detail failed; using Kitsu fallback (mapping)",
                                &tracked.title,
                            )
                            .await;
                            return Ok((db_series, kitsu_detail.id, kitsu_detail, false));
                        }
                        let kitsu_titles = vec![
                            tracked.title.clone(),
                            tracked.title_romaji.clone(),
                            tracked.title_english.clone(),
                            tracked.title_native.clone(),
                        ];
                        if let Ok(kitsu_detail) =
                            kitsu::get_anime_detail_by_titles(&kitsu_titles, None, tracked.episodes)
                                .await
                        {
                            logger::warn(
                                db,
                                LogCategory::AniList,
                                "AniList and MAL detail failed; using Kitsu fallback (titles)",
                                &tracked.title,
                            )
                            .await;
                            return Ok((db_series, kitsu_detail.id, kitsu_detail, false));
                        }
                    }
                    return Err(e);
                }
            }
        }
    };

    if !force_fallback
        && let Some((reconciled, upgraded_detail)) =
            maybe_reconcile_mal_entry(db, db_series.clone()).await
    {
        provider_id = reconciled.anilist_id;
        db_series = Some(reconciled);
        detail = upgraded_detail;
    }

    if db_series.is_none() {
        // AniList id first: a MAL id can name several AniList entries
        // (#292), and only a MAL-fallback row of it is this series.
        db_series = series::get_by_anilist_id(db, detail.id)
            .await
            .ok()
            .flatten();
        if db_series.is_none()
            && let Some(mid) = detail.id_mal
        {
            db_series = series::get_by_mal_id_for_entry(db, detail.id, mid)
                .await
                .ok()
                .flatten();
        }
    }

    if detail.id != 0 {
        let _ = metadata_cache::upsert_provider(db, detail.id, detail.id_mal, &detail).await;
    }
    if let Some(ref tracked) = db_series
        && should_persist_detail_cache(tracked.anilist_id, &detail)
    {
        let _ = metadata_cache::upsert(db, tracked.id, detail.id, detail.id_mal, &detail).await;
    }
    // NOTE: we intentionally do NOT pre-warm the Jikan episode cache here.
    // `build_episodes` calls `jikan::fetch_episode_titles_for_detail` itself
    // with the same (db, detail) arguments; calling it here too would double
    // the work on every page load (cache lookup + decode) for zero benefit.

    Ok((db_series, provider_id, detail, false))
}

fn should_persist_detail_cache(tracked_anilist_id: i64, detail: &anilist::AnimeDetail) -> bool {
    if tracked_anilist_id <= 0 {
        return true;
    }
    detail.id > 0 && detail.id == tracked_anilist_id
}

#[cfg(test)]
pub(crate) fn should_persist_detail_cache_for_test(
    tracked_anilist_id: i64,
    detail: &anilist::AnimeDetail,
) -> bool {
    should_persist_detail_cache(tracked_anilist_id, detail)
}

pub(super) async fn reconcile_all_fallback_entries(db: &SqlitePool) -> ReconcileReport {
    let rows = match series::get_unreconciled_fallbacks(db).await {
        Ok(rows) => rows,
        Err(_) => {
            return ReconcileReport {
                checked: 0,
                upgraded: 0,
                failed: 1,
            };
        }
    };

    let mut report = ReconcileReport {
        checked: rows.len(),
        upgraded: 0,
        failed: 0,
    };
    for row in rows {
        if maybe_reconcile_mal_entry(db, Some(row)).await.is_some() {
            report.upgraded += 1;
        } else {
            report.failed += 1;
        }
    }
    report
}

/// Fill each item's cover URL with the cached `/media/art/...` URL when
/// one exists for `series-<id>-cover`. Wraps the build-cache-keys →
/// batch-fetch → zip-write pattern shared by `index` and
/// `needs_review_page` — both used to fire one
/// `artwork::cached_or_source_url` per series, which on a 200-series
/// library was 200 sequential SQLite queries before the topbar even
/// rendered.
pub(crate) async fn populate_series_cover_urls<T, S, M>(
    db: &sqlx::SqlitePool,
    items: &mut [T],
    series_id_of: S,
    set_cover: M,
) where
    S: Fn(&T) -> i64,
    M: Fn(&mut T, String),
{
    if items.is_empty() {
        return;
    }
    let cache_keys: Vec<String> = items
        .iter()
        .map(|item| format!("series-{}-cover", series_id_of(item)))
        .collect();
    let Ok(url_map) = crate::models::artwork_cache::get_local_urls_batch(db, &cache_keys).await
    else {
        return;
    };
    for (item, key) in items.iter_mut().zip(cache_keys.iter()) {
        if let Some(url) = url_map.get(key) {
            set_cover(item, url.clone());
        }
    }
}

#[cfg(test)]
mod series_id_kind_tests {
    use super::*;

    #[tokio::test]
    async fn an_anilist_link_never_resolves_to_an_internal_id() {
        // A library big enough that internal id 1 exists, and Cowboy
        // Bebop (AniList 1) tracked as internal id 2. The relation card
        // for Bebop links `/series/1?by=anilist`; without the marker
        // the id was read as internal id 1, another show.
        let db = crate::test_support::in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 500, "Some Other Show").await;
        let bebop = crate::test_support::seed_series(&db, 1, "Cowboy Bebop").await;
        assert_eq!(first, 1, "the colliding internal id");

        let (by_anilist, _) = resolve_series_request(&db, 1, true).await.unwrap();
        assert_eq!(by_anilist.map(|s| s.id), Some(bebop));
        let (by_internal, _) = resolve_series_request(&db, 1, false).await.unwrap();
        assert_eq!(
            by_internal.map(|s| s.id),
            Some(first),
            "unmarked ids stay internal-first"
        );
    }
}

#[cfg(test)]
mod removed_id_tests {
    use super::*;

    /// A page left open on a series that was then removed keeps sending
    /// its library id. Library ids are small numbers and so are the
    /// AniList ids of the classics: read as an AniList id, the request
    /// grabbed into, or deleted from, whichever series had that number.
    #[tokio::test]
    async fn a_removed_series_id_is_never_read_as_an_anilist_id() {
        let db = crate::test_support::in_memory_pool().await;
        let removed = crate::test_support::seed_series(&db, 500, "Removed Show").await;
        let classic = crate::test_support::seed_series(&db, removed, "Classic").await;
        sqlx::query("DELETE FROM series WHERE id = ?")
            .bind(removed)
            .execute(&db)
            .await
            .unwrap();

        assert!(
            resolve_tracked_series(&db, removed)
                .await
                .unwrap()
                .is_none()
        );
        let (row, provider_id) = resolve_series_request(&db, removed, false).await.unwrap();
        assert!(row.is_none(), "no library series answers a removed id");
        assert_eq!(provider_id, removed);

        // A link that says it carries an AniList id still finds it.
        let (row, _) = resolve_series_request(&db, removed, true).await.unwrap();
        assert_eq!(row.map(|s| s.id), Some(classic));
    }

    /// A number the library never gave out as an id can only be an
    /// AniList id, and finds its series as before.
    #[tokio::test]
    async fn a_number_that_was_never_a_library_id_is_an_anilist_id() {
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 9000, "Far Away").await;
        assert_eq!(
            resolve_tracked_series(&db, 9000)
                .await
                .unwrap()
                .map(|s| s.id),
            Some(id)
        );
        let (row, provider_id) = resolve_series_request(&db, 9000, false).await.unwrap();
        assert_eq!(row.map(|s| s.id), Some(id));
        assert_eq!(provider_id, 9000);
    }
}

#[cfg(test)]
mod stale_refresh_tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn entry(gate: &StaleRefreshGate, series_id: i64) -> Option<StaleRefresh> {
        gate.entries.lock().unwrap().get(&series_id).copied()
    }

    #[test]
    fn a_second_refresh_waits_for_the_running_one() {
        let gate = StaleRefreshGate::new();
        let t0 = Instant::now();
        let claim = gate.try_start(15, t0).expect("first view starts a refresh");
        assert!(gate.try_start(15, t0 + Duration::from_secs(1)).is_none());
        // Still running eleven minutes on: still one refresh.
        assert!(gate.try_start(15, t0 + 11 * MINUTE).is_none());
        // Another series is not held up.
        assert!(gate.try_start(16, t0).is_some());
        drop(claim);
    }

    #[test]
    fn a_finished_refresh_is_tried_again_after_ten_minutes() {
        let gate = StaleRefreshGate::new();
        let t0 = Instant::now();
        drop(gate.try_start(15, t0).expect("first view starts a refresh"));
        assert!(gate.try_start(15, t0 + 5 * MINUTE).is_none());
        assert!(gate.try_start(15, t0 + 11 * MINUTE).is_some());
    }

    #[test]
    fn dropping_the_claim_marks_the_refresh_finished() {
        let gate = StaleRefreshGate::new();
        let t0 = Instant::now();
        let claim = gate.try_start(15, t0).unwrap();
        assert_eq!(
            entry(&gate, 15),
            Some(StaleRefresh {
                started_at: t0,
                in_flight: true
            })
        );
        drop(claim);
        assert_eq!(
            entry(&gate, 15),
            Some(StaleRefresh {
                started_at: t0,
                in_flight: false
            })
        );
    }

    #[tokio::test]
    async fn a_refresh_that_panics_is_finished_too() {
        let gate: &'static StaleRefreshGate = Box::leak(Box::new(StaleRefreshGate::new()));
        let claim = gate.try_start(15, Instant::now()).unwrap();
        let task = tokio::spawn(async move {
            let _claim = claim;
            panic!("refresh panicked");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert!(!entry(gate, 15).unwrap().in_flight);
    }

    #[test]
    fn old_finished_entries_are_pruned_and_running_ones_kept() {
        let gate = StaleRefreshGate::new();
        let t0 = Instant::now();
        for id in 1..=3 {
            drop(gate.try_start(id, t0).unwrap());
        }
        let running = gate.try_start(4, t0).unwrap();
        drop(gate.try_start(5, t0 + 11 * MINUTE).unwrap());
        let mut ids: Vec<i64> = gate.entries.lock().unwrap().keys().copied().collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![4, 5], "finished and old: pruned; running: kept");
        drop(running);
    }

    #[test]
    fn the_cap_clears_the_map_and_an_old_claim_leaves_a_new_entry_alone() {
        let gate = StaleRefreshGate::new();
        let t0 = Instant::now();
        let old = gate.try_start(0, t0).unwrap();
        for id in 1..STALE_REFRESH_CAP as i64 {
            drop(gate.try_start(id, t0).unwrap());
        }
        assert_eq!(gate.entries.lock().unwrap().len(), STALE_REFRESH_CAP);
        let t1 = t0 + Duration::from_secs(1);
        let _next = gate.try_start(-1, t1).unwrap();
        assert_eq!(gate.entries.lock().unwrap().len(), 1, "cleared at the cap");
        // Series 0's refresh is still running, but its entry went with
        // the clear: a view may start another, and the first one
        // finishing does not mark the second finished.
        let _again = gate.try_start(0, t1).unwrap();
        drop(old);
        assert!(entry(&gate, 0).unwrap().in_flight);
    }
}
