//! Which of a series' episodes are monitored: the rows of
//! `episode_monitor_state`, and the two ways they are written.
//!
//! **A mode is applied when it is chosen** ([`set_mode`],
//! [`recompute_series_monitoring`]): every row is rebuilt from the mode,
//! the files on disk and how far the series has aired. That is the
//! only write that replaces a row.
//!
//! **An episode that becomes known later gets a row of its own**
//! ([`ensure_series_monitoring_rows`], run by every RSS pass and every
//! series page view): the count grew, the schedule lists next week's
//! episode, or under Missing Episodes an episode has now aired. The
//! rows already there are not decided again, so a choice made by hand
//! holds, and so does an episode that was monitored before it aired.
//! Before, any change in the count rebuilt every row from the mode: a
//! long-runner's hand-set episodes came back every week, and Future
//! Episodes dropped each episode the moment it had aired.
//!
//! "Aired" is `local_metadata::aired_through`, the answer the Wanted
//! page, the library cards and the series page give.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::{
    models::{
        config, episode_airings, local_metadata, metadata_cache,
        monitoring::{self, EpisodeMonitorState, MonitorMode},
        series,
    },
    services::{anilist, media, own_season},
};

/// Held across "write the mode, then the rows computed from it", and
/// across every other write of the rows. Two picker choices made at the
/// same moment used to interleave (each read its mode, walked the
/// folder, then wrote), leaving All Episodes over rows that monitored
/// nothing. One lock for the process: the writes are short, and the
/// read that finds nothing to do never takes it.
static MONITOR_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

#[derive(Debug, Clone)]
pub struct MonitoringSummary {
    pub mode: MonitorMode,
    pub monitored_count: usize,
    pub total_count: usize,
}

pub async fn apply_monitor_mode(
    db: &SqlitePool,
    series_id: i64,
    mode: MonitorMode,
) -> Result<MonitoringSummary, String> {
    set_mode(db, series_id, mode, None).await
}

/// Write a series' mode, and with `manual_override` its pin too, then
/// rebuild its rows from it, as one step no other writer of either
/// comes between.
pub async fn set_mode(
    db: &SqlitePool,
    series_id: i64,
    mode: MonitorMode,
    manual_override: Option<bool>,
) -> Result<MonitoringSummary, String> {
    let _guard = MONITOR_LOCK.lock().await;
    match manual_override {
        Some(flag) => {
            series::update_monitor_mode_with_override(db, series_id, mode.as_str(), flag).await
        }
        None => series::update_monitor_mode(db, series_id, mode.as_str()).await,
    }
    .map_err(|e| e.to_string())?;
    recompute_locked(db, series_id).await
}

/// What a request from another app does to a series' monitoring: an
/// add or an update through the Sonarr / Radarr shims, where all that
/// is said is "monitored" or not.
///
/// - A series the request created takes All Episodes or None.
/// - A series that was here already and monitors its own episodes is
///   left as it is, mode and rows. Sonarr's series flag does not touch
///   its episodes' either, and flattening the series to All Episodes
///   undid the mode the user had chosen and every episode set by hand.
/// - A series that monitors none of its own (None, Future Seasons)
///   becomes All Episodes when asked for: that is what the request is.
/// - "Not monitored" turns an existing series off only when `explicit`
///   (an update that says so). On an add it is a default the request
///   carries, not a wish about a series it did not add.
///
/// The mode is written with the pin, like a picker's choice: the
/// request is a choice, and the watch-list sync must not undo it.
pub async fn apply_request(
    db: &SqlitePool,
    series_id: i64,
    created: bool,
    monitored: bool,
    explicit: bool,
) -> Result<(), String> {
    let mode = if monitored {
        MonitorMode::All
    } else {
        MonitorMode::None
    };
    if !created {
        let Some(row) = series::get_by_id(db, series_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err("Series not found".to_string());
        };
        let monitors_own = row.monitor_mode_enum().monitors_own_episodes();
        let leave = if monitored {
            monitors_own
        } else {
            !explicit || row.monitor_mode_enum() == MonitorMode::None
        };
        if leave {
            return Ok(());
        }
    }
    set_mode(db, series_id, mode, Some(true)).await.map(|_| ())
}

/// Apply the series' mode afresh: every row rebuilt. For a mode that
/// was just chosen, and for a new series once its metadata has arrived.
/// Not for a series whose count changed: see
/// [`ensure_series_monitoring_rows`].
pub async fn recompute_series_monitoring(
    db: &SqlitePool,
    series_id: i64,
) -> Result<MonitoringSummary, String> {
    let _guard = MONITOR_LOCK.lock().await;
    recompute_locked(db, series_id).await
}

