//! Building `SonarrSeries` payloads: resolving AniList entries from a
//! TVDB id, fetching detail, and building from a search result or a
//! library row.

use axum::{Json, http::StatusCode};

use crate::AppState;
use crate::handlers::arr_files::series_path;
use crate::handlers::arr_shared::{self, alternate_titles};
use crate::models::{config, metadata_cache, series};
use crate::services::{anibridge, anilist, media, own_season};

use super::types::{
    SonarrImage, SonarrRatings, SonarrSeason, SonarrSeasonStats, SonarrSeries, SonarrStatistics,
};

// ── Helpers ────────────────────────────────────────────────────────────────

/// AniList's 0-100 score (Jikan's 0-10 is scaled up in `services::jikan`)
/// as Sonarr's 0-10 `ratings.value`. `None` gives zeroed ratings so the
/// payload keeps its shape. `votes` is always 0: neither provider has a
/// count that maps onto Sonarr's, and Sonarr itself sends a value with 0
/// votes for new entries.
pub(super) fn ratings_from_score(score: Option<i32>) -> SonarrRatings {
    match score {
        Some(s) if s > 0 => SonarrRatings {
            votes: 0,
            value: f64::from(s) / 10.0,
        },
        _ => SonarrRatings {
            votes: 0,
            value: 0.0,
        },
    }
}

/// The cached `AnimeDetail` for `series_id`, for the score the `series`
/// row doesn't carry. `None` on a miss or decode error, which reports a
/// zeroed rating.
pub(super) async fn cached_detail_for(
    db: &sqlx::SqlitePool,
    series_id: i64,
) -> Option<anilist::AnimeDetail> {
    metadata_cache::get_by_series_id(db, series_id)
        .await
        .ok()
        .flatten()
        .map(|c| c.detail)
}

/// The ids the shim reports for one series.
#[derive(Clone, Copy)]
pub(super) struct ShimIds {
    pub tvdb_id: i64,
    pub tvdb_season: i32,
    pub tmdb_id: i64,
}

/// `tvdbId` is the TVDB show Seerr asked for when it added the series
/// (`stored`), else the anibridge mappings' one, else 0. Never a TMDB id:
/// Seerr's Sonarr scan resolves every listed series by TVDB id and declines
/// a request whose show it doesn't find.
///
/// The season is reported as mapped, 0 included. Season 0 is TVDB's
/// Specials, which Seerr ignores; clamped to 1, an OVA would read as
/// season 1 of its parent show and could mark that season Available.
pub(super) async fn shim_ids(
    stored: Option<(i64, i32)>,
    anilist_id: i64,
    mal_id: Option<i64>,
) -> ShimIds {
    let (tvdb_id, tvdb_season) = match stored {
        Some(ids) => ids,
        None => anibridge::resolve_tvdb(anilist_id, mal_id)
            .await
            .unwrap_or((0, 1)),
    };
    ShimIds {
        tvdb_id,
        tvdb_season: tvdb_season.max(0),
        tmdb_id: anibridge::resolve_tmdb_id(anilist_id, mal_id).await,
    }
}

/// A library row and the ids every route of the shim reports it by.
pub(super) struct LibraryRow {
    pub series: series::Series,
    pub ids: ShimIds,
}

impl LibraryRow {
    async fn of(series: series::Series, stored: Option<(i64, i32)>) -> Self {
        let ids = shim_ids(stored, series.anilist_id, series.mal_id).await;
        Self { series, ids }
    }

    /// As `/series` lists it.
    pub(super) async fn resource(
        &self,
        db: &sqlx::SqlitePool,
        cfg: &config::Config,
    ) -> SonarrSeries {
        let detail = cached_detail_for(db, self.series.id).await;
        build_sonarr_series_from_tracked(db, &self.series, detail.as_ref(), self.ids, cfg).await
    }
}

pub(super) async fn library_rows(db: &sqlx::SqlitePool) -> Result<Vec<LibraryRow>, sqlx::Error> {
    // Without the mappings a row with no stored TVDB id has none.
    anibridge::ensure_loaded().await;
    let stored = series::all_tvdb_ids(db).await.unwrap_or_default();
    let mut rows = Vec::new();
    for series in series::get_all(db).await? {
        let ids = stored.get(&series.id).copied();
        rows.push(LibraryRow::of(series, ids).await);
    }
    Ok(rows)
}

