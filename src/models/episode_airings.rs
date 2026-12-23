//! Local cache of AniList airing schedules: one row per upcoming or
//! recent episode of a library series, written by
//! `services::airing_refresh` and read by `services::calendar`.
//!
//! Serving the calendar and the iCal feed from this table instead of
//! asking AniList per request matters: AniList's degraded
//! `airingSchedules` budget is 30 requests a minute, which a few iCal
//! pollers would drain. The FK on `series_id` is `ON DELETE CASCADE`.

use sqlx::SqlitePool;

#[derive(Debug, Clone)]
pub struct EpisodeAiring {
    pub series_id: i64,
    pub episode: i32,
    pub airing_at: i64,
    pub duration_minutes: i32,
}

/// Upsert one series' airings in one transaction, so a failure on a
/// later series leaves earlier ones stamped. An existing
/// `(series_id, episode)` row is overwritten: AniList is the source of
/// truth and air dates shift.
pub async fn upsert_for_series(
    db: &SqlitePool,
    series_id: i64,
    rows: &[EpisodeAiring],
) -> Result<(), sqlx::Error> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut tx = db.begin().await?;
    for r in rows {
        sqlx::query(
            "INSERT INTO episode_airings \
                (series_id, episode, airing_at, duration_minutes, refreshed_at) \
             VALUES (?, ?, ?, ?, strftime('%s','now')) \
             ON CONFLICT(series_id, episode) DO UPDATE SET \
                airing_at = excluded.airing_at, \
                duration_minutes = excluded.duration_minutes, \
                refreshed_at = excluded.refreshed_at",
        )
        .bind(series_id)
        .bind(r.episode)
        .bind(r.airing_at)
        .bind(r.duration_minutes)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// When each episode the schedule lists for a series airs, in Unix seconds.
pub async fn slots_of(
    db: &SqlitePool,
    series_id: i64,
) -> Result<std::collections::HashMap<i32, i64>, sqlx::Error> {
    let rows: Vec<(i32, i64)> =
        sqlx::query_as("SELECT episode, airing_at FROM episode_airings WHERE series_id = ?")
            .bind(series_id)
            .fetch_all(db)
            .await?;
    Ok(rows.into_iter().collect())
}

/// The highest episode the schedule lists for a series, aired or not.
/// For a series with no episode count this is how far ahead its
/// episodes are known.
pub async fn last_scheduled_episode(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT MAX(episode) FROM episode_airings WHERE series_id = ?")
        .bind(series_id)
        .fetch_one(db)
        .await
}

/// Remove a series' slots inside `from..to` (both exclusive, the
/// bounds the schedule was asked with) for every episode not in
/// `listed`: the slots AniList stopped listing. The caller answers for
/// the answer being whole; a slot outside the stretch is never touched.
pub async fn delete_unlisted(
    db: &SqlitePool,
    series_id: i64,
    from: i64,
    to: i64,
    listed: &[i32],
) -> Result<u64, sqlx::Error> {
    let placeholders = vec!["?"; listed.len()].join(", ");
    let sql = format!(
        "DELETE FROM episode_airings \
         WHERE series_id = ? AND airing_at > ? AND airing_at < ? \
           AND episode NOT IN ({placeholders})"
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(series_id)
        .bind(from)
        .bind(to);
    for episode in listed {
        query = query.bind(episode);
    }
    Ok(query.execute(db).await?.rows_affected())
}

/// The last episode with a slot at or before `until`.
pub async fn last_episode_by(
    db: &SqlitePool,
    series_id: i64,
    until: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT MAX(episode) FROM episode_airings WHERE series_id = ? AND airing_at <= ?",
    )
    .bind(series_id)
    .bind(until)
    .fetch_one(db)
    .await
}

/// Whether a series has a slot inside `from..to` (both exclusive).
pub async fn has_slot_within(
    db: &SqlitePool,
    series_id: i64,
    from: i64,
    to: i64,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM episode_airings \
          WHERE series_id = ? AND airing_at > ? AND airing_at < ?)",
    )
    .bind(series_id)
    .bind(from)
    .bind(to)
    .fetch_one(db)
    .await
}

