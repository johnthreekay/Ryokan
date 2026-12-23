//! `/api/v3/parse`, for cross-seed and qui, which look up a release's ids
//! with it, and `/api/v3/release/push`, autobrr's Sonarr action.

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::handlers::arr_shared::ParseQuery;
use crate::handlers::webhook::autobrr::{self, AutobrrPayload};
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

/// The release autobrr sends. Its other fields (the download client to use,
/// the freeleech flag, the publish date) are ones Ryokan decides itself or
/// has no use for.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ReleasePush {
    title: String,
    download_url: Option<String>,
    magnet_url: Option<String>,
    info_hash: Option<String>,
    size: u64,
    indexer: Option<String>,
}

/// POST /api/v3/release/push: judged and grabbed as a push to Ryokan's own
/// autobrr webhook is.
pub async fn push_release(
    State(state): State<AppState>,
    Json(release): Json<ReleasePush>,
) -> Response {
    let payload = AutobrrPayload {
        torrent_name: release.title.clone(),
        info_hash: release.info_hash.unwrap_or_default(),
        magnet_uri: release.magnet_url.unwrap_or_default(),
        torrent_url: release.download_url.unwrap_or_default(),
        indexer: release.indexer.unwrap_or_default(),
        filter: String::new(),
        size_bytes: release.size,
    };
    let (status, Json(answer)) = autobrr::take_push(&state, payload).await;
    let body = match status {
        StatusCode::OK => {
            let approved = answer.status == "ok";
            let rejections = if approved {
                vec![]
            } else {
                vec![answer.message]
            };
            json!([{
                "title": release.title,
                "approved": approved,
                "rejected": !approved,
                "temporarilyRejected": false,
                "rejections": rejections,
            }])
        }
        // Sonarr's own answer to a release it can't read.
        StatusCode::BAD_REQUEST => json!([{
            "propertyName": "",
            "errorMessage": answer.message,
            "errorCode": "",
            "attemptedValue": release.title,
            "severity": "error",
        }]),
        _ => json!({ "message": answer.message }),
    };
    (status, Json(body)).into_response()
}
