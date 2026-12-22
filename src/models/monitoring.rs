use sqlx::{Row, SqlitePool};

/// Which of a series' episodes are monitored. The slug (`as_str`) is
/// what `series.monitor_mode` stores and what the pickers send.
///
/// `FutureSeasons` monitors none of the entry's own episodes. It asks
/// `services::future_seasons` to watch the entry's SEQUEL chain and add
/// a sequel that has not finished airing, with `Future`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorMode {
    All,
    Future,
    Missing,
    Existing,
    FutureSeasons,
    None,
}

impl MonitorMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MonitorMode::All => "all",
            MonitorMode::Future => "future",
            MonitorMode::Missing => "missing",
            MonitorMode::Existing => "existing",
            MonitorMode::FutureSeasons => "future_seasons",
            MonitorMode::None => "none",
        }
    }

    /// A stored mode, an unknown one reading as Future Episodes. What a
    /// request asks for goes through [`MonitorMode::known`].
    pub fn from_str(value: &str) -> Self {
        Self::known(value).unwrap_or(MonitorMode::Future)
    }

    /// The mode a slug names, `None` when it names none.
    pub fn known(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "all" => Some(MonitorMode::All),
            "future" => Some(MonitorMode::Future),
            "missing" => Some(MonitorMode::Missing),
            "existing" => Some(MonitorMode::Existing),
            "future_seasons" => Some(MonitorMode::FutureSeasons),
            "none" => Some(MonitorMode::None),
            _ => None,
        }
    }

    /// True when the mode monitors episodes of the entry itself: every
    /// mode but `None` and `FutureSeasons`, which watches the sequels.
    /// What the Sonarr / Radarr shims report as "monitored".
    pub fn monitors_own_episodes(self) -> bool {
        !matches!(self, MonitorMode::None | MonitorMode::FutureSeasons)
    }

    pub fn label(self) -> &'static str {
        match self {
            MonitorMode::All => "All Episodes",
            MonitorMode::Future => "Future Episodes",
            MonitorMode::Missing => "Missing Episodes",
            MonitorMode::Existing => "Existing Episodes",
            MonitorMode::FutureSeasons => "Future Seasons",
            MonitorMode::None => "None",
        }
    }
}

/// What a picker sends for "Sync from AL/MAL". It is not a mode: it
/// clears `series.monitor_mode_manual_override`, and the watch-list
/// sync then writes the mode the list's status maps to
/// (`external_sync::normalize::monitor_mode_for`).
pub const SYNC_CHOICE: &str = "sync";

/// One row of a monitor picker. Every picker renders `picker_choices`, so
/// they all offer the same modes in the same order with the same words.
#[derive(Debug, Clone)]
pub struct MonitorChoice {
    /// A `MonitorMode` slug, or `SYNC_CHOICE`.
    pub value: &'static str,
    pub label: String,
    pub desc: &'static str,
    /// Why the row cannot be picked. Empty when it can.
    pub disabled_reason: &'static str,
}

/// The picker rows, in the order they are shown. `sync_provider` is the
/// linked account's name ("AniList", "MyAnimeList"); with no account
/// the sync row is listed but cannot be picked, and says why.
pub fn picker_choices(sync_provider: Option<&str>) -> Vec<MonitorChoice> {
    let mode = |m: MonitorMode, desc: &'static str| MonitorChoice {
        value: m.as_str(),
        label: m.label().to_string(),
        desc,
        disabled_reason: "",
    };
    let sync_provider = sync_provider.filter(|p| !p.trim().is_empty());
    vec![
        mode(MonitorMode::All, "Monitor every episode"),
        mode(MonitorMode::Future, "Only episodes that haven't aired yet"),
        mode(MonitorMode::Missing, "Aired episodes that are not on disk"),
        mode(MonitorMode::Existing, "Only episodes already on disk"),
        MonitorChoice {
            value: SYNC_CHOICE,
            label: format!("Sync from {}", sync_provider.unwrap_or("AL/MAL")),
            desc: "Follow your list. Shows you are watching or plan to watch are monitored. Paused, dropped and completed ones are not.",
            disabled_reason: if sync_provider.is_some() {
                ""
            } else {
                "Link an AniList or MyAnimeList account on Settings \u{2192} Connections first."
            },
        },
        mode(
            MonitorMode::FutureSeasons,
            "No episodes of this entry. A sequel is added with Future Episodes once it is listed.",
        ),
        mode(MonitorMode::None, "Don't monitor any episodes"),
    ]
}

/// Why a row is provisional: the bits of `episode_monitor_state.provisional`.
/// 0 is a row decided for good.
///
/// Nothing said how far the series had aired.
pub const AIRED_UNKNOWN: i64 = 1;
/// The one file that holds the episode carries a later season's tag, and it
/// was not known yet whether that season is the series' own.
pub const SEASON_UNKNOWN: i64 = 2;

