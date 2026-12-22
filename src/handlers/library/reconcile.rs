//! Series-row resolution and metadata reconciliation: turns a request's
//! series id into (tracked row, provider id, detail), and promotes
//! MAL-fallback rows to AniList once AniList knows the entry.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use sqlx::SqlitePool;

use crate::models::log::LogCategory;
use crate::models::{config, mal_entry_titles, metadata_cache, series};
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

/// Series that have had grab-time PREQUEL hydration tried in this process,
/// so `maybe_hydrate_cumulative_offset` doesn't rerun on every search when
/// the answer was legitimately 0 or AniList throttled. A restart or the
/// `metadata_refresh` sweep tries again.
static HYDRATED_CUMULATIVE: LazyLock<Mutex<HashSet<i64>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// How long after a stale-series refresh started before a view may start
/// another. A success keeps the cache fresh for 12 hours, so this only
/// paces retries of a failure.
const STALE_REFRESH_RETRY: Duration = Duration::from_secs(10 * 60);

/// Past this many entries [`STALE_REFRESHES`] is cleared whole. Finished
/// entries older than [`STALE_REFRESH_RETRY`] are pruned, so in practice it
/// holds no more than the library.
const STALE_REFRESH_CAP: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq)]
struct StaleRefresh {
    started_at: Instant,
    in_flight: bool,
}

/// The background refreshes `resolve_series_context_raw` starts for a
/// stale `series_metadata_cache` row, by series id: one at a time per
/// series. Every page, poll, search and grab resolves a series, and one
/// refresh each piled up in the AniList pacer (2.2 s a turn), starving
/// interactive requests. Bounded by [`STALE_REFRESH_CAP`] and the prune in
/// `try_start`.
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

/// Grab-time hydration of `cumulative_prior_episodes`.
///
/// The Seerr fan-out in `sonarr_compat::add_series` adds sibling series
/// without walking each PREQUEL chain (it would stall the response), so
/// the walk waits for the first search, which needs the offset anyway.
///
/// Runs only when the stored offset is 0 and the detail lists a TV
/// PREQUEL, or a PREQUEL sharing the series' MAL id. A first cour with no
/// such prequel (JJK S1, whose prequel is the movie JJK 0) has 0 already.
/// Tried once per series per process (`HYDRATED_CUMULATIVE`).
pub(super) async fn maybe_hydrate_cumulative_offset(
    db: &SqlitePool,
    tracked: Option<series::Series>,
    detail: &anilist::AnimeDetail,
) -> Option<series::Series> {
    let t = tracked?;
    if t.cumulative_prior_episodes != 0 {
        return Some(t);
    }
    // A curated anime-relations rule answers without the AniList walk,
    // even when AniList lists no TV prequel (the gap the rules fill). The
    // rule's source entry is cached so the search can read its aliases.
    if let Some(rule) = anime_relations::offset_for_entry(db, t.anilist_id, t.mal_id).await {
        let tag_season = anime_relations::OffsetSource::Rule(rule)
            .tag_season_to_store(&t, t.anilist_id, rule.episodes)
            .await;
        return match series::update_cumulative_prior_episodes(
            db,
            t.id,
            rule.episodes,
            crate::services::numbering::OffsetSource::Rule,
            tag_season,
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
    // A prequel AniList split out of the same MAL entry (Steel Ball Run
    // 1st STAGE for 2nd - 3rd STAGE, both ONA) can set the offset too. A
    // TV prequel that aired after the series (story order) adds nothing,
    // as in the walk.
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

/// The series a `/series/{id}` request names: an internal id, or with
/// `by_anilist` (`?by=anilist`) an AniList id. Unmarked ids are tried as
/// internal first, so AniList ids must carry the marker (Cowboy Bebop is
/// AniList 1).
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
    // An unmarked id that is no library id is read as an AniList id, for
    // calls an untracked series page makes without the marker. Never for a
    // removed series' id (`was_a_library_id`).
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

/// The library has issued `id` to a series at some point: it is at or below
/// the `sqlite_sequence` high-water mark (AUTOINCREMENT keeps it past
/// deletes). Such an id with no row is a removed series, sent by a page
/// left open on it. Read as an AniList id it would hit another series
/// (library ids and the classics' AniList ids are both small), and a grab
/// or delete would land there.
async fn was_a_library_id(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let highest: Option<i64> =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'series'")
            .fetch_optional(db)
            .await?;
    Ok(id > 0 && highest.is_some_and(|highest| id <= highest))
}

/// [`resolve_series_context`] for endpoints that need only the tracked row,
/// such as the 5-second progress poll: one or two `series::get_by_*`
/// queries (internal id, then AniList id unless `was_a_library_id`), no
/// metadata, no fallback.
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

    // Every AniList entry on the MAL id, with full detail. More than one
    // means AniList split the MAL entry: nothing says which part the
    // user's files are, so the row stays a MAL series rather than guess.
    let mut found = anilist::find_anime_details_by_mal_id(mal_id).await.ok()?;
    if found.len() > 1 {
        // An add of one of those entries must not take this row over either.
        let _ = mal_entry_titles::mark_split(db, &existing).await;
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
    // One entry, whatever an earlier answer said: the row is that entry.
    let _ = mal_entry_titles::forget(db, mal_id).await;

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

    // The row has the AniList id now, but `series_metadata_cache` still
    // holds the MAL detail (`id < 0`), which the page reads to pick the
    // MAL or AniList link. Overwrite it. Best-effort: the next refresh
    // fixes a failure, since `series.anilist_id` is already right.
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
    // A removed series' id names no anime. Read as an AniList id, a page
    // still open on the series would search that entry and send its
    // releases to the download client.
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
                                // Kitsu's MAL mapping (one exact request) before
                                // the title search (one to four fuzzy ones).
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
                        // Kitsu's MAL mapping (one exact request) before the
                        // title search (one to four fuzzy ones).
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
        // AniList id first: a MAL id can name several AniList entries,
        // and only a MAL-fallback row of it is this series.
        db_series = series::get_by_anilist_id(db, detail.id)
            .await
            .ok()
            .flatten();
        if db_series.is_none()
            && let Some(mid) = detail.id_mal
        {
            db_series = crate::services::library_add::mal_row_for_entry(db, detail.id, mid)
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
    // Don't pre-warm the Jikan episode cache here: `build_episodes` calls
    // `jikan::fetch_episode_titles_for_detail` itself.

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

/// Sets each item's cover URL to its cached `/media/art/...` URL, when
/// `series-<id>-cover` has one, in one batch query.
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
        // Internal id 1 is another show and Cowboy Bebop (AniList 1) is
        // internal id 2. The relation card links `/series/1?by=anilist`.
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

    /// A page left open on a removed series keeps sending its library id,
    /// which must not resolve as the AniList id of another series.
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
        // Series 0's entry went with the clear while its refresh runs: a
        // view may start another, and the old claim's drop must not mark
        // the new one finished.
        let _again = gate.try_start(0, t1).unwrap();
        drop(old);
        assert!(entry(&gate, 0).unwrap().in_flight);
    }
}
