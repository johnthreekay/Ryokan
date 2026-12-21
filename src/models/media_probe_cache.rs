//! Cache of raw ffprobe JSON for the classifier's ffprobe layer, keyed by
//! path and invalidated when the file's mtime or size changes. Writes are
//! best effort. Rows for deleted or moved files are never invalidated by a
//! lookup, so [`cleanup`] drops them by age.

use sqlx::{Row, SqlitePool};

pub async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS media_probe_cache (
            path        TEXT PRIMARY KEY,
            mtime       INTEGER NOT NULL,
            size        INTEGER NOT NULL,
            probe_json  TEXT NOT NULL,
            cached_at   DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Cached probe JSON for `path`. `None` when the row is missing, stale
/// (mtime or size changed) or the lookup fails: the caller probes live.
pub async fn get(db: &SqlitePool, path: &str, mtime: i64, size: i64) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let row = sqlx::query("SELECT mtime, size, probe_json FROM media_probe_cache WHERE path = ?")
        .bind(path)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()?;

    let cached_mtime: i64 = row.get("mtime");
    let cached_size: i64 = row.get("size");
    if cached_mtime != mtime || cached_size != size {
        return None;
    }
    Some(row.get::<String, _>("probe_json"))
}

/// Insert or replace a probe JSON blob. Errors are swallowed: the next
/// lookup just misses.
pub async fn upsert(db: &SqlitePool, path: &str, mtime: i64, size: i64, probe_json: &str) {
    if path.is_empty() {
        return;
    }
    let _ = sqlx::query(
        r#"INSERT INTO media_probe_cache (path, mtime, size, probe_json)
           VALUES (?, ?, ?, ?)
           ON CONFLICT(path) DO UPDATE SET
               mtime = excluded.mtime,
               size = excluded.size,
               probe_json = excluded.probe_json,
               cached_at = CURRENT_TIMESTAMP"#,
    )
    .bind(path)
    .bind(mtime)
    .bind(size)
    .bind(probe_json)
    .execute(db)
    .await;
}

/// Drop rows whose `cached_at` is older than `max_age_days`, which evicts
/// orphans. Unchanged live files age out too and cost one re-probe per
/// window, so keep the window generous.
pub async fn cleanup(db: &SqlitePool, max_age_days: i32) -> Result<u64, sqlx::Error> {
    let cutoff = format!("-{} days", max_age_days);
    let res = sqlx::query("DELETE FROM media_probe_cache WHERE cached_at < datetime('now', ?)")
        .bind(cutoff)
        .execute(db)
        .await?;
    Ok(res.rows_affected())
}