#[derive(Debug, Clone)]
pub struct EpisodeMonitorState {
    pub episode_number: i32,
    pub monitored: bool,
}

pub async fn replace_series_states(
    db: &SqlitePool,
    series_id: i64,
    states: &[EpisodeMonitorState],
) -> Result<(), sqlx::Error> {
    replace_series_states_as(db, series_id, states, |_| 0).await
}

/// [`replace_series_states`] for the rows a mode writes. `provisional`
/// gives why an episode's row is to be decided again, or 0
/// ([`settle_provisional`]).
pub async fn replace_series_states_as(
    db: &SqlitePool,
    series_id: i64,
    states: &[EpisodeMonitorState],
    provisional: impl Fn(i32) -> i64,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM episode_monitor_state WHERE series_id = ?")
        .bind(series_id)
        .execute(&mut *tx)
        .await?;

    for state in states {
        sqlx::query(
            "INSERT INTO episode_monitor_state (series_id, episode_number, monitored, provisional) VALUES (?, ?, ?, ?)",
        )
        .bind(series_id)
        .bind(state.episode_number)
        .bind(if state.monitored { 1 } else { 0 })
        .bind(provisional(state.episode_number))
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

pub async fn get_series_states(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<EpisodeMonitorState>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT episode_number, monitored FROM episode_monitor_state WHERE series_id = ? ORDER BY episode_number ASC",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| EpisodeMonitorState {
            episode_number: row.get("episode_number"),
            monitored: row.get::<i64, _>("monitored") != 0,
        })
        .collect())
}

/// (rows, monitored rows) for a series, without reading the rows.
pub async fn state_counts(db: &SqlitePool, series_id: i64) -> Result<(i64, i64), sqlx::Error> {
    sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(monitored != 0), 0) FROM episode_monitor_state WHERE series_id = ?",
    )
    .bind(series_id)
    .fetch_one(db)
    .await
}

/// How many of a series' episodes `1..=through` have a monitor row, how
/// many of all its rows are monitored, and why rows are provisional
/// (every row's bits together). The first is what tells
/// `services::monitoring` whether an episode is still waiting for a row,
/// the last whether a row is waiting to be decided again.
pub async fn rows_within(
    db: &SqlitePool,
    series_id: i64,
    through: i32,
) -> Result<(i64, i64, i64), sqlx::Error> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT COALESCE(SUM(episode_number BETWEEN 1 AND ?), 0), COALESCE(SUM(monitored != 0), 0), \
         {ALL_BITS} \
         FROM episode_monitor_state WHERE series_id = ?"
    )))
    .bind(through)
    .bind(series_id)
    .fetch_one(db)
    .await
}

/// The `provisional` bits of a group of rows, or'ed.
const ALL_BITS: &str = "COALESCE(MAX(provisional & 1) + MAX(provisional & 2), 0)";

/// Add rows for episodes that have none. A row already there is left
/// as it is, whoever wrote it: this is the write for an episode that
/// became known after the mode was applied, and never a second opinion
/// on one that was decided.
pub async fn add_states(
    db: &SqlitePool,
    series_id: i64,
    states: &[EpisodeMonitorState],
) -> Result<(), sqlx::Error> {
    add_states_as(db, series_id, states, |_| 0).await
}