async fn recompute_locked(db: &SqlitePool, series_id: i64) -> Result<MonitoringSummary, String> {
    // Read under the lock, so the mode is the one the rows are for.
    let Some(row) = series::get_by_id(db, series_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Series not found".to_string());
    };

    let mode = row.monitor_mode_enum();
    // With the cached detail: its next airing episode says how far the
    // series has aired when nothing else does yet (a series added a
    // moment ago, before its air dates are stamped).
    let cached = cached_detail(db, row.id).await;
    let known = known_episodes(db, &row, cached.as_ref()).await;
    if known.total <= 0 {
        monitoring::replace_series_states(db, row.id, &[])
            .await
            .map_err(|e| e.to_string())?;
        return Ok(MonitoringSummary {
            mode,
            monitored_count: 0,
            total_count: 0,
        });
    }

    let facts = Facts::load(db, &row, mode, &known).await;
    let states: Vec<EpisodeMonitorState> = (1..=known.total)
        .filter_map(|ep| {
            facts
                .decide(ep, false)
                .map(|monitored| EpisodeMonitorState {
                    episode_number: ep,
                    monitored,
                })
        })
        .collect();

    monitoring::replace_series_states(db, row.id, &states)
        .await
        .map_err(|e| e.to_string())?;

    Ok(MonitoringSummary {
        mode,
        monitored_count: states.iter().filter(|s| s.monitored).count(),
        total_count: known.total as usize,
    })
}

pub async fn ensure_series_monitoring_rows(
    db: &SqlitePool,
    tracked: &series::Series,
) -> Result<MonitoringSummary, String> {
    ensure_series_monitoring_rows_with_detail(db, tracked, None).await
}

/// [`ensure_series_monitoring_rows`] for a caller that already holds the
/// series' `series_metadata_cache` detail (the series page): the episode
/// count is taken from it instead of reading and parsing the row again.
///
/// Gives every episode that has no row yet the one its mode says, and
/// touches no row that exists. Most calls find nothing missing and only
/// count.
pub async fn ensure_series_monitoring_rows_with_detail(
    db: &SqlitePool,
    tracked: &series::Series,
    cached_detail: Option<&anilist::AnimeDetail>,
) -> Result<MonitoringSummary, String> {
    let mode = tracked.monitor_mode_enum();
    let known = known_episodes(db, tracked, cached_detail).await;
    let due = rows_due(db, tracked, mode, &known).await;
    let (have, monitored) = monitoring::rows_within(db, tracked.id, due)
        .await
        .map_err(|e| e.to_string())?;
    if have >= i64::from(due) {
        return Ok(MonitoringSummary {
            mode,
            monitored_count: monitored as usize,
            total_count: known.total.max(0) as usize,
        });
    }

    let _guard = MONITOR_LOCK.lock().await;
    // Again under the lock: a mode chosen meanwhile has rebuilt the
    // rows, and what is added here has to be that mode's.
    let Some(row) = series::get_by_id(db, tracked.id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Series not found".to_string());
    };
    let mode = row.monitor_mode_enum();
    // The rows are decided with the cached detail in hand, as a mode
    // choice decides them.
    let read = match cached_detail {
        Some(_) => None,
        None => self::cached_detail(db, row.id).await,
    };
    let known = known_episodes(db, &row, cached_detail.or(read.as_ref())).await;
    let existing: Vec<i32> = monitoring::get_series_states(db, row.id)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|s| s.episode_number)
        .collect();
    let had: HashSet<i32> = existing.iter().copied().collect();
    // An episode past every row the series had came to be known after
    // its mode was applied.
    let last_row = existing.iter().copied().max();
    let facts = Facts::load(db, &row, mode, &known).await;
    let new: Vec<EpisodeMonitorState> = (1..=known.total)
        .filter(|ep| !had.contains(ep))
        .filter_map(|ep| {
            let late = last_row.is_some_and(|last| ep > last);
            facts.decide(ep, late).map(|monitored| EpisodeMonitorState {
                episode_number: ep,
                monitored,
            })
        })
        .collect();
    monitoring::add_states(db, row.id, &new)
        .await
        .map_err(|e| e.to_string())?;

    let (_, monitored) = monitoring::rows_within(db, row.id, known.total)
        .await
        .map_err(|e| e.to_string())?;
    Ok(MonitoringSummary {
        mode,
        monitored_count: monitored as usize,
        total_count: known.total.max(0) as usize,
    })
}

/// Give every episode that has aired since its series' rows were last
/// looked at the row its mode says, and return how many series gained
/// one. For the pages that read the rows of the whole library (Wanted,
/// the library cards): an RSS sync or a view of the series' page gives
/// an episode its row, and with RSS off neither happened, so a newly
/// aired episode was on Wanted only once somebody opened its series.
///
/// One query over the rows for the library. A series is opened only when
/// an aired episode has no row, which is once an episode. `aired` is
/// `local_metadata::aired_episode_counts`' answer.
pub async fn ensure_rows_for_aired(
    db: &SqlitePool,
    library: &[series::Series],
    aired: &HashMap<i64, i64>,
) -> usize {
    let Ok(rows) = monitoring::row_extent_all_series(db).await else {
        return 0;
    };
    let mut gained = 0;
    for s in library {
        if !s.monitor_mode_enum().monitors_own_episodes() {
            continue;
        }
        let total = i64::from(s.episodes.unwrap_or(0));
        let bound = local_metadata::aired_bound(&s.status, total, aired.get(&s.id).copied());
        let due = if total > 0 { bound.min(total) } else { bound };
        let (count, last) = rows.get(&s.id).copied().unwrap_or((0, 0));
        if count >= due && count == last {
            continue;
        }
        // Rows with a gap between them (an episode ahead set by hand).
        if count != last {
            let due = due.clamp(0, i64::from(i32::MAX)) as i32;
            match monitoring::rows_within(db, s.id, due).await {
                Ok((have, _)) if have < i64::from(due) => {}
                _ => continue,
            }
        }
        if ensure_series_monitoring_rows(db, s).await.is_ok() {
            gained += 1;
        }
    }
    gained
}

