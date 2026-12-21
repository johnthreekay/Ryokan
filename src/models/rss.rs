use serde::Serialize;
use sqlx::SqlitePool;

// Row tuples for the `rss_runs` and `rss_seen` SELECTs (aliased for
// clippy's `type_complexity`).
type RssRunRow = (
    i64,
    String,
    Option<String>,
    String,
    String,
    i64,
    i64,
    i64,
    i64,
    String,
);

type RssDecisionRow = (
    i64,
    String,
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
);

#[derive(Debug, Clone, Serialize)]
pub struct RssRun {
    pub id: i64,
    pub started_at: String,
    pub finished_at: String,
    pub trigger_source: String,
    pub status: String,
    pub items_seen: i32,
    pub matched: i32,
    pub grabbed: i32,
    pub skipped: i32,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RssDecision {
    pub id: i64,
    pub created_at: String,
    pub title: String,
    pub series_title: String,
    pub group_name: String,
    pub decision: String,
    pub reason: String,
    pub source: String,
    pub is_batch: bool,
}

pub async fn start_run(db: &SqlitePool, trigger_source: &str) -> Result<i64, sqlx::Error> {
    let result = sqlx::query("INSERT INTO rss_runs (trigger_source, status) VALUES (?, 'running')")
        .bind(trigger_source)
        .execute(db)
        .await?;
    Ok(result.last_insert_rowid())
}

/// Per-run counters `finish_run` writes back to `rss_runs`.
pub struct RunSummary<'a> {
    pub status: &'a str,
    pub items_seen: i32,
    pub matched: i32,
    pub grabbed: i32,
    pub skipped: i32,
    pub detail: &'a str,
}

pub async fn finish_run(
    db: &SqlitePool,
    id: i64,
    summary: RunSummary<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"UPDATE rss_runs
           SET finished_at = CURRENT_TIMESTAMP,
               status = ?,
               items_seen = ?,
               matched = ?,
               grabbed = ?,
               skipped = ?,
               detail = ?
         WHERE id = ?"#,
    )
    .bind(summary.status)
    .bind(summary.items_seen)
    .bind(summary.matched)
    .bind(summary.grabbed)
    .bind(summary.skipped)
    .bind(summary.detail)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Every `item_key` with `decision = 'grabbed'`, ignoring the source. The
/// sync's dedup uses [`grabbed_item_keys_scoped`].
pub async fn grabbed_item_keys(
    db: &SqlitePool,
) -> Result<std::collections::HashSet<String>, sqlx::Error> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT item_key FROM rss_seen WHERE decision = 'grabbed'")
            .fetch_all(db)
            .await?;
    Ok(rows.into_iter().map(|(k,)| k).collect())
}

/// The grabbed set as `(item_key, source, source_id)`, read once per sync.
/// Scoped by source because different sites can share a numeric GUID, and
/// an unscoped check would dedup one site's item against another's.
pub async fn grabbed_item_keys_scoped(
    db: &SqlitePool,
) -> Result<std::collections::HashSet<(String, String, Option<i64>)>, sqlx::Error> {
    let rows: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "SELECT item_key, source, source_id FROM rss_seen WHERE decision = 'grabbed'",
    )
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Payload for `record_decision`. `source` + `source_id` are the dedup
/// scope: `('nyaa', None)` for Nyaa direct, `('indexer', Some(indexer_id))`
/// for indexer RSS, `('direct', Some(feed_id))` for direct feeds.
pub struct DecisionRecord<'a> {
    pub item_key: &'a str,
    pub title: &'a str,
    pub link: &'a str,
    pub series_id: Option<i64>,
    pub series_title: &'a str,
    pub group_name: &'a str,
    pub is_batch: bool,
    pub decision: &'a str,
    pub reason: &'a str,
    pub source: &'a str,
    pub source_id: Option<i64>,
}

