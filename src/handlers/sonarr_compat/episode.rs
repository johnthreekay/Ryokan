//! `/api/v3/episode` and `/api/v3/episodefile`, and the episode every
//! other route attaches.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::AppState;
use crate::handlers::arr_files::{self, App, ArrFile};
use crate::handlers::arr_shared::{id_list, is_true};
use crate::models::{config, episode_airings, local_metadata, monitoring};
use crate::services::anibridge::{self, TvdbPlacement};
use crate::services::{datetime, monitoring as monitoring_service};

use super::helpers::{LibraryRow, ShimIds, cached_detail_for, library_row};
use super::types::SonarrSeries;

pub(super) type Failure = (StatusCode, String);

pub(super) fn db_error(e: sqlx::Error) -> Failure {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// An episode id holds its row and its number in it, so every route gives
/// an episode the same one and none has to be stored.
const EPISODES_PER_ROW: i64 = 10_000;

pub(super) fn episode_id(row_id: i64, own: i32) -> i64 {
    row_id * EPISODES_PER_ROW + i64::from(own)
}

/// The row and the row's own episode of an [`episode_id`].
pub(super) fn episode_of(id: i64) -> (i64, i32) {
    (id / EPISODES_PER_ROW, (id % EPISODES_PER_ROW) as i32)
}

/// The TVDB season and episode of the entry's own episode `own`.
///
/// An AniList entry is not always one TVDB season: a second cour often
/// starts at `s01e13` (offset 12), and Gintama is seasons 1 to 4 of its
/// show (offsets 0, -49, -99, -150). Each placement turns `own` into a
/// number in its season; the episode is in the season where that number is
/// positive and smallest. An entry of the Specials alone is numbered among
/// them. With no usable placement, it is the row's listed season and the
/// entry's own number.
pub(super) fn tvdb_slot(own: i32, ids: &ShimIds, placements: &[TvdbPlacement]) -> (i32, i32) {
    let specials = ids.tvdb_season == 0;
    placements
        .iter()
        .filter(|p| p.tvdb_id == ids.tvdb_id && (p.season == 0) == specials)
        .filter_map(|p| Some((p.season, own.saturating_add(p.episode_offset?))))
        .filter(|(_, number)| *number > 0)
        .min_by_key(|(_, number)| *number)
        .unwrap_or((ids.tvdb_season, own))
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SonarrEpisode {
    pub id: i64,
    pub series_id: i64,
    pub tvdb_id: i64,
    /// 0 with no file, as in Sonarr.
    pub episode_file_id: i64,
    pub season_number: i32,
    pub episode_number: i32,
    pub absolute_episode_number: i32,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub air_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub air_date_utc: Option<String>,
    pub runtime: i32,
    pub overview: String,
    pub has_file: bool,
    pub monitored: bool,
    pub unverified_scene_numbering: bool,
    pub images: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_file: Option<ArrFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<SonarrSeries>,
}

/// What one row's episodes are told from: where they are on TVDB, their
/// titles and when they air.
pub(super) struct EpisodeTable {
    row_id: i64,
    ids: ShimIds,
    prior: i32,
    placements: Vec<TvdbPlacement>,
    titles: HashMap<i32, local_metadata::CachedEpisodeMetadata>,
    /// Unix seconds, from the schedule.
    slots: HashMap<i32, i64>,
}

impl EpisodeTable {
    pub(super) async fn load(db: &sqlx::SqlitePool, row: &LibraryRow) -> Result<Self, sqlx::Error> {
        let id = row.series.id;
        let mut titles = local_metadata::get_episode_map_compact_for_series(db, id).await?;
        let provider_id = row.series.anilist_id;
        if titles.is_empty() && provider_id != 0 {
            titles = local_metadata::get_episode_map_compact_for_provider(db, provider_id).await?;
        }
        Ok(Self {
            row_id: id,
            ids: row.ids,
            prior: row.series.cumulative_prior_episodes.max(0),
            placements: anibridge::tvdb_placements(row.series.anilist_id).await,
            titles,
            slots: episode_airings::slots_of(db, id).await?,
        })
    }

    /// The episode with nothing said of its file, as if it had none.
    pub(super) fn episode(&self, own: i32) -> SonarrEpisode {
        let (season, number) = tvdb_slot(own, &self.ids, &self.placements);
        let known = self.titles.get(&own);
        let title = known
            .map(|e| [&e.title_english, &e.title])
            .and_then(|names| names.into_iter().find(|name| !name.is_empty()))
            .cloned()
            .unwrap_or_else(|| format!("Episode {own}"));
        // The schedule has the minute and a provider only the day.
        let aired = self
            .slots
            .get(&own)
            .copied()
            .or_else(|| datetime::parse_date(known?.aired.get(..10)?).map(datetime::day_start));
        let aired = aired.and_then(datetime::from_unix);
        SonarrEpisode {
            id: episode_id(self.row_id, own),
            series_id: self.row_id,
            tvdb_id: 0,
            episode_file_id: 0,
            season_number: season,
            episode_number: number,
            absolute_episode_number: own.saturating_add(self.prior),
            title,
            air_date: aired.map(|at| datetime::format_date(at.date())),
            air_date_utc: aired.map(datetime::rfc3339),
            runtime: 24,
            overview: String::new(),
            has_file: false,
            monitored: true,
            unverified_scene_numbering: false,
            images: Vec::new(),
            episode_file: None,
            series: None,
        }
    }

    /// The own numbers the titles and the schedule know of.
    fn numbers(&self) -> impl Iterator<Item = i32> {
        self.titles.keys().chain(self.slots.keys()).copied()
    }
}

/// Every episode of a library row, with its file. None for a film, whose
/// file is the Radarr side's.
async fn episodes(state: &AppState, row: &LibraryRow) -> Result<Vec<SonarrEpisode>, Failure> {
    let db = &state.db;
    if arr_files::is_film(db, &row.series).await {
        return Ok(Vec::new());
    }
    let cfg = config::get_config(db)
        .await
        .map_err(db_error)?
        .unwrap_or_default();
    let detail = cached_detail_for(db, row.series.id).await;
    let known = monitoring_service::known_episode_count(db, &row.series, detail.as_ref()).await;
    let table = EpisodeTable::load(db, row).await.map_err(db_error)?;
    let mut files = arr_files::files_by_episode(db, &cfg, &row.series, known, App::Sonarr).await;
    let monitored: HashSet<i32> = monitoring::get_monitored_episode_numbers(db, row.series.id)
        .await
        .map_err(db_error)?
        .into_iter()
        .collect();
    let monitors = row.series.monitor_mode_enum().monitors_own_episodes();
    // The count when there is one, else whatever tells of an episode.
    let listed: BTreeSet<i32> = if known > 0 {
        (1..=known).collect()
    } else {
        table.numbers().chain(files.keys().copied()).collect()
    };
    let own = listed
        .into_iter()
        .filter(|n| (1..EPISODES_PER_ROW).contains(&i64::from(*n)));
    Ok(own
        .map(|n| {
            let mut episode = table.episode(n);
            episode.episode_file = files.remove(&n);
            episode.has_file = episode.episode_file.is_some();
            episode.episode_file_id = episode.episode_file.as_ref().map_or(0, |file| file.id);
            // Ryokan stops monitoring an episode once it is in. To the
            // other tools that would read as "leave it alone".
            episode.monitored = monitors && (episode.has_file || monitored.contains(&n));
            episode
        })
        .collect())
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EpisodeQuery {
    series_id: Option<String>,
    season_number: Option<String>,
    include_episode_file: Option<String>,
    include_series: Option<String>,
}

impl EpisodeQuery {
    async fn row(&self, state: &AppState) -> Result<LibraryRow, Failure> {
        let id = id_list(&self.series_id).first().copied().ok_or((
            StatusCode::BAD_REQUEST,
            "seriesId must be provided".to_string(),
        ))?;
        find_row(state, id).await
    }
}

async fn find_row(state: &AppState, id: i64) -> Result<LibraryRow, Failure> {
    library_row(&state.db, id)
        .await
        .map_err(db_error)?
        .ok_or((StatusCode::NOT_FOUND, "Series not found".to_string()))
}

/// GET /api/v3/episode
pub async fn list_episodes(
    State(state): State<AppState>,
    Query(query): Query<EpisodeQuery>,
) -> Result<Json<Vec<SonarrEpisode>>, Failure> {
    let row = query.row(&state).await?;
    let mut list = episodes(&state, &row).await?;
    if let Some(season) = id_list(&query.season_number).first() {
        list.retain(|e| i64::from(e.season_number) == *season);
    }
    let series = if is_true(&query.include_series) {
        let cfg = config::get_config(&state.db)
            .await
            .map_err(db_error)?
            .unwrap_or_default();
        Some(row.resource(&state.db, &cfg).await)
    } else {
        None
    };
    for episode in &mut list {
        episode.series = series.clone();
        if !is_true(&query.include_episode_file) {
            episode.episode_file = None;
        }
    }
    Ok(Json(list))
}

/// GET /api/v3/episode/{id}
pub async fn get_episode(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Result<Json<SonarrEpisode>, Failure> {
    let (row_id, _) = episode_of(id);
    let row = find_row(&state, row_id).await?;
    let list = episodes(&state, &row).await?;
    list.into_iter()
        .find(|episode| episode.id == id)
        .map(Json)
        .ok_or((StatusCode::NOT_FOUND, "Episode not found".to_string()))
}

/// An `episodeFile` of Sonarr's own list, which says whose it is.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SonarrEpisodeFile {
    series_id: i64,
    season_number: i32,
    #[serde(flatten)]
    file: ArrFile,
}

/// GET /api/v3/episodefile: each file once, whatever it holds.
pub async fn list_episode_files(
    State(state): State<AppState>,
    Query(query): Query<EpisodeQuery>,
) -> Result<Json<Vec<SonarrEpisodeFile>>, Failure> {
    let row = query.row(&state).await?;
    let mut seen = HashSet::new();
    let files = episodes(&state, &row)
        .await?
        .into_iter()
        .filter_map(|episode| {
            let file = episode.episode_file?;
            seen.insert(file.id).then_some(SonarrEpisodeFile {
                series_id: episode.series_id,
                season_number: episode.season_number,
                file,
            })
        })
        .collect();
    Ok(Json(files))
}
