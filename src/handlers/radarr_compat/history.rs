//! `GET /radarr/api/v3/history`: one record for each grab.

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};

use crate::AppState;
use crate::handlers::arr_history::{self, HistoryQuery, HistoryRecord};
use crate::handlers::arr_shared::Page;

pub async fn history(
    State(state): State<AppState>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Page<HistoryRecord>>, (StatusCode, String)> {
    let only = HistoryQuery::ids(&query.movie_ids);
    let page = arr_history::page(&state.db, &query, only, |grab, of| {
        vec![HistoryRecord {
            movie_id: Some(grab.series_id),
            ..of(grab.id)
        }]
    });
    page.await
        .map(Json)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}