/// Upserts the decision for `item_key`. A `grabbed` row is the dedup
/// tombstone, so a later decision that is not a grab never replaces it
/// (the `WHERE` on the conflict arm). Overwriting it would take the item
/// out of the dedup set and the next sync would grab it again.
pub async fn record_decision(
    db: &SqlitePool,
    record: DecisionRecord<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO rss_seen
           (item_key, title, link, series_id, series_title, group_name, is_batch, decision, reason, source, source_id, created_at)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)
           ON CONFLICT(item_key) DO UPDATE SET
               title = excluded.title,
               link = excluded.link,
               series_id = excluded.series_id,
               series_title = excluded.series_title,
               group_name = excluded.group_name,
               is_batch = excluded.is_batch,
               decision = excluded.decision,
               reason = excluded.reason,
               source = excluded.source,
               source_id = excluded.source_id,
               created_at = CURRENT_TIMESTAMP
           WHERE rss_seen.decision != 'grabbed' OR excluded.decision = 'grabbed'"#,
    )
    .bind(record.item_key)
    .bind(record.title)
    .bind(record.link)
    .bind(record.series_id)
    .bind(record.series_title)
    .bind(record.group_name)
    .bind(i64::from(record.is_batch))
    .bind(record.decision)
    .bind(record.reason)
    .bind(record.source)
    .bind(record.source_id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn latest_run(db: &SqlitePool) -> Result<Option<RssRun>, sqlx::Error> {
    let row: Option<RssRunRow> = sqlx::query_as(
        r#"SELECT id, started_at, finished_at, trigger_source, status, items_seen, matched, grabbed, skipped, detail
           FROM rss_runs ORDER BY id DESC LIMIT 1"#,
    )
    .fetch_optional(db)
    .await?;

    Ok(row.map(
        |(
            id,
            started_at,
            finished_at,
            trigger_source,
            status,
            items_seen,
            matched,
            grabbed,
            skipped,
            detail,
        )| RssRun {
            id,
            started_at,
            finished_at: finished_at.unwrap_or_default(),
            trigger_source,
            status,
            items_seen: items_seen as i32,
            matched: matched as i32,
            grabbed: grabbed as i32,
            skipped: skipped as i32,
            detail,
        },
    ))
}

pub async fn recent_decisions(
    db: &SqlitePool,
    limit: i64,
) -> Result<Vec<RssDecision>, sqlx::Error> {
    recent_decisions_paginated(db, limit, None).await
}

/// [`recent_decisions`] with a cursor: `Some(before_id)` returns rows with
/// `id < before_id`.
pub async fn recent_decisions_paginated(
    db: &SqlitePool,
    limit: i64,
    before_id: Option<i64>,
) -> Result<Vec<RssDecision>, sqlx::Error> {
    let rows: Vec<RssDecisionRow> = if let Some(before) = before_id {
        sqlx::query_as(
            r#"SELECT id, created_at, title, series_title, group_name, decision, reason, source, is_batch
               FROM rss_seen WHERE id < ? ORDER BY id DESC LIMIT ?"#,
        )
        .bind(before)
        .bind(limit)
        .fetch_all(db)
        .await?
    } else {
        sqlx::query_as(
            r#"SELECT id, created_at, title, series_title, group_name, decision, reason, source, is_batch
               FROM rss_seen ORDER BY id DESC LIMIT ?"#,
        )
        .bind(limit)
        .fetch_all(db)
        .await?
    };

    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                created_at,
                title,
                series_title,
                group_name,
                decision,
                reason,
                source,
                is_batch,
            )| RssDecision {
                id,
                created_at,
                title,
                series_title,
                group_name,
                decision,
                reason,
                source,
                is_batch: is_batch != 0,
            },
        )
        .collect())
}

/// What every grab on record is known by in a download client: its hash,
/// or its title when it has none. Tells a torrent some grab accounts for
/// (in any state) from one nobody knows.
#[derive(Debug, Default)]
pub struct GrabIdentities {
    hashes: std::collections::HashSet<String>,
    hashless_titles: std::collections::HashSet<String>,
}

impl GrabIdentities {
    pub fn accounts_for(&self, hash: &str, name: &str) -> bool {
        (!hash.is_empty() && self.hashes.contains(&hash.to_lowercase()))
            || self.hashless_titles.contains(name)
    }
}

pub async fn grab_identities(db: &SqlitePool) -> Result<GrabIdentities, sqlx::Error> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT hash, torrent_name FROM grabbed_torrents")
            .fetch_all(db)
            .await?;
    let mut grabs = GrabIdentities::default();
    for (hash, title) in rows {
        if hash.is_empty() {
            grabs.hashless_titles.insert(title);
        } else {
            grabs.hashes.insert(hash.to_lowercase());
        }
    }
    Ok(grabs)
}

/// Delete all RSS decisions older than `days` days, grabbed included.
/// Nyaa's feed holds items for about 2 days, so 30 days of tombstones is
/// plenty to prevent re-grabs.
pub async fn cleanup_old_decisions(db: &SqlitePool, days: i64) -> Result<u64, sqlx::Error> {
    let result = sqlx::query(
        r#"DELETE FROM rss_seen
           WHERE created_at < datetime('now', '-' || ? || ' days')"#,
    )
    .bind(days)
    .execute(db)
    .await?;
    Ok(result.rows_affected())
}

/// Clear all grab history so previously-grabbed items can be re-evaluated.
pub async fn clear_grab_history(db: &SqlitePool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM rss_seen WHERE decision = 'grabbed'")
        .execute(db)
        .await?;
    Ok(result.rows_affected())
}