/// How many episodes a series is known to have ([`known_episodes`]), for
/// the searches. `detail` is its cached detail when the caller has it.
pub async fn known_episode_count(
    db: &SqlitePool,
    row: &series::Series,
    detail: Option<&anilist::AnimeDetail>,
) -> i32 {
    known_episodes(db, row, detail).await.total.max(0)
}

/// A series' monitored and total episode counts as its rows stand, for
/// a caller that changed one row by hand and must not have the mode
/// applied over it.
pub async fn summary(db: &SqlitePool, series_id: i64) -> Result<MonitoringSummary, String> {
    let Some(row) = series::get_by_id(db, series_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Series not found".to_string());
    };
    let known = known_episodes(db, &row, None).await;
    let (rows, monitored) = monitoring::state_counts(db, row.id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(MonitoringSummary {
        mode: row.monitor_mode_enum(),
        monitored_count: monitored as usize,
        // The episodes, not the rows: under Missing Episodes an episode
        // has no row until it has aired. The rows when they are more
        // (a count that is no longer known).
        total_count: i64::from(known.total).max(rows) as usize,
    })
}

async fn cached_detail(db: &SqlitePool, series_id: i64) -> Option<anilist::AnimeDetail> {
    metadata_cache::get_by_series_id(db, series_id)
        .await
        .ok()
        .flatten()
        .map(|cached| cached.detail)
}

/// The episodes a series is known to have.
struct Known {
    /// `1..=total` are its episodes. For a series with a count, the
    /// count. For one without (a long-runner, a season whose length is
    /// not announced) the episodes aired so far and the ones the
    /// schedule already lists, so next week's episode has a row before
    /// it airs.
    total: i32,
    /// The cached detail's next airing episode, when the detail was at
    /// hand.
    next_airing: Option<i32>,
}

/// The episodes a tracked series is known to have, preferring the
/// AniList-reported `episodes` field and falling back through cached
/// metadata (`next_airing_episode - 1`) and the cached episode map.
/// This matters for currently-airing long-runners like One Piece where
/// AniList reports `episodes: null`: without the fallback, monitoring
/// recomputes against zero episodes and the per-episode Monitor buttons
/// have nothing to toggle. `cached_detail` is the series'
/// `series_metadata_cache` detail when the caller has already read it.
async fn known_episodes(
    db: &SqlitePool,
    row: &series::Series,
    cached_detail: Option<&anilist::AnimeDetail>,
) -> Known {
    // Each source read through the provider bound: a row or blob
    // stored before it existed, or an airing schedule's episode number,
    // becomes the length of a `1..=n` vector below.
    if let Some(n) = row
        .episodes
        .and_then(|n| anilist::plausible_episode_count(n.into()))
    {
        return Known {
            total: n,
            next_airing: cached_detail.and_then(|d| d.next_airing_episode),
        };
    }
    let read;
    let detail = match cached_detail {
        Some(detail) => Some(detail),
        None => {
            read = self::cached_detail(db, row.id).await;
            read.as_ref()
        }
    };
    let next_airing = detail.and_then(|d| d.next_airing_episode);
    let from_cache = detail.map_or(0, |d| d.effective_episode_count());
    let listed = if from_cache > 0 {
        from_cache
    } else {
        match local_metadata::get_episode_map_for_series(db, row.id).await {
            Ok(map) => map
                .keys()
                .copied()
                .filter(|&n| anilist::plausible_episode_count(n.into()).is_some())
                .max()
                .unwrap_or(0),
            Err(_) => 0,
        }
    };
    if detail.is_some_and(|d| d.episodes.is_some_and(|n| n > 0)) {
        // The cached detail has the count the row lacks.
        return Known {
            total: listed,
            next_airing,
        };
    }
    let scheduled = episode_airings::last_scheduled_episode(db, row.id)
        .await
        .ok()
        .flatten()
        .and_then(anilist::plausible_episode_count)
        .unwrap_or(0);
    Known {
        total: listed.max(next_airing.unwrap_or(0)).max(scheduled),
        next_airing,
    }
}

fn has_ended(status: &str) -> bool {
    matches!(
        status.trim().to_ascii_uppercase().as_str(),
        "FINISHED" | "FINISHED_AIRING" | "CANCELLED"
    )
}

/// How far the series has aired: `local_metadata::aired_through`, the
/// cached dates and the airing schedule read together. Cache-only by
/// design, like everything here: this runs on the request path for a
/// monitor change, an add and a series page view, where a live provider
/// fetch once stalled the handler for seconds.
async fn aired_through(db: &SqlitePool, row: &series::Series, known: &Known) -> i64 {
    local_metadata::aired_through(
        db,
        row.id,
        row.status.trim().to_ascii_uppercase().as_str(),
        i64::from(known.total),
        known.next_airing,
    )
    .await
}

/// The last episode that is due a row. Every known episode, except
/// under Missing Episodes on a series still airing, where an episode
/// waits for its row until it has aired.
async fn rows_due(db: &SqlitePool, row: &series::Series, mode: MonitorMode, known: &Known) -> i32 {
    if mode != MonitorMode::Missing || has_ended(&row.status) || known.total <= 0 {
        return known.total.max(0);
    }
    aired_through(db, row, known)
        .await
        .clamp(0, i64::from(known.total)) as i32
}

/// What a series' rows are decided from.
struct Facts {
    mode: MonitorMode,
    ended: bool,
    /// Episodes at or below this have aired.
    aired: i64,
    on_disk: HashSet<i32>,
}

impl Facts {
    async fn load(db: &SqlitePool, row: &series::Series, mode: MonitorMode, known: &Known) -> Self {
        let cfg = config::get_config(db)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let disk_files = media::scan_series_folder(&cfg.media_root, &row.folder_name).await;
        Facts {
            mode,
            ended: has_ended(&row.status),
            aired: aired_through(db, row, known).await,
            on_disk: own_season::read_files(
                db,
                row.id,
                i64::from(row.episodes.unwrap_or(0)),
                disk_files,
            )
            .await
            .present_episodes(),
        }
    }

    fn decide(&self, episode: i32, late: bool) -> Option<bool> {
        monitored_by_mode(
            self.mode,
            self.on_disk.contains(&episode),
            i64::from(episode) <= self.aired,
            self.ended,
            late,
        )
    }
}

/// Whether a mode monitors an episode, or `None` when the episode gets
/// no row yet. `late` is an episode that came to be known after the
/// mode was applied to the series: one more aired, or the count grew.
///
/// - Missing Episodes is "aired and not on disk", so an episode that
///   has not aired has no row, and gets one when it has. Deciding it
///   early would leave next week's episode unmonitored for good.
/// - Future Episodes is "not aired yet" at the moment the mode is
///   applied. An episode that turns up later is one of those, whether
///   or not it has aired by the time Ryokan hears of it. A series that
///   has ended has nothing ahead, however late its count is corrected.
fn monitored_by_mode(
    mode: MonitorMode,
    on_disk: bool,
    aired: bool,
    ended: bool,
    late: bool,
) -> Option<bool> {
    match mode {
        MonitorMode::All => Some(true),
        MonitorMode::None => Some(false),
        // The entry's own episodes are not what this mode is
        // for: `services::future_seasons` adds its sequels.
        MonitorMode::FutureSeasons => Some(false),
        MonitorMode::Existing => Some(on_disk),
        MonitorMode::Missing if on_disk => Some(false),
        MonitorMode::Missing => aired.then_some(true),
        MonitorMode::Future => Some(!on_disk && !ended && (!aired || late)),
    }
}

#[cfg(test)]
mod tests {
    //! `monitored_by_mode` drives every "what should I grab?" decision
    //! in Ryokan: the modes crossed with on disk or not, aired or not,
    //! ended or not, and whether the episode came to be known after the
    //! mode was applied. It is pure, so the whole table is cheap to pin.
    use super::*;

    /// `(on_disk, aired, ended, late)` for every combination.
    fn every_case() -> Vec<(bool, bool, bool, bool)> {
        let b = [false, true];
        let mut out = Vec::new();
        for on_disk in b {
            for aired in b {
                for ended in b {
                    for late in b {
                        out.push((on_disk, aired, ended, late));
                    }
                }
            }
        }
        out
    }

    #[test]
    fn all_none_and_future_seasons_do_not_look_at_the_episode() {
        for (on_disk, aired, ended, late) in every_case() {
            let ask = |mode| monitored_by_mode(mode, on_disk, aired, ended, late);
            assert_eq!(ask(MonitorMode::All), Some(true));
            assert_eq!(ask(MonitorMode::None), Some(false));
            // The mode is about the sequels.
            assert_eq!(ask(MonitorMode::FutureSeasons), Some(false));
        }
    }

    #[test]
    fn existing_mode_monitors_only_on_disk() {
        for (on_disk, aired, ended, late) in every_case() {
            assert_eq!(
                monitored_by_mode(MonitorMode::Existing, on_disk, aired, ended, late),
                Some(on_disk)
            );
        }
    }

    #[test]
    fn missing_mode_is_aired_and_not_on_disk() {
        for (on_disk, aired, ended, late) in every_case() {
            let got = monitored_by_mode(MonitorMode::Missing, on_disk, aired, ended, late);
            let want = match (on_disk, aired) {
                (true, _) => Some(false),
                (false, true) => Some(true),
                // Not aired yet: no row until it has.
                (false, false) => None,
            };
            assert_eq!(got, want, "on_disk={on_disk} aired={aired}");
        }
    }

    #[test]
    fn future_mode_monitors_what_had_not_aired_when_it_was_applied() {
        let ask = |on_disk, aired, ended, late| {
            monitored_by_mode(MonitorMode::Future, on_disk, aired, ended, late)
        };
        // Applied now: the unaired episodes, and not the backlog.
        assert_eq!(ask(false, false, false, false), Some(true));
        assert_eq!(ask(false, true, false, false), Some(false));
        // An episode that turned up later was ahead when the mode was
        // applied, even when it has aired by now.
        assert_eq!(ask(false, true, false, true), Some(true));
        assert_eq!(ask(false, false, false, true), Some(true));
        // Even a future-aired episode that's somehow on disk (manual
        // import? grab landed early?) is not monitored: it's already
        // there, no point in re-grabbing.
        for (_, aired, ended, late) in every_case() {
            assert_eq!(ask(true, aired, ended, late), Some(false));
        }
        // A finished series has, by definition, nothing in the future,
        // whether its air dates are cached or not, and however late
        // its count is corrected.
        for (on_disk, aired, _, late) in every_case() {
            assert_eq!(ask(on_disk, aired, true, late), Some(false));
        }
    }

    #[test]
    fn finished_statuses_from_every_provider_count_as_ended() {
        for status in ["FINISHED", "finished_airing", " Cancelled "] {
            assert!(has_ended(status), "{status:?}");
        }
        for status in ["RELEASING", "NOT_YET_RELEASED", "HIATUS", ""] {
            assert!(!has_ended(status), "{status:?}");
        }
    }
}

#[cfg(test)]
mod count_bound_tests {
    use crate::test_support::{in_memory_pool, seed_series};

    #[tokio::test]
    async fn a_stored_count_past_the_bound_never_becomes_a_range() {
        // A row written before the provider bound existed: the
        // recompute built `1..=episodes` whole.
        let db = in_memory_pool().await;
        let id = seed_series(&db, 77, "Show").await;
        sqlx::query("UPDATE series SET episodes = 2147483647 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let summary = super::recompute_series_monitoring(&db, id).await.unwrap();
        assert_eq!(summary.total_count, 0);
    }
}

#[cfg(test)]
mod ensure_tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    fn detail(id: i64, next_airing_episode: Option<i32>) -> anilist::AnimeDetail {
        anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: "Long Runner".to_string(),
            title_english: "Long Runner".to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: "RELEASING".to_string(),
            status_display: "Releasing".to_string(),
            episodes: None,
            duration: Some(24),
            season: String::new(),
            season_year: Some(1999),
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        }
    }

    async fn set_series(db: &SqlitePool, id: i64, episodes: Option<i32>, mode: &str) {
        sqlx::query("UPDATE series SET episodes = ?, monitor_mode = ? WHERE id = ?")
            .bind(episodes)
            .bind(mode)
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }

    async fn row(db: &SqlitePool, id: i64) -> series::Series {
        series::get_by_id(db, id).await.unwrap().unwrap()
    }

    /// With every episode's row in place, nothing is written: the
    /// summary counts the monitored rows as they stand.
    #[tokio::test]
    async fn ensure_only_counts_when_no_episode_lacks_a_row() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 41, "Twelve").await;
        set_series(&db, id, Some(12), "all").await;

        let summary = ensure_series_monitoring_rows(&db, &row(&db, id).await)
            .await
            .unwrap();
        assert_eq!((summary.total_count, summary.monitored_count), (12, 12));
        assert_eq!(monitoring::state_counts(&db, id).await.unwrap(), (12, 12));

        monitoring::set_episode_monitored(&db, id, 3, false)
            .await
            .unwrap();
        monitoring::set_episode_monitored(&db, id, 4, false)
            .await
            .unwrap();
        let summary = ensure_series_monitoring_rows(&db, &row(&db, id).await)
            .await
            .unwrap();
        assert_eq!((summary.total_count, summary.monitored_count), (12, 10));
        assert_eq!(monitoring::state_counts(&db, id).await.unwrap(), (12, 10));
        let read = summary_of(&db, id).await;
        assert_eq!((read.total_count, read.monitored_count), (12, 10));
    }

    async fn summary_of(db: &SqlitePool, id: i64) -> MonitoringSummary {
        summary(db, id).await.unwrap()
    }

    /// A series with no episode count of its own (One Piece) takes it
    /// from its cached detail: handing that detail over gives the total
    /// the cache read gives, and the detail handed over is what counts.
    #[tokio::test]
    async fn a_passed_detail_gives_the_cached_total() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 42, "Long Runner").await;
        set_series(&db, id, None, "all").await;
        let cached = detail(42, Some(9));
        crate::models::metadata_cache::upsert(&db, id, 42, None, &cached)
            .await
            .unwrap();

        // Eight have aired and the ninth is the next: nine episodes
        // are known.
        let tracked = row(&db, id).await;
        let read = ensure_series_monitoring_rows(&db, &tracked).await.unwrap();
        let passed = ensure_series_monitoring_rows_with_detail(&db, &tracked, Some(&cached))
            .await
            .unwrap();
        assert_eq!(read.total_count, 9);
        assert_eq!(passed.total_count, read.total_count);
        assert_eq!(passed.monitored_count, read.monitored_count);

        // The cache is not read when a detail is handed over: a detail
        // whose next episode is the eleventh makes eleven rows, where
        // the cache's nine would have added none.
        let newer = detail(42, Some(11));
        let passed = ensure_series_monitoring_rows_with_detail(&db, &tracked, Some(&newer))
            .await
            .unwrap();
        assert_eq!((passed.total_count, passed.monitored_count), (11, 11));
        assert_eq!(monitoring::state_counts(&db, id).await.unwrap(), (11, 11));
    }
}

