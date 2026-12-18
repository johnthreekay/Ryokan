//! /series/lookup, /series, /series/{id}, /command — the real Sonarr
//! resource surface.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde_json;

use crate::AppState;
use crate::handlers::arr_shared::LookupQuery;
use crate::models::log::LogCategory;
use crate::models::{config, series};
use crate::services::{anibridge, anilist, logger, monitoring as monitoring_service};

use super::helpers::{
    build_sonarr_series_from_search, build_sonarr_series_from_tracked, cached_detail_for,
    lookup_by_external_id, shim_ids,
};
use super::types::{AddSeriesBody, CommandBody, SonarrSeries, UpdateSeriesBody};

pub async fn series_lookup(
    State(state): State<AppState>,
    Query(params): Query<LookupQuery>,
) -> Result<Json<Vec<SonarrSeries>>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    if let Some(tvdb_id_str) = params.term.strip_prefix("tvdb:") {
        // TVDB ID lookup through the anibridge TVDB index.
        let tvdb_id: i64 = tvdb_id_str
            .trim()
            .parse()
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid ID".to_string()))?;

        return lookup_by_external_id(&state, &cfg, tvdb_id).await;
    }

    // Title search — search AniList and return results in Sonarr format.
    let results = anilist::search_anime(&params.term)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

    // One batched DB read keyed on every AL id we got back, instead of
    // N sequential round-trips per result. Seerr polls this endpoint
    // every connection-test and every search submission.
    let result_ids: Vec<i64> = results.iter().map(|r| r.id).collect();
    let db_by_id = series::get_by_anilist_ids(&state.db, &result_ids)
        .await
        .unwrap_or_default();

    let mut sonarr_results = Vec::new();
    for r in results {
        let db_series = db_by_id.get(&r.id);

        let stored = match db_series {
            Some(s) => series::tvdb_ids(&state.db, s.id).await.ok().flatten(),
            None => None,
        };
        let ids = shim_ids(stored, r.id, r.id_mal).await;
        let title = if !r.title_english.is_empty() {
            &r.title_english
        } else {
            &r.title_romaji
        };

        sonarr_results.push(
            build_sonarr_series_from_search(&state.db, &r, title, ids, db_series, &cfg).await,
        );
    }

    Ok(Json(sonarr_results))
}

/// GET /api/v3/series — list all tracked series.
/// `GET /api/v3/series` query. Sonarr filters by `tvdbId`; Seerr asks
/// with it before resetting a request whose series it didn't see in a
/// scan, so a list that ignored it read as "not in Sonarr".
#[derive(Debug, Default, serde::Deserialize)]
pub struct SeriesListQuery {
    #[serde(rename = "tvdbId")]
    pub tvdb_id: Option<i64>,
}

pub async fn list_series(
    State(state): State<AppState>,
    Query(query): Query<SeriesListQuery>,
) -> Result<Json<Vec<SonarrSeries>>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let stored = series::all_tvdb_ids(&state.db).await.unwrap_or_default();
    let mut results = Vec::new();
    for s in &tracked {
        let ids = shim_ids(stored.get(&s.id).copied(), s.anilist_id, s.mal_id).await;
        if query.tvdb_id.is_some_and(|want| want != ids.tvdb_id) {
            continue;
        }
        let detail = cached_detail_for(&state.db, s.id).await;
        results
            .push(build_sonarr_series_from_tracked(&state.db, s, detail.as_ref(), ids, &cfg).await);
    }

    Ok(Json(results))
}

/// GET /api/v3/series/{id} — get a single tracked series by Ryokan's internal ID.
pub async fn get_series(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<SonarrSeries>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let s = series::get_by_id(&state.db, id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))?;

    let stored = series::tvdb_ids(&state.db, s.id).await.ok().flatten();
    let ids = shim_ids(stored, s.anilist_id, s.mal_id).await;
    let detail = cached_detail_for(&state.db, s.id).await;
    Ok(Json(
        build_sonarr_series_from_tracked(&state.db, &s, detail.as_ref(), ids, &cfg).await,
    ))
}