/// Clear all RSS decision history.
#[allow(dead_code)]
pub async fn clear_all_history(db: &SqlitePool) -> Result<u64, sqlx::Error> {
    let result = sqlx::query("DELETE FROM rss_seen").execute(db).await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    fn record<'a>(item_key: &'a str, title: &'a str, decision: &'a str) -> DecisionRecord<'a> {
        DecisionRecord {
            item_key,
            title,
            link: "https://nyaa.si/view/123",
            series_id: None,
            series_title: "Show",
            group_name: "GroupX",
            is_batch: false,
            decision,
            reason: "test",
            source: "nyaa",
            source_id: None,
        }
    }

    #[tokio::test]
    async fn start_run_then_finish_run_round_trips_summary() {
        let db = in_memory_pool().await;
        let id = start_run(&db, "scheduled").await.unwrap();
        finish_run(
            &db,
            id,
            RunSummary {
                status: "ok",
                items_seen: 100,
                matched: 5,
                grabbed: 3,
                skipped: 2,
                detail: "done",
            },
        )
        .await
        .unwrap();

        let run = latest_run(&db).await.unwrap().expect("a run");
        assert_eq!(run.id, id);
        assert_eq!(run.trigger_source, "scheduled");
        assert_eq!(run.status, "ok");
        assert_eq!(run.items_seen, 100);
        assert_eq!(run.matched, 5);
        assert_eq!(run.grabbed, 3);
        assert_eq!(run.skipped, 2);
        assert_eq!(run.detail, "done");
        assert!(!run.finished_at.is_empty());
    }

    #[tokio::test]
    async fn latest_run_returns_none_on_empty_table() {
        let db = in_memory_pool().await;
        assert!(latest_run(&db).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn latest_run_returns_most_recent_by_id() {
        let db = in_memory_pool().await;
        let _first = start_run(&db, "scheduled").await.unwrap();
        let second = start_run(&db, "manual").await.unwrap();
        let run = latest_run(&db).await.unwrap().expect("latest");
        assert_eq!(run.id, second);
        assert_eq!(run.trigger_source, "manual");
        // An unfinished run reads back an empty finished_at.
        assert!(run.finished_at.is_empty());
    }

    #[tokio::test]
    async fn record_decision_inserts_row_and_upserts_on_conflict() {
        let db = in_memory_pool().await;
        record_decision(&db, record("guid:1", "Title v1", "skipped"))
            .await
            .unwrap();
        record_decision(&db, record("guid:1", "Title v2", "grabbed"))
            .await
            .unwrap();

        let recents = recent_decisions(&db, 10).await.unwrap();
        assert_eq!(recents.len(), 1);
        assert_eq!(recents[0].title, "Title v2");
        assert_eq!(recents[0].decision, "grabbed");
    }

    #[tokio::test]
    async fn record_decision_never_downgrades_a_grabbed_row() {
        // A later "already grabbed, skipping" write must not take the item
        // out of the dedup set.
        let db = in_memory_pool().await;
        record_decision(&db, record("guid:1", "Grabbed title", "grabbed"))
            .await
            .unwrap();
        for later in ["skipped", "rejected", "failed"] {
            record_decision(&db, record("guid:1", "Later title", later))
                .await
                .unwrap();
        }

        let recents = recent_decisions(&db, 10).await.unwrap();
        assert_eq!(recents.len(), 1);
        assert_eq!(recents[0].decision, "grabbed");
        assert_eq!(recents[0].title, "Grabbed title");
        assert!(grabbed_item_keys(&db).await.unwrap().contains("guid:1"));

        // A fresh grab of the same key still refreshes the row.
        record_decision(&db, record("guid:1", "Regrabbed title", "grabbed"))
            .await
            .unwrap();
        let recents = recent_decisions(&db, 10).await.unwrap();
        assert_eq!(recents[0].title, "Regrabbed title");
    }

    #[tokio::test]
    async fn grabbed_item_keys_returns_only_grabbed() {
        let db = in_memory_pool().await;
        record_decision(&db, record("k:1", "Grabbed", "grabbed"))
            .await
            .unwrap();
        record_decision(&db, record("k:2", "Skipped", "skipped"))
            .await
            .unwrap();
        record_decision(&db, record("k:3", "Failed", "failed"))
            .await
            .unwrap();

        let keys = grabbed_item_keys(&db).await.unwrap();
        assert_eq!(keys.len(), 1);
        assert!(keys.contains("k:1"));
    }

    #[tokio::test]
    async fn recent_decisions_orders_desc_and_respects_limit() {
        let db = in_memory_pool().await;
        for i in 0..5 {
            record_decision(
                &db,
                record(&format!("k:{i}"), &format!("Title {i}"), "grabbed"),
            )
            .await
            .unwrap();
        }
        let rows = recent_decisions(&db, 3).await.unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title, "Title 4");
        assert_eq!(rows[2].title, "Title 2");
    }

    #[tokio::test]
    async fn recent_decisions_paginated_skips_entries_at_or_above_cursor() {
        // `before_id = N` means `id < N`, so the boundary row isn't on two
        // pages.
        let db = in_memory_pool().await;
        for i in 0..6 {
            record_decision(
                &db,
                record(&format!("k:{i}"), &format!("Title {i}"), "grabbed"),
            )
            .await
            .unwrap();
        }
        let first_page = recent_decisions_paginated(&db, 3, None).await.unwrap();
        assert_eq!(first_page.len(), 3);
        assert_eq!(first_page[0].title, "Title 5");
        assert_eq!(first_page[2].title, "Title 3");

        let cursor = first_page.last().unwrap().id;
        let second_page = recent_decisions_paginated(&db, 3, Some(cursor))
            .await
            .unwrap();
        assert_eq!(second_page.len(), 3);
        assert_eq!(second_page[0].title, "Title 2");
        assert!(
            !second_page.iter().any(|r| r.title == "Title 3"),
            "boundary row at the cursor must NOT appear on the next page; got {second_page:?}"
        );
    }

    #[tokio::test]
    async fn recent_decisions_paginated_returns_empty_when_cursor_past_oldest() {
        let db = in_memory_pool().await;
        record_decision(&db, record("only", "Only", "grabbed"))
            .await
            .unwrap();
        let only = recent_decisions_paginated(&db, 10, None).await.unwrap();
        let cursor = only[0].id;
        let past = recent_decisions_paginated(&db, 10, Some(cursor))
            .await
            .unwrap();
        assert!(
            past.is_empty(),
            "cursor at the oldest row's id must return empty page (no `id < cursor`); got {past:?}"
        );
    }

    #[tokio::test]
    async fn grab_identities_know_a_grab_by_hash_or_by_title_when_it_has_none() {
        let db = in_memory_pool().await;
        let series = crate::test_support::seed_series(&db, 1, "Show").await;
        let failed = crate::test_support::seed_grabbed_torrent(
            &db,
            series,
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "[G] Show - 01",
            &[1],
        )
        .await;
        sqlx::query("UPDATE grabbed_torrents SET state = 'failed' WHERE id = ?")
            .bind(failed)
            .execute(&db)
            .await
            .unwrap();
        crate::test_support::seed_grabbed_torrent(&db, series, "", "[G] Show - 02", &[2]).await;

        let grabs = grab_identities(&db).await.unwrap();
        assert!(
            grabs.accounts_for("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "another name"),
            "by hash, case aside, whatever the grab's state"
        );
        assert!(grabs.accounts_for("", "[G] Show - 02"), "by title");
        assert!(
            !grabs.accounts_for("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "[G] Show - 01"),
            "a title stands for a grab only when the grab has no hash"
        );
        assert!(!grabs.accounts_for("", "[G] Show - 03"));
    }

    #[tokio::test]
    async fn cleanup_old_decisions_removes_only_aged_rows() {
        let db = in_memory_pool().await;
        record_decision(&db, record("k:5d", "Recent", "grabbed"))
            .await
            .unwrap();
        record_decision(&db, record("k:35d", "Older", "grabbed"))
            .await
            .unwrap();
        record_decision(&db, record("k:60d", "Oldest", "grabbed"))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE rss_seen SET created_at = datetime('now', '-5 days') WHERE item_key = 'k:5d'",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE rss_seen SET created_at = datetime('now', '-35 days') WHERE item_key = 'k:35d'",
        )
        .execute(&db)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE rss_seen SET created_at = datetime('now', '-60 days') WHERE item_key = 'k:60d'",
        )
        .execute(&db)
        .await
        .unwrap();

        let removed = cleanup_old_decisions(&db, 30).await.unwrap();
        assert_eq!(removed, 2);

        let remaining = recent_decisions(&db, 10).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].title, "Recent");
    }

    #[tokio::test]
    async fn clear_grab_history_only_removes_grabbed_rows() {
        let db = in_memory_pool().await;
        record_decision(&db, record("k:1", "G", "grabbed"))
            .await
            .unwrap();
        record_decision(&db, record("k:2", "S", "skipped"))
            .await
            .unwrap();

        let removed = clear_grab_history(&db).await.unwrap();
        assert_eq!(removed, 1);

        let remaining = recent_decisions(&db, 10).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].decision, "skipped");
    }

    #[tokio::test]
    async fn clear_all_history_drops_every_row() {
        let db = in_memory_pool().await;
        record_decision(&db, record("k:1", "G", "grabbed"))
            .await
            .unwrap();
        record_decision(&db, record("k:2", "S", "skipped"))
            .await
            .unwrap();

        let removed = clear_all_history(&db).await.unwrap();
        assert_eq!(removed, 2);
        assert!(recent_decisions(&db, 10).await.unwrap().is_empty());
    }
}