/// [`add_states`], with `provisional` as in [`replace_series_states_as`].
pub async fn add_states_as(
    db: &SqlitePool,
    series_id: i64,
    states: &[EpisodeMonitorState],
    provisional: impl Fn(i32) -> i64,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for state in states {
        sqlx::query(
            "INSERT INTO episode_monitor_state (series_id, episode_number, monitored, provisional) VALUES (?, ?, ?, ?) \
             ON CONFLICT(series_id, episode_number) DO NOTHING",
        )
        .bind(series_id)
        .bind(state.episode_number)
        .bind(if state.monitored { 1 } else { 0 })
        .bind(provisional(state.episode_number))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Write rows over whatever is there for their episodes, with
/// `provisional` as in [`replace_series_states_as`]. For the few rows a
/// changed folder decides again (`services::monitoring::folder_changed`).
/// A row set by hand goes through [`set_episode_monitored`].
pub async fn put_states_as(
    db: &SqlitePool,
    series_id: i64,
    states: &[EpisodeMonitorState],
    provisional: impl Fn(i32) -> i64,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for state in states {
        sqlx::query(
            "INSERT INTO episode_monitor_state (series_id, episode_number, monitored, provisional) VALUES (?, ?, ?, ?) \
             ON CONFLICT(series_id, episode_number) DO UPDATE SET \
                monitored = excluded.monitored, provisional = excluded.provisional",
        )
        .bind(series_id)
        .bind(state.episode_number)
        .bind(if state.monitored { 1 } else { 0 })
        .bind(provisional(state.episode_number))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// A series' rows that are provisional for the reason `why`: the episodes
/// a mode decided without knowing it, and that nobody has set by hand
/// since.
pub async fn provisional_episodes(
    db: &SqlitePool,
    series_id: i64,
    why: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT episode_number FROM episode_monitor_state \
         WHERE series_id = ? AND provisional & ? != 0 ORDER BY episode_number ASC",
    )
    .bind(series_id)
    .bind(why)
    .fetch_all(db)
    .await
}

/// What becomes of a provisional row ([`settle_provisional`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// It stands as it is.
    Stands,
    Monitored(bool),
    /// Deleted: an episode Missing Episodes took early gets its row back
    /// when it airs.
    Dropped,
}

/// Decide provisional rows, now that `why` is known. A row still
/// provisional for another reason stays so. Only a row that is still
/// provisional for `why` is touched, so one set by hand since it was read
/// is left alone, and so is every row from before the column existed.
pub async fn settle_provisional(
    db: &SqlitePool,
    series_id: i64,
    why: i64,
    rows: &[(i32, Settled)],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    for (episode, settled) in rows {
        let query = match settled {
            Settled::Dropped => sqlx::query(
                "DELETE FROM episode_monitor_state \
                 WHERE series_id = ? AND episode_number = ? AND provisional & ? != 0",
            )
            .bind(series_id)
            .bind(episode)
            .bind(why),
            Settled::Stands => sqlx::query(
                "UPDATE episode_monitor_state SET provisional = provisional & ~? \
                 WHERE series_id = ? AND episode_number = ? AND provisional & ? != 0",
            )
            .bind(why)
            .bind(series_id)
            .bind(episode)
            .bind(why),
            Settled::Monitored(monitored) => sqlx::query(
                "UPDATE episode_monitor_state SET monitored = ?, \
                    provisional = provisional & ~?, updated_at = CURRENT_TIMESTAMP \
                 WHERE series_id = ? AND episode_number = ? AND provisional & ? != 0",
            )
            .bind(i64::from(*monitored))
            .bind(why)
            .bind(series_id)
            .bind(episode)
            .bind(why),
        };
        query.execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Under Future Episodes: how many episodes had aired when the mode was
/// applied to the series, so the ones past it are the ones the mode
/// asked for whenever their rows come to be written. `None` when that
/// was not known, or for a mode applied before the column existed.
pub async fn future_after(db: &SqlitePool, series_id: i64) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT future_after FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_optional(db)
        .await
        .map(Option::flatten)
}

pub async fn set_future_after(
    db: &SqlitePool,
    series_id: i64,
    aired: Option<i64>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE series SET future_after = ? WHERE id = ?")
        .bind(aired)
        .bind(series_id)
        .execute(db)
        .await?;
    Ok(())
}

/// One episode set by hand. The row is no longer provisional: a choice a
/// person made is not decided again when the series' metadata arrives.
pub async fn set_episode_monitored(
    db: &SqlitePool,
    series_id: i64,
    episode_number: i32,
    monitored: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO episode_monitor_state (series_id, episode_number, monitored)
           VALUES (?, ?, ?)
           ON CONFLICT(series_id, episode_number) DO UPDATE SET monitored = excluded.monitored, provisional = 0"#,
    )
    .bind(series_id)
    .bind(episode_number)
    .bind(if monitored { 1i64 } else { 0i64 })
    .execute(db)
    .await?;
    Ok(())
}

/// [`get_grabbable_episode_numbers`] for every series in one query, for the
/// Wanted page's library-wide missing list and the library cards' count.
pub async fn get_grabbable_all_series(
    db: &SqlitePool,
) -> Result<std::collections::HashMap<i64, std::collections::HashSet<i32>>, sqlx::Error> {
    let rows: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT m.series_id, m.episode_number \
         FROM episode_monitor_state m JOIN series s ON s.id = m.series_id \
         WHERE m.monitored = 1 AND (m.provisional & 1 = 0 OR s.monitor_mode = 'missing')",
    )
    .fetch_all(db)
    .await?;
    let mut out: std::collections::HashMap<i64, std::collections::HashSet<i32>> =
        std::collections::HashMap::new();
    for (sid, ep) in rows {
        out.entry(sid).or_default().insert(ep);
    }
    Ok(out)
}

/// Each series' number of monitor rows, its highest episode with one and
/// why rows of it are provisional ([`rows_within`]), for
/// `services::monitoring::ensure_rows_for_aired`.
pub async fn row_extent_all_series(
    db: &SqlitePool,
) -> Result<std::collections::HashMap<i64, (i64, i64, i64)>, sqlx::Error> {
    let rows: Vec<(i64, i64, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT series_id, COUNT(*), MAX(episode_number), {ALL_BITS} \
         FROM episode_monitor_state WHERE episode_number >= 1 GROUP BY series_id"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, count, last, provisional)| (id, (count, last, provisional)))
        .collect())
}

pub async fn get_monitored_episode_numbers(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT episode_number FROM episode_monitor_state WHERE series_id = ? AND monitored = 1 ORDER BY episode_number ASC",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|row| row.get("episode_number"))
        .collect())
}

