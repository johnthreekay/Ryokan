//! `/history` on both shims: the grabs. Bazarr reads a download's from it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::handlers::arr_queue::download_id;
use crate::handlers::arr_shared::{DEFAULT_PAGE_SIZE, Page, PageQuery, id_list};
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::indexers;
use crate::services::{datetime, release_title};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryQuery {
    #[serde(flatten)]
    pub(crate) page: PageQuery,
    event_type: Option<String>,
    pub(crate) episode_id: Option<String>,
    pub(crate) series_ids: Option<String>,
    pub(crate) movie_ids: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub episode_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub movie_id: Option<i64>,
    pub source_title: String,
    pub date: String,
    pub event_type: &'static str,
    pub download_id: String,
    pub data: Value,
}

impl HistoryQuery {
    /// Whether grabs are asked for: Sonarr's event 1, or no event named.
    fn asks_for_grabs(&self) -> bool {
        match self.event_type.as_deref().map(str::trim) {
            None | Some("" | "1") => true,
            Some(name) => name.eq_ignore_ascii_case("grabbed"),
        }
    }

    pub(crate) fn ids(list: &Option<String>) -> Option<Vec<i64>> {
        list.as_deref().filter(|l| !l.trim().is_empty())?;
        Some(id_list(list))
    }
}

/// One page of grabs, newest first. `record` turns a grab into its records
/// (Sonarr has one for each episode), given what both apps report of it.
pub(crate) async fn page(
    db: &SqlitePool,
    query: &HistoryQuery,
    only: Option<Vec<i64>>,
    record: impl Fn(&GrabbedTorrent, &dyn Fn(i64) -> HistoryRecord) -> Vec<HistoryRecord>,
) -> Result<Page<HistoryRecord>, sqlx::Error> {
    let grabs = if query.asks_for_grabs() {
        grabbed_torrents::history(db, only.as_deref()).await?
    } else {
        Vec::new()
    };
    let indexers: HashMap<i64, String> = indexers::list_all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.id, row.name))
        .collect();
    let mut records = Vec::new();
    for grab in &grabs {
        let indexer = grab.indexer_id.and_then(|id| indexers.get(&id));
        let of = |id: i64| HistoryRecord {
            id,
            series_id: None,
            episode_id: None,
            movie_id: None,
            source_title: grab.torrent_name.clone(),
            date: datetime::parse_sqlite(&grab.grabbed_at)
                .map(datetime::rfc3339)
                .unwrap_or_default(),
            event_type: "grabbed",
            download_id: download_id(&grab.hash),
            // Not the download link: it can hold a passkey.
            data: json!({
                "indexer": indexer.map_or("", String::as_str),
                "releaseGroup": release_title::release_fields(&grab.torrent_name).group,
            }),
        };
        records.extend(record(grab, &of));
    }
    Ok(query
        .page
        .cut(records, DEFAULT_PAGE_SIZE, ("date", "descending")))
}
