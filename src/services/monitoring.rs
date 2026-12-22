//! Which of a series' episodes are monitored: the rows of
//! `episode_monitor_state`, and the two ways they are written.
//!
//! A mode is applied when it is chosen ([`set_mode`],
//! [`recompute_series_monitoring`]): every row is rebuilt from the mode,
//! the files on disk and how far the series has aired. That is the only
//! write that replaces a row.
//!
//! An episode that becomes known later gets a row of its own
//! ([`ensure_series_monitoring_rows`]): the count grew, the schedule lists
//! next week's episode, or under Missing Episodes an episode has aired.
//! Existing rows are not decided again, so a choice made by hand holds,
//! and so does an episode monitored before it aired.
//!
//! "Aired" is `local_metadata::aired_through`, the answer the Wanted page,
//! the library cards and the series page give. It has three shapes
//! (`local_metadata::Aired`):
//!
//! - None has aired: Future Episodes monitors every episode and Missing
//!   Episodes writes no row yet.
//! - Nothing says (an add while AniList is down, a MAL series whose list
//!   has no dates): the rows are written provisional. Missing Episodes
//!   takes every episode not on disk, Future Episodes the ones past what
//!   is on disk, and the first pass that knows better decides them again
//!   ([`settle`]). A row set by hand is never provisional. Until then
//!   nothing automatic downloads for a provisional row of Future Episodes
//!   (`monitoring::get_grabbable_episode_numbers`): it may be the backlog
//!   the mode leaves out.
//! - Through episode n: the split both modes are named for.
//!
//! A row is provisional too when the only file that holds its episode
//! carries a later season's tag and it is not known yet whose season that
//! is (`own_season`, the first minutes after an add). It counts as on disk
//! until then, and the first pass that knows decides it again.
//!
//! Future Episodes is "not aired yet" at the moment the mode is applied.
//! That moment's count is kept on the series (`monitoring::future_after`),
//! because its rows are often written later (a series added before its
//! count was announced).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::{
    models::{
        config, episode_airings,
        local_metadata::{self, Aired},
        metadata_cache,
        monitoring::{
            self, AIRED_UNKNOWN, EpisodeMonitorState, MonitorMode, SEASON_UNKNOWN, Settled,
        },
        series,
    },
    services::{anibridge::AskedEpisodes, anilist, media, own_season},
};

/// Held across "write the mode, then the rows computed from it", and
/// across every other write of the rows, so two simultaneous choices
/// can't interleave and leave a mode over another mode's rows. One lock
/// for the process: the writes are short, the folder is walked before it
/// is taken ([`OnDisk`]), and a read that finds nothing to do never takes
/// it.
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

/// Write a series' mode (and with `manual_override` its pin), then
/// rebuild its rows from it, as one step under [`MONITOR_LOCK`].
pub async fn set_mode(
    db: &SqlitePool,
    series_id: i64,
    mode: MonitorMode,
    manual_override: Option<bool>,
) -> Result<MonitoringSummary, String> {
    let scan = OnDisk::read_for(db, series_id, Some(mode)).await;
    let _guard = MONITOR_LOCK.lock().await;
    match manual_override {
        Some(flag) => {
            series::update_monitor_mode_with_override(db, series_id, mode.as_str(), flag).await
        }
        None => series::update_monitor_mode(db, series_id, mode.as_str()).await,
    }
    .map_err(|e| e.to_string())?;
    recompute_locked(db, series_id, scan).await
}

/// What a request from another app does to a series' monitoring: an
/// add or an update through the Sonarr / Radarr shims, where all that
/// is said is "monitored" or not.
///
/// - A series the request created takes All Episodes or None.
/// - A series that was here already and monitors its own episodes is
///   left as it is, mode and rows. Sonarr's series flag doesn't touch its
///   episodes either.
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

/// [`apply_request`] for an add that names seasons, where `asked` is the
/// episodes of the series they hold.
///
/// - A part of a series is monitored alone: rows for its episodes, and the
///   others off. The mode says what happens to an episode that becomes
///   known later: All Episodes when the part takes those, Existing Episodes
///   (off) when it ends before them.
/// - A second request for another part adds to the first. The rows are
///   the requests' until somebody picks a mode
///   (`series::is_monitored_by_part`), and then they are left alone like
///   any other series that was here already.
/// - A part grows to the whole series only when every episode was asked
///   for. A request that can't say which ones it means (a title guess)
///   leaves it.
pub async fn apply_season_request(
    db: &SqlitePool,
    series_id: i64,
    created: bool,
    asked: &AskedEpisodes,
) -> Result<(), String> {
    let guard = MONITOR_LOCK.lock().await;
    let Some(row) = series::get_by_id(db, series_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Series not found".to_string());
    };
    let mode = row.monitor_mode_enum();
    let adds_to_part = !created
        && mode.monitors_own_episodes()
        && series::is_monitored_by_part(db, series_id)
            .await
            .map_err(|e| e.to_string())?;
    let part = match asked {
        AskedEpisodes::Part(part) => part,
        AskedEpisodes::All if adds_to_part => {
            drop(guard);
            let all = set_mode(db, series_id, MonitorMode::All, Some(true)).await;
            return all.map(|_| ());
        }
        AskedEpisodes::All | AskedEpisodes::Unknown => {
            drop(guard);
            return apply_request(db, series_id, created, true, false).await;
        }
    };
    if !created && mode.monitors_own_episodes() && !adds_to_part {
        return Ok(());
    }

    let takes_later = part.takes_later() || (adds_to_part && mode == MonitorMode::All);
    let mode = if takes_later {
        MonitorMode::All
    } else {
        MonitorMode::Existing
    };
    series::update_monitor_mode_with_override(db, series_id, mode.as_str(), true)
        .await
        .map_err(|e| e.to_string())?;
    monitoring::set_future_after(db, series_id, None)
        .await
        .map_err(|e| e.to_string())?;
    // Through the part's own end too: a series just created may have no
    // count yet, and its later rows are the mode's.
    let cached = cached_detail(db, series_id).await;
    let known = known_episodes(db, &row, cached.as_ref()).await.total;
    let states: Vec<EpisodeMonitorState> = (1..=known.max(part.last_bound()))
        .map(|episode_number| EpisodeMonitorState {
            episode_number,
            monitored: part.contains(episode_number),
        })
        .collect();
    let written = if adds_to_part {
        let (on, off): (Vec<_>, Vec<_>) = states.into_iter().partition(|s| s.monitored);
        match monitoring::put_states_as(db, series_id, &on, |_| 0).await {
            Ok(()) => monitoring::add_states(db, series_id, &off).await,
            failed => failed,
        }
    } else {
        monitoring::replace_series_states(db, series_id, &states).await
    };
    written.map_err(|e| e.to_string())?;
    series::set_monitored_by_part(db, series_id)
        .await
        .map_err(|e| e.to_string())
}