/// The monitored episodes something automatic may look for or take (a
/// search, RSS, autobrr, the Wanted page). [`get_monitored_episode_numbers`]
/// is what a page shows.
///
/// Leaves out the rows Future Episodes wrote while nothing said how far the
/// series had aired. An episode with a release has aired, so taking one on
/// such a row is taking the backlog the mode was chosen to leave out. The
/// same rows of Missing Episodes count: that mode asks for what has aired.
/// Those two are the only modes that write such rows, and a row set by hand
/// is never one.
pub async fn get_grabbable_episode_numbers(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT m.episode_number \
         FROM episode_monitor_state m JOIN series s ON s.id = m.series_id \
         WHERE m.series_id = ? AND m.monitored = 1 \
           AND (m.provisional & 1 = 0 OR s.monitor_mode = 'missing') \
         ORDER BY m.episode_number ASC",
    )
    .bind(series_id)
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod picker_tests {
    use super::*;

    #[test]
    fn every_mode_round_trips_through_its_slug() {
        for mode in [
            MonitorMode::All,
            MonitorMode::Future,
            MonitorMode::Missing,
            MonitorMode::Existing,
            MonitorMode::FutureSeasons,
            MonitorMode::None,
        ] {
            assert_eq!(MonitorMode::from_str(mode.as_str()), mode);
        }
        // Unknown text is Future.
        assert_eq!(MonitorMode::from_str("nonsense"), MonitorMode::Future);
        // The sync choice is not a mode.
        assert_eq!(MonitorMode::from_str(SYNC_CHOICE), MonitorMode::Future);
    }

    #[test]
    fn the_pickers_list_seven_choices_in_the_agreed_order() {
        let values: Vec<&str> = picker_choices(Some("AniList"))
            .iter()
            .map(|c| c.value)
            .collect();
        assert_eq!(
            values,
            [
                "all",
                "future",
                "missing",
                "existing",
                "sync",
                "future_seasons",
                "none"
            ]
        );
    }

    #[test]
    fn the_sync_choice_needs_a_linked_account() {
        let linked = picker_choices(Some("MyAnimeList"));
        let sync = linked.iter().find(|c| c.value == SYNC_CHOICE).unwrap();
        assert_eq!(sync.label, "Sync from MyAnimeList");
        assert!(sync.disabled_reason.is_empty());

        for unlinked in [picker_choices(None), picker_choices(Some(""))] {
            let sync = unlinked.iter().find(|c| c.value == SYNC_CHOICE).unwrap();
            assert_eq!(sync.label, "Sync from AL/MAL");
            assert!(!sync.disabled_reason.is_empty());
            // Every other choice can always be picked.
            assert!(
                unlinked
                    .iter()
                    .filter(|c| c.value != SYNC_CHOICE)
                    .all(|c| c.disabled_reason.is_empty())
            );
        }
    }
}

#[cfg(test)]
mod state_count_tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    #[tokio::test]
    async fn state_counts_are_the_rows_and_the_monitored_ones() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 31, "Counted").await;
        let other = seed_series(&db, 32, "Other").await;
        assert_eq!(state_counts(&db, id).await.unwrap(), (0, 0));

        let states: Vec<EpisodeMonitorState> = (1..=7)
            .map(|n| EpisodeMonitorState {
                episode_number: n,
                monitored: n % 3 == 0,
            })
            .collect();
        replace_series_states(&db, id, &states).await.unwrap();
        replace_series_states(
            &db,
            other,
            &[EpisodeMonitorState {
                episode_number: 1,
                monitored: true,
            }],
        )
        .await
        .unwrap();
        assert_eq!(state_counts(&db, id).await.unwrap(), (7, 2));

        // Any non-zero value counts as monitored, as `get_series_states`
        // reads it.
        sqlx::query("UPDATE episode_monitor_state SET monitored = 5 WHERE series_id = ? AND episode_number = 1")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(state_counts(&db, id).await.unwrap(), (7, 3));
        let read = get_series_states(&db, id).await.unwrap();
        assert_eq!(read.iter().filter(|s| s.monitored).count(), 3);
    }
}
