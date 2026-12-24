//! `/movie/lookup`, `/movie`, `/movie/{id}` and `/command`.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
};
use serde_json::{Value, json};

use crate::AppState;
use crate::handlers::arr_shared::{LookupQuery, ParseQuery};
use crate::handlers::arr_system;
use crate::handlers::arr_title_match::{self, Found, Wanted};
use crate::models::log::LogCategory;
use crate::models::{config, series};
use crate::services::{
    anibridge, anilist, logger, monitoring as monitoring_service, release_title, rss,
};

use super::helpers::{
    build_radarr_movie_from_search, build_radarr_movie_from_tracked, cached_detail_for, film_file,
    lookup_by_tmdb_id,
};
use super::types::{AddMovieBody, RadarrCommandBody, RadarrMovie, UpdateMovieBody};

pub async fn movie_lookup(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<LookupQuery>,
) -> Result<Json<Vec<RadarrMovie>>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    if let Some(tmdb_id_str) = params.term.strip_prefix("tmdb:") {
        let tmdb_id: i64 = tmdb_id_str
            .trim()
            .parse()
            .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid TMDB ID".to_string()))?;

        return lookup_by_tmdb_id(&state, &cfg, tmdb_id).await;
    }

    if let Some(title) = params.library_title(&headers)? {
        let film = named_film(&state, title).await?;
        return Ok(Json(film.into_iter().collect()));
    }

    // Title search fallback.
    let results = anilist::search_anime(&params.term)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

    let mut movies = Vec::new();
    for r in results {
        let db_series = series::get_by_anilist_id(&state.db, r.id)
            .await
            .ok()
            .flatten();

        let tmdb_id = anibridge::resolve_tmdb_movie_id(r.id, r.id_mal).await;
        let title = if !r.title_english.is_empty() {
            &r.title_english
        } else {
            &r.title_romaji
        };

        movies.push(
            build_radarr_movie_from_search(&r, title, tmdb_id, db_series.as_ref(), &cfg).await,
        );
    }

    Ok(Json(movies))
}

/// GET /radarr/api/v3/movie: every library series, as movies.
pub async fn list_movies(
    State(state): State<AppState>,
) -> Result<Json<Vec<RadarrMovie>>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let tracked = series::get_all(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut results = Vec::new();
    // Bazarr keeps one film per TMDB id.
    let mut with_file = std::collections::HashSet::new();
    for s in &tracked {
        let tmdb_id = anibridge::resolve_tmdb_movie_id(s.anilist_id, s.mal_id).await;
        let detail = cached_detail_for(&state.db, s.id).await;
        let mut movie = build_radarr_movie_from_tracked(s, detail.as_ref(), tmdb_id, &cfg).await;
        if !with_file.contains(&tmdb_id) {
            movie.movie_file = film_file(&state.db, &cfg, s).await;
        }
        if movie.movie_file.is_some() {
            with_file.insert(tmdb_id);
        }
        results.push(movie);
    }

    Ok(Json(results))
}

/// GET /radarr/api/v3/movie/{id}
pub async fn get_movie(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<RadarrMovie>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .unwrap_or_default();

    let s = series::get_by_id(&state.db, id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Movie not found".to_string()))?;

    let tmdb_id = anibridge::resolve_tmdb_movie_id(s.anilist_id, s.mal_id).await;
    let detail = cached_detail_for(&state.db, s.id).await;
    let mut movie = build_radarr_movie_from_tracked(&s, detail.as_ref(), tmdb_id, &cfg).await;
    movie.movie_file = film_file(&state.db, &cfg, &s).await;
    Ok(Json(movie))
}

/// GET /radarr/api/v3/parse: the film in the library a release title names.
pub async fn parse(
    State(state): State<AppState>,
    Query(query): Query<ParseQuery>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let title = query.title()?;
    let read = release_title::parse(title);
    let mut answer = json!({
        "title": title,
        "parsedMovieInfo": {
            "movieTitle": read.series_title,
            "releaseGroup": read.group,
        },
    });
    if let Some(movie) = named_film(&state, title).await? {
        answer["movie"] = json!(movie);
    }
    Ok(Json(answer))
}

/// The film in the library a title names.
async fn named_film(
    state: &AppState,
    title: &str,
) -> Result<Option<RadarrMovie>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let named = rss::series_named_by(&state.db, title)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let Some((row, _)) = named else {
        return Ok(None);
    };
    if anibridge::resolve_tmdb_movie_id(row.anilist_id, row.mal_id).await <= 0 {
        return Ok(None);
    }
    let Json(movie) = get_movie(State(state.clone()), Path(row.id)).await?;
    Ok(Some(movie))
}