/// Apply the series' mode afresh, every row rebuilt, for a mode just
/// chosen. A changed count or new metadata goes through
/// [`ensure_series_monitoring_rows`] instead.
pub async fn recompute_series_monitoring(
    db: &SqlitePool,
    series_id: i64,
) -> Result<MonitoringSummary, String> {
    let scan = OnDisk::read_for(db, series_id, None).await;
    let _guard = MONITOR_LOCK.lock().await;
    recompute_locked(db, series_id, scan).await
}

async fn recompute_locked(
    db: &SqlitePool,
    series_id: i64,
    scan: Option<OnDisk>,
) -> Result<MonitoringSummary, String> {
    // Read under the lock, so the mode is the one the rows are for.
    let Some(row) = series::get_by_id(db, series_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Series not found".to_string());
    };

    let mode = row.monitor_mode_enum();
    // The cached detail's next airing episode says how far the series has
    // aired before its air dates are stamped.
    let cached = cached_detail(db, row.id).await;
    let known = known_episodes(db, &row, cached.as_ref()).await;
    let aired = aired_through(db, &row, &known).await;
    // Kept even with no rows to write: a later pass that writes them has
    // to know what was ahead now.
    let future_after = match (mode, aired) {
        (MonitorMode::Future, Aired::Through(n)) => Some(n),
        _ => None,
    };
    monitoring::set_future_after(db, row.id, future_after)
        .await
        .map_err(|e| e.to_string())?;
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

    let facts = Facts {
        mode,
        ended: has_ended(&row.status),
        aired,
        on_disk: OnDisk::current(scan, db, &row, mode).await,
        future_after,
    };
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

    monitoring::replace_series_states_as(db, row.id, &states, |ep| facts.provisional(ep))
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
/// series' cached detail.
///
/// Gives every episode with no row the one its mode says, and touches no
/// existing row, except a provisional one once what it waits for is known
/// ([`settle`]).
pub async fn ensure_series_monitoring_rows_with_detail(
    db: &SqlitePool,
    tracked: &series::Series,
    cached_detail: Option<&anilist::AnimeDetail>,
) -> Result<MonitoringSummary, String> {
    let mode = tracked.monitor_mode_enum();
    let known = known_episodes(db, tracked, cached_detail).await;
    let due = rows_due(db, tracked, mode, &known).await;
    let (have, monitored, provisional) = monitoring::rows_within(db, tracked.id, due)
        .await
        .map_err(|e| e.to_string())?;
    // A provisional row is no reason to walk the folder while what it
    // waits for is still not known.
    let to_settle = (provisional & AIRED_UNKNOWN != 0
        && aired_through(db, tracked, &known).await != Aired::Unknown)
        || (provisional & SEASON_UNKNOWN != 0 && own_season::is_settled(db, tracked).await);
    if have >= i64::from(due) && !to_settle {
        return Ok(MonitoringSummary {
            mode,
            monitored_count: monitored as usize,
            total_count: known.total.max(0) as usize,
        });
    }

    let scan = if reads_disk(mode) {
        Some(OnDisk::read(db, tracked).await)
    } else {
        None
    };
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
    let aired = aired_through(db, &row, &known).await;
    let mut future_after = match mode {
        MonitorMode::Future => monitoring::future_after(db, row.id)
            .await
            .map_err(|e| e.to_string())?,
        _ => None,
    };
    // Not recorded when the mode was applied: what has aired by now is
    // taken as the backlog from here on.
    if mode == MonitorMode::Future
        && future_after.is_none()
        && let Aired::Through(n) = aired
    {
        monitoring::set_future_after(db, row.id, Some(n))
            .await
            .map_err(|e| e.to_string())?;
        future_after = Some(n);
    }
    let facts = Facts {
        mode,
        ended: has_ended(&row.status),
        aired,
        on_disk: OnDisk::current(scan, db, &row, mode).await,
        future_after,
    };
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
    monitoring::add_states_as(db, row.id, &new, |ep| facts.provisional(ep))
        .await
        .map_err(|e| e.to_string())?;
    settle(db, row.id, &facts).await?;

    let (_, monitored, _) = monitoring::rows_within(db, row.id, known.total)
        .await
        .map_err(|e| e.to_string())?;
    Ok(MonitoringSummary {
        mode,
        monitored_count: monitored as usize,
        total_count: known.total.max(0) as usize,
    })
}

/// Decide a series' provisional rows again once what they wait for is
/// known. How far it has aired:
///
/// - Missing Episodes: unaired episodes lose their row until they air.
/// - Future Episodes: episodes that have aired by now were the backlog and
///   are turned off. In a series that has ended that is all of them.
/// - Missing Episodes of a series that has ended keeps its rows:
///   MyAnimeList calls a series finished the day its last episode airs,
///   before any release exists.
///
/// Whose season a file is of: the row is what the mode says now that the
/// episode is known to be on disk or not, for an ended series as well.
async fn settle(db: &SqlitePool, series_id: i64, facts: &Facts) -> Result<(), String> {
    if let Aired::Through(aired) = facts.aired {
        let rows = monitoring::provisional_episodes(db, series_id, AIRED_UNKNOWN)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|ep| {
                let settled = match facts.mode {
                    MonitorMode::Missing if !facts.ended && i64::from(ep) > aired => {
                        Settled::Dropped
                    }
                    MonitorMode::Future => {
                        Settled::Monitored(facts.decide(ep, false) == Some(true))
                    }
                    _ => Settled::Stands,
                };
                (ep, settled)
            })
            .collect::<Vec<_>>();
        monitoring::settle_provisional(db, series_id, AIRED_UNKNOWN, &rows)
            .await
            .map_err(|e| e.to_string())?;
    }
    let rows = monitoring::provisional_episodes(db, series_id, SEASON_UNKNOWN)
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|ep| !facts.on_disk.undecided.contains(ep))
        .map(|ep| {
            let settled = match facts.decide(ep, false) {
                Some(monitored) => Settled::Monitored(monitored),
                None => Settled::Dropped,
            };
            (ep, settled)
        })
        .collect::<Vec<_>>();
    monitoring::settle_provisional(db, series_id, SEASON_UNKNOWN, &rows)
        .await
        .map_err(|e| e.to_string())
}

