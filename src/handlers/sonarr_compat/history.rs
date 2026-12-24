//! `GET /api/v3/history`: one record for each episode of a grab.

use axum::{
    Json,
    extract::{Query, State},
};

use crate::AppState;
use crate::handlers::arr_history::{self, HistoryQuery, HistoryRecord};
use crate::handlers::arr_shared::{Page, id_list};

use super::episode::{Failure, db_error, episode_id, episode_of};

pub async fn history(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Page<HistoryRecord>>, Failure> {
    let episode = id_list(&query.episode_id).first().map(|id| episode_of(*id));
    let only = match episode {
        Some((row_id, _)) => Some(vec![row_id]),
        None => HistoryQuery::ids(&query.series_ids),
    };
    let page = arr_history::page(&state.db, &query, only, |grab, of| {
        let of_episode = |own: i32| HistoryRecord {
            series_id: Some(grab.series_id),
            episode_id: Some(episode_id(grab.series_id, own)),
            ..of(episode_id(grab.id, own))
        };
        grab.episode_numbers
            .iter()
            .filter(|own| episode.is_none_or(|(_, asked)| asked == **own))
            .map(|own| of_episode(*own))
            .collect()
    });
    page.await.map(Json).map_err(db_error)
}
