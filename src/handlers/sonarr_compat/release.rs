//! `/api/v3/parse`, for cross-seed and qui, which look up a release's ids
//! with it.

use axum::{
    Json,
    extract::{Query, State},
};
use serde_json::{Value, json};

use crate::AppState;
use crate::handlers::arr_shared::ParseQuery;
use crate::models::config;
use crate::services::{release_title, rss};

use super::episode::{EpisodeTable, Failure, db_error};
use super::helpers::library_row;

/// GET /api/v3/parse: the show in the library a release title names, with
/// the episodes it is of. No `series` when it names none.
pub async fn parse(
    State(state): State<AppState>,
    Query(query): Query<ParseQuery>,
) -> Result<Json<Value>, Failure> {
    let title = query.title()?;
    let read = release_title::parse(title);
    let mut answer = json!({
        "title": title,
        "parsedEpisodeInfo": {
            "seriesTitle": read.series_title,
            "seasonNumber": read.seasons.numbers.first().copied().unwrap_or(0),
            "episodeNumbers": [],
            "releaseGroup": read.group,
        },
        "episodes": [],
    });
    let db = &state.db;
    let Some((series, own)) = rss::series_named_by(db, title).await.map_err(db_error)? else {
        return Ok(Json(answer));
    };
    let Some(row) = library_row(db, series.id).await.map_err(db_error)? else {
        return Ok(Json(answer));
    };
    let cfg = config::get_config(db)
        .await
        .map_err(db_error)?
        .unwrap_or_default();
    let table = EpisodeTable::load(db, &row).await.map_err(db_error)?;
    let episodes: Vec<_> = own.into_iter().map(|own| table.episode(own)).collect();
    let numbers: Vec<i32> = episodes.iter().map(|e| e.episode_number).collect();
    let season = episodes
        .first()
        .map_or(row.ids.tvdb_season, |e| e.season_number);
    answer["parsedEpisodeInfo"]["seasonNumber"] = json!(season);
    answer["parsedEpisodeInfo"]["episodeNumbers"] = json!(numbers);
    answer["episodes"] = json!(episodes);
    answer["series"] = json!(row.resource(db, &cfg).await);
    Ok(Json(answer))
}
