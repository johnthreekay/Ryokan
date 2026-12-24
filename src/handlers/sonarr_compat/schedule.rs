//! `/api/v3/calendar` and `/api/v3/wanted/missing`, for the dashboards.
//! What airs and what is missing is what Ryokan's own two pages say.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;

use crate::AppState;
use crate::handlers::arr_shared::{DEFAULT_PAGE_SIZE, Page, PageQuery, is_true};
use crate::handlers::wanted;
use crate::models::config;
use crate::services::{calendar, datetime};

use super::episode::{EpisodeTable, Failure, SonarrEpisode, db_error};
use super::helpers::{LibraryRow, library_rows};

const DAY: i64 = 86_400;

/// The library's rows by id, each with its episodes' table and its
/// `/series` payload once something asked for them.
struct Shows<'a> {
    state: &'a AppState,
    cfg: &'a config::Config,
    rows: HashMap<i64, LibraryRow>,
    tables: HashMap<i64, EpisodeTable>,
    resources: HashMap<i64, super::types::SonarrSeries>,
}

impl<'a> Shows<'a> {
    async fn load(state: &'a AppState, cfg: &'a config::Config) -> Result<Self, Failure> {
        let rows = library_rows(&state.db).await.map_err(db_error)?;
        Ok(Self {
            state,
            cfg,
            rows: rows.into_iter().map(|row| (row.series.id, row)).collect(),
            tables: HashMap::new(),
            resources: HashMap::new(),
        })
    }

    /// `None` for a row removed since.
    async fn episode(&mut self, row_id: i64, own: i32) -> Option<SonarrEpisode> {
        let row = self.rows.get(&row_id)?;
        let table = match self.tables.entry(row_id) {
            Entry::Occupied(table) => table.into_mut(),
            Entry::Vacant(place) => {
                place.insert(EpisodeTable::load(&self.state.db, row).await.ok()?)
            }
        };
        Some(table.episode(own))
    }

    async fn attach_series(&mut self, episode: &mut SonarrEpisode) {
        let id = episode.series_id;
        let Some(row) = self.rows.get(&id) else {
            return;
        };
        if let Entry::Vacant(place) = self.resources.entry(id) {
            place.insert(row.resource(&self.state.db, self.cfg).await);
        }
        episode.series = self.resources.get(&id).cloned();
    }
}

async fn config_of(state: &AppState) -> Result<config::Config, Failure> {
    let cfg = config::get_config(&state.db).await.map_err(db_error)?;
    Ok(cfg.unwrap_or_default())
}

// ── Calendar ───────────────────────────────────────────────────────────────

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CalendarQuery {
    start: Option<String>,
    end: Option<String>,
    unmonitored: Option<String>,
    include_series: Option<String>,
}

/// A date, or a date and time, as Unix seconds.
fn moment(text: &Option<String>) -> Option<i64> {
    // A `+` in a query is a space.
    let text = text.as_deref()?.trim().replace(' ', "+");
    datetime::parse_rfc3339(&text)
        .map(|at| at.unix_timestamp())
        .or_else(|| datetime::parse_date(text.get(..10)?).map(datetime::day_start))
}

/// GET /api/v3/calendar. From today for two days when no days are named,
/// as Sonarr does.
pub async fn calendar(
    State(state): State<AppState>,
    Query(query): Query<CalendarQuery>,
) -> Result<Json<Vec<SonarrEpisode>>, Failure> {
    let cfg = config_of(&state).await?;
    let now = datetime::now_unix();
    let start = moment(&query.start).unwrap_or_else(|| datetime::day_start(datetime::today()));
    let end = moment(&query.end).unwrap_or(start + 2 * DAY);
    let monitored_only = !is_true(&query.unmonitored);
    let airing = calendar::fetch_upcoming(&state.db, &cfg, start, end, monitored_only, now)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let mut shows = Shows::load(&state, &cfg).await?;
    let mut list = Vec::with_capacity(airing.len());
    for slot in airing {
        let Some(mut episode) = shows.episode(slot.series_id, slot.episode).await else {
            continue;
        };
        episode.has_file = slot.state == calendar::EpisodeState::Downloaded;
        episode.monitored = slot.monitored;
        episode.runtime = slot.duration_minutes;
        if is_true(&query.include_series) {
            shows.attach_series(&mut episode).await;
        }
        list.push(episode);
    }
    Ok(Json(list))
}

// ── Wanted ─────────────────────────────────────────────────────────────────

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WantedQuery {
    #[serde(flatten)]
    page: PageQuery,
    sort_direction: Option<String>,
    include_series: Option<String>,
}

/// GET /api/v3/wanted/missing: what the Wanted page lists as missing, by
/// air date.
pub async fn wanted_missing(
    State(state): State<AppState>,
    Query(query): Query<WantedQuery>,
) -> Result<Json<Page<SonarrEpisode>>, Failure> {
    let cfg = config_of(&state).await?;
    let missing = wanted::missing(&state, &cfg).await.map_err(db_error)?;
    let mut shows = Shows::load(&state, &cfg).await?;
    let mut list = Vec::new();
    for row in missing {
        for slot in &row.slots {
            list.extend(shows.episode(row.series_id, slot.episode).await);
        }
    }
    list.sort_by(|a, b| {
        let key = |e: &SonarrEpisode| (e.air_date_utc.clone(), e.id);
        key(a).cmp(&key(b))
    });
    let direction = match query.sort_direction.as_deref() {
        Some(d) if d.eq_ignore_ascii_case("descending") => {
            list.reverse();
            "descending"
        }
        _ => "ascending",
    };
    let mut page = query
        .page
        .cut(list, DEFAULT_PAGE_SIZE, ("episodes.airDateUtc", direction));
    if is_true(&query.include_series) {
        for episode in &mut page.records {
            shows.attach_series(episode).await;
        }
    }
    Ok(Json(page))
}
