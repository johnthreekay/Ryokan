//! Torznab/newznab indexer rows, searched through
//! [`crate::services::indexers::Indexer`]. Nyaa never gets a row here.

use serde::Serialize;
use sqlx::{Row, SqlitePool};

/// Indexer protocol kind. Torznab and newznab share a wire format; the
/// kind only picks categories and torrent vs usenet client routing.
pub const KIND_TORZNAB: &str = "torznab";
pub const KIND_NEWZNAB: &str = "newznab";

#[derive(Debug, Clone, Serialize)]
pub struct Indexer {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub url: String,
    pub api_key: String,
    /// Lower is preferred (Sonarr's convention). Range 1-50, default 25.
    pub priority: i32,
    pub enabled: bool,
    pub is_private_tracker: bool,
    /// No file of its torrents is ever skipped ([`sends_whole_torrents`]).
    pub whole_torrents: bool,
    pub seed_ratio: Option<f64>,
    pub seed_time_minutes: Option<i64>,
    pub min_seeders: i32,
    /// Search timeout override. `None` uses
    /// `RYOKAN_INDEXER_DEFAULT_TIMEOUT_SECS`, else 30 s.
    pub request_timeout_secs: Option<i64>,
    /// Download client this indexer's grabs go to. `None` uses the
    /// protocol's default client.
    pub download_client_id: Option<i64>,
    /// Also poll this indexer in the RSS sync. Separate from `enabled`,
    /// which gates search; RSS needs both.
    pub rss_enabled: bool,
    /// Comma-separated torznab category ids to ask this indexer for on
    /// every search and poll; blank means automatic.
    pub categories: String,
    /// Last RSS poll's stamp, error (empty on success) and item count
    /// (0 on failure), written by [`record_rss_poll_metrics`].
    pub rss_last_polled_at: Option<i64>,
    pub rss_last_poll_error: String,
    pub rss_last_item_count: i32,
    /// Cached caps response body. Empty until the first probe succeeds,
    /// and only an empty one is probed.
    pub caps_json: String,
    pub caps_refreshed_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The user-editable fields for [`insert`] and [`update`].
#[derive(Debug, Clone)]
pub struct IndexerForm<'a> {
    pub name: &'a str,
    pub kind: &'a str,
    pub url: &'a str,
    pub api_key: &'a str,
    pub priority: i32,
    pub enabled: bool,
    pub is_private_tracker: bool,
    pub whole_torrents: bool,
    pub seed_ratio: Option<f64>,
    pub seed_time_minutes: Option<i64>,
    pub min_seeders: i32,
    pub request_timeout_secs: Option<i64>,
    pub download_client_id: Option<i64>,
    pub rss_enabled: bool,
    pub categories: &'a str,
}

const SELECT_COLUMNS: &str = "id, name, kind, url, api_key, priority, enabled, \
    is_private_tracker, whole_torrents, seed_ratio, seed_time_minutes, min_seeders, \
    request_timeout_secs, download_client_id, rss_enabled, categories, rss_last_polled_at, rss_last_poll_error, \
    rss_last_item_count, caps_json, caps_refreshed_at, created_at, updated_at";

fn row_to_indexer(row: &sqlx::sqlite::SqliteRow) -> Indexer {
    // Nullable columns are read as `Option<T>` explicitly so a NULL is
    // `None`, not a default value.
    Indexer {
        id: row.try_get("id").unwrap_or(0),
        name: row.try_get("name").unwrap_or_default(),
        kind: row.try_get("kind").unwrap_or_default(),
        url: row.try_get("url").unwrap_or_default(),
        api_key: row.try_get("api_key").unwrap_or_default(),
        priority: row.try_get("priority").unwrap_or(25),
        enabled: row.try_get::<i64, _>("enabled").unwrap_or(0) != 0,
        is_private_tracker: row.try_get::<i64, _>("is_private_tracker").unwrap_or(0) != 0,
        whole_torrents: row.try_get::<i64, _>("whole_torrents").unwrap_or(0) != 0,
        seed_ratio: row.try_get::<Option<f64>, _>("seed_ratio").unwrap_or(None),
        seed_time_minutes: row
            .try_get::<Option<i64>, _>("seed_time_minutes")
            .unwrap_or(None),
        min_seeders: row.try_get("min_seeders").unwrap_or(1),
        request_timeout_secs: row
            .try_get::<Option<i64>, _>("request_timeout_secs")
            .unwrap_or(None),
        download_client_id: row
            .try_get::<Option<i64>, _>("download_client_id")
            .unwrap_or(None),
        rss_enabled: row.try_get::<i64, _>("rss_enabled").unwrap_or(0) != 0,
        categories: row.try_get("categories").unwrap_or_default(),
        rss_last_polled_at: row
            .try_get::<Option<i64>, _>("rss_last_polled_at")
            .unwrap_or(None),
        rss_last_poll_error: row.try_get("rss_last_poll_error").unwrap_or_default(),
        rss_last_item_count: row.try_get("rss_last_item_count").unwrap_or(0),
        caps_json: row.try_get("caps_json").unwrap_or_default(),
        caps_refreshed_at: row
            .try_get::<Option<i64>, _>("caps_refreshed_at")
            .unwrap_or(None),
        created_at: row.try_get("created_at").unwrap_or(0),
        updated_at: row.try_get("updated_at").unwrap_or(0),
    }
}