pub(super) async fn library_row(
    db: &sqlx::SqlitePool,
    id: i64,
) -> Result<Option<LibraryRow>, sqlx::Error> {
    anibridge::ensure_loaded().await;
    let Some(series) = series::get_by_id(db, id).await? else {
        return Ok(None);
    };
    let stored = series::tvdb_ids(db, id).await.ok().flatten();
    Ok(Some(LibraryRow::of(series, stored).await))
}

fn title_of(s: &series::Series) -> &str {
    if s.title.is_empty() {
        &s.title_romaji
    } else {
        &s.title
    }
}

/// The page of a library row. Seerr and the dashboards link a series as
/// `<address>/series/<titleSlug>`, which is where Ryokan has it.
fn title_slug(row_id: i64) -> String {
    row_id.to_string()
}

fn poster_images(row_id: i64, cover_url: &str) -> Vec<SonarrImage> {
    let poster = arr_shared::poster(row_id, cover_url);
    let image = |(url, remote_url)| SonarrImage {
        cover_type: "poster".to_string(),
        url,
        remote_url,
    };
    poster.map(image).into_iter().collect()
}

/// Look up anime by TVDB id through the anibridge TVDB index. There is no
/// TMDB fallback: a TVDB id equal to some anime's TMDB id would add the
/// wrong show.
///
/// Returns one series with a season per AniList entry, as Sonarr returns a
/// multi-season show, so Seerr can request single seasons.
pub(super) async fn lookup_by_external_id(
    _state: &AppState,
    cfg: &config::Config,
    tvdb_id: i64,
) -> Result<Json<Vec<SonarrSeries>>, (StatusCode, String)> {
    // No stub for an id that could not even be looked up.
    anibridge::require_loaded().await?;

    let season_entries = anibridge::lookup_tvdb_seasons(tvdb_id).await;
    let season_numbers = anibridge::season_numbers(tvdb_id).await;

    if season_entries.is_empty() {
        tracing::warn!(
            "No anibridge mapping for TVDB ID {}; returning stub for Seerr",
            tvdb_id
        );
        return Ok(Json(vec![build_stub_series(tvdb_id, cfg)]));
    }

    // The show-level title and art come from a numbered season's first
    // entry, never a season-0 special. Seerr keys on the TVDB id, so a
    // part-specific title (a Jikan fallback) is harmless.
    let first_ids = &season_entries
        .iter()
        .find(|(season, _)| *season > 0)
        .unwrap_or(&season_entries[0])
        .1;
    let show_detail = fetch_anime_detail(first_ids).await;
    let show_title = show_detail
        .as_ref()
        .map(|d| {
            if !d.title_english.is_empty() {
                d.title_english.clone()
            } else {
                d.title_romaji.clone()
            }
        })
        .unwrap_or_else(|| format!("TVDB:{}", tvdb_id));
    let show_cover = show_detail
        .as_ref()
        .map(|d| d.cover_url.clone())
        .unwrap_or_default();

    // Seerr requests a season by sending this list back with it marked, so
    // a season TMDB numbers and TVDB doesn't has to be in it. Season 0 is
    // the show's Specials and is listed as such, as Sonarr does.
    let mut seasons = Vec::new();
    for season_number in season_numbers {
        seasons.push(SonarrSeason {
            season_number,
            monitored: false,
            statistics: SonarrSeasonStats {
                episode_file_count: 0,
                episode_count: 0,
                total_episode_count: 0,
                size_on_disk: 0,
                percent_of_episodes: 0.0,
            },
        });
    }

    // Sonarr's season count leaves Specials out.
    let season_count = seasons.iter().filter(|s| s.season_number > 0).count() as i32;
    let year = show_detail
        .as_ref()
        .and_then(|d| d.season_year)
        .unwrap_or(0);

    // The folder a fresh add would create, so Seerr shows Ryokan's path.
    let folder = crate::services::naming::series_folder(
        &cfg.series_folder_format,
        &cfg.title_language,
        &crate::services::naming::SeriesNames {
            title: &show_title,
            year: show_detail.as_ref().and_then(|d| d.season_year),
            ..Default::default()
        },
    );
    let path = series_path(cfg, &folder);

    let result = SonarrSeries {
        id: 0,
        title: show_title.clone(),
        alternate_titles: Vec::new(),
        ended: false,
        sort_title: show_title.to_lowercase(),
        status: show_detail
            .as_ref()
            .map(|d| map_status(&d.status))
            .unwrap_or_else(|| "continuing".to_string()),
        overview: String::new(),
        network: String::new(),
        air_time: String::new(),
        images: vec![SonarrImage {
            cover_type: "poster".to_string(),
            url: show_cover.clone(),
            remote_url: show_cover.clone(),
        }],
        remote_poster: show_cover,
        seasons,
        year,
        path,
        profile_id: 1,
        language_profile_id: 1,
        season_folder: true,
        monitored: false,
        use_scene_numbering: false,
        runtime: 24,
        tvdb_id,
        tmdb_id: anibridge::resolve_tmdb_id(first_ids.anilist_id.unwrap_or(0), first_ids.mal_id)
            .await,
        tv_rage_id: 0,
        tv_maze_id: 0,
        first_aired: String::new(),
        series_type: "anime".to_string(),
        clean_title: show_title
            .to_lowercase()
            .replace(|c: char| !c.is_alphanumeric(), ""),
        imdb_id: String::new(),
        title_slug: format!("ryokan-tvdb-{}", tvdb_id),
        certification: String::new(),
        genres: vec!["Anime".to_string()],
        tags: vec![],
        added: String::new(),
        ratings: ratings_from_score(show_detail.as_ref().and_then(|d| d.average_score)),
        quality_profile_id: 1,
        root_folder_path: cfg.media_root.clone(),
        statistics: SonarrStatistics {
            season_count,
            episode_file_count: 0,
            episode_count: 0,
            total_episode_count: 0,
            size_on_disk: 0,
            percent_of_episodes: 0.0,
        },
    };

    tracing::info!(
        "series_lookup TVDB {}: returning 1 series with {} seasons",
        tvdb_id,
        season_count,
    );

    Ok(Json(vec![result]))
}