/// Remove a series' slots inside `from..to` (both exclusive) that were
/// still ahead at `read_at`, when its provider entry was read and named
/// no next episode; with `nothing_aired`, the ones before it too. A slot
/// stamped after that reading is newer than it and stays.
pub async fn delete_ahead_of(
    db: &SqlitePool,
    series_id: i64,
    from: i64,
    to: i64,
    read_at: i64,
    nothing_aired: bool,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        "DELETE FROM episode_airings \
         WHERE series_id = ? AND airing_at > ? AND airing_at < ? \
           AND refreshed_at <= ? AND (airing_at > ? OR ?)",
    )
    .bind(series_id)
    .bind(from)
    .bind(to)
    .bind(read_at)
    .bind(read_at)
    .bind(nothing_aired)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Drop airings whose `airing_at` is before `older_than_unix`, so the
/// table doesn't grow without bound.
pub async fn prune_older_than(db: &SqlitePool, older_than_unix: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM episode_airings WHERE airing_at < ?")
        .bind(older_than_unix)
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        crate::test_support::in_memory_pool().await
    }

    async fn add_series(pool: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO series (anilist_id, title, monitor_mode) \
             VALUES (?, ?, 'all') RETURNING id",
        )
        .bind(anilist_id)
        .bind(title)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn upsert_inserts_then_overwrites_on_conflict() {
        let pool = pool().await;
        let series_id = add_series(&pool, 1, "Test").await;

        let rows = vec![EpisodeAiring {
            series_id,
            episode: 1,
            airing_at: 1_700_000_000,
            duration_minutes: 24,
        }];
        upsert_for_series(&pool, series_id, &rows).await.unwrap();

        // Same (series_id, episode), shifted airing_at: overwrite, not
        // duplicate or fail.
        let rows = vec![EpisodeAiring {
            series_id,
            episode: 1,
            airing_at: 1_700_000_000 + 86_400,
            duration_minutes: 25,
        }];
        upsert_for_series(&pool, series_id, &rows).await.unwrap();

        let row: (i64, i64) = sqlx::query_as(
            "SELECT airing_at, duration_minutes FROM episode_airings \
             WHERE series_id = ? AND episode = ?",
        )
        .bind(series_id)
        .bind(1)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.0, 1_700_000_000 + 86_400);
        assert_eq!(row.1, 25);

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_airings WHERE series_id = ?")
                .bind(series_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn series_delete_cascades_to_airings() {
        let pool = pool().await;
        // FK enforcement is opt-in per-connection in SQLite.
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&pool)
            .await
            .unwrap();
        let series_id = add_series(&pool, 1, "Test").await;
        upsert_for_series(
            &pool,
            series_id,
            &[EpisodeAiring {
                series_id,
                episode: 1,
                airing_at: 1_700_000_000,
                duration_minutes: 24,
            }],
        )
        .await
        .unwrap();

        sqlx::query("DELETE FROM series WHERE id = ?")
            .bind(series_id)
            .execute(&pool)
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_airings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "FK cascade should clear airings");
    }

    #[tokio::test]
    async fn prune_drops_only_past_rows() {
        let pool = pool().await;
        let series_id = add_series(&pool, 1, "Test").await;
        upsert_for_series(
            &pool,
            series_id,
            &[
                EpisodeAiring {
                    series_id,
                    episode: 1,
                    airing_at: 1_000,
                    duration_minutes: 24,
                },
                EpisodeAiring {
                    series_id,
                    episode: 2,
                    airing_at: 2_000,
                    duration_minutes: 24,
                },
                EpisodeAiring {
                    series_id,
                    episode: 3,
                    airing_at: 3_000,
                    duration_minutes: 24,
                },
            ],
        )
        .await
        .unwrap();

        let dropped = prune_older_than(&pool, 2_500).await.unwrap();
        assert_eq!(dropped, 2);
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_airings")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, 1);
    }
}