/// POST /radarr/api/v3/movie: add a film.
///
/// Finished whether or not Seerr still waits (it does for 10 seconds).
pub async fn add_movie(
    State(state): State<AppState>,
    Json(body): Json<AddMovieBody>,
) -> Result<Json<RadarrMovie>, (StatusCode, String)> {
    crate::handlers::grab::outlive_request(add_requested(state, body)).await
}

async fn add_requested(
    state: AppState,
    body: AddMovieBody,
) -> Result<Json<RadarrMovie>, (StatusCode, String)> {
    let tmdb_id = body.tmdb_id.unwrap_or(0);

    // Without the mappings the id is unknown, not unmapped: 503, never
    // the title-search fallback below.
    anibridge::require_loaded().await?;
    let anime_ids = anibridge::lookup_by_tmdb_movie(tmdb_id).await;
    let requested_anilist_id = anime_ids.first().and_then(|a| a.anilist_id);

    let detail = if let Some(ids) = anime_ids
        .first()
        .filter(|a| a.anilist_id.is_some() || a.mal_id.is_some())
    {
        if let Some(al_id) = ids.anilist_id {
            match anilist::get_anime_detail(al_id).await {
                Ok(d) => d,
                Err(_) if ids.mal_id.is_some() => {
                    crate::services::jikan::get_anime_detail_cached(ids.mal_id.unwrap())
                        .await
                        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?
                }
                Err(e) => return Err((StatusCode::BAD_GATEWAY, e)),
            }
        } else if let Some(mal_id) = ids.mal_id {
            crate::services::jikan::get_anime_detail_cached(mal_id)
                .await
                .map_err(|e| (StatusCode::BAD_GATEWAY, e))?
        } else {
            return Err((
                StatusCode::BAD_GATEWAY,
                "No AniList or MAL ID available for TMDB mapping".to_string(),
            ));
        }
    } else {
        // No mapping: the AniList film of that title and year.
        let search_title = body.title.as_deref().unwrap_or("");
        if search_title.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("No mapping for TMDB ID {} and no title provided", tmdb_id),
            ));
        }
        tracing::info!(
            "No anibridge mapping for TMDB {}; searching AniList for '{}'",
            tmdb_id,
            search_title
        );

        let found = arr_title_match::find(search_title, Wanted::Film { year: body.year })
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
        let best = match found {
            Found::Entry(id) => id,
            Found::Nothing(why) => {
                let year = body.year.unwrap_or(0);
                let id = format!("tmdb_id={tmdb_id}, year={year}");
                return Err(arr_title_match::refuse(&state.db, search_title, &id, &why).await);
            }
        };

        anilist::get_anime_detail(best)
            .await
            .map_err(|e| (StatusCode::BAD_GATEWAY, e))?
    };

    // AniList unreachable, MAL data in hand: the MAL entry may be one
    // AniList split, and `upsert` would hand back the sibling's row.
    if let (Some(al_id), Some(mal_id), true) = (requested_anilist_id, detail.id_mal, detail.id <= 0)
        && let Some(sibling) = series::other_anilist_entry_on_mal_id(&state.db, al_id, mal_id)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        let message = format!(
            "Seerr add: skipped AniList {al_id}. AniList is unavailable, and its MyAnimeList entry is also {} in the library.",
            sibling.title
        );
        logger::warn(
            &state.db,
            LogCategory::Library,
            &message,
            &format!(
                "mal_id={mal_id}, sibling_series_id={}. Request it again once AniList answers.",
                sibling.id
            ),
        )
        .await;
        return Err((StatusCode::BAD_GATEWAY, message));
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

    // A film that was here before the request keeps the mode its owner
    // set (`monitoring::apply_request`).
    let _ = monitoring_service::apply_request(
        &state.db,
        id,
        created,
        body.monitored.unwrap_or(true),
        false,
    )
    .await;
    // As an Add New add: metadata, air date and classify scan.
    let hydrated = match series::get_by_id(&state.db, id).await {
        Ok(Some(row)) if created => Some(crate::services::library_add::start_hydration_tracked(
            &state, &row,
        )),
        _ => None,
    };

    logger::info(
        &state.db,
        LogCategory::Library,
        &format!("Added via Seerr (Radarr): {}", title),
        &format!("tmdb_id={}, provider_id={}, id={}", tmdb_id, detail.id, id),
    )
    .await;

    if body
        .add_options
        .as_ref()
        .and_then(|o| o.search_for_movie)
        .unwrap_or(false)
    {
        match hydrated {
            // A new film is searched once its metadata is in.
            Some(hydrated) => {
                let owed = series::OwedSearch::Requested;
                super::super::library::crud::follow_new_series(&state, id, owed, hydrated).await;
            }
            None => {
                super::super::library::search::queue_shim_search(
                    state.clone(),
                    id,
                    std::time::Duration::from_secs(2),
                )
                .await;
            }
        }
    }

    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

    let s = series::get_by_id(&state.db, id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Movie not found after insert".to_string(),
        ))?;

    let detail = cached_detail_for(&state.db, s.id).await;
    Ok(Json(
        build_radarr_movie_from_tracked(&s, detail.as_ref(), tmdb_id, &cfg).await,
    ))
}