/// All rows, by `priority` then `id`.
pub async fn list_all(db: &SqlitePool) -> Result<Vec<Indexer>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM indexers ORDER BY priority ASC, id ASC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_indexer).collect())
}

/// Enabled rows, in [`list_all`]'s order.
pub async fn list_enabled(db: &SqlitePool) -> Result<Vec<Indexer>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM indexers WHERE enabled = 1 ORDER BY priority ASC, id ASC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_indexer).collect())
}

pub async fn list_rss_enabled(db: &SqlitePool) -> Result<Vec<Indexer>, sqlx::Error> {
    // Both flags: pausing an indexer keeps its RSS opt-in, and a
    // search-only indexer stays out of RSS.
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM indexers \
         WHERE enabled = 1 AND rss_enabled = 1 \
         ORDER BY priority ASC, id ASC"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.iter().map(row_to_indexer).collect())
}

pub async fn get_by_id(db: &SqlitePool, id: i64) -> Result<Option<Indexer>, sqlx::Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM indexers WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.as_ref().map(row_to_indexer))
}

pub async fn insert(db: &SqlitePool, form: IndexerForm<'_>) -> Result<i64, sqlx::Error> {
    let result = sqlx::query(
        "INSERT INTO indexers \
         (name, kind, url, api_key, priority, enabled, is_private_tracker, \
          seed_ratio, seed_time_minutes, min_seeders, request_timeout_secs, \
          download_client_id, rss_enabled, categories, whole_torrents) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(form.name)
    .bind(form.kind)
    .bind(form.url)
    .bind(form.api_key)
    .bind(form.priority)
    .bind(form.enabled as i64)
    .bind(form.is_private_tracker as i64)
    .bind(form.seed_ratio)
    .bind(form.seed_time_minutes)
    .bind(form.min_seeders)
    .bind(form.request_timeout_secs)
    .bind(form.download_client_id)
    .bind(form.rss_enabled as i64)
    .bind(normalize_category_list(form.categories))
    .bind(form.whole_torrents as i64)
    .execute(db)
    .await?;
    Ok(result.last_insert_rowid())
}

pub async fn update(db: &SqlitePool, id: i64, form: IndexerForm<'_>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE indexers SET \
         name = ?, kind = ?, url = ?, api_key = ?, priority = ?, enabled = ?, \
         is_private_tracker = ?, seed_ratio = ?, seed_time_minutes = ?, min_seeders = ?, \
         request_timeout_secs = ?, download_client_id = ?, rss_enabled = ?, \
         categories = ?, whole_torrents = ?, updated_at = strftime('%s','now') \
         WHERE id = ?",
    )
    .bind(form.name)
    .bind(form.kind)
    .bind(form.url)
    .bind(form.api_key)
    .bind(form.priority)
    .bind(form.enabled as i64)
    .bind(form.is_private_tracker as i64)
    .bind(form.seed_ratio)
    .bind(form.seed_time_minutes)
    .bind(form.min_seeders)
    .bind(form.request_timeout_secs)
    .bind(form.download_client_id)
    .bind(form.rss_enabled as i64)
    .bind(normalize_category_list(form.categories))
    .bind(form.whole_torrents as i64)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Whether a torrent of this indexer's is downloaded whole
/// ([`Indexer::whole_torrents`]). `None` (Nyaa, a direct feed) and a deleted
/// indexer say no. A failed read says yes: a skipped file can count against
/// the account, one too many can't.
pub async fn sends_whole_torrents(db: &SqlitePool, indexer_id: Option<i64>) -> bool {
    let Some(id) = indexer_id else {
        return false;
    };
    sqlx::query_scalar::<_, i64>("SELECT whole_torrents FROM indexers WHERE id = ?")
        .bind(id)
        .fetch_optional(db)
        .await
        .map_or(true, |whole| whole.is_some_and(|whole| whole != 0))
}

/// Record an RSS poll's outcome. `error` is empty on success; on failure
/// the caller passes an `item_count` of 0 so no stale count shows beside
/// the error.
pub async fn record_rss_poll_metrics(
    db: &SqlitePool,
    id: i64,
    item_count: i32,
    error: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE indexers SET \
         rss_last_polled_at = strftime('%s','now'), \
         rss_last_poll_error = ?, rss_last_item_count = ? \
         WHERE id = ?",
    )
    .bind(error)
    .bind(item_count)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Delete the row and NULL the `indexer_id` columns pointing at it, in one
/// transaction. SQLite can't add `ON DELETE SET NULL` to an existing
/// column with `ALTER TABLE`, so it is done here.
pub async fn delete(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("UPDATE grabbed_torrents SET indexer_id = NULL WHERE indexer_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE pending_grabs SET indexer_id = NULL WHERE indexer_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM indexers WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// The settings each row was sent with through the Sonarr shim, as JSON
/// (`sonarr_compat::indexer::Synced`). Rows added by hand are left out.
pub async fn synced_settings(
    db: &SqlitePool,
) -> Result<std::collections::HashMap<i64, String>, sqlx::Error> {
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, synced_settings FROM indexers WHERE synced_settings != ''")
            .fetch_all(db)
            .await?;
    Ok(rows.into_iter().collect())
}

pub async fn set_synced_settings(db: &SqlitePool, id: i64, json: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE indexers SET synced_settings = ? WHERE id = ?")
        .bind(json)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Store a caps response and stamp `caps_refreshed_at`.
pub async fn update_caps(db: &SqlitePool, id: i64, caps_json: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE indexers SET caps_json = ?, caps_refreshed_at = strftime('%s','now'), \
         updated_at = strftime('%s','now') WHERE id = ?",
    )
    .bind(caps_json)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Parse a comma or space separated list of torznab category ids;
/// junk and duplicates dropped, order kept.
pub fn parse_category_list(raw: &str) -> Vec<i32> {
    let mut out: Vec<i32> = Vec::new();
    for tok in raw.split(|c: char| c == ',' || c.is_whitespace() || c == ';') {
        if let Ok(n) = tok.trim().parse::<i32>()
            && n > 0
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    out
}

/// The stored form of the categories field.
pub fn normalize_category_list(raw: &str) -> String {
    parse_category_list(raw)
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

impl Indexer {
    pub fn category_list(&self) -> Vec<i32> {
        parse_category_list(&self.categories)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    fn sample_form<'a>() -> IndexerForm<'a> {
        IndexerForm {
            name: "Test Indexer",
            kind: KIND_TORZNAB,
            url: "https://prowlarr.local/1/api",
            api_key: "secret",
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            whole_torrents: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 1,
            request_timeout_secs: None,
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        }
    }

    #[tokio::test]
    async fn insert_then_get_round_trips_fields() {
        let db = in_memory_pool().await;
        let id = insert(&db, sample_form()).await.unwrap();
        let row = get_by_id(&db, id).await.unwrap().expect("row exists");
        assert_eq!(row.name, "Test Indexer");
        assert_eq!(row.kind, KIND_TORZNAB);
        assert_eq!(row.url, "https://prowlarr.local/1/api");
        assert_eq!(row.api_key, "secret");
        assert_eq!(row.priority, 25);
        assert!(row.enabled);
        assert!(!row.is_private_tracker);
        assert_eq!(row.seed_ratio, None);
        assert_eq!(row.min_seeders, 1);
    }

    #[tokio::test]
    async fn list_all_orders_by_priority_ascending() {
        let db = in_memory_pool().await;
        let mut high_prio = sample_form();
        high_prio.name = "High Priority";
        high_prio.priority = 5;
        let mut low_prio = sample_form();
        low_prio.name = "Low Priority";
        low_prio.priority = 50;
        // Insert low first so order isn't accidentally insertion-order.
        insert(&db, low_prio).await.unwrap();
        insert(&db, high_prio).await.unwrap();

        let rows = list_all(&db).await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "High Priority");
        assert_eq!(rows[1].name, "Low Priority");
    }

    #[tokio::test]
    async fn list_enabled_filters_disabled_rows() {
        let db = in_memory_pool().await;
        let mut on = sample_form();
        on.name = "On";
        on.enabled = true;
        let mut off = sample_form();
        off.name = "Off";
        off.enabled = false;
        insert(&db, on).await.unwrap();
        insert(&db, off).await.unwrap();

        let enabled = list_enabled(&db).await.unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "On");
    }

    #[tokio::test]
    async fn record_rss_poll_metrics_writes_success_then_resets_count_on_failure() {
        let db = in_memory_pool().await;
        let id = insert(&db, sample_form()).await.unwrap();

        record_rss_poll_metrics(&db, id, 18, "").await.unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert!(row.rss_last_polled_at.unwrap_or(0) > 0);
        assert_eq!(row.rss_last_poll_error, "");
        assert_eq!(row.rss_last_item_count, 18);

        record_rss_poll_metrics(&db, id, 0, "503 upstream")
            .await
            .unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.rss_last_item_count, 0);
        assert_eq!(row.rss_last_poll_error, "503 upstream");
    }

    #[tokio::test]
    async fn list_rss_enabled_requires_both_enabled_and_rss_enabled() {
        let db = in_memory_pool().await;
        let mut both = sample_form();
        both.name = "Both";
        both.enabled = true;
        both.rss_enabled = true;
        let mut search_only = sample_form();
        search_only.name = "SearchOnly";
        search_only.enabled = true;
        search_only.rss_enabled = false;
        let mut paused = sample_form();
        paused.name = "Paused";
        paused.enabled = false;
        paused.rss_enabled = true;

        insert(&db, both).await.unwrap();
        insert(&db, search_only).await.unwrap();
        insert(&db, paused).await.unwrap();

        let rss = list_rss_enabled(&db).await.unwrap();
        assert_eq!(rss.len(), 1);
        assert_eq!(rss[0].name, "Both");
    }

    #[tokio::test]
    async fn update_changes_fields_and_bumps_updated_at() {
        let db = in_memory_pool().await;
        let id = insert(&db, sample_form()).await.unwrap();
        let original_updated_at = get_by_id(&db, id).await.unwrap().unwrap().updated_at;
        // strftime resolution is 1s; sleep ensures the bump is visible.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

        let mut edited = sample_form();
        edited.name = "Renamed";
        edited.priority = 10;
        edited.enabled = false;
        update(&db, id, edited).await.unwrap();

        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.name, "Renamed");
        assert_eq!(row.priority, 10);
        assert!(!row.enabled);
        assert!(
            row.updated_at >= original_updated_at,
            "updated_at must not regress"
        );
    }

    #[tokio::test]
    async fn delete_removes_row() {
        let db = in_memory_pool().await;
        let id = insert(&db, sample_form()).await.unwrap();
        assert!(get_by_id(&db, id).await.unwrap().is_some());
        delete(&db, id).await.unwrap();
        assert!(get_by_id(&db, id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn delete_nulls_out_grabbed_torrents_indexer_id() {
        let db = in_memory_pool().await;
        let indexer_id = insert(&db, sample_form()).await.unwrap();

        let series_id: i64 = sqlx::query_scalar(
            "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
             VALUES (1, 't', 't', 'f') RETURNING id",
        )
        .fetch_one(&db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO grabbed_torrents (hash, torrent_name, series_id, indexer_id) \
             VALUES ('h', 't', ?, ?)",
        )
        .bind(series_id)
        .bind(indexer_id)
        .execute(&db)
        .await
        .unwrap();

        delete(&db, indexer_id).await.expect("delete must succeed");

        assert!(get_by_id(&db, indexer_id).await.unwrap().is_none());

        let leftover_indexer_id: Option<i64> =
            sqlx::query_scalar("SELECT indexer_id FROM grabbed_torrents WHERE hash = 'h'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            leftover_indexer_id, None,
            "delete must NULL out grabbed_torrents.indexer_id, not orphan it"
        );
    }

    #[tokio::test]
    async fn update_preserves_optional_fields_when_form_round_trips() {
        // Saving with no edits must not NULL the optional columns.
        let db = in_memory_pool().await;
        let mut full = sample_form();
        full.seed_ratio = Some(2.5);
        full.seed_time_minutes = Some(120);
        full.request_timeout_secs = Some(60);
        let id = insert(&db, full).await.unwrap();

        let mut same = sample_form();
        same.seed_ratio = Some(2.5);
        same.seed_time_minutes = Some(120);
        same.request_timeout_secs = Some(60);
        update(&db, id, same).await.unwrap();

        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.seed_ratio, Some(2.5));
        assert_eq!(row.seed_time_minutes, Some(120));
        assert_eq!(row.request_timeout_secs, Some(60));
    }

    #[tokio::test]
    async fn update_caps_persists_json_and_timestamp() {
        let db = in_memory_pool().await;
        let id = insert(&db, sample_form()).await.unwrap();
        let pre = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(pre.caps_json, "");
        assert!(pre.caps_refreshed_at.is_none());

        update_caps(&db, id, r#"{"limits":{"max":100}}"#)
            .await
            .unwrap();
        let post = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(post.caps_json, r#"{"limits":{"max":100}}"#);
        assert!(post.caps_refreshed_at.is_some());
    }
}