/// The entries an add that names no season resolves to: every regular
/// season's, without the Specials (season 0). Sonarr's own "all" leaves
/// specials unmonitored, and here each one is a series of its own that
/// would be added monitored and searched. A show the mappings file only
/// under Specials still resolves to those entries rather than to a
/// title guess.
async fn whole_show_entries(tvdb_id: i64) -> Vec<anibridge::AnimeIds> {
    let mut entries: Vec<anibridge::AnimeIds> = Vec::new();
    for (season, ids) in anibridge::lookup_tvdb_seasons(tvdb_id).await {
        let listed = ids
            .anilist_id
            .is_some_and(|al| entries.iter().any(|e| e.anilist_id == Some(al)));
        if season != 0 && !listed {
            entries.push(ids);
        }
    }
    if entries.is_empty() {
        return anibridge::lookup_by_tvdb(tvdb_id, None).await;
    }
    entries
}

/// POST /api/v3/series — add a new series.
///
/// Seerr sends tvdbId which is a real TVDB ID. We map it to AniList/MAL via
/// anibridge, add the series to Ryokan's library, and return a Sonarr-format response.
pub async fn add_series(
    State(state): State<AppState>,
    Json(body): Json<AddSeriesBody>,
) -> Result<Json<SonarrSeries>, (StatusCode, String)> {
    let tvdb_id = body.tvdb_id.unwrap_or(0);

    // The seasons Seerr is requesting. One POST carries the whole
    // request, every season of it marked monitored (Seerr 3.5's
    // `MediaRequestSubscriber`), so a request for seasons 1 to 3 names
    // three. This read "the highest one" once, and seasons 1 and 2 were
    // never added.
    // Season 0 is the show's Specials: it never stands beside a real
    // season, but a request that monitors it alone is a request for
    // the Specials. Read as "no season", that request added every
    // entry of the show, monitored.
    let requested_seasons: Vec<i32> = body
        .seasons
        .as_ref()
        .map(|seasons| {
            let mut monitored: Vec<i32> = seasons
                .iter()
                .filter(|s| s.monitored)
                .map(|s| s.season_number)
                .collect();
            monitored.sort_unstable();
            monitored.dedup();
            if monitored.iter().any(|n| *n > 0) {
                monitored.retain(|n| *n > 0);
            }
            monitored
        })
        .unwrap_or_default();

    tracing::info!(
        "Seerr add_series: tvdb_id={}, title={:?}, requested_seasons={:?}, seasons={:?}",
        tvdb_id,
        body.title,
        requested_seasons,
        body.seasons,
    );

    // Resolve TVDB + season → AniList/MAL IDs via anibridge. Without
    // the mappings the id is not "unmapped", it is unknown: 503, never
    // the title-search fallback below.
    anibridge::require_loaded().await?;
    // No TMDB fallback: Seerr sends real TVDB ids, and one that equals
    // some anime's TMDB id would add the wrong show. An unmapped id goes
    // to the title search below.
    //
    // Each entry keeps the season it was found under, the lowest when
    // one entry spans several (a long-runner TVDB cuts into seasons).
    let mut anime_ids: Vec<anibridge::AnimeIds> = Vec::new();
    let mut season_of: Vec<Option<i32>> = Vec::new();
    if requested_seasons.is_empty() {
        anime_ids = whole_show_entries(tvdb_id).await;
        season_of = vec![None; anime_ids.len()];
    } else {
        let mut unmapped: Vec<i32> = Vec::new();
        for season in &requested_seasons {
            let entries = anibridge::lookup_by_tvdb(tvdb_id, Some(*season)).await;
            if entries.is_empty() {
                unmapped.push(*season);
            }
            for ids in entries {
                let listed = anime_ids.iter().any(|known| match ids.anilist_id {
                    Some(al) => known.anilist_id == Some(al),
                    None => known.anilist_id.is_none() && known.mal_id == ids.mal_id,
                });
                if !listed {
                    anime_ids.push(ids);
                    season_of.push(Some(*season));
                }
            }
        }
        // A season the mappings lack is left out of a request whose
        // other seasons resolved, with a line to find: Seerr goes on
        // showing it as requested. (When none resolved, the title
        // search below stands in, as for any unmapped show.)
        if !anime_ids.is_empty() && !unmapped.is_empty() {
            logger::warn(
                &state.db,
                LogCategory::Library,
                &format!(
                    "Seerr add: TVDB {tvdb_id} has no mapping for season {}",
                    unmapped
                        .iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                "The request's other seasons were added. Add this one from Add New.",
            )
            .await;
        }
    }

    // #26 — TMDB often models multi-cour anime as one flat season
    // (JJK, Bleach TYBW, Demon Slayer) so Seerr requests "season 1"
    // even when it covers 2–3 AL entries. Sort by AL ID ascending so
    // the earliest-aired cour is the "primary" we return to Seerr —
    // AL IDs are assigned chronologically at entry-creation time, so
    // this picks the right cour as the face of the request even though
    // all siblings get added below.
    let mut paired: Vec<(anibridge::AnimeIds, Option<i32>)> =
        anime_ids.into_iter().zip(season_of).collect();
    paired.sort_by_key(|(a, _)| a.anilist_id.unwrap_or(i64::MAX));
    let (anime_ids, season_of): (Vec<anibridge::AnimeIds>, Vec<Option<i32>>) =
        paired.into_iter().unzip();

    tracing::info!(
        "Anibridge resolved TVDB {} seasons {:?} → {} entries: {:?}",
        tvdb_id,
        requested_seasons,
        anime_ids.len(),
        anime_ids,
    );

    // #26 — Squashed-merge detection. >1 AL entry means TMDB collapsed
    // multiple cours into a single season; we fan out one Ryokan series
    // per AL entry so a single Seerr request seeds all the relevant
    // cours at once. Single-entry adds skip the fan-out path and behave
    // exactly as before.
    let is_squashed_merge = anime_ids.len() > 1;

    // Squashed-merge regrab shortcut: if every AL entry the anibridge
    // mapping returned is already present in Ryokan's DB, skip all
    // AL/Jikan detail fetches — the user has already added this
    // franchise once, Seerr is just re-asking. We still re-apply
    // monitoring and re-trigger auto-search below so a regrab from the
    // Seerr UI actually does something.
    let existing_siblings: Vec<Option<series::Series>> = {
        let mut v = Vec::with_capacity(anime_ids.len());
        for ids in &anime_ids {
            let row = if let Some(al) = ids.anilist_id {
                series::get_by_anilist_id(&state.db, al)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            } else if let Some(mal) = ids.mal_id {
                series::get_by_mal_id(&state.db, mal)
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            } else {
                None
            };
            v.push(row);
        }
        v
    };
    let all_exist = !anime_ids.is_empty() && existing_siblings.iter().all(|o| o.is_some());

    // Gather the series rows we ultimately apply monitoring + auto-search
    // to. For the regrab path this is populated from `existing_siblings`
    // directly. For the fresh (or partial-fresh) path each missing entry
    // takes the AL/Jikan fetch + upsert branch below.
    let mut processed: Vec<series::Series> = Vec::new();
    // The season each processed row was requested under, by row id.
    let mut row_season: std::collections::HashMap<i64, i32> = std::collections::HashMap::new();
    // The rows this request created. Only these take the request's
    // monitoring as it stands and get the post-add setup.
    let mut created_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
    // Used purely for the "Added via Seerr: <title>" log line so a regrab
    // doesn't claim to have "added" anything.
    let mut newly_added = 0_usize;
    // A row the title search below landed on that was already in the
    // library: the search is a guess, so it never gets this request's
    // TVDB ids.
    let mut found_by_title: Option<i64> = None;

    if all_exist {
        for (row, season) in existing_siblings.iter().zip(&season_of) {
            if let Some(row) = row {
                if let Some(season) = season {
                    row_season.insert(row.id, *season);
                }
                processed.push(row.clone());
            }
        }
        if is_squashed_merge {
            logger::info(
                &state.db,
                LogCategory::Library,
                &format!(
                    "Seerr regrab: TVDB {} seasons {:?} already mapped to {} existing series — skipping AL fetch",
                    tvdb_id, requested_seasons, processed.len()
                ),
                &format!("series_ids={:?}", processed.iter().map(|s| s.id).collect::<Vec<_>>()),
            ).await;
        }
    } else if !anime_ids.is_empty()
        && anime_ids
            .iter()
            .any(|a| a.anilist_id.is_some() || a.mal_id.is_some())
    {
        if is_squashed_merge {
            let al_ids: Vec<i64> = anime_ids.iter().filter_map(|a| a.anilist_id).collect();
            logger::info(
                &state.db,
                LogCategory::Library,
                &format!(
                    "Seerr add: TVDB {} seasons {:?} map to {} AniList entries — fanning out",
                    tvdb_id,
                    requested_seasons,
                    anime_ids.len()
                ),
                &format!("al_ids_sorted={:?}", al_ids),
            )
            .await;
        }

        // Pre-batch every still-missing AniList id into one
        // `Page(media(id_in:[]))` call so the per-entry loop below
        // hits DETAIL_CACHE instead of issuing N sequential GraphQL
        // queries. A 7-entry fan-out becomes 1 round-trip + 7 cache
        // hits instead of 7 throttled-serial round-trips.
        let prefetch_ids: Vec<i64> = anime_ids
            .iter()
            .zip(existing_siblings.iter())
            .filter_map(|(ids, existing)| {
                if existing.is_some() {
                    None
                } else {
                    ids.anilist_id.filter(|id| *id > 0)
                }
            })
            .collect();
        if !prefetch_ids.is_empty()
            && let Err(e) = anilist::get_anime_details_batch(&prefetch_ids).await
        {
            tracing::debug!("Seerr add: AL batch prefetch failed (per-id loop will retry): {e}");
        }

        for ((ids, existing), season) in anime_ids.iter().zip(existing_siblings).zip(&season_of) {
            // Skip entries that already exist — regrab-within-fresh case.
            // A partial fan-out (user added JJK S1 manually last month, now
            // Seerr adds JJK) shouldn't re-fetch S1's detail.
            if let Some(row) = existing {
                if let Some(season) = season {
                    row_season.insert(row.id, *season);
                }
                processed.push(row);
                continue;
            }
            if ids.anilist_id.is_none() && ids.mal_id.is_none() {
                continue;
            }

            let detail_result = if let Some(al_id) = ids.anilist_id {
                match anilist::get_anime_detail(al_id).await {
                    Ok(d) => Ok(d),
                    Err(_) if ids.mal_id.is_some() => {
                        crate::services::jikan::get_anime_detail_cached(ids.mal_id.unwrap()).await
                    }
                    Err(e) => Err(e),
                }
            } else if let Some(mal_id) = ids.mal_id {
                crate::services::jikan::get_anime_detail_cached(mal_id).await
            } else {
                unreachable!("checked above");
            };

            let detail = match detail_result {
                Ok(d) => d,
                Err(e) => {
                    // In a squashed fan-out, a single sibling's detail
                    // fetch failing shouldn't nuke the whole add — log
                    // it and keep going. For a single-entry add this
                    // leaves `processed` empty and we fall through to
                    // the error return below.
                    logger::warn(
                        &state.db,
                        LogCategory::Library,
                        &format!(
                            "Seerr add: skipped AL entry {:?} / MAL {:?} after detail fetch failure",
                            ids.anilist_id, ids.mal_id
                        ),
                        &e,
                    ).await;
                    continue;
                }
            };

            // AniList unreachable, MAL data in hand: the MAL entry may be
            // one AniList split (#292), and `upsert` would hand back the
            // sibling's row for this request.
            if let (Some(al_id), Some(mal_id), true) =
                (ids.anilist_id, detail.id_mal, detail.id <= 0)
                && let Some(sibling) =
                    series::other_anilist_entry_on_mal_id(&state.db, al_id, mal_id)
                        .await
                        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            {
                logger::warn(
                    &state.db,
                    LogCategory::Library,
                    &format!(
                        "Seerr add: skipped AniList {al_id}. AniList is unavailable, and its MyAnimeList entry is also {} in the library.",
                        sibling.title
                    ),
                    &format!("mal_id={mal_id}, sibling_series_id={}. Request it again once AniList answers.", sibling.id),
                )
                .await;
                continue;
            }

            let title = if !detail.title_english.is_empty() {
                &detail.title_english
            } else {
                &detail.title_romaji
            };
            let (id, created) = series::upsert(
                &state.db,
                series::SeriesCore {
                    anilist_id: detail.id,
                    mal_id: detail.id_mal,
                    title,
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
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

            let s = series::get_by_id(&state.db, id)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
                .ok_or((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Series not found after insert".to_string(),
                ))?;
            if let Some(season) = season {
                row_season.insert(s.id, *season);
            }
            if created {
                created_ids.insert(s.id);
            }
            processed.push(s);
            newly_added += 1;
        }
    } else {
        // No anibridge mapping — fall back to AniList title search.
        // Single-path only: we have nothing to fan out over.
        let search_title = body.title.as_deref().unwrap_or("");
        if search_title.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("No mapping for TVDB ID {} and no title provided", tvdb_id),
            ));
        }
        tracing::info!(
            "No anibridge mapping for TVDB {}; searching AniList for '{}'",
            tvdb_id,
            search_title
        );

        let results = anilist::search_anime(search_title)
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

        let best = results.first().ok_or((
            StatusCode::NOT_FOUND,
            format!("No AniList results for '{}'", search_title),
        ))?;

        let detail = anilist::get_anime_detail(best.id)
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

        let title = if !detail.title_english.is_empty() {
            &detail.title_english
        } else {
            &detail.title_romaji
        };
        let (id, created) = series::upsert(
            &state.db,
            series::SeriesCore {
                anilist_id: detail.id,
                mal_id: detail.id_mal,
                title,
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
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if created {
            created_ids.insert(id);
        } else {
            found_by_title = Some(id);
        }

        let s = series::get_by_id(&state.db, id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .ok_or((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Series not found after insert".to_string(),
            ))?;
        processed.push(s);
        newly_added += 1;
    }

    if processed.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            format!("No usable AniList/MAL mapping for TVDB ID {}", tvdb_id),
        ));
    }

    // Remember the TVDB show Seerr knows these series by, so the shim
    // reports it even for a show the mappings don't have (the title
    // search above). The season is the one the entry was requested
    // under, else the one requested when there is only one (the title
    // search), else the mappings' season for the entry (0 for
    // Specials), else 1. A pair already stored is kept
    // (`set_tvdb_ids_if_unset`): a season 2 request the mappings don't
    // know yet could otherwise title-search its way onto the season 1
    // row and move it to season 2 for good.
    if tvdb_id > 0 {
        let only_requested = match requested_seasons.as_slice() {
            [season] => Some(*season),
            _ => None,
        };
        for s in processed.iter().filter(|s| Some(s.id) != found_by_title) {
            let season = match row_season.get(&s.id).copied().or(only_requested) {
                Some(season) => season,
                None => anibridge::resolve_tvdb(s.anilist_id, s.mal_id)
                    .await
                    .filter(|(mapped, _)| *mapped == tvdb_id)
                    .map(|(_, season)| season)
                    .unwrap_or(1),
            };
            let _ = series::set_tvdb_ids_if_unset(&state.db, s.id, tvdb_id, season).await;
        }
    }

    // Set monitoring based on what Seerr requested, on every series of
    // the request: each requested season, and each cour of a season
    // TMDB keeps as one. A series that was here before the request
    // keeps the mode and the episodes its owner set
    // (`monitoring::apply_request`).
    let should_monitor = if requested_seasons.is_empty() {
        body.monitored.unwrap_or(true)
    } else {
        true
    };
    for s in &processed {
        let _ = monitoring_service::apply_request(
            &state.db,
            s.id,
            created_ids.contains(&s.id),
            should_monitor,
            false,
        )
        .await;
    }

    // What an add from the Add New page starts: the metadata fetch, the
    // air dates and the classify scan. Without it a requested series
    // had no cached detail (so RSS matched it by its bare titles), no
    // episode list and no place on the calendar until the 12-hour
    // sweeps reached it. After the monitoring: the metadata task gives
    // the episodes it brings their rows once the count and air dates
    // are in.
    // The new series of one request are hydrated as a group: one
    // question for their air dates, and one franchise walk they share.
    let created: Vec<series::Series> = processed
        .iter()
        .filter(|s| created_ids.contains(&s.id))
        .cloned()
        .collect();
    let mut hydrating: std::collections::HashMap<i64, tokio::task::JoinHandle<()>> =
        crate::services::library_add::start_hydration_group(&state, &created)
            .into_iter()
            .collect();

    if newly_added > 0 {
        let primary_title = &processed[0].title;
        let added_ids: Vec<i64> = processed.iter().map(|s| s.id).collect();
        logger::info(
            &state.db,
            LogCategory::Library,
            &format!(
                "Added via Seerr: {}{}",
                primary_title,
                if is_squashed_merge {
                    format!(
                        " (+{} sibling cour{})",
                        processed.len().saturating_sub(1),
                        if processed.len() == 2 { "" } else { "s" }
                    )
                } else {
                    String::new()
                }
            ),
            &format!(
                "tvdb_id={}, series_ids={:?}, newly_added={}",
                tvdb_id, added_ids, newly_added
            ),
        )
        .await;
    }

    // Auto-search if requested. Each sibling in a fan-out gets its own
    // spawned auto-search — the grab-time hydration hook inside
    // `auto_search_series` will lazily walk each series' PREQUEL chain
    // and set `cumulative_prior_episodes` on first run so absolute-
    // numbered releases route to the right cour.
    if body
        .add_options
        .as_ref()
        .and_then(|o| o.search_for_missing_episodes)
        .unwrap_or(false)
    {
        for s in &processed {
            // A new series is searched once its metadata is in: what is
            // monitored and what has aired is only known then.
            if let Some(hydrated) = hydrating.remove(&s.id) {
                let state = state.clone();
                let id = s.id;
                tokio::spawn(async move {
                    let _ = hydrated.await;
                    super::super::library::search::queue_shim_search(
                        state,
                        id,
                        std::time::Duration::ZERO,
                    )
                    .await;
                });
                continue;
            }
            super::super::library::search::queue_shim_search(
                state.clone(),
                s.id,
                std::time::Duration::from_secs(2),
            )
            .await;
        }
    }

    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

    // Return the primary (earliest AL ID) as the Sonarr payload. Seerr
    // keys off tvdb_id, not the Ryokan series id, so a single response
    // representing the whole request is what it expects — the sibling
    // cours exist in Ryokan's DB but don't need to be reflected in the
    // Sonarr response shape.
    let primary = &processed[0];
    let detail = cached_detail_for(&state.db, primary.id).await;
    let stored = series::tvdb_ids(&state.db, primary.id).await.ok().flatten();
    let ids = shim_ids(stored, primary.anilist_id, primary.mal_id).await;
    Ok(Json(
        build_sonarr_series_from_tracked(&state.db, primary, detail.as_ref(), ids, &cfg).await,
    ))
}

