//! `/series/lookup`, `/series`, `/series/{id}` and `/command`.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use serde_json;

use crate::AppState;
use crate::handlers::arr_shared::LookupQuery;
use crate::handlers::arr_system;
use crate::handlers::arr_title_match::{self, Found, Wanted};
use crate::models::log::LogCategory;
use crate::models::{config, series};
use crate::services::{anibridge, anilist, logger, monitoring as monitoring_service, rss};

use super::helpers::{
    build_sonarr_series_from_search, build_sonarr_series_from_tracked, cached_detail_for,
    library_row, library_rows, lookup_by_external_id, shim_ids,
};
use super::types::{AddSeriesBody, CommandBody, SonarrSeries, UpdateSeriesBody};

pub async fn series_lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<LookupQuery>,
) -> Result<Json<Vec<SonarrSeries>>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    if let Some(tvdb_id_str) = params.term.strip_prefix("tvdb:") {
        let tvdb_id: i64 = tvdb_id_str
            .trim()
            .parse()
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid ID".to_string()))?;

        return lookup_by_external_id(&state, &cfg, tvdb_id).await;
    }

    if let Some(title) = params.library_title(&headers)? {
        let db_error = |e: sqlx::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        let named = rss::series_named_by(&state.db, title)
            .await
            .map_err(db_error)?;
        let row = match named {
            Some((series, _)) => library_row(&state.db, series.id).await.map_err(db_error)?,
            None => None,
        };
        return Ok(Json(match row {
            Some(row) => vec![row.resource(&state.db, &cfg).await],
            None => vec![],
        }));
    }

    // Title search on AniList.
    let results = anilist::search_anime(&params.term)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

    // One DB read for every result's AniList id: Seerr calls this on every
    // connection test and search.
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

/// `GET /api/v3/series` query. Sonarr filters by `tvdbId`; Seerr asks with
/// it before resetting a request whose series its scan didn't see, so the
/// filter must be honored.
#[derive(Debug, Default, serde::Deserialize)]
pub struct SeriesListQuery {
    #[serde(rename = "tvdbId")]
    pub tvdb_id: Option<i64>,
}

/// GET /api/v3/series: every library series.
pub async fn list_series(
    State(state): State<AppState>,
    Query(query): Query<SeriesListQuery>,
) -> Result<Json<Vec<SonarrSeries>>, (StatusCode, String)> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();
    let rows = library_rows(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut results = Vec::new();
    for row in &rows {
        if query.tvdb_id.is_none_or(|want| want == row.ids.tvdb_id) {
            results.push(row.resource(&state.db, &cfg).await);
        }
    }

    Ok(Json(results))
}

/// GET /api/v3/series/{id}, by Ryokan's internal id.
pub async fn get_series(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<SonarrSeries>, (StatusCode, String)> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();
    let row = library_row(&state.db, id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))?;
    Ok(Json(row.resource(&state.db, &cfg).await))
}

/// What a request's seasons ask for of one entry.
#[derive(Clone)]
struct AskedFor {
    /// The lowest of them.
    season: i32,
    episodes: anibridge::AskedEpisodes,
}

/// The entries an add that names no season resolves to: every regular
/// season's, without the Specials. Sonarr's "all" leaves specials
/// unmonitored, and here each would be its own series, added monitored and
/// searched. A show the mappings file only under Specials still resolves to
/// those entries rather than to a title guess.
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

/// POST /api/v3/series: add a series. Seerr's `tvdbId` is a real TVDB id,
/// mapped to AniList / MAL through anibridge.
///
/// Seerr waits 10 seconds, and a request of many entries takes longer on a
/// slow AniList. It is finished without Seerr then, and a Retry finds every
/// series of it.
pub async fn add_series(
    State(state): State<AppState>,
    Json(body): Json<AddSeriesBody>,
) -> Result<Json<SonarrSeries>, (StatusCode, String)> {
    crate::handlers::grab::outlive_request(add_requested(state, body)).await
}

