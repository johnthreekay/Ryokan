//! `GET /api/v3/queue`: what is downloading, in Sonarr's shape, for
//! Seerr's download-sync job and the dashboards. The client join is
//! `handlers::arr_queue`.

use std::collections::{BTreeMap, HashMap};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Serialize;

use crate::AppState;
use crate::handlers::arr_queue::{self, QueueBase, QueueQuery};
use crate::handlers::arr_shared::Page;
use crate::models::config;
use crate::services::datetime;

use super::episode::{EpisodeTable, Failure, SonarrEpisode, db_error};
use super::helpers::{LibraryRow, library_rows};
use super::types::SonarrSeries;

/// One episode of one download. A pack is one record per episode, all
/// sharing a `downloadId`, which Seerr folds into "Season N".
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SonarrQueueRecord {
    pub series_id: i64,
    pub episode_id: i64,
    pub season_number: i32,
    /// Sonarr's `includeEpisode`; absent for a grab that names no
    /// episode (a pick of specials only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode: Option<SonarrEpisode>,
    /// Sonarr's `includeSeries`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series: Option<SonarrSeries>,
    #[serde(flatten)]
    pub base: QueueBase,
    pub id: i64,
}

/// GET /api/v3/queue
pub async fn queue(
    State(state): State<AppState>,
    Query(query): Query<QueueQuery>,
) -> Result<Json<Page<SonarrQueueRecord>>, Failure> {
    let (records, own) = records(&state, &query, query.every_row()).await?;
    Ok(Json(query.page(records, own)))
}

/// GET /api/v3/queue/details: the queue as a plain list, for Homepage.
pub async fn queue_details(
    State(state): State<AppState>,
    Query(query): Query<QueueQuery>,
) -> Result<Json<Vec<SonarrQueueRecord>>, Failure> {
    Ok(Json(records(&state, &query, false).await?.0))
}

/// The queue's records and how many of them are under their own row.
/// `every_row` lists a download under the other rows of its show too.
async fn records(
    state: &AppState,
    query: &QueueQuery,
    every_row: bool,
) -> Result<(Vec<SonarrQueueRecord>, usize), Failure> {
    let entries = arr_queue::load_entries(state)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    if entries.is_empty() {
        return Ok((Vec::new(), 0));
    }

    // Every row's ids exactly as `list_series` reports them, so a record's
    // `seriesId` is one Seerr has seen. A row with no TVDB id shares with
    // nothing and is listed under its own id.
    let rows = library_rows(&state.db).await.map_err(db_error)?;
    let rows: BTreeMap<i64, LibraryRow> =
        rows.into_iter().map(|row| (row.series.id, row)).collect();
    let show_by_row = rows
        .iter()
        .map(|(id, row)| (*id, row.ids.tvdb_id))
        .collect();

    let now = datetime::now();
    let mut own_records = 0;
    let mut records = Vec::new();
    for entry in &entries {
        let own_row = entry.grab.series_id;
        let Some(row) = rows.get(&own_row) else {
            continue;
        };
        let base = entry.base(now);
        let table = EpisodeTable::load(&state.db, row).await.map_err(db_error)?;
        // Listed under every row of the show: Seerr keeps one row per
        // show, and the season and episode say what is downloading.
        let mut listed_under = arr_queue::rows_sharing_show(own_row, &show_by_row);
        if !every_row {
            listed_under.truncate(1);
        }
        for series_id in listed_under {
            let mine = series_id == own_row;
            if entry.grab.episode_numbers.is_empty() {
                own_records += usize::from(mine);
                records.push(SonarrQueueRecord {
                    series_id,
                    episode_id: 0,
                    season_number: row.ids.tvdb_season,
                    episode: None,
                    series: None,
                    id: arr_queue::record_id(&base.download_id, series_id, 0),
                    base: base.clone(),
                });
            }
            for &own in &entry.grab.episode_numbers {
                let mut episode = table.episode(own);
                let (season, number) = (episode.season_number, episode.episode_number);
                if !mine {
                    episode.id =
                        arr_queue::record_id(&format!("episode-s{season}"), series_id, number);
                    episode.series_id = series_id;
                }
                own_records += usize::from(mine);
                records.push(SonarrQueueRecord {
                    series_id,
                    episode_id: episode.id,
                    season_number: season,
                    id: arr_queue::record_id(
                        &base.download_id,
                        series_id,
                        season.saturating_mul(10_000).saturating_add(number),
                    ),
                    episode: query.include_episode().then_some(episode),
                    series: None,
                    base: base.clone(),
                });
            }
        }
    }
    if let Some(only) = query.series_id() {
        records.retain(|record| record.series_id == only);
        own_records = records.len();
    }
    if query.include_series() {
        let cfg = config::get_config(&state.db)
            .await
            .map_err(db_error)?
            .unwrap_or_default();
        let mut resources = HashMap::new();
        for record in &mut records {
            if !resources.contains_key(&record.series_id)
                && let Some(row) = rows.get(&record.series_id)
            {
                resources.insert(record.series_id, row.resource(&state.db, &cfg).await);
            }
            record.series = resources.get(&record.series_id).cloned();
        }
    }
    Ok((records, own_records))
}
