//! Cache of torrent description bodies scraped from Nyaa `/view/{id}` pages,
//! for Layer 2 of source classification. Live fetches are limited to one a
//! second, so repeat classifications of a torrent read from here.
//!
//! Keyed on `info_hash` (content-addressed), so a row stays valid as long as
//! the torrent exists. The hourly cleanup task prunes rows whose `cached_at`
//! is over 90 days old. `cached_at` is refreshed only by a write (a live
//! fetch), not by a hit, so an evicted row costs one re-fetch, never data.

use sqlx::{Row, SqlitePool};

pub async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS nyaa_description_cache (
            info_hash   TEXT PRIMARY KEY COLLATE NOCASE,
            description TEXT NOT NULL DEFAULT '',
            cached_at   DATETIME DEFAULT CURRENT_TIMESTAMP
        )
        "#,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Cached description body by info hash. `None` on a miss or a DB error:
/// Layer 2 falls back to a live fetch either way.
pub async fn get(db: &SqlitePool, info_hash: &str) -> Option<String> {
    let trimmed = info_hash.trim();
    if trimmed.is_empty() {
        return None;
    }
    let row = sqlx::query("SELECT description FROM nyaa_description_cache WHERE info_hash = ?")
        .bind(trimmed)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()?;
    Some(row.get::<String, _>("description"))
}

/// Insert or replace a cached body. Errors are ignored: a failed cache write
/// must not break classification, and the next lookup just misses.
pub async fn upsert(db: &SqlitePool, info_hash: &str, description: &str) {
    let trimmed = info_hash.trim();
    if trimmed.is_empty() {
        return;
    }
    let _ = sqlx::query(
        r#"INSERT INTO nyaa_description_cache (info_hash, description)
           VALUES (?, ?)
           ON CONFLICT(info_hash) DO UPDATE SET
               description = excluded.description,
               cached_at = CURRENT_TIMESTAMP"#,
    )
    .bind(trimmed)
    .bind(description)
    .execute(db)
    .await;
}

/// Delete rows whose `cached_at` is older than `max_age_days`.
pub async fn cleanup(db: &SqlitePool, max_age_days: i32) -> Result<u64, sqlx::Error> {
    let cutoff = format!("-{} days", max_age_days);
    let res =
        sqlx::query("DELETE FROM nyaa_description_cache WHERE cached_at < datetime('now', ?)")
            .bind(cutoff)
            .execute(db)
            .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    /// BT v1 hex shape, mixed case for the case-insensitivity test.
    const HASH_A: &str = "AbCdEf0123456789aBcDeF0123456789aBcDeF01";
    const HASH_B: &str = "1111111111111111111111111111111111111111";

    #[tokio::test]
    async fn get_returns_none_for_missing_hash() {
        let db = in_memory_pool().await;
        assert!(get(&db, HASH_A).await.is_none());
    }

    #[tokio::test]
    async fn get_returns_none_for_empty_hash() {
        // An unknown hash (e.g. an RSS item whose hash didn't parse) must
        // miss and fall back to a live fetch, not hit an empty-key row.
        let db = in_memory_pool().await;
        assert!(get(&db, "").await.is_none());
        assert!(get(&db, "   ").await.is_none());
    }

    #[tokio::test]
    async fn upsert_inserts_then_get_round_trips_the_body() {
        let db = in_memory_pool().await;
        upsert(&db, HASH_A, "Source: Blu-ray\nGroup: VCB-Studio").await;
        let got = get(&db, HASH_A).await.expect("row must be present");
        assert_eq!(got, "Source: Blu-ray\nGroup: VCB-Studio");
    }

    #[tokio::test]
    async fn upsert_replaces_on_conflict() {
        // The latest write wins and no second row appears.
        let db = in_memory_pool().await;
        upsert(&db, HASH_A, "first").await;
        upsert(&db, HASH_A, "second").await;
        let got = get(&db, HASH_A).await.expect("row must be present");
        assert_eq!(got, "second");

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM nyaa_description_cache WHERE info_hash = ?")
                .bind(HASH_A)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn upsert_no_ops_on_empty_hash() {
        let db = in_memory_pool().await;
        upsert(&db, "", "would be a phantom row").await;
        upsert(&db, "   ", "also phantom").await;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nyaa_description_cache")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn lookup_is_case_insensitive() {
        // Hashes arrive in either case (magnet URIs uppercase, some feeds
        // lowercase). The NOCASE key must match both and keep one row.
        let db = in_memory_pool().await;
        upsert(&db, HASH_A, "the body").await;
        let lower = HASH_A.to_lowercase();
        let upper = HASH_A.to_uppercase();
        assert_eq!(get(&db, &lower).await.as_deref(), Some("the body"));
        assert_eq!(get(&db, &upper).await.as_deref(), Some("the body"));
        upsert(&db, &lower, "updated under lowercase").await;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nyaa_description_cache")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            get(&db, &upper).await.as_deref(),
            Some("updated under lowercase")
        );
    }

    #[tokio::test]
    async fn cleanup_evicts_rows_older_than_cutoff() {
        let db = in_memory_pool().await;
        upsert(&db, HASH_A, "stale").await;
        upsert(&db, HASH_B, "fresh").await;

        sqlx::query(
            "UPDATE nyaa_description_cache SET cached_at = datetime('now', '-100 days') \
             WHERE info_hash = ?",
        )
        .bind(HASH_A)
        .execute(&db)
        .await
        .unwrap();

        let removed = cleanup(&db, 90).await.unwrap();
        assert_eq!(removed, 1, "one stale row must be evicted; got {removed}");
        assert!(get(&db, HASH_A).await.is_none());
        assert_eq!(get(&db, HASH_B).await.as_deref(), Some("fresh"));
    }

    #[tokio::test]
    async fn cleanup_is_a_noop_when_nothing_is_stale() {
        let db = in_memory_pool().await;
        upsert(&db, HASH_A, "fresh").await;
        let removed = cleanup(&db, 90).await.unwrap();
        assert_eq!(removed, 0);
        assert_eq!(get(&db, HASH_A).await.as_deref(), Some("fresh"));
    }

    #[tokio::test]
    async fn upsert_refreshes_cached_at_on_conflict() {
        // A re-fetched torrent must survive the sweep: upsert resets
        // `cached_at`.
        let db = in_memory_pool().await;
        upsert(&db, HASH_A, "v1").await;
        sqlx::query(
            "UPDATE nyaa_description_cache SET cached_at = datetime('now', '-100 days') \
             WHERE info_hash = ?",
        )
        .bind(HASH_A)
        .execute(&db)
        .await
        .unwrap();
        upsert(&db, HASH_A, "v2").await;
        let removed = cleanup(&db, 90).await.unwrap();
        assert_eq!(
            removed, 0,
            "upsert-refreshed row must NOT be evicted by the 90-day sweep"
        );
        assert_eq!(get(&db, HASH_A).await.as_deref(), Some("v2"));
    }
}