/// Monitor of a series what the request names of it: each requested season,
/// and each cour of a season TMDB keeps as one. Of a series that is several
/// seasons only the requested ones' episodes. A series here before the
/// request keeps its mode and episodes (`monitoring::apply_request`).
async fn monitor_as_asked(
    state: &AppState,
    body: &AddSeriesBody,
    requested_seasons: &[i32],
    series_id: i64,
    created: bool,
    asked: Option<&AskedFor>,
) {
    let _ = if requested_seasons.is_empty() {
        let monitored = body.monitored.unwrap_or(true);
        monitoring_service::apply_request(&state.db, series_id, created, monitored, false).await
    } else {
        // Found by title: nothing says what of it the seasons are.
        let asked = asked.map_or(&anibridge::AskedEpisodes::Unknown, |asked| &asked.episodes);
        monitoring_service::apply_season_request(&state.db, series_id, created, asked).await
    };
}

async fn add_requested(
    state: AppState,
    body: AddSeriesBody,
) -> Result<Json<SonarrSeries>, (StatusCode, String)> {
    let tvdb_id = body.tvdb_id.unwrap_or(0);

    // The seasons Seerr requests: one POST carries the whole request with
    // every requested season marked monitored (Seerr 3.5's
    // `MediaRequestSubscriber`), and each one is added. Season 0 (Specials)
    // never stands beside a real season, but a request that monitors it
    // alone is a request for the Specials, not for the whole show.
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

    // Without the mappings the id is unknown, not unmapped: 503, never the
    // title-search fallback below.
    anibridge::require_loaded().await?;

    // Seerr marks the requested seasons in the list the lookup gave it, so
    // one the list lacks arrives as seasons with none monitored. That names
    // a season Ryokan can't place, not the whole show. Refused, Seerr marks
    // the request failed.
    let lists_seasons = body.seasons.as_ref().is_some_and(|s| !s.is_empty());
    if lists_seasons && requested_seasons.is_empty() && body.monitored != Some(false) {
        let listed: Vec<i32> = body
            .seasons
            .iter()
            .flatten()
            .map(|s| s.season_number)
            .collect();
        let title = match body.title.as_deref() {
            Some(title) if !title.is_empty() => title.to_string(),
            _ => format!("TVDB {tvdb_id}"),
        };
        logger::warn(
            &state.db,
            LogCategory::Library,
            &format!(
                "Seerr add: nothing added for {title}. The requested season is not one Ryokan knows for this show."
            ),
            &format!("tvdb_id={tvdb_id}, known seasons={listed:?}. Add the season from Add New."),
        )
        .await;
        return Err((
            StatusCode::BAD_REQUEST,
            "The requested season is not one Ryokan knows for this show, so nothing was added. Add it from Add New in Ryokan.".to_string(),
        ));
    }

    // No TMDB fallback: one that equals some anime's TMDB id would add the
    // wrong show. An unmapped id goes to the title search below.
    //
    // Each entry keeps the season it was found under, the lowest when one
    // entry spans several (long runners are cut into seasons), and which of
    // its episodes the requested ones hold.
    let mut anime_ids: Vec<anibridge::AnimeIds> = Vec::new();
    let mut season_of: Vec<Option<AskedFor>> = Vec::new();
    if requested_seasons.is_empty() {
        anime_ids = whole_show_entries(tvdb_id).await;
        season_of = vec![None; anime_ids.len()];
    } else {
        let numbers = config::get_sonarr_season_numbers(&state.db).await;
        let anibridge::RequestedSeasons {
            entries,
            unmapped,
            read_as_tvdb,
        } = anibridge::entries_of_seasons(tvdb_id, &requested_seasons, numbers).await;
        for entry in entries {
            anime_ids.push(entry.ids);
            season_of.push(Some(AskedFor {
                season: entry.season,
                episodes: entry.episodes,
            }));
        }
        if !read_as_tvdb.is_empty() {
            logger::warn(
                &state.db,
                LogCategory::Library,
                &format!(
                    "Seerr add: TMDB has no season {} of TVDB {tvdb_id}, so TheTVDB's was added",
                    read_as_tvdb
                        .iter()
                        .map(|n| n.to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                "If Seerr takes its series metadata from TheTVDB, set Season numbers to TheTVDB in Settings → Connections.",
            )
            .await;
        }
        // A season the mappings lack is skipped when others resolved, with
        // a log line, since Seerr keeps showing it as requested. When none
        // resolved, the title search below stands in.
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

    // TMDB often keeps several cours as one season (JJK, Bleach TYBW), so
    // "season 1" can cover several AniList entries. Sorted by AniList id
    // (assigned in creation order) so the earliest cour is the one returned
    // to Seerr; every sibling is still added.
    let mut paired: Vec<(anibridge::AnimeIds, Option<AskedFor>)> =
        anime_ids.into_iter().zip(season_of).collect();
    paired.sort_by_key(|(a, _)| a.anilist_id.unwrap_or(i64::MAX));
    let (anime_ids, season_of): (Vec<anibridge::AnimeIds>, Vec<Option<AskedFor>>) =
        paired.into_iter().unzip();

    tracing::info!(
        "Anibridge resolved TVDB {} seasons {:?} → {} entries: {:?}",
        tvdb_id,
        requested_seasons,
        anime_ids.len(),
        anime_ids,
    );

    // More than one entry: one Ryokan series per entry, all from this one
    // request.
    let is_squashed_merge = anime_ids.len() > 1;

    // Every entry already in the library: Seerr is asking again, so skip
    // the detail fetches but still re-apply monitoring and search.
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

    // The rows monitoring and search apply to: the existing siblings, or
    // each missing entry fetched and upserted below.
    let mut processed: Vec<series::Series> = Vec::new();
    // What of each processed row was requested, by row id.
    let mut row_season: std::collections::HashMap<i64, AskedFor> = std::collections::HashMap::new();
    // The rows this request created. Only these take the request's
    // monitoring as it stands and get the post-add setup.
    let mut created_ids: std::collections::HashSet<i64> = std::collections::HashSet::new();
    // Only for the "Added via Seerr" log line.
    let mut newly_added = 0_usize;
    // An existing row the title search landed on: a guess, so it never gets
    // this request's TVDB ids.
    let mut found_by_title: Option<i64> = None;

    if all_exist {
        for (row, season) in existing_siblings.iter().zip(&season_of) {
            if let Some(row) = row {
                if let Some(season) = season {
                    row_season.insert(row.id, season.clone());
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

        // One batched `Page(media(id_in:[]))` call for every missing id, so
        // the loop below reads DETAIL_CACHE instead of making a throttled
        // request per entry.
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
            // Already in the library (a partial fan-out): no fetch.
            if let Some(row) = existing {
                if let Some(season) = season {
                    row_season.insert(row.id, season.clone());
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
                    // One sibling failing doesn't fail a fan-out. For a
                    // single-entry add, `processed` stays empty and the
                    // error return below fires.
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
            // one AniList split, and `upsert` would return the sibling's
            // row.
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
            let (id, created) = crate::services::library_add::upsert_series(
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
                row_season.insert(s.id, season.clone());
            }
            // With its row, not after the last one: a request cut off in
            // between leaves this one done, and the next sees a series that
            // was here before.
            if created {
                created_ids.insert(s.id);
                let asked = season.as_ref();
                monitor_as_asked(&state, &body, &requested_seasons, s.id, true, asked).await;
            }
            processed.push(s);
            newly_added += 1;
        }
    } else {
        // No mapping: the AniList entry of that title, if there is one.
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

        // Seerr's word that it is no anime. A live-action remake has the
        // anime's own title.
        let other_type = body
            .series_type
            .as_deref()
            .filter(|kind| !kind.is_empty() && !kind.eq_ignore_ascii_case("anime"));
        let found = match other_type {
            Some(kind) => Found::Nothing(format!("Seerr sent it as a {kind} series, not as anime")),
            None => arr_title_match::find(search_title, Wanted::Series { tvdb_id })
                .await
                .map_err(|e| (StatusCode::BAD_GATEWAY, e))?,
        };
        let best = match found {
            Found::Entry(id) => id,
            Found::Nothing(why) => {
                let id = format!("tvdb_id={tvdb_id}");
                return Err(arr_title_match::refuse(&state.db, search_title, &id, &why).await);
            }
        };

        let detail = anilist::get_anime_detail(best)
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

        let title = if !detail.title_english.is_empty() {
            &detail.title_english
        } else {
            &detail.title_romaji
        };
        let (id, created) = crate::services::library_add::upsert_series(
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
            monitor_as_asked(&state, &body, &requested_seasons, id, true, None).await;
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

    // Store the TVDB show Seerr knows these series by, so the shim reports
    // it even for a show the mappings lack. The season is the entry's
    // requested season, else the only requested one (title search), else
    // the mappings' season (0 for Specials), else 1. A stored pair is kept
    // (`set_tvdb_ids_if_unset`): otherwise an unmapped season 2 request
    // could title-search onto the season 1 row and move it to season 2.
    if tvdb_id > 0 {
        let only_requested = match requested_seasons.as_slice() {
            [season] => Some(*season),
            _ => None,
        };
        for s in processed.iter().filter(|s| Some(s.id) != found_by_title) {
            let asked = row_season.get(&s.id).map(|asked| asked.season);
            let season = match asked.or(only_requested) {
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

    for s in processed.iter().filter(|s| !created_ids.contains(&s.id)) {
        let asked = row_season.get(&s.id);
        monitor_as_asked(&state, &body, &requested_seasons, s.id, false, asked).await;
    }

    // What an Add New add starts (metadata, air dates, classify scan), so a
    // requested series has its detail, episodes and calendar place without
    // waiting for the 12-hour sweeps. Runs after the monitoring, so the
    // episodes the metadata brings get their rows. A request's new series
    // hydrate as a group: one air-date query, one shared franchise walk.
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

    // Search if requested, each series on its own.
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
                let owed = series::OwedSearch::Requested;
                super::super::library::crud::follow_new_series(&state, s.id, owed, hydrated).await;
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

    // Return the primary (earliest AniList id): Seerr keys on the TVDB id
    // and expects one series per request.
    let primary = &processed[0];
    let detail = cached_detail_for(&state.db, primary.id).await;
    let stored = series::tvdb_ids(&state.db, primary.id).await.ok().flatten();
    let ids = shim_ids(stored, primary.anilist_id, primary.mal_id).await;
    Ok(Json(
        build_sonarr_series_from_tracked(&state.db, primary, detail.as_ref(), ids, &cfg).await,
    ))
}

/// PUT /api/v3/series: update an existing series.
pub async fn update_series(
    State(state): State<AppState>,
    Json(body): Json<UpdateSeriesBody>,
) -> Result<Json<SonarrSeries>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let s = series::get_by_id(&state.db, body.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))?;

    // A series that already monitors its own episodes is "monitored" to
    // Seerr whatever its mode, and stays as it is
    // (`monitoring::apply_request`).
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

/// POST /api/v3/command. Seerr sends `SeriesSearch`, and Bazarr
/// `RescanSeries` when it has saved a subtitle.
pub async fn execute_command(
    State(state): State<AppState>,
    Json(body): Json<CommandBody>,
) -> Json<serde_json::Value> {
    let name = body.name.unwrap_or_default();

    if let Some(series_id) = body.series_id {
        match name.as_str() {
            "SeriesSearch" => {
                super::super::library::search::queue_shim_search(
                    state.clone(),
                    series_id,
                    std::time::Duration::ZERO,
                )
                .await;
            }
            "RescanSeries" => arr_system::rescan(&state, series_id),
            _ => {}
        }
    }

    Json(arr_system::queued_command(&name))
}
