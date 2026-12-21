//! AniList custom-list memberships, one row per (series, provider, list
//! name), written by the watch-list sync. Only AniList has custom lists
//! (MAL entries carry none); the `provider` column keeps another provider's
//! rows apart should one appear.
//!
//! Replace-on-merge, not upsert: AniList sends the full `customLists`
//! map per entry, and clearing first drops a list the user took the
//! series out of.

use sqlx::SqlitePool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomListMembership {
    pub series_id: i64,
    pub provider: String,
    pub list_name: String,
}

/// Replace the memberships of `series_id` under `provider` with
/// `list_names` (empty clears them).
pub async fn replace_for_series(
    db: &SqlitePool,
    series_id: i64,
    provider: &str,
    list_names: &[String],
) -> Result<(), sqlx::Error> {
    // One transaction, so a reader never sees a half-cleared set.
    let mut tx = db.begin().await?;

    sqlx::query("DELETE FROM series_custom_lists WHERE series_id = ? AND provider = ?")
        .bind(series_id)
        .bind(provider)
        .execute(&mut *tx)
        .await?;

    for name in list_names {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        // OR IGNORE: collapses a name given twice.
        sqlx::query(
            "INSERT OR IGNORE INTO series_custom_lists (series_id, provider, list_name) \
             VALUES (?, ?, ?)",
        )
        .bind(series_id)
        .bind(provider)
        .bind(trimmed)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

/// Memberships of one series, sorted by list name for a stable badge order.
pub async fn list_for_series(
    db: &SqlitePool,
    series_id: i64,
) -> Result<Vec<CustomListMembership>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (i64, String, String)>(
        "SELECT series_id, provider, list_name FROM series_custom_lists \
         WHERE series_id = ? ORDER BY list_name",
    )
    .bind(series_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(sid, provider, list_name)| CustomListMembership {
            series_id: sid,
            provider,
            list_name,
        })
        .collect())
}

/// Distinct list names across the library, sorted.
pub async fn distinct_list_names(db: &SqlitePool) -> Result<Vec<String>, sqlx::Error> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT list_name FROM series_custom_lists ORDER BY list_name",
    )
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// List names with their member counts, for the library page's list
/// chips. The FK cascades on series delete, so counts are of library
/// series only.
pub async fn list_counts(db: &SqlitePool) -> Result<Vec<(String, i64)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, i64)>(
        "SELECT list_name, COUNT(DISTINCT series_id) FROM series_custom_lists
         GROUP BY list_name ORDER BY list_name COLLATE NOCASE",
    )
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Drop every membership of `provider`, on account unlink, inside the
/// unlink's transaction. Keyed by provider alone because
/// `external_accounts::link` allows only one linked account at a time;
/// allowing more would mean keying this by account too.
pub async fn clear_for_provider(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    provider: &str,
) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM series_custom_lists WHERE provider = ?")
        .bind(provider)
        .execute(&mut **tx)
        .await?;
    Ok(result.rows_affected())
}

/// Series ids that belong to `list_name`.
pub async fn series_ids_in_list(db: &SqlitePool, list_name: &str) -> Result<Vec<i64>, sqlx::Error> {
    let rows = sqlx::query_scalar::<_, i64>(
        "SELECT series_id FROM series_custom_lists WHERE list_name = ?",
    )
    .bind(list_name)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    #[tokio::test]
    async fn replace_inserts_initial_memberships() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;

        replace_for_series(
            &db,
            series_id,
            "anilist",
            &["Hidden Gems".into(), "Rewatching".into()],
        )
        .await
        .unwrap();

        let rows = list_for_series(&db, series_id).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].list_name, "Hidden Gems");
        assert_eq!(rows[1].list_name, "Rewatching");
        assert_eq!(rows[0].provider, "anilist");
    }

    #[tokio::test]
    async fn replace_drops_removed_lists() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;
        replace_for_series(&db, series_id, "anilist", &["Hidden Gems".into()])
            .await
            .unwrap();
        replace_for_series(&db, series_id, "anilist", &["Top 10".into()])
            .await
            .unwrap();

        let rows = list_for_series(&db, series_id).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].list_name, "Top 10");
    }

    #[tokio::test]
    async fn replace_with_empty_list_clears_memberships() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;
        replace_for_series(&db, series_id, "anilist", &["Hidden Gems".into()])
            .await
            .unwrap();
        replace_for_series(&db, series_id, "anilist", &[])
            .await
            .unwrap();

        let rows = list_for_series(&db, series_id).await.unwrap();
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn replace_skips_blank_names() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;
        replace_for_series(
            &db,
            series_id,
            "anilist",
            &["".into(), "   ".into(), "Real List".into()],
        )
        .await
        .unwrap();

        let rows = list_for_series(&db, series_id).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].list_name, "Real List");
    }

    #[tokio::test]
    async fn replace_dedups_repeat_names() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;
        replace_for_series(
            &db,
            series_id,
            "anilist",
            &["Top 10".into(), "Top 10".into()],
        )
        .await
        .unwrap();

        let rows = list_for_series(&db, series_id).await.unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[tokio::test]
    async fn replace_per_provider_is_namespaced() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;
        replace_for_series(&db, series_id, "anilist", &["AL List".into()])
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO series_custom_lists (series_id, provider, list_name) VALUES (?, ?, ?)",
        )
        .bind(series_id)
        .bind("future_provider")
        .bind("FP List")
        .execute(&db)
        .await
        .unwrap();

        replace_for_series(&db, series_id, "anilist", &["AL List 2".into()])
            .await
            .unwrap();

        let rows = list_for_series(&db, series_id).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r.provider == "anilist" && r.list_name == "AL List 2")
        );
        assert!(rows.iter().any(|r| r.provider == "future_provider"));
    }

    #[tokio::test]
    async fn distinct_list_names_returns_sorted_unique() {
        let db = in_memory_pool().await;
        let s1 = seed_series(&db, 100, "Show 1").await;
        let s2 = seed_series(&db, 200, "Show 2").await;
        replace_for_series(&db, s1, "anilist", &["B".into(), "A".into()])
            .await
            .unwrap();
        replace_for_series(&db, s2, "anilist", &["A".into(), "C".into()])
            .await
            .unwrap();

        let names = distinct_list_names(&db).await.unwrap();
        assert_eq!(names, vec!["A", "B", "C"]);
    }

    #[tokio::test]
    async fn distinct_list_names_empty_when_nothing_synced() {
        let db = in_memory_pool().await;
        assert!(distinct_list_names(&db).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn series_ids_in_list_returns_matching_rows() {
        let db = in_memory_pool().await;
        let s1 = seed_series(&db, 100, "Show 1").await;
        let s2 = seed_series(&db, 200, "Show 2").await;
        let s3 = seed_series(&db, 300, "Show 3").await;
        replace_for_series(&db, s1, "anilist", &["Top 10".into()])
            .await
            .unwrap();
        replace_for_series(&db, s2, "anilist", &["Hidden Gems".into()])
            .await
            .unwrap();
        replace_for_series(&db, s3, "anilist", &["Top 10".into()])
            .await
            .unwrap();

        let mut ids = series_ids_in_list(&db, "Top 10").await.unwrap();
        ids.sort();
        assert_eq!(ids, vec![s1, s3]);
    }

    #[tokio::test]
    async fn series_delete_cascades_to_custom_lists() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 100, "Show").await;
        replace_for_series(&db, series_id, "anilist", &["Top 10".into()])
            .await
            .unwrap();
        sqlx::query("DELETE FROM series WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let rows = list_for_series(&db, series_id).await.unwrap();
        assert!(rows.is_empty());
    }
}