/// PUT /radarr/api/v3/movie: update a film.
pub async fn update_movie(
    State(state): State<AppState>,
    Json(body): Json<UpdateMovieBody>,
) -> Result<Json<RadarrMovie>, (StatusCode, String)> {
    anibridge::ensure_loaded().await;
    let s = series::get_by_id(&state.db, body.id)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or((StatusCode::NOT_FOUND, "Movie not found".to_string()))?;

    if let Some(monitored) = body.monitored {
        let _ = monitoring_service::apply_request(&state.db, s.id, false, monitored, true).await;
    }

    logger::info(
        &state.db,
        LogCategory::Library,
        &format!("Updated via Seerr (Radarr): {}", s.title),
        &format!("id={}, monitored={:?}", s.id, body.monitored),
    )
    .await;

    let cfg = config::get_config(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();

    let tmdb_id = anibridge::resolve_tmdb_movie_id(s.anilist_id, s.mal_id).await;
    let detail = cached_detail_for(&state.db, s.id).await;
    Ok(Json(
        build_radarr_movie_from_tracked(&s, detail.as_ref(), tmdb_id, &cfg).await,
    ))
}

/// POST /radarr/api/v3/command. Seerr sends `MoviesSearch` with `movieIds`
/// and Bazarr `RescanMovie` with `movieId`.
pub async fn execute_command(
    State(state): State<AppState>,
    Json(body): Json<RadarrCommandBody>,
) -> Json<serde_json::Value> {
    let name = body.name.unwrap_or_default();

    if name == "MoviesSearch"
        && let Some(movie_ids) = body.movie_ids
    {
        for movie_id in movie_ids {
            super::super::library::search::queue_shim_search(
                state.clone(),
                movie_id,
                std::time::Duration::ZERO,
            )
            .await;
        }
    } else if name == "RescanMovie"
        && let Some(movie_id) = body.movie_id
    {
        arr_system::rescan(&state, movie_id);
    }

    Json(arr_system::queued_command(&name))
}
