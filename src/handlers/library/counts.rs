//! What each series of the library has, is missing and is downloading:
//! the numbers on a library card, and in `GET /api/library`.

use std::collections::{HashMap, HashSet};

use sqlx::SqlitePool;

use crate::models::{episode_tags, local_metadata, monitoring, series};
use crate::services::own_season::SeriesFiles;
use crate::services::{media, monitoring as monitoring_service, own_season};

/// One series' numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SeriesCounts {
    pub aired: i64,
    pub downloaded: i64,
    /// Aired episodes that are monitored and not here.
    pub missing: usize,
    pub downloading: bool,
}

/// What the counts are read from, loaded once for many series.
pub(crate) struct LibraryCounts {
    disk: HashMap<i64, SeriesFiles>,
    aired: HashMap<i64, i64>,
    completed: HashMap<i64, HashSet<i32>>,
    downloading: HashSet<i64>,
    monitored: HashMap<i64, HashSet<i32>>,
}

impl LibraryCounts {
    /// Each source is one round trip, proportional to the library: a
    /// batched folder scan (single spawn_blocking hop), the aired-count
    /// GROUP BY, the active-tag-state slice and the monitored rows.
    pub(crate) async fn load(
        db: &SqlitePool,
        media_root: &str,
        library: &[series::Series],
    ) -> Self {
        let folders: Vec<(i64, String)> = library
            .iter()
            .map(|s| (s.id, s.folder_name.clone()))
            .collect();
        let (disk, aired, tag_rows, monitored) = tokio::join!(
            media::scan_series_folders_batch(media_root, folders),
            local_metadata::aired_episode_counts(db),
            episode_tags::active_states_all_series(db),
            monitoring::get_monitored_all_series(db),
        );
        let totals: HashMap<i64, i64> = library
            .iter()
            .map(|s| (s.id, i64::from(s.episodes.unwrap_or(0))))
            .collect();
        let disk =
            own_season::read_batch(db, disk, |id| totals.get(&id).copied().unwrap_or(0)).await;
        let aired = aired.unwrap_or_default();
        let mut monitored = monitored.unwrap_or_default();
        // An episode that has just aired has no row yet, and a card would
        // not count it as missing. As the Wanted page does.
        if monitoring_service::ensure_rows_for_aired(db, library, &aired).await > 0 {
            monitored = monitoring::get_monitored_all_series(db)
                .await
                .unwrap_or(monitored);
        }
        let mut completed: HashMap<i64, HashSet<i32>> = HashMap::new();
        let mut downloading: HashSet<i64> = HashSet::new();
        for (sid, ep, tag_state) in tag_rows.unwrap_or_default() {
            if tag_state == "grabbed" {
                downloading.insert(sid);
            } else {
                completed.entry(sid).or_default().insert(ep);
            }
        }
        Self {
            disk,
            aired,
            completed,
            downloading,
            monitored,
        }
    }

    pub(crate) fn of(&self, s: &series::Series) -> SeriesCounts {
        let total = i64::from(s.episodes.unwrap_or(0));
        // Downloaded = distinct episode numbers on disk or with a
        // completed grab tag: the same union the series page's
        // `downloaded` flag uses, over the files that page shows
        // (`services::own_season`).
        let mut have: HashSet<i32> = self
            .disk
            .get(&s.id)
            .map(SeriesFiles::shown_episodes)
            .unwrap_or_default();
        if let Some(eps) = self.completed.get(&s.id) {
            have.extend(eps);
        }
        // A number past the count is an extra (`S01E13` beside twelve),
        // and counted as one it made up for an episode that is missing.
        if total > 0 {
            have.retain(|ep| i64::from(*ep) <= total);
        }
        // The Wanted page's bound too: one rule, in the model.
        let aired = local_metadata::aired_bound(&s.status, total, self.aired.get(&s.id).copied());
        // Aired episodes that are monitored and not here: what the
        // Wanted page lists for the series, and what Sonarr means by
        // "missing". An aired episode nobody asked for (everything
        // before the join point under the default `future` mode) is
        // absent, not missing: counting those turned a series red, and
        // listed it under Filter > Missing, while Wanted had nothing to
        // search for. So is one whose file may be another season's:
        // nothing looks for it.
        let unclear = self
            .disk
            .get(&s.id)
            .map(SeriesFiles::unclear_episodes)
            .unwrap_or_default();
        let missing = if s.monitor_mode == "none" {
            0
        } else {
            self.monitored.get(&s.id).map_or(0, |eps| {
                eps.iter()
                    .filter(|ep| **ep >= 1 && i64::from(**ep) <= aired && !have.contains(*ep))
                    .filter(|ep| !unclear.contains(*ep))
                    .count()
            })
        };
        SeriesCounts {
            aired,
            downloaded: have.len() as i64,
            missing,
            downloading: self.downloading.contains(&s.id),
        }
    }
}