/// The rows a mode leaves behind, and what a later change in what is
/// known of the series does to them.
#[cfg(test)]
mod row_tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    fn detail(id: i64, next_airing_episode: Option<i32>) -> anilist::AnimeDetail {
        anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: "Show".to_string(),
            title_english: "Show".to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: "RELEASING".to_string(),
            status_display: "Releasing".to_string(),
            episodes: None,
            duration: Some(24),
            season: String::new(),
            season_year: Some(1999),
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        }
    }

    /// A releasing series in `mode` with `episodes` as its count.
    async fn airing_series(db: &SqlitePool, anilist_id: i64, episodes: Option<i32>) -> i64 {
        let id = seed_series(db, anilist_id, &format!("Show {anilist_id}")).await;
        sqlx::query("UPDATE series SET episodes = ?, status = 'RELEASING' WHERE id = ?")
            .bind(episodes)
            .bind(id)
            .execute(db)
            .await
            .unwrap();
        id
    }

    /// The airing slot of an episode, `offset` seconds from now.
    async fn slot(db: &SqlitePool, id: i64, episode: i32, offset: i64) {
        sqlx::query(
            "INSERT INTO episode_airings (series_id, episode, airing_at)
             VALUES (?, ?, unixepoch() + ?)
             ON CONFLICT(series_id, episode) DO UPDATE SET airing_at = excluded.airing_at",
        )
        .bind(id)
        .bind(episode)
        .bind(offset)
        .execute(db)
        .await
        .unwrap();
    }

    /// A cached episode row: dated `days` from today, or Kitsu's `-`.
    async fn dated(db: &SqlitePool, id: i64, episode: i32, days: Option<i64>) {
        sqlx::query(
            "INSERT INTO series_episode_metadata (series_id, episode_number, title, aired, source)
             VALUES (?, ?, 'e', COALESCE(date('now', ? || ' days'), '-'), 'kitsu')",
        )
        .bind(id)
        .bind(episode)
        .bind(days)
        .execute(db)
        .await
        .unwrap();
    }

    async fn choose(db: &SqlitePool, id: i64, mode: MonitorMode) -> MonitoringSummary {
        apply_monitor_mode(db, id, mode).await.unwrap()
    }

    async fn ensure(db: &SqlitePool, id: i64) -> MonitoringSummary {
        let row = series::get_by_id(db, id).await.unwrap().unwrap();
        ensure_series_monitoring_rows(db, &row).await.unwrap()
    }

    async fn monitored(db: &SqlitePool, id: i64) -> Vec<i32> {
        monitoring::get_monitored_episode_numbers(db, id)
            .await
            .unwrap()
    }

    const DAY: i64 = 86_400;

    /// One Piece: AniList gives no count, so the series' episodes are
    /// the ones aired. Future Episodes has to reach the next one, or it
    /// monitors nothing at all.
    #[tokio::test]
    async fn future_monitors_the_next_episode_of_a_series_with_no_count() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 21, None).await;
        metadata_cache::upsert(&db, id, 21, None, &detail(21, Some(9)))
            .await
            .unwrap();
        for ep in 1..=8 {
            dated(&db, id, ep, Some(-7 * i64::from(9 - ep))).await;
            slot(&db, id, ep, -7 * DAY * i64::from(9 - ep)).await;
        }
        slot(&db, id, 9, 2 * DAY).await;

        let summary = choose(&db, id, MonitorMode::Future).await;
        assert_eq!(monitored(&db, id).await, [9]);
        assert_eq!((summary.monitored_count, summary.total_count), (1, 9));

        // It airs, and the one after it is scheduled: episode 9 stays
        // monitored and episode 10 joins it.
        slot(&db, id, 9, -DAY).await;
        slot(&db, id, 10, 6 * DAY).await;
        dated(&db, id, 9, Some(-1)).await;
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [9, 10]);
    }

    /// A new episode appearing leaves the rows already there alone: the
    /// choices a person made by hand on a weekly show held for a week.
    #[tokio::test]
    async fn a_count_change_only_adds_rows_for_the_new_episodes() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 22, Some(12)).await;
        choose(&db, id, MonitorMode::All).await;
        monitoring::set_episode_monitored(&db, id, 3, false)
            .await
            .unwrap();
        monitoring::set_episode_monitored(&db, id, 4, false)
            .await
            .unwrap();

        sqlx::query("UPDATE series SET episodes = 14 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let summary = ensure(&db, id).await;
        assert_eq!((summary.total_count, summary.monitored_count), (14, 12));
        let states = monitoring::get_series_states(&db, id).await.unwrap();
        assert_eq!(states.len(), 14);
        assert!(!states[2].monitored && !states[3].monitored);
        assert!(states[12].monitored && states[13].monitored);

        // A count that shrinks takes no row away either.
        sqlx::query("UPDATE series SET episodes = 13 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        ensure(&db, id).await;
        assert_eq!(
            monitoring::get_series_states(&db, id).await.unwrap().len(),
            14
        );
    }

    /// A season in progress whose provider dates stop short of what has
    /// aired (Tenrai lags, Kitsu writes `-`): the airing schedule says
    /// episode 10 aired, so Missing takes it and Future does not.
    #[tokio::test]
    async fn missing_and_future_read_the_airing_schedule() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 23, Some(12)).await;
        for ep in 1..=9 {
            dated(&db, id, ep, Some(-7 * i64::from(11 - ep))).await;
        }
        for ep in 10..=12 {
            dated(&db, id, ep, None).await;
        }
        slot(&db, id, 10, -6 * DAY).await;
        slot(&db, id, 11, DAY).await;

        choose(&db, id, MonitorMode::Missing).await;
        assert_eq!(monitored(&db, id).await, (1..=10).collect::<Vec<_>>());
        choose(&db, id, MonitorMode::Future).await;
        assert_eq!(monitored(&db, id).await, [11, 12]);
    }

    /// No provider date at all, as Kitsu leaves a season in progress:
    /// Missing monitored nothing and Future the whole backlog.
    #[tokio::test]
    async fn an_undated_season_is_split_by_the_schedule_alone() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 24, Some(13)).await;
        for ep in 1..=13 {
            dated(&db, id, ep, None).await;
            slot(&db, id, ep, i64::from(ep - 11) * 7 * DAY - DAY).await;
        }
        choose(&db, id, MonitorMode::Missing).await;
        assert_eq!(monitored(&db, id).await, (1..=11).collect::<Vec<_>>());
        choose(&db, id, MonitorMode::Future).await;
        assert_eq!(monitored(&db, id).await, [12, 13]);
    }

    /// A series added a moment ago: its air dates are not stamped yet
    /// and its provider lists none, but the cached detail says which
    /// episode is next. The mode is split there, not at "everything has
    /// aired", which left Future Episodes monitoring nothing for good.
    #[tokio::test]
    async fn the_cached_next_episode_splits_a_series_with_no_dates_yet() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 28, Some(12)).await;
        metadata_cache::upsert(&db, id, 28, None, &detail(28, Some(5)))
            .await
            .unwrap();
        choose(&db, id, MonitorMode::Future).await;
        assert_eq!(monitored(&db, id).await, (5..=12).collect::<Vec<_>>());
        choose(&db, id, MonitorMode::Missing).await;
        assert_eq!(monitored(&db, id).await, [1, 2, 3, 4]);
    }

    /// Missing Episodes takes an episode once it has aired, and a row a
    /// person set by hand is not decided again.
    #[tokio::test]
    async fn missing_takes_an_episode_when_it_airs() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 25, Some(6)).await;
        for ep in 1..=6 {
            slot(&db, id, ep, i64::from(ep - 3) * 7 * DAY - DAY).await;
        }
        choose(&db, id, MonitorMode::Missing).await;
        assert_eq!(monitored(&db, id).await, [1, 2, 3]);
        // Episode 2 is one the user does not want; 5 one they do.
        monitoring::set_episode_monitored(&db, id, 2, false)
            .await
            .unwrap();

        // A week on: episode 4 has aired.
        for ep in 1..=6 {
            slot(&db, id, ep, i64::from(ep - 4) * 7 * DAY - DAY).await;
        }
        let summary = ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [1, 3, 4]);
        assert_eq!(summary.total_count, 6);
        assert_eq!(summary.monitored_count, 3);
    }

    /// f25: in a folder merged the Sonarr way, `Season 02/... S02E03` is
    /// the sequel's third episode. The page, the card and Wanted called
    /// episode 3 missing, and Missing Episodes left it unmonitored
    /// because it "exists".
    #[tokio::test]
    async fn another_seasons_file_is_not_this_series_episode() {
        let db = in_memory_pool().await;
        let root = tempfile::tempdir().unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: root.path().to_string_lossy().into_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let id = airing_series(&db, 40, Some(4)).await;
        // Refreshed, with nothing before it: a first season.
        sqlx::query(
            "UPDATE series SET status = 'FINISHED', cumulative_offset_known = 1 WHERE id = ?",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let folder = root.path().join(row.folder_name);
        std::fs::create_dir_all(folder.join("Season 02")).unwrap();
        std::fs::write(folder.join("Show 40 - S01E01.mkv"), b"x").unwrap();
        std::fs::write(folder.join("Season 02/Show 40 - S02E03.mkv"), b"x").unwrap();
        choose(&db, id, MonitorMode::Missing).await;
        assert_eq!(monitored(&db, id).await, [2, 3, 4]);
        choose(&db, id, MonitorMode::Existing).await;
        assert_eq!(monitored(&db, id).await, [1]);
    }

    /// A sequel kept under its own season has its episodes, and so does
    /// one whose season nothing gives: Missing Episodes must not turn
    /// them on.
    #[tokio::test]
    async fn a_sequel_s_own_season_files_are_not_missing() {
        let db = in_memory_pool().await;
        let root = tempfile::tempdir().unwrap();
        config::save_config(
            &db,
            &config::Config {
                media_root: root.path().to_string_lossy().into_owned(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        for (anilist_id, title) in [(43, "Kept Show Season 2"), (44, "Kept Show: Farmland")] {
            let id = seed_series(&db, anilist_id, title).await;
            sqlx::query("UPDATE series SET episodes = 4, status = 'FINISHED' WHERE id = ?")
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
            let row = series::get_by_id(&db, id).await.unwrap().unwrap();
            let folder = root.path().join(row.folder_name).join("Season 02");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("Kept Show - S02E03.mkv"), b"x").unwrap();
            choose(&db, id, MonitorMode::Missing).await;
            assert_eq!(monitored(&db, id).await, [1, 2, 4], "{title}");
        }
    }

    /// An episode that has aired since its series' rows were written
    /// gets its row from one look at the library, and only its series is
    /// opened for it.
    #[tokio::test]
    async fn a_newly_aired_episode_gets_its_row_from_a_look_at_the_library() {
        let db = in_memory_pool().await;
        let airing = airing_series(&db, 41, Some(6)).await;
        for ep in 1..=6 {
            slot(&db, airing, ep, i64::from(ep - 3) * 7 * DAY - DAY).await;
        }
        choose(&db, airing, MonitorMode::Missing).await;
        let off = airing_series(&db, 42, Some(6)).await;
        for ep in 1..=6 {
            slot(&db, off, ep, -DAY).await;
        }
        choose(&db, off, MonitorMode::None).await;
        monitoring::replace_series_states(&db, off, &[])
            .await
            .unwrap();
        let library = series::get_all(&db).await.unwrap();
        let look = || async {
            let aired = local_metadata::aired_episode_counts(&db).await.unwrap();
            ensure_rows_for_aired(&db, &library, &aired).await
        };
        assert_eq!(look().await, 0, "nothing has aired since");

        for ep in 1..=6 {
            slot(&db, airing, ep, i64::from(ep - 4) * 7 * DAY - DAY).await;
        }
        assert_eq!(look().await, 1);
        assert_eq!(monitored(&db, airing).await, [1, 2, 3, 4]);
        assert_eq!(look().await, 0, "and only once");
        assert!(
            monitoring::get_series_states(&db, off)
                .await
                .unwrap()
                .is_empty(),
            "a series set to None wants nothing"
        );
    }

    /// A finished series under Future Episodes has nothing ahead of it,
    /// whenever its episodes come to be known.
    #[tokio::test]
    async fn a_finished_series_gains_no_monitored_episode_under_future() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 26, Some(14)).await;
        sqlx::query("UPDATE series SET status = 'FINISHED' WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        choose(&db, id, MonitorMode::Future).await;
        // AniList counts 28 where the fallback provider counted 14.
        sqlx::query("UPDATE series SET episodes = 28 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let summary = ensure(&db, id).await;
        assert_eq!((summary.total_count, summary.monitored_count), (28, 0));
    }

    /// The mode and the rows computed from it are written as one step:
    /// two choices made at the same moment leave one of them, whole.
    #[tokio::test]
    async fn two_mode_changes_at_once_leave_the_mode_and_the_rows_agreeing() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 27, Some(12)).await;
        for _ in 0..40 {
            let (a, b) = tokio::join!(
                apply_monitor_mode(&db, id, MonitorMode::All),
                apply_monitor_mode(&db, id, MonitorMode::None),
            );
            a.unwrap();
            b.unwrap();
            let row = series::get_by_id(&db, id).await.unwrap().unwrap();
            let want = if row.monitor_mode_enum() == MonitorMode::All {
                12
            } else {
                0
            };
            assert_eq!(monitored(&db, id).await.len(), want, "{}", row.monitor_mode);
        }
    }
}
