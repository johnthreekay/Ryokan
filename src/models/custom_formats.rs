//! Storage for Sonarr-v4-compatible Custom Formats.
//!
//! - `custom_formats`: one row per CF. `json` keeps the original Sonarr
//!   JSON so an export round-trips byte for byte.
//! - `custom_format_scores`: `(custom_format_id, profile_id)` to score.
//!   `profile_id` is always 1; the column leaves room for profiles.
//!   Cascades on CF delete.

use sqlx::{FromRow, Sqlite, SqlitePool, Transaction};

/// A `custom_formats` row with its score; a missing score row reads `0`.
#[derive(Debug, Clone, FromRow)]
pub struct CustomFormatRow {
    pub id: i64,
    pub name: String,
    pub trash_id: Option<String>,
    pub json: String,
    pub score: i64,
    /// One of the `ORIGIN_*` values: the form, the Sonarr import box, or
    /// "Install Defaults". Reset to Defaults replaces only `defaults` rows.
    pub origin: String,
    // Stored but not shown yet.
    #[allow(dead_code)]
    pub created_at: i64,
    #[allow(dead_code)]
    pub updated_at: i64,
}

/// Values of the `origin` column.
pub const ORIGIN_MANUAL: &str = "manual";
pub const ORIGIN_IMPORT: &str = "import";
pub const ORIGIN_DEFAULTS: &str = "defaults";

pub async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    // Older databases get `origin` from an `ALTER TABLE ... ADD COLUMN`
    // in the main migrations.
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS custom_formats (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            name       TEXT NOT NULL UNIQUE,
            trash_id   TEXT,
            json       TEXT NOT NULL,
            origin     TEXT NOT NULL DEFAULT 'manual',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        )
        "#,
    )
    .execute(db)
    .await?;

    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS custom_format_scores (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            custom_format_id INTEGER NOT NULL REFERENCES custom_formats(id) ON DELETE CASCADE,
            profile_id       INTEGER NOT NULL DEFAULT 1,
            score            INTEGER NOT NULL DEFAULT 0,
            UNIQUE(custom_format_id, profile_id)
        )
        "#,
    )
    .execute(db)
    .await?;

    Ok(())
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Every CF with its score, by name, case-insensitively.
pub async fn list_with_scores(db: &SqlitePool) -> Result<Vec<CustomFormatRow>, sqlx::Error> {
    sqlx::query_as::<_, CustomFormatRow>(
        r#"
        SELECT cf.id, cf.name, cf.trash_id, cf.json,
               COALESCE(cfs.score, 0) AS score,
               cf.origin,
               cf.created_at, cf.updated_at
        FROM custom_formats cf
        LEFT JOIN custom_format_scores cfs
               ON cfs.custom_format_id = cf.id
              AND cfs.profile_id = 1
        ORDER BY cf.name COLLATE NOCASE
        "#,
    )
    .fetch_all(db)
    .await
}