/// The episodes in a series' folder as its mode reads them, for a caller
/// about to point the series at another folder ([`folder_changed`]).
/// Empty for a mode that does not look at the folder.
pub async fn episodes_on_disk(db: &SqlitePool, row: &series::Series) -> HashSet<i32> {
    if reads_disk(row.monitor_mode_enum()) {
        OnDisk::read(db, row).await.episodes
    } else {
        HashSet::new()
    }
}

/// A series was pointed at another folder. The rows stand, except for
/// episodes in one folder and not the other, which are decided again as
/// the mode reads the new folder. Applying the mode afresh would undo
/// hand-set episodes. The rows of a season request are not the folder's,
/// and all stand. `before` is [`episodes_on_disk`] for the old folder.
pub async fn folder_changed(
    db: &SqlitePool,
    series_id: i64,
    before: &HashSet<i32>,
) -> Result<MonitoringSummary, String> {
    let Some(tracked) = series::get_by_id(db, series_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Err("Series not found".to_string());
    };
    let requested = series::is_monitored_by_part(db, series_id)
        .await
        .map_err(|e| e.to_string())?;
    if reads_disk(tracked.monitor_mode_enum()) && !requested {
        let scan = OnDisk::read(db, &tracked).await;
        let _guard = MONITOR_LOCK.lock().await;
        let Some(row) = series::get_by_id(db, series_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err("Series not found".to_string());
        };
        let mode = row.monitor_mode_enum();
        let cached = cached_detail(db, row.id).await;
        let known = known_episodes(db, &row, cached.as_ref()).await;
        let future_after = match mode {
            MonitorMode::Future => monitoring::future_after(db, row.id)
                .await
                .map_err(|e| e.to_string())?,
            _ => None,
        };
        let facts = Facts {
            mode,
            ended: has_ended(&row.status),
            aired: aired_through(db, &row, &known).await,
            on_disk: OnDisk::current(Some(scan), db, &row, mode).await,
            future_after,
        };
        let decided: Vec<EpisodeMonitorState> = before
            .symmetric_difference(&facts.on_disk.episodes)
            .copied()
            .filter(|ep| (1..=known.total).contains(ep))
            .filter_map(|ep| {
                facts
                    .decide(ep, false)
                    .map(|monitored| EpisodeMonitorState {
                        episode_number: ep,
                        monitored,
                    })
            })
            .collect();
        monitoring::put_states_as(db, row.id, &decided, |ep| facts.provisional(ep))
            .await
            .map_err(|e| e.to_string())?;
    }
    // And the rows an episode count the new folder goes with may lack.
    ensure_series_monitoring_rows(db, &tracked).await
}