/// Fetch anime detail from AniList or Jikan, returning None on failure.
pub(super) async fn fetch_anime_detail(ids: &anibridge::AnimeIds) -> Option<anilist::AnimeDetail> {
    if let Some(al_id) = ids.anilist_id
        && let Ok(d) = anilist::get_anime_detail(al_id).await
    {
        return Some(d);
    }
    if let Some(mal_id) = ids.mal_id
        && let Ok(d) = crate::services::jikan::get_anime_detail_cached(mal_id).await
    {
        return Some(d);
    }
    None
}

pub(super) async fn build_sonarr_series_from_search(
    db: &sqlx::SqlitePool,
    r: &anilist::AnimeEntry,
    title: &str,
    ids: ShimIds,
    db_series: Option<&series::Series>,
    cfg: &config::Config,
) -> SonarrSeries {
    let total_eps = r.episodes.unwrap_or(0).max(0);
    let is_in_library = db_series.is_some();
    let internal_id = db_series.map(|s| s.id).unwrap_or(0);

    let folder_name = db_series.map(|s| s.folder_name.clone()).unwrap_or_else(|| {
        crate::services::naming::series_folder(
            &cfg.series_folder_format,
            &cfg.title_language,
            &crate::services::naming::SeriesNames {
                title,
                ..crate::services::naming::SeriesNames::from_entry(r)
            },
        )
    });

    let (on_disk, size_on_disk) = if is_in_library {
        episodes_on_disk(db, cfg, internal_id, &folder_name, total_eps).await
    } else {
        (0, 0)
    };

    let path = series_path(cfg, &folder_name);

    let monitored = db_series
        .map(|s| s.monitor_mode_enum().monitors_own_episodes())
        .unwrap_or(true);

    SonarrSeries {
        id: internal_id,
        title: title.to_string(),
        alternate_titles: Vec::new(),
        sort_title: title.to_lowercase(),
        ended: has_ended(&r.status),
        status: map_status(&r.status),
        overview: String::new(),
        network: String::new(),
        air_time: String::new(),
        images: vec![SonarrImage {
            cover_type: "poster".to_string(),
            url: r.cover_url.clone(),
            remote_url: r.cover_url.clone(),
        }],
        remote_poster: r.cover_url.clone(),
        seasons: vec![SonarrSeason {
            season_number: ids.tvdb_season,
            monitored,
            statistics: SonarrSeasonStats {
                episode_file_count: on_disk,
                episode_count: total_eps,
                total_episode_count: total_eps,
                size_on_disk,
                percent_of_episodes: if total_eps > 0 {
                    (on_disk as f64 / total_eps as f64) * 100.0
                } else {
                    0.0
                },
            },
        }],
        year: r.season_year.unwrap_or(0),
        path,
        profile_id: 1,
        language_profile_id: 1,
        season_folder: true,
        monitored,
        use_scene_numbering: false,
        runtime: 24,
        tvdb_id: ids.tvdb_id,
        tmdb_id: ids.tmdb_id,
        tv_rage_id: 0,
        tv_maze_id: 0,
        first_aired: String::new(),
        series_type: "anime".to_string(),
        clean_title: title
            .to_lowercase()
            .replace(|c: char| !c.is_alphanumeric(), ""),
        imdb_id: String::new(),
        title_slug: match db_series {
            Some(s) => title_slug(s.id),
            None => format!("ryokan-{}", r.id),
        },
        certification: String::new(),
        genres: vec!["Anime".to_string()],
        tags: vec![],
        added: String::new(),
        ratings: ratings_from_score(r.average_score),
        quality_profile_id: 1,
        root_folder_path: cfg.media_root.clone(),
        statistics: SonarrStatistics {
            season_count: i32::from(ids.tvdb_season > 0),
            episode_file_count: on_disk,
            episode_count: total_eps,
            total_episode_count: total_eps,
            size_on_disk,
            percent_of_episodes: if total_eps > 0 {
                (on_disk as f64 / total_eps as f64) * 100.0
            } else {
                0.0
            },
        },
    }
}