/// One CF with its score.
pub async fn get_by_id(db: &SqlitePool, id: i64) -> Result<Option<CustomFormatRow>, sqlx::Error> {
    sqlx::query_as::<_, CustomFormatRow>(
        r#"
        SELECT cf.id, cf.name, cf.trash_id, cf.json,
               COALESCE(cfs.score, 0) AS score,
               cf.origin,
               cf.created_at, cf.updated_at
        FROM custom_formats cf
        LEFT JOIN custom_format_scores cfs
               ON cfs.custom_format_id = cf.id
              AND cfs.profile_id = 1
        WHERE cf.id = ?
        "#,
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Insert a CF and its score in one transaction and return its id.
/// `origin` is one of the `ORIGIN_*` constants.
pub async fn insert(
    db: &SqlitePool,
    name: &str,
    trash_id: Option<&str>,
    json: &str,
    score: i32,
    origin: &str,
) -> Result<i64, sqlx::Error> {
    let mut tx = db.begin().await?;
    let id = insert_with_tx(&mut tx, name, trash_id, json, score, origin).await?;
    tx.commit().await?;
    Ok(id)
}

/// [`insert`] inside the caller's transaction, which it does not commit.
pub async fn insert_with_tx(
    tx: &mut Transaction<'_, Sqlite>,
    name: &str,
    trash_id: Option<&str>,
    json: &str,
    score: i32,
    origin: &str,
) -> Result<i64, sqlx::Error> {
    let now = now_unix();
    let res = sqlx::query(
        r#"
        INSERT INTO custom_formats (name, trash_id, json, origin, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(name)
    .bind(trash_id)
    .bind(json)
    .bind(origin)
    .bind(now)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    let id = res.last_insert_rowid();

    sqlx::query(
        r#"
        INSERT INTO custom_format_scores (custom_format_id, profile_id, score)
        VALUES (?, 1, ?)
        "#,
    )
    .bind(id)
    .bind(score as i64)
    .execute(&mut **tx)
    .await?;

    Ok(id)
}

/// Update a CF and its score. The score is upserted, so a CF without a
/// score row gets one.
pub async fn update(
    db: &SqlitePool,
    id: i64,
    name: &str,
    trash_id: Option<&str>,
    json: &str,
    score: i32,
) -> Result<(), sqlx::Error> {
    let now = now_unix();
    let mut tx = db.begin().await?;

    sqlx::query(
        r#"
        UPDATE custom_formats
        SET name = ?, trash_id = ?, json = ?, updated_at = ?
        WHERE id = ?
        "#,
    )
    .bind(name)
    .bind(trash_id)
    .bind(json)
    .bind(now)
    .bind(id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO custom_format_scores (custom_format_id, profile_id, score)
        VALUES (?, 1, ?)
        ON CONFLICT(custom_format_id, profile_id) DO UPDATE SET score = excluded.score
        "#,
    )
    .bind(id)
    .bind(score as i64)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(())
}

/// Delete a CF; its score row cascades.
pub async fn delete(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM custom_formats WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Delete every `defaults` row inside the caller's transaction (not
/// committed), leaving `manual` and `import` rows alone. Reset to
/// Defaults reinstalls in the same transaction, so a failed install rolls
/// the whole reset back. Returns the number of rows dropped.
pub async fn delete_defaults_with_tx(tx: &mut Transaction<'_, Sqlite>) -> Result<u64, sqlx::Error> {
    let res = sqlx::query("DELETE FROM custom_formats WHERE origin = ?")
        .bind(ORIGIN_DEFAULTS)
        .execute(&mut **tx)
        .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    #[tokio::test]
    async fn insert_then_list_round_trips_with_score_join() {
        let db = in_memory_pool().await;
        let id = insert(
            &db,
            "BD-1080p-Tier",
            Some("trash-abc"),
            r#"{"k":1}"#,
            250,
            ORIGIN_MANUAL,
        )
        .await
        .unwrap();
        assert!(id > 0);

        let rows = list_with_scores(&db).await.unwrap();
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.id, id);
        assert_eq!(r.name, "BD-1080p-Tier");
        assert_eq!(r.trash_id.as_deref(), Some("trash-abc"));
        assert_eq!(r.json, r#"{"k":1}"#);
        assert_eq!(r.score, 250);
        assert_eq!(r.origin, ORIGIN_MANUAL);
        assert!(r.created_at > 0);
        assert_eq!(r.created_at, r.updated_at);
    }

    #[tokio::test]
    async fn list_orders_by_name_case_insensitively() {
        let db = in_memory_pool().await;
        insert(&db, "Zulu", None, "{}", 1, ORIGIN_MANUAL)
            .await
            .unwrap();
        insert(&db, "alpha", None, "{}", 1, ORIGIN_MANUAL)
            .await
            .unwrap();
        insert(&db, "Mango", None, "{}", 1, ORIGIN_MANUAL)
            .await
            .unwrap();

        let rows = list_with_scores(&db).await.unwrap();
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "Mango", "Zulu"]);
    }

    #[tokio::test]
    async fn get_by_id_returns_none_for_unknown_id() {
        let db = in_memory_pool().await;
        assert!(get_by_id(&db, 9999).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn get_by_id_includes_zero_score_when_score_row_missing() {
        let db = in_memory_pool().await;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO custom_formats (name, trash_id, json, origin, created_at, updated_at) \
             VALUES ('orphan', NULL, '{}', 'manual', 1, 1) RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();

        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.score, 0);
    }

    #[tokio::test]
    async fn update_changes_name_and_score_in_place() {
        let db = in_memory_pool().await;
        let id = insert(&db, "Old", Some("t1"), "{}", 100, ORIGIN_MANUAL)
            .await
            .unwrap();
        let original = get_by_id(&db, id).await.unwrap().unwrap();

        update(&db, id, "New", Some("t2"), r#"{"v":2}"#, 200)
            .await
            .unwrap();
        let updated = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(updated.name, "New");
        assert_eq!(updated.trash_id.as_deref(), Some("t2"));
        assert_eq!(updated.json, r#"{"v":2}"#);
        assert_eq!(updated.score, 200);
        // Equal when the test runs within one second.
        assert!(updated.updated_at >= original.updated_at);
    }

    #[tokio::test]
    async fn update_inserts_score_row_when_missing() {
        // `RETURNING id`, not a second `last_insert_rowid()` statement:
        // the pool may run that on another connection.
        let db = in_memory_pool().await;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO custom_formats (name, trash_id, json, origin, created_at, updated_at) \
             VALUES ('NeedsScore', NULL, '{}', 'manual', 1, 1) RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();
        update(&db, id, "NeedsScore", None, "{}", 333)
            .await
            .unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.score, 333);
    }

    #[tokio::test]
    async fn delete_removes_row_and_cascades_score_via_fk() {
        let db = in_memory_pool().await;
        let id = insert(&db, "ToDelete", None, "{}", 50, ORIGIN_MANUAL)
            .await
            .unwrap();
        delete(&db, id).await.unwrap();
        assert!(get_by_id(&db, id).await.unwrap().is_none());
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM custom_format_scores WHERE custom_format_id = ?",
        )
        .bind(id)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(count, 0, "score row must cascade-drop with the CF");
    }

    #[tokio::test]
    async fn delete_defaults_with_tx_only_drops_defaults_origin() {
        let db = in_memory_pool().await;
        insert(&db, "user-cf", None, "{}", 100, ORIGIN_MANUAL)
            .await
            .unwrap();
        insert(&db, "imported-cf", None, "{}", 100, ORIGIN_IMPORT)
            .await
            .unwrap();
        insert(&db, "default-1", None, "{}", 100, ORIGIN_DEFAULTS)
            .await
            .unwrap();
        insert(&db, "default-2", None, "{}", 100, ORIGIN_DEFAULTS)
            .await
            .unwrap();

        let mut tx = db.begin().await.unwrap();
        let dropped = delete_defaults_with_tx(&mut tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(dropped, 2);

        let remaining = list_with_scores(&db).await.unwrap();
        let names: Vec<_> = remaining.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["imported-cf", "user-cf"]);
    }

    #[tokio::test]
    async fn insert_with_tx_lets_caller_bundle_multi_step_operations() {
        let db = in_memory_pool().await;
        let mut tx = db.begin().await.unwrap();
        let _id = insert_with_tx(&mut tx, "EphemeralA", None, "{}", 1, ORIGIN_DEFAULTS)
            .await
            .unwrap();
        let _id = insert_with_tx(&mut tx, "EphemeralB", None, "{}", 1, ORIGIN_DEFAULTS)
            .await
            .unwrap();
        drop(tx);

        let rows = list_with_scores(&db).await.unwrap();
        assert!(rows.is_empty(), "uncommitted tx must roll back");
    }

    #[tokio::test]
    async fn insert_rejects_duplicate_name() {
        // A save must not silently overwrite another CF of that name.
        let db = in_memory_pool().await;
        insert(&db, "Unique", None, "{}", 1, ORIGIN_MANUAL)
            .await
            .unwrap();
        let err = insert(&db, "Unique", None, "{}", 2, ORIGIN_MANUAL).await;
        assert!(err.is_err());
    }
}