/// PUT /api/v3/series — update an existing series.
pub async fn update_series(
    State(state): State<AppState>,
    Json(body): Json<UpdateSeriesBody>,
) -> Result<Json<SonarrSeries>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let s = series::get_by_id(&state.db, body.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))?;

    // Update monitoring. A series that already monitors its own
    // episodes is "monitored" to Seerr whatever its mode, and stays as
    // it is (`monitoring::apply_request`).
    if let Some(monitored) = body.monitored {
        let _ = monitoring_service::apply_request(&state.db, s.id, false, monitored, true).await;
    }

    logger::info(
        &state.db,
        LogCategory::Library,
        &format!("Updated via Seerr: {}", s.title),
        &format!("id={}, monitored={:?}", s.id, body.monitored),
    )
    .await;

    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

    let stored = series::tvdb_ids(&state.db, s.id).await.ok().flatten();
    let ids = shim_ids(stored, s.anilist_id, s.mal_id).await;
    let detail = cached_detail_for(&state.db, s.id).await;
    Ok(Json(
        build_sonarr_series_from_tracked(&state.db, &s, detail.as_ref(), ids, &cfg).await,
    ))
}

/// POST /api/v3/command — execute a command. Seerr sends SeriesSearch.
pub async fn execute_command(
    State(state): State<AppState>,
    Json(body): Json<CommandBody>,
) -> Json<serde_json::Value> {
    let name = body.name.unwrap_or_default();

    if name == "SeriesSearch"
        && let Some(series_id) = body.series_id
    {
        super::super::library::search::queue_shim_search(
            state.clone(),
            series_id,
            std::time::Duration::ZERO,
        )
        .await;
    }

    Json(serde_json::json!({
        "id": 1,
        "name": name,
        "commandName": name,
        "status": "queued",
        "queued": crate::services::datetime::rfc3339(crate::services::datetime::now()),
    }))
}