/// How many of a series' own episodes its files hold, as the library card
/// counts them: each episode once, a multi-episode file for each it holds,
/// no other season's file (`services::own_season`), nothing past the count.
/// Seerr compares this with the episode count to call a season available.
/// With it, the bytes of those files.
async fn episodes_on_disk(
    db: &sqlx::SqlitePool,
    cfg: &config::Config,
    series_id: i64,
    folder_name: &str,
    total_eps: i32,
) -> (i32, i64) {
    let files = media::scan_series_folder(&cfg.media_root, folder_name).await;
    let read = own_season::read_files(db, series_id, i64::from(total_eps), files).await;
    let episodes = read
        .shown_episodes()
        .into_iter()
        .filter(|ep| total_eps <= 0 || *ep <= total_eps)
        .count() as i32;
    let bytes: u64 = read.shown().map(|file| file.size_bytes).sum();
    (episodes, i64::try_from(bytes).unwrap_or(0))
}

pub(super) async fn build_sonarr_series_from_tracked(
    db: &sqlx::SqlitePool,
    s: &series::Series,
    detail: Option<&anilist::AnimeDetail>,
    ids: ShimIds,
    cfg: &config::Config,
) -> SonarrSeries {
    let total_eps = s.episodes.unwrap_or(0).max(0);
    let (on_disk, size_on_disk) = episodes_on_disk(db, cfg, s.id, &s.folder_name, total_eps).await;
    let monitored = s.monitor_mode_enum().monitors_own_episodes();
    let path = series_path(cfg, &s.folder_name);
    let title = title_of(s);

    SonarrSeries {
        id: s.id,
        title: title.to_string(),
        alternate_titles: alternate_titles(title, s, detail),
        sort_title: title.to_lowercase(),
        ended: has_ended(&s.status),
        status: map_status(&s.status),
        overview: String::new(),
        network: String::new(),
        air_time: String::new(),
        images: poster_images(s.id, &s.cover_url),
        remote_poster: s.cover_url.clone(),
        seasons: vec![SonarrSeason {
            season_number: ids.tvdb_season,
            monitored,
            statistics: SonarrSeasonStats {
                episode_file_count: on_disk,
                episode_count: total_eps,
                total_episode_count: total_eps,
                size_on_disk,
                percent_of_episodes: if total_eps > 0 {
                    (on_disk as f64 / total_eps as f64) * 100.0
                } else {
                    0.0
                },
            },
        }],
        year: s.season_year.unwrap_or(0),
        path,
        profile_id: 1,
        language_profile_id: 1,
        season_folder: true,
        monitored,
        use_scene_numbering: false,
        runtime: 24,
        tvdb_id: ids.tvdb_id,
        tmdb_id: ids.tmdb_id,
        tv_rage_id: 0,
        tv_maze_id: 0,
        first_aired: String::new(),
        series_type: "anime".to_string(),
        clean_title: title
            .to_lowercase()
            .replace(|c: char| !c.is_alphanumeric(), ""),
        imdb_id: String::new(),
        title_slug: title_slug(s.id),
        certification: String::new(),
        genres: vec!["Anime".to_string()],
        tags: vec![],
        added: String::new(),
        ratings: ratings_from_score(detail.and_then(|d| d.average_score)),
        quality_profile_id: 1,
        root_folder_path: cfg.media_root.clone(),
        statistics: SonarrStatistics {
            season_count: i32::from(ids.tvdb_season > 0),
            episode_file_count: on_disk,
            episode_count: total_eps,
            total_episode_count: total_eps,
            size_on_disk,
            percent_of_episodes: if total_eps > 0 {
                (on_disk as f64 / total_eps as f64) * 100.0
            } else {
                0.0
            },
        },
    }
}

