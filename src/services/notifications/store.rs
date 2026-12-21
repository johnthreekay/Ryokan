//! Reads of `notification_providers` and the per-event opt-in matrix in
//! `notification_settings`.

use sqlx::SqlitePool;
use std::collections::HashMap;

/// Row shape for `notification_providers`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProviderRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub config_json: String,
}

/// Every enabled provider row, for the cache rebuild.
pub async fn list_enabled(db: &SqlitePool) -> Result<Vec<ProviderRow>, sqlx::Error> {
    sqlx::query_as::<_, ProviderRow>(
        "SELECT id, name, kind, enabled, config_json
         FROM notification_providers
         WHERE enabled = 1
         ORDER BY id ASC",
    )
    .fetch_all(db)
    .await
}

/// One provider row by id, disabled rows included.
pub async fn get_provider(db: &SqlitePool, id: i64) -> Result<Option<ProviderRow>, sqlx::Error> {
    sqlx::query_as::<_, ProviderRow>(
        "SELECT id, name, kind, enabled, config_json
         FROM notification_providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(db)
    .await
}

/// One provider's opt-ins by `event_kind`. A kind missing from the map
/// is off.
pub async fn matrix_for_provider(
    db: &SqlitePool,
    provider_id: i64,
) -> Result<HashMap<String, bool>, sqlx::Error> {
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "SELECT event_kind, enabled FROM notification_settings WHERE provider_id = ?",
    )
    .bind(provider_id)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Turns on `DEFAULT_ON_EVENT_KINDS` for a new provider. `INSERT OR
/// IGNORE`, so a re-run never re-enables a kind the user turned off.
pub async fn seed_default_matrix(db: &SqlitePool, provider_id: i64) -> Result<(), sqlx::Error> {
    for kind in super::event::DEFAULT_ON_EVENT_KINDS {
        sqlx::query(
            "INSERT OR IGNORE INTO notification_settings (provider_id, event_kind, enabled)
             VALUES (?, ?, 1)",
        )
        .bind(provider_id)
        .bind(*kind)
        .execute(db)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    async fn insert_provider(db: &SqlitePool, name: &str, kind: &str, enabled: bool) -> i64 {
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO notification_providers (name, kind, enabled, config_json)
             VALUES (?, ?, ?, '{}') RETURNING id",
        )
        .bind(name)
        .bind(kind)
        .bind(enabled as i64)
        .fetch_one(db)
        .await
        .unwrap();
        row.0
    }

    #[tokio::test]
    async fn list_enabled_skips_disabled_rows() {
        let db = in_memory_pool().await;
        let live = insert_provider(&db, "live", "webhook", true).await;
        let _muted = insert_provider(&db, "muted", "webhook", false).await;
        let rows = list_enabled(&db).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, live);
    }

    #[tokio::test]
    async fn seed_default_matrix_inserts_default_on_kinds() {
        let db = in_memory_pool().await;
        let id = insert_provider(&db, "p", "webhook", true).await;
        seed_default_matrix(&db, id).await.unwrap();
        let m = matrix_for_provider(&db, id).await.unwrap();
        // Every default-on kind must be present and enabled; nothing else.
        for k in super::super::event::DEFAULT_ON_EVENT_KINDS {
            assert_eq!(m.get(*k), Some(&true), "{k} should be default-on");
        }
        assert_eq!(m.len(), super::super::event::DEFAULT_ON_EVENT_KINDS.len());
    }

    #[tokio::test]
    async fn seed_default_matrix_is_idempotent() {
        // A re-run neither duplicates rows nor re-enables one the
        // user turned off.
        let db = in_memory_pool().await;
        let id = insert_provider(&db, "p", "webhook", true).await;
        seed_default_matrix(&db, id).await.unwrap();
        // User flips Grabbed off.
        sqlx::query(
            "UPDATE notification_settings SET enabled = 0
             WHERE provider_id = ? AND event_kind = 'Grabbed'",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        // Re-seed (e.g. on a settings save).
        seed_default_matrix(&db, id).await.unwrap();
        let m = matrix_for_provider(&db, id).await.unwrap();
        assert_eq!(m.get("Grabbed"), Some(&false));
    }

    #[tokio::test]
    async fn provider_delete_cascades_matrix_rows() {
        // `ON DELETE CASCADE` on `notification_settings.provider_id`:
        // orphan rows would re-attach if a provider id were reused.
        let db = in_memory_pool().await;
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&db)
            .await
            .unwrap();
        let id = insert_provider(&db, "p", "webhook", true).await;
        seed_default_matrix(&db, id).await.unwrap();
        sqlx::query("DELETE FROM notification_providers WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let m = matrix_for_provider(&db, id).await.unwrap();
        assert!(m.is_empty(), "matrix rows must cascade out");
    }
}