/// Give every episode that has aired since its series' rows were last
/// looked at the row its mode says, and return how many series were
/// written to. For the pages that read the whole library's rows (Wanted,
/// the library cards), so a newly aired episode shows there with RSS off
/// and its series page unopened.
///
/// One query for the library. A series is opened only when an aired
/// episode has no row, or when its provisional rows can now be settled.
/// `aired` is `local_metadata::aired_episode_counts`' answer.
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
        let state = local_metadata::aired_state(&s.status, total, aired.get(&s.id).copied());
        let (count, last, provisional) = rows.get(&s.id).copied().unwrap_or((0, 0, 0));
        let to_settle = (provisional & AIRED_UNKNOWN != 0 && state != Aired::Unknown)
            || (provisional & SEASON_UNKNOWN != 0 && own_season::is_settled(db, s).await);
        if !to_settle {
            let bound = state.or_total(total);
            let due = if total > 0 { bound.min(total) } else { bound };
            if count >= due && count == last {
                continue;
            }
            // Rows with a gap between them (an episode ahead set by hand).
            if count != last {
                let due = due.clamp(0, i64::from(i32::MAX)) as i32;
                match monitoring::rows_within(db, s.id, due).await {
                    Ok((have, _, _)) if have < i64::from(due) => {}
                    _ => continue,
                }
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

/// A series' monitored and total episode counts as its rows stand, with
/// no mode applied over a row changed by hand.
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
        // The episodes, not the rows (under Missing Episodes an episode
        // has no row until it airs), unless the rows are more.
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
    /// `1..=total` are its episodes: the count, or without one the
    /// episodes aired plus the ones the schedule lists, so next week's
    /// episode has a row before it airs.
    total: i32,
    /// The cached detail's next airing episode, when the detail was at
    /// hand.
    next_airing: Option<i32>,
}

/// The episodes a tracked series is known to have: the row's `episodes`,
/// else the cached detail (`next_airing_episode - 1`) and episode map, for
/// long-runners like One Piece with no AniList count. `cached_detail` is
/// the series' cached detail when the caller has already read it.
async fn known_episodes(
    db: &SqlitePool,
    row: &series::Series,
    cached_detail: Option<&anilist::AnimeDetail>,
) -> Known {
    // Every source goes through the provider bound: each becomes the
    // length of a `1..=n` vector below.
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
/// design: this runs on the request path, where a provider fetch would
/// stall the handler.
async fn aired_through(db: &SqlitePool, row: &series::Series, known: &Known) -> Aired {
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
/// waits for its row until it has aired. With nothing to say how far
/// the series has aired every episode is due one (a provisional one).
async fn rows_due(db: &SqlitePool, row: &series::Series, mode: MonitorMode, known: &Known) -> i32 {
    if mode != MonitorMode::Missing || has_ended(&row.status) || known.total <= 0 {
        return known.total.max(0);
    }
    aired_through(db, row, known)
        .await
        .or_total(i64::from(known.total))
        .clamp(0, i64::from(known.total)) as i32
}

/// True for the modes that look at the series' folder.
fn reads_disk(mode: MonitorMode) -> bool {
    matches!(
        mode,
        MonitorMode::Existing | MonitorMode::Missing | MonitorMode::Future
    )
}

/// The episodes in a series' folder, read before [`MONITOR_LOCK`] is
/// taken: the lock is process-wide, and a slow share walked under it
/// would hold up every other writer.
#[derive(Default)]
struct OnDisk {
    /// The folder that was read. A writer that finds another one on the
    /// row once it holds the lock reads again.
    folder: String,
    episodes: HashSet<i32>,
    /// The ones among them that may yet turn out to be another season's
    /// (`own_season::SeriesFiles::undecided_episodes`).
    undecided: HashSet<i32>,
}

impl OnDisk {
    async fn read(db: &SqlitePool, row: &series::Series) -> Self {
        let cfg = config::get_config(db)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let disk_files = media::scan_series_folder(&cfg.media_root, &row.folder_name).await;
        let files =
            own_season::read_files(db, row.id, i64::from(row.episodes.unwrap_or(0)), disk_files)
                .await;
        Self {
            folder: row.folder_name.clone(),
            episodes: files.present_episodes(),
            undecided: files.undecided_episodes(),
        }
    }

    /// The scan for a series about to be written under `mode` (its
    /// stored mode when `None`). Nothing is read for a mode that does
    /// not look at the folder.
    async fn read_for(db: &SqlitePool, series_id: i64, mode: Option<MonitorMode>) -> Option<Self> {
        let row = series::get_by_id(db, series_id).await.ok().flatten()?;
        let mode = mode.unwrap_or_else(|| row.monitor_mode_enum());
        if reads_disk(mode) {
            Some(Self::read(db, &row).await)
        } else {
            None
        }
    }

    /// What is on disk for `row` as it stands under the lock: the scan made
    /// before it, unless the mode or the folder changed in between.
    async fn current(
        scan: Option<Self>,
        db: &SqlitePool,
        row: &series::Series,
        mode: MonitorMode,
    ) -> Self {
        if !reads_disk(mode) {
            return Self::default();
        }
        match scan {
            Some(scan) if scan.folder == row.folder_name => scan,
            _ => Self::read(db, row).await,
        }
    }
}

/// What a series' rows are decided from.
struct Facts {
    mode: MonitorMode,
    ended: bool,
    aired: Aired,
    on_disk: OnDisk,
    /// Under Future Episodes: how many episodes had aired when the mode
    /// was applied (`monitoring::future_after`).
    future_after: Option<i64>,
}

impl Facts {
    /// What the row these facts decide for an episode is a guess about, as
    /// bits: the mode asks what has aired, or what is on disk, and nothing
    /// says. Such a row is decided again by [`settle`].
    fn provisional(&self, episode: i32) -> i64 {
        let mut why = 0;
        if !self.ended
            && self.aired == Aired::Unknown
            && matches!(self.mode, MonitorMode::Missing | MonitorMode::Future)
        {
            why |= AIRED_UNKNOWN;
        }
        if self.on_disk.undecided.contains(&episode) {
            why |= SEASON_UNKNOWN;
        }
        why
    }

    fn decide(&self, episode: i32, late: bool) -> Option<bool> {
        let number = i64::from(episode);
        let was_ahead = self.future_after.is_some_and(|aired| number > aired);
        let aired = match self.aired {
            Aired::Through(n) => Some(number <= n),
            // What had aired when the mode was applied has aired.
            Aired::Unknown => self
                .future_after
                .is_some_and(|aired| number <= aired)
                .then_some(true),
        };
        monitored_by_mode(
            self.mode,
            self.on_disk.episodes.contains(&episode),
            aired,
            self.ended,
            late || was_ahead,
            self.on_disk.episodes.iter().all(|have| episode > *have),
        )
    }
}

/// Whether a mode monitors an episode, or `None` when the episode gets
/// no row yet.
///
/// - `aired`: whether the episode has aired, `None` when nothing says.
/// - `ahead`: the episode had not aired when the mode was applied to the
///   series, or came to be known after that: one more aired, or the
///   count grew.
/// - `past_disk`: the episode is past every one on disk.
///
/// - Missing Episodes is "aired and not on disk", so an unaired episode
///   has no row until it airs (deciding early would leave it unmonitored
///   for good). With nothing to say what has aired it takes the episode:
///   the series may never have dates.
/// - Future Episodes is "not aired yet" when the mode is applied. An
///   episode that turns up later is one of those, aired or not. A series
///   that has ended has nothing ahead, however late its count is
///   corrected. With nothing to say what has aired, the new episodes are
///   the ones past what is on disk.
fn monitored_by_mode(
    mode: MonitorMode,
    on_disk: bool,
    aired: Option<bool>,
    ended: bool,
    ahead: bool,
    past_disk: bool,
) -> Option<bool> {
    match mode {
        MonitorMode::All => Some(true),
        MonitorMode::None => Some(false),
        // The entry's own episodes are not what this mode is
        // for: `services::future_seasons` adds its sequels.
        MonitorMode::FutureSeasons => Some(false),
        MonitorMode::Existing => Some(on_disk),
        MonitorMode::Missing if on_disk => Some(false),
        MonitorMode::Missing => (aired != Some(false)).then_some(true),
        MonitorMode::Future if on_disk || ended => Some(false),
        MonitorMode::Future => Some(match aired {
            Some(true) => ahead,
            Some(false) => true,
            None => ahead || past_disk,
        }),
    }
}

#[cfg(test)]
mod tests {
    //! `monitored_by_mode` drives every "what should I grab?" decision.
    //! It is pure, so the whole table is pinned.
    use super::*;

    /// `(on_disk, aired, ended, ahead, past_disk)` for every combination.
    fn every_case() -> Vec<(bool, Option<bool>, bool, bool, bool)> {
        let b = [false, true];
        let mut out = Vec::new();
        for on_disk in b {
            for aired in [Some(false), Some(true), None] {
                for ended in b {
                    for ahead in b {
                        for past_disk in b {
                            out.push((on_disk, aired, ended, ahead, past_disk));
                        }
                    }
                }
            }
        }
        out
    }

    #[test]
    fn all_none_and_future_seasons_do_not_look_at_the_episode() {
        for (on_disk, aired, ended, ahead, past_disk) in every_case() {
            let ask = |mode| monitored_by_mode(mode, on_disk, aired, ended, ahead, past_disk);
            assert_eq!(ask(MonitorMode::All), Some(true));
            assert_eq!(ask(MonitorMode::None), Some(false));
            // The mode is about the sequels.
            assert_eq!(ask(MonitorMode::FutureSeasons), Some(false));
        }
    }

    #[test]
    fn existing_mode_monitors_only_on_disk() {
        for (on_disk, aired, ended, ahead, past_disk) in every_case() {
            assert_eq!(
                monitored_by_mode(
                    MonitorMode::Existing,
                    on_disk,
                    aired,
                    ended,
                    ahead,
                    past_disk
                ),
                Some(on_disk)
            );
        }
    }

    #[test]
    fn missing_mode_is_aired_and_not_on_disk() {
        for (on_disk, aired, ended, ahead, past_disk) in every_case() {
            let got = monitored_by_mode(
                MonitorMode::Missing,
                on_disk,
                aired,
                ended,
                ahead,
                past_disk,
            );
            let want = match (on_disk, aired) {
                (true, _) => Some(false),
                (false, Some(true)) => Some(true),
                // Not aired yet: no row until it has.
                (false, Some(false)) => None,
                // Nothing says: taken, since nothing may ever say.
                (false, None) => Some(true),
            };
            assert_eq!(got, want, "on_disk={on_disk} aired={aired:?}");
        }
    }

    #[test]
    fn future_mode_monitors_what_had_not_aired_when_it_was_applied() {
        let ask = |on_disk, aired, ended, ahead| {
            monitored_by_mode(MonitorMode::Future, on_disk, aired, ended, ahead, false)
        };
        // Applied now: the unaired episodes, and not the backlog.
        assert_eq!(ask(false, Some(false), false, false), Some(true));
        assert_eq!(ask(false, Some(true), false, false), Some(false));
        // An episode that was still ahead when the mode was applied is
        // one of those, even when it has aired by now.
        assert_eq!(ask(false, Some(true), false, true), Some(true));
        assert_eq!(ask(false, Some(false), false, true), Some(true));
        // An unaired episode already on disk is not monitored.
        for (_, aired, ended, ahead, past_disk) in every_case() {
            assert_eq!(
                monitored_by_mode(MonitorMode::Future, true, aired, ended, ahead, past_disk),
                Some(false)
            );
        }
        // A finished series has nothing ahead, however late its count is
        // corrected.
        for (on_disk, aired, _, ahead, past_disk) in every_case() {
            assert_eq!(
                monitored_by_mode(MonitorMode::Future, on_disk, aired, true, ahead, past_disk),
                Some(false)
            );
        }
    }

    /// With nothing to say what has aired, Future Episodes goes by the
    /// folder: the episodes past the newest one on disk are the new ones.
    #[test]
    fn future_mode_with_nothing_known_takes_what_is_past_the_folder() {
        let ask = |ahead, past_disk| {
            monitored_by_mode(MonitorMode::Future, false, None, false, ahead, past_disk)
        };
        assert_eq!(ask(false, true), Some(true));
        // A gap below what is on disk is the backlog.
        assert_eq!(ask(false, false), Some(false));
        // Known to have been ahead when the mode was applied.
        assert_eq!(ask(true, false), Some(true));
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
        // A stored count past the provider bound must not build
        // `1..=episodes` whole.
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

    /// A series with no count of its own (One Piece) takes it from its
    /// cached detail, and a detail handed over wins over the cache read.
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
    use crate::services::anibridge::EpisodePart;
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

    /// The episodes something automatic may take, by both queries.
    async fn grabbable(db: &SqlitePool, id: i64) -> Vec<i32> {
        let one = monitoring::get_grabbable_episode_numbers(db, id)
            .await
            .unwrap();
        let all = monitoring::get_grabbable_all_series(db).await.unwrap();
        let mut from_all: Vec<i32> = all.get(&id).into_iter().flatten().copied().collect();
        from_all.sort_unstable();
        assert_eq!(from_all, one);
        one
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

    async fn row(db: &SqlitePool, id: i64) -> series::Series {
        series::get_by_id(db, id).await.unwrap().unwrap()
    }

    async fn monitored(db: &SqlitePool, id: i64) -> Vec<i32> {
        monitoring::get_monitored_episode_numbers(db, id)
            .await
            .unwrap()
    }

    const DAY: i64 = 86_400;

    /// One Piece: no AniList count, so Future Episodes has to reach the
    /// next scheduled episode or it monitors nothing.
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

    /// A new episode appearing leaves the existing rows alone, choices
    /// made by hand included.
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

    /// No provider date at all, as Kitsu leaves a season in progress.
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

    /// A series added a moment ago: no air dates yet, but the cached
    /// detail says which episode is next, and the mode splits there.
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

    /// In a folder merged the Sonarr way, `Season 02/... S02E03` is the
    /// sequel's third episode, and Missing Episodes must see it as such.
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

    /// Whose season `S02E03` is of is not known until the series' relations
    /// are in. Its episode counts as on disk until then, and is decided
    /// again when they are.
    #[tokio::test]
    async fn an_episode_of_an_unknown_season_is_decided_when_the_season_is_known() {
        let _guard = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        crate::services::anibridge::seed_tvdb_placements_for_tests(&[]).await;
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
        let mut next = 60;
        // (mode, status, the guess, a first season, a later one). Episode 6
        // is turned off by hand in between.
        for (mode, status, guess, first, later) in [
            (
                MonitorMode::Missing,
                "FINISHED",
                vec![1, 2, 4, 7, 8],
                vec![1, 2, 3, 4, 7, 8],
                vec![1, 2, 4, 7, 8],
            ),
            (
                MonitorMode::Existing,
                "FINISHED",
                vec![3, 5, 6],
                vec![5],
                vec![3, 5],
            ),
            // Two have aired.
            (
                MonitorMode::Missing,
                "RELEASING",
                vec![1, 2],
                vec![1, 2],
                vec![1, 2],
            ),
            (
                MonitorMode::Future,
                "RELEASING",
                vec![4, 7, 8],
                vec![3, 4, 7, 8],
                vec![4, 7, 8],
            ),
        ] {
            for (offset, expected) in [(0, &first), (12, &later)] {
                next += 1;
                let id = airing_series(&db, next, Some(8)).await;
                set_status(&db, id, status).await;
                for ep in 1..=8 {
                    slot(&db, id, ep, i64::from(ep - 3) * 7 * DAY + 3600).await;
                }
                let row = series::get_by_id(&db, id).await.unwrap().unwrap();
                let folder = root.path().join(row.folder_name);
                std::fs::create_dir_all(&folder).unwrap();
                for tag in ["S01E05", "S02E03", "S02E06"] {
                    std::fs::write(folder.join(format!("Show - {tag}.mkv")), b"x").unwrap();
                }

                choose(&db, id, mode).await;
                let what = format!("{mode:?} {status} offset {offset}");
                assert_eq!(monitored(&db, id).await, guess, "{what}");
                monitoring::set_episode_monitored(&db, id, 6, false)
                    .await
                    .unwrap();
                ensure(&db, id).await;
                assert_eq!(look_at_library(&db).await, 0, "{what}: nothing new");

                sqlx::query(
                    "UPDATE series SET cumulative_offset_known = 1, \
                     cumulative_prior_episodes = ? WHERE id = ?",
                )
                .bind(offset)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
                look_at_library(&db).await;
                assert_eq!(monitored(&db, id).await, *expected, "{what}");
                assert!(provisional(&db, id).await.is_empty(), "{what}");
                assert_eq!(look_at_library(&db).await, 0, "{what}: settled");
            }
        }
        crate::services::anibridge::clear_cache_for_tests().await;
    }

    async fn request(db: &SqlitePool, id: i64, created: bool, asked: AskedEpisodes) {
        apply_season_request(db, id, created, &asked).await.unwrap();
    }

    fn part(first: i32, last: Option<i32>) -> AskedEpisodes {
        AskedEpisodes::Part(EpisodePart::new(vec![(first, last)]))
    }

    /// One Piece is one entry and 23 seasons: a request for one of them
    /// monitors its episodes, and the next request adds its own.
    #[tokio::test]
    async fn a_season_request_monitors_its_part_of_a_long_series() {
        let db = in_memory_pool().await;
        // Just added, with no count yet.
        let id = airing_series(&db, 21, None).await;
        request(&db, id, true, part(3, Some(5))).await;
        assert_eq!(monitored(&db, id).await, [3, 4, 5]);
        // The count arrives, and episodes go on airing.
        for (count, ep) in [(9, 9), (10, 10)] {
            slot(&db, id, ep, -DAY).await;
            assert_eq!(ensure(&db, id).await.total_count, count);
            assert_eq!(monitored(&db, id).await, [3, 4, 5]);
        }

        request(&db, id, false, part(1, Some(1))).await;
        assert_eq!(monitored(&db, id).await, [1, 3, 4, 5]);
        // The season still airing takes what comes.
        request(&db, id, false, part(9, None)).await;
        slot(&db, id, 11, DAY).await;
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [1, 3, 4, 5, 9, 10, 11]);
        // And goes on doing so when an older season is added.
        request(&db, id, false, part(6, Some(7))).await;
        slot(&db, id, 12, 2 * DAY).await;
        ensure(&db, id).await;
        let parts = [1, 3, 4, 5, 6, 7, 9, 10, 11, 12];
        assert_eq!(monitored(&db, id).await, parts);

        // A request that can't say which episodes it means adds none.
        request(&db, id, false, AskedEpisodes::Unknown).await;
        assert_eq!(monitored(&db, id).await, parts);
        // Every season: the whole series.
        request(&db, id, false, AskedEpisodes::All).await;
        assert_eq!(monitored(&db, id).await, (1..=12).collect::<Vec<_>>());
        assert_eq!(row(&db, id).await.monitor_mode_enum(), MonitorMode::All);
    }

    /// A series whose mode somebody picked keeps it and its rows, one that
    /// monitors nothing takes the request.
    #[tokio::test]
    async fn a_season_request_leaves_a_chosen_mode_alone() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 21, Some(12)).await;
        request(&db, id, true, part(3, Some(5))).await;
        // The same mode the request had written, now picked.
        choose(&db, id, MonitorMode::Existing).await;
        for asked in [part(6, Some(7)), AskedEpisodes::All] {
            request(&db, id, false, asked).await;
            assert!(monitored(&db, id).await.is_empty());
        }
        choose(&db, id, MonitorMode::Future).await;
        monitoring::set_episode_monitored(&db, id, 1, true)
            .await
            .unwrap();
        let before = monitored(&db, id).await;
        request(&db, id, false, part(6, Some(7))).await;
        assert_eq!(monitored(&db, id).await, before);

        for mode in [MonitorMode::None, MonitorMode::FutureSeasons] {
            choose(&db, id, mode).await;
            request(&db, id, false, part(6, Some(7))).await;
            assert_eq!(monitored(&db, id).await, [6, 7]);
        }
    }

    /// The part's mode reads "Existing Episodes", and its rows still don't
    /// come from the folder: another one takes none of them away.
    #[tokio::test]
    async fn another_folder_leaves_a_requested_part_alone() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 21, Some(12)).await;
        request(&db, id, true, part(3, Some(5))).await;
        // Episode 3 had been downloaded into the old folder.
        folder_changed(&db, id, &HashSet::from([1, 3]))
            .await
            .unwrap();
        assert_eq!(monitored(&db, id).await, [3, 4, 5]);
        // Under the mode as a person picks it, the folder decides.
        choose(&db, id, MonitorMode::Existing).await;
        monitoring::set_episode_monitored(&db, id, 3, true)
            .await
            .unwrap();
        folder_changed(&db, id, &HashSet::from([1, 3]))
            .await
            .unwrap();
        assert!(monitored(&db, id).await.is_empty());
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

    /// The mode and its rows are written as one step: two simultaneous
    /// choices leave one of them, whole. Needs a file database with several
    /// connections; an in-memory pool has one and can't interleave.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_mode_changes_at_once_leave_the_mode_and_the_rows_agreeing() {
        let dir = tempfile::tempdir().unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.path().join("monitoring.db"))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(10));
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .unwrap();
        crate::models::migrate(&db).await.unwrap();
        let id = airing_series(&db, 27, Some(12)).await;
        for round in 0..40 {
            let tasks: Vec<_> = [
                MonitorMode::All,
                MonitorMode::None,
                MonitorMode::All,
                MonitorMode::None,
            ]
            .into_iter()
            .map(|mode| {
                let db = db.clone();
                tokio::spawn(async move { apply_monitor_mode(&db, id, mode).await })
            })
            .collect();
            for task in tasks {
                task.await.unwrap().unwrap();
            }
            let row = series::get_by_id(&db, id).await.unwrap().unwrap();
            let want = if row.monitor_mode_enum() == MonitorMode::All {
                12
            } else {
                0
            };
            assert_eq!(
                monitored(&db, id).await.len(),
                want,
                "round {round}: {}",
                row.monitor_mode
            );
        }
    }

    async fn set_status(db: &SqlitePool, id: i64, status: &str) {
        sqlx::query("UPDATE series SET status = ? WHERE id = ?")
            .bind(status)
            .bind(id)
            .execute(db)
            .await
            .unwrap();
    }

    async fn provisional(db: &SqlitePool, id: i64) -> Vec<i32> {
        monitoring::provisional_episodes(db, id, AIRED_UNKNOWN | SEASON_UNKNOWN)
            .await
            .unwrap()
    }

    /// The pages that list the whole library look at every series' rows.
    async fn look_at_library(db: &SqlitePool) -> usize {
        let library = series::get_all(db).await.unwrap();
        let aired = local_metadata::aired_episode_counts(db).await.unwrap();
        ensure_rows_for_aired(db, &library, &aired).await
    }

    /// On premiere day AniList calls a series releasing with episode 1
    /// hours off. None has aired, which must not read as "no count" and so
    /// "everything has aired".
    #[tokio::test]
    async fn on_the_day_a_series_starts_none_of_it_has_aired() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 31, Some(12)).await;
        metadata_cache::upsert(&db, id, 31, None, &detail(31, Some(1)))
            .await
            .unwrap();
        slot(&db, id, 1, 6 * 3600).await;
        slot(&db, id, 2, 7 * DAY + 6 * 3600).await;

        choose(&db, id, MonitorMode::Future).await;
        assert_eq!(monitored(&db, id).await, (1..=12).collect::<Vec<_>>());
        assert!(provisional(&db, id).await.is_empty());

        let summary = choose(&db, id, MonitorMode::Missing).await;
        assert!(
            monitoring::get_series_states(&db, id)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!((summary.monitored_count, summary.total_count), (0, 12));
        // It airs, and Missing takes it then.
        slot(&db, id, 1, -3600).await;
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [1]);

        // The schedule alone says as much, for a series whose entry is
        // not cached yet.
        let bare = airing_series(&db, 32, Some(12)).await;
        slot(&db, bare, 1, 3600).await;
        let summary = choose(&db, bare, MonitorMode::Future).await;
        assert_eq!((summary.monitored_count, summary.total_count), (12, 12));
    }

    /// A MAL series, or one refreshed from a fallback while AniList was
    /// down, carries that provider's word for "not started".
    #[tokio::test]
    async fn not_started_in_another_provider_s_words_has_aired_nothing() {
        let db = in_memory_pool().await;
        for (n, status) in ["NOT_YET_AIRED", "UPCOMING", "UNRELEASED", "TBA"]
            .into_iter()
            .enumerate()
        {
            let id = airing_series(&db, -52_990 - n as i64, Some(12)).await;
            set_status(&db, id, status).await;
            choose(&db, id, MonitorMode::Future).await;
            assert_eq!(
                monitored(&db, id).await,
                (1..=12).collect::<Vec<_>>(),
                "{status}"
            );
            choose(&db, id, MonitorMode::Missing).await;
            assert!(monitored(&db, id).await.is_empty(), "{status}");
        }

        // The 12-hour refresh writes MAL's answer onto an AniList row
        // while AniList is down. Missing Episodes gains no row from it.
        let id = airing_series(&db, 33, Some(12)).await;
        set_status(&db, id, "NOT_YET_RELEASED").await;
        choose(&db, id, MonitorMode::Missing).await;
        set_status(&db, id, "NOT_YET_AIRED").await;
        ensure(&db, id).await;
        assert_eq!(look_at_library(&db).await, 0);
        assert!(
            monitoring::get_series_states(&db, id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// Nothing says how far a MAL series has aired (no schedule, no dates
    /// while the season runs). Future Episodes marks what is past the
    /// folder, new episodes join, and the rows wait to be decided: until
    /// then nothing is grabbed for them, since what a release exists for has
    /// aired. Missing Episodes grabs for its own.
    #[tokio::test]
    async fn with_nothing_to_say_what_has_aired_future_rows_wait_to_be_decided() {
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
        let id = airing_series(&db, -52_995, Some(12)).await;
        set_status(&db, id, "CURRENTLY_AIRING").await;
        for ep in 1..=12 {
            dated(&db, id, ep, None).await;
        }
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let folder = root.path().join(row.folder_name);
        std::fs::create_dir_all(&folder).unwrap();
        for ep in [1, 3] {
            std::fs::write(folder.join(format!("Show - S01E{ep:02}.mkv")), b"x").unwrap();
        }

        choose(&db, id, MonitorMode::Future).await;
        assert_eq!(monitored(&db, id).await, (4..=12).collect::<Vec<_>>());
        assert_eq!(provisional(&db, id).await.len(), 12);
        assert!(grabbable(&db, id).await.is_empty());
        // A thirteenth episode is announced.
        sqlx::query("UPDATE series SET episodes = 13 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, (4..=13).collect::<Vec<_>>());

        // Missing Episodes cannot tell what has aired either, and takes
        // what is not on disk.
        choose(&db, id, MonitorMode::Missing).await;
        assert_eq!(
            monitored(&db, id).await,
            [2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        assert_eq!(grabbable(&db, id).await, monitored(&db, id).await);

        // MyAnimeList calls a series finished on the day its last
        // episode airs. Missing Episodes keeps what it took.
        set_status(&db, id, "FINISHED_AIRING").await;
        ensure(&db, id).await;
        assert_eq!(
            monitored(&db, id).await,
            [2, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]
        );
        assert!(provisional(&db, id).await.is_empty());

        // Future Episodes guessed at what was still ahead, and an ended
        // series has nothing ahead. A row set by hand stays.
        set_status(&db, id, "CURRENTLY_AIRING").await;
        choose(&db, id, MonitorMode::Future).await;
        monitoring::set_episode_monitored(&db, id, 13, true)
            .await
            .unwrap();
        set_status(&db, id, "FINISHED_AIRING").await;
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [13]);
        assert_eq!(grabbable(&db, id).await, [13]);
        assert!(provisional(&db, id).await.is_empty());
    }

    /// The air dates of a series added under Future Episodes arrive after
    /// the add: only then is there something to grab, and it is what is
    /// still ahead.
    #[tokio::test]
    async fn future_episodes_grabs_nothing_until_it_is_known_what_has_aired() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 203_473, Some(12)).await;
        set_mode(&db, id, MonitorMode::Future, Some(true))
            .await
            .unwrap();
        assert_eq!(monitored(&db, id).await, (1..=12).collect::<Vec<_>>());
        assert!(grabbable(&db, id).await.is_empty());
        monitoring::set_episode_monitored(&db, id, 4, true)
            .await
            .unwrap();
        assert_eq!(
            grabbable(&db, id).await,
            [4],
            "a row set by hand is no guess"
        );

        for ep in 1..=12 {
            slot(&db, id, ep, i64::from(ep - 11) * 7 * DAY - DAY).await;
        }
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [4, 12]);
        assert_eq!(grabbable(&db, id).await, [4, 12]);
    }

    /// An add while AniList is down or throttled writes provisional rows
    /// from the search card, and the first pass that knows better decides
    /// them. A row set by hand in between holds.
    #[tokio::test]
    async fn rows_written_with_nothing_known_are_decided_when_the_truth_arrives() {
        let db = in_memory_pool().await;
        let future = airing_series(&db, 34, Some(12)).await;
        set_mode(&db, future, MonitorMode::Future, Some(true))
            .await
            .unwrap();
        assert_eq!(monitored(&db, future).await, (1..=12).collect::<Vec<_>>());
        let missing = airing_series(&db, 35, Some(12)).await;
        choose(&db, missing, MonitorMode::Missing).await;
        assert_eq!(monitored(&db, missing).await, (1..=12).collect::<Vec<_>>());
        for id in [future, missing] {
            monitoring::set_episode_monitored(&db, id, 2, false)
                .await
                .unwrap();
            monitoring::set_episode_monitored(&db, id, 3, true)
                .await
                .unwrap();
            monitoring::set_episode_monitored(&db, id, 9, false)
                .await
                .unwrap();
            monitoring::set_episode_monitored(&db, id, 11, true)
                .await
                .unwrap();
            // Still nothing known: a pass changes nothing.
            ensure(&db, id).await;
            assert_eq!(provisional(&db, id).await.len(), 8);
        }
        assert_eq!(look_at_library(&db).await, 0);

        // The sweep caches the entries and the schedule twelve hours on:
        // four episodes have aired and the fifth is next.
        for (id, anilist_id) in [(future, 34), (missing, 35)] {
            metadata_cache::upsert(&db, id, anilist_id, None, &detail(anilist_id, Some(5)))
                .await
                .unwrap();
            for ep in 1..=12 {
                slot(&db, id, ep, i64::from(ep - 5) * 7 * DAY + 3600).await;
            }
        }
        // The series' own pass (RSS, its page, a search) for one, a page
        // that lists the library for the other.
        ensure(&db, future).await;
        assert_eq!(look_at_library(&db).await, 1);
        // Future: the backlog goes, what is ahead stays.
        assert_eq!(monitored(&db, future).await, [3, 5, 6, 7, 8, 10, 11, 12]);
        // Missing: the aired ones stay, the rest wait for their day.
        assert_eq!(monitored(&db, missing).await, [1, 3, 4, 11]);
        let rows: Vec<i32> = monitoring::get_series_states(&db, missing)
            .await
            .unwrap()
            .iter()
            .map(|s| s.episode_number)
            .collect();
        assert_eq!(rows, [1, 2, 3, 4, 9, 11]);
        for id in [future, missing] {
            assert!(provisional(&db, id).await.is_empty());
        }

        // And from there on as for any series: the fifth airs.
        for id in [future, missing] {
            slot(&db, id, 5, -3600).await;
            ensure(&db, id).await;
        }
        assert_eq!(monitored(&db, future).await, [3, 5, 6, 7, 8, 10, 11, 12]);
        assert_eq!(monitored(&db, missing).await, [1, 3, 4, 5, 11]);
    }

    /// An announced series has no count, so Future Episodes writes no row
    /// when chosen. When the count arrives after the premiere, episode 1
    /// was still ahead when the mode was applied.
    #[tokio::test]
    async fn a_series_added_before_its_episodes_were_known_keeps_the_first() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 36, None).await;
        set_status(&db, id, "NOT_YET_RELEASED").await;
        choose(&db, id, MonitorMode::Future).await;
        assert!(
            monitoring::get_series_states(&db, id)
                .await
                .unwrap()
                .is_empty()
        );

        // Weeks later: twelve episodes, and the first aired an hour ago.
        sqlx::query("UPDATE series SET status = 'RELEASING', episodes = 12 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        metadata_cache::upsert(&db, id, 36, None, &detail(36, Some(2)))
            .await
            .unwrap();
        slot(&db, id, 1, -3600).await;
        slot(&db, id, 2, 7 * DAY - 3600).await;
        assert_eq!(look_at_library(&db).await, 1);
        assert_eq!(monitored(&db, id).await, (1..=12).collect::<Vec<_>>());
    }

    /// A long-runner added while nothing could be fetched: its backlog is
    /// not "what turned up later".
    #[tokio::test]
    async fn a_running_series_added_with_nothing_known_takes_no_backlog() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 37, None).await;
        choose(&db, id, MonitorMode::Future).await;
        assert!(
            monitoring::get_series_states(&db, id)
                .await
                .unwrap()
                .is_empty()
        );
        metadata_cache::upsert(&db, id, 37, None, &detail(37, Some(9)))
            .await
            .unwrap();
        for ep in 1..=8 {
            slot(&db, id, ep, -7 * DAY * i64::from(9 - ep)).await;
        }
        slot(&db, id, 9, 2 * DAY).await;
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [9]);
        // The ninth airs before the tenth is listed, and stays.
        slot(&db, id, 9, -DAY).await;
        slot(&db, id, 10, 6 * DAY).await;
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [9, 10]);
    }

    /// Existing rows are not decided again by any pass: a row set by hand
    /// can't be told from one an older rule wrote, and monitoring a backlog
    /// starts downloads nobody asked for.
    #[tokio::test]
    async fn rows_from_before_are_left_as_they_are() {
        let db = in_memory_pool().await;
        let id = airing_series(&db, 38, Some(12)).await;
        sqlx::query("UPDATE series SET monitor_mode = 'future' WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        // What the older rule left on premiere day: nothing monitored.
        let old: Vec<EpisodeMonitorState> = (1..=12)
            .map(|episode_number| EpisodeMonitorState {
                episode_number,
                monitored: false,
            })
            .collect();
        monitoring::replace_series_states(&db, id, &old)
            .await
            .unwrap();
        metadata_cache::upsert(&db, id, 38, None, &detail(38, Some(5)))
            .await
            .unwrap();
        for ep in 1..=12 {
            slot(&db, id, ep, i64::from(ep - 5) * 7 * DAY + 3600).await;
        }
        ensure(&db, id).await;
        assert_eq!(look_at_library(&db).await, 0);
        assert!(monitored(&db, id).await.is_empty());
        // An episode that turns up later joins as it always did.
        sqlx::query("UPDATE series SET episodes = 13 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        ensure(&db, id).await;
        assert_eq!(monitored(&db, id).await, [13]);
    }
}