fn has_ended(anilist_status: &str) -> bool {
    map_status(anilist_status) == "ended"
}

pub(super) fn map_status(anilist_status: &str) -> String {
    match anilist_status.to_uppercase().as_str() {
        "RELEASING" | "NOT_YET_RELEASED" => "continuing".to_string(),
        "FINISHED" | "FINISHED_AIRING" | "CANCELLED" => "ended".to_string(),
        _ => "continuing".to_string(),
    }
}

/// A minimal series for a TVDB id the mappings don't have, so Seerr goes on
/// to the add step, which falls back to an AniList title search.
pub(super) fn build_stub_series(tvdb_id: i64, cfg: &config::Config) -> SonarrSeries {
    let path = series_path(cfg, "Unknown");

    SonarrSeries {
        id: 0,
        title: format!("TVDB:{}", tvdb_id),
        alternate_titles: Vec::new(),
        ended: false,
        sort_title: format!("tvdb:{}", tvdb_id),
        status: "continuing".to_string(),
        overview: String::new(),
        network: String::new(),
        air_time: String::new(),
        images: vec![],
        remote_poster: String::new(),
        seasons: vec![SonarrSeason {
            season_number: 1,
            monitored: true,
            statistics: SonarrSeasonStats {
                episode_file_count: 0,
                episode_count: 0,
                total_episode_count: 0,
                size_on_disk: 0,
                percent_of_episodes: 0.0,
            },
        }],
        year: 0,
        path,
        profile_id: 1,
        language_profile_id: 1,
        season_folder: true,
        monitored: true,
        use_scene_numbering: false,
        runtime: 24,
        tvdb_id,
        tmdb_id: 0,
        tv_rage_id: 0,
        tv_maze_id: 0,
        first_aired: String::new(),
        series_type: "anime".to_string(),
        clean_title: String::new(),
        imdb_id: String::new(),
        title_slug: format!("tvdb-{}", tvdb_id),
        certification: String::new(),
        genres: vec!["Anime".to_string()],
        tags: vec![],
        added: String::new(),
        ratings: SonarrRatings {
            votes: 0,
            value: 0.0,
        },
        quality_profile_id: 1,
        root_folder_path: cfg.media_root.clone(),
        statistics: SonarrStatistics {
            season_count: 1,
            episode_file_count: 0,
            episode_count: 0,
            total_episode_count: 0,
            size_on_disk: 0,
            percent_of_episodes: 0.0,
        },
    }
}
