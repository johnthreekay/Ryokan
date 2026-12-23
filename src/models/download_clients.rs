//! One row per configured download client. Indexers, direct feeds and
//! the built-in Nyaa search can pin a client; an unpinned grab goes to
//! the `is_default` row of its protocol (one torrent and one usenet
//! default may coexist). Resolution lives on `AppState`.
//!
//! `kind` is validated by the form; reads trust it.

use sqlx::{Row, SqlitePool};

#[derive(Debug, Clone)]
pub struct DownloadClientRow {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub url: String,
    pub username: String,
    pub password: String,
    pub label: String,
    pub download_path: String,
    pub enabled: bool,
    pub is_default: bool,
    /// Sonarr's "Remove Completed": remove an imported download (files
    /// included) once it has finished seeding; usenet jobs and move-mode
    /// torrents go right after import. Set through
    /// `set_remove_completed`, not the form.
    pub remove_completed: bool,
    /// Sonarr's per-client "Remove Failed Downloads": a download the
    /// client itself reported as failed is deleted from it, files
    /// included, before the replacement search. Off keeps the item in
    /// the client for a look; the grab still fails and blocklists.
    /// Set through `set_remove_failed`.
    pub remove_failed: bool,
    /// Whether the misgrab sweep deletes a wrong usenet download from the
    /// client, files included. A torrent client has no such switch. Set
    /// through `set_remove_misgrabs`.
    pub remove_misgrabs: bool,
    /// The daemon a Deluge client last used, by its id in the web UI's
    /// Connection Manager. Empty when it isn't known. Written by the client
    /// itself through `set_deluge_daemon`, never by the form.
    pub deluge_daemon: String,
}

pub struct DownloadClientForm<'a> {
    pub name: &'a str,
    pub kind: &'a str,
    pub url: &'a str,
    pub username: &'a str,
    pub password: &'a str,
    pub label: &'a str,
    pub download_path: &'a str,
    pub enabled: bool,
    pub is_default: bool,
}

const SELECT_COLS: &str = "id, name, kind, url, username, password, label, \
                           download_path, enabled, is_default, remove_completed, \
                           remove_failed, remove_misgrabs, deluge_daemon";

/// `torrent` or `usenet` for a client kind. Duplicates
/// `services::download_client::protocol_for_client_kind` so models don't
/// depend on services: keep the two in step. Scopes the `is_default`
/// rule: at most one default per protocol.
pub fn protocol_for_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "qbittorrent" | "deluge" | "transmission" | "rtorrent" => Some("torrent"),
        "sabnzbd" => Some("usenet"),
        _ => None,
    }
}

fn map_row(r: sqlx::sqlite::SqliteRow) -> DownloadClientRow {
    DownloadClientRow {
        id: r.get("id"),
        name: r.get("name"),
        kind: r.get("kind"),
        url: r.get("url"),
        username: r.try_get("username").unwrap_or_default(),
        password: r.try_get("password").unwrap_or_default(),
        label: r.try_get("label").unwrap_or_default(),
        download_path: r.try_get("download_path").unwrap_or_default(),
        enabled: r
            .try_get::<i64, _>("enabled")
            .map(|v| v != 0)
            .unwrap_or(true),
        is_default: r
            .try_get::<i64, _>("is_default")
            .map(|v| v != 0)
            .unwrap_or(false),
        remove_completed: r
            .try_get::<i64, _>("remove_completed")
            .map(|v| v != 0)
            .unwrap_or(true),
        remove_failed: r
            .try_get::<i64, _>("remove_failed")
            .map(|v| v != 0)
            .unwrap_or(true),
        remove_misgrabs: r
            .try_get::<i64, _>("remove_misgrabs")
            .map(|v| v != 0)
            .unwrap_or(true),
        deluge_daemon: r.try_get("deluge_daemon").unwrap_or_default(),
    }
}

pub async fn list_all(db: &SqlitePool) -> Result<Vec<DownloadClientRow>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLS} FROM download_clients ORDER BY is_default DESC, name COLLATE NOCASE"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(map_row).collect())
}

/// Enabled rows, the ones the client pool builds.
pub async fn list_enabled(db: &SqlitePool) -> Result<Vec<DownloadClientRow>, sqlx::Error> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLS} FROM download_clients WHERE enabled = 1 ORDER BY id"
    )))
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(map_row).collect())
}

pub async fn get_by_id(db: &SqlitePool, id: i64) -> Result<Option<DownloadClientRow>, sqlx::Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLS} FROM download_clients WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(map_row))
}

/// The lowest-id default client of any protocol. With both a torrent
/// and a usenet default, use [`get_default_for_protocol`] to pick one.
pub async fn get_default(db: &SqlitePool) -> Result<Option<DownloadClientRow>, sqlx::Error> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLS} FROM download_clients WHERE is_default = 1 ORDER BY id LIMIT 1"
    )))
    .fetch_optional(db)
    .await?;
    Ok(row.map(map_row))
}

/// The default client for `"torrent"` or `"usenet"`, if any.
pub async fn get_default_for_protocol(
    db: &SqlitePool,
    protocol: &str,
) -> Result<Option<DownloadClientRow>, sqlx::Error> {
    let kinds: &[&str] = match protocol {
        "torrent" => &["qbittorrent", "deluge", "transmission", "rtorrent"],
        "usenet" => &["sabnzbd"],
        _ => return Ok(None),
    };
    let placeholders = vec!["?"; kinds.len()].join(", ");
    let sql = format!(
        "SELECT {SELECT_COLS} FROM download_clients \
         WHERE is_default = 1 AND kind IN ({placeholders}) \
         ORDER BY id LIMIT 1"
    );
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    for k in kinds {
        q = q.bind(*k);
    }
    let row = q.fetch_optional(db).await?;
    Ok(row.map(map_row))
}

/// Insert a row and return its id. A new default clears the other
/// default of its protocol in the same transaction.
pub async fn insert(db: &SqlitePool, form: DownloadClientForm<'_>) -> Result<i64, sqlx::Error> {
    let mut tx = db.begin().await?;
    if form.is_default {
        clear_other_defaults_in_protocol(&mut tx, form.kind, None).await?;
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO download_clients
             (name, kind, url, username, password, label, download_path, enabled, is_default)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         RETURNING id",
    )
    .bind(form.name.trim())
    .bind(form.kind)
    .bind(form.url.trim())
    .bind(form.username.trim())
    // Never trim the password: edge whitespace can be part of it.
    .bind(form.password)
    .bind(form.label.trim())
    .bind(form.download_path.trim().trim_end_matches('/'))
    .bind(if form.enabled { 1_i64 } else { 0_i64 })
    .bind(if form.is_default { 1_i64 } else { 0_i64 })
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn update(
    db: &SqlitePool,
    id: i64,
    form: DownloadClientForm<'_>,
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    // A client changed from torrents to usenet, or back, is another
    // program: what was sent to the old one is not in it, and its list
    // would mark those grabs removed. Their stamps go as in [`delete`].
    sqlx::query(
        "UPDATE grabbed_torrents
         SET download_client_id = NULL, client_deleted_at = CURRENT_TIMESTAMP
         WHERE download_client_id = ?1 AND EXISTS (
             SELECT 1 FROM download_clients WHERE id = ?1 AND (kind = 'sabnzbd') != ?2)",
    )
    .bind(id)
    .bind(protocol_for_kind(form.kind) == Some("usenet"))
    .execute(&mut *tx)
    .await?;
    // The row before the defaults: one deleted in another tab is
    // `RowNotFound` and nothing is written. Clearing the other defaults
    // first would leave the protocol with none.
    let updated = sqlx::query(
        "UPDATE download_clients
         SET name = ?, kind = ?, url = ?, username = ?, password = ?, label = ?,
             download_path = ?, enabled = ?, is_default = ?,
             updated_at = strftime('%s','now')
         WHERE id = ?",
    )
    .bind(form.name.trim())
    .bind(form.kind)
    .bind(form.url.trim())
    .bind(form.username.trim())
    .bind(form.password)
    .bind(form.label.trim())
    .bind(form.download_path.trim().trim_end_matches('/'))
    .bind(if form.enabled { 1_i64 } else { 0_i64 })
    .bind(if form.is_default { 1_i64 } else { 0_i64 })
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        return Err(sqlx::Error::RowNotFound);
    }
    if form.is_default {
        clear_other_defaults_in_protocol(&mut tx, form.kind, Some(id)).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// The per-client "Remove completed downloads" switch.
pub async fn set_remove_completed(db: &SqlitePool, id: i64, on: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE download_clients SET remove_completed = ?, updated_at = strftime('%s','now') \
         WHERE id = ?",
    )
    .bind(if on { 1_i64 } else { 0_i64 })
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// The per-client "Remove failed downloads" switch (Sonarr's
/// `RemoveFailedDownloads`).
pub async fn set_remove_failed(db: &SqlitePool, id: i64, on: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE download_clients SET remove_failed = ?, updated_at = strftime('%s','now') \
         WHERE id = ?",
    )
    .bind(if on { 1_i64 } else { 0_i64 })
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// SABnzbd's "Remove wrong downloads" switch.
pub async fn set_remove_misgrabs(db: &SqlitePool, id: i64, on: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE download_clients SET remove_misgrabs = ?, updated_at = strftime('%s','now') \
         WHERE id = ?",
    )
    .bind(if on { 1_i64 } else { 0_i64 })
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// The daemon a Deluge client uses ([`DownloadClientRow::deluge_daemon`]).
pub async fn set_deluge_daemon(db: &SqlitePool, id: i64, daemon: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE download_clients SET deluge_daemon = ?1 WHERE id = ?2 AND deluge_daemon != ?1",
    )
    .bind(daemon)
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// Delete the row and, in the same transaction, NULL every pin naming
/// it: `indexers`, `config.nyaa_download_client_id` and
/// `grabbed_torrents`. A grab stamped with a client that no longer
/// exists would stay pending forever. With no stamp, post-processing
/// asks every client that could hold it, and an hour after the delete
/// it can mark the grab removed.
///
/// A deleted default is replaced by the lowest-id survivor of its
/// protocol, so grabs don't fail until someone picks a new one.
pub async fn delete(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    // `BEGIN IMMEDIATE`: this transaction reads before it writes. A
    // deferred one that has read is refused the write lock at once in
    // WAL mode when another connection wrote meanwhile ("database is
    // locked", with no wait for the busy timeout); taking the write
    // lock up front waits its turn instead. `set_default` is the same.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    // Read before deleting: whether to promote, and in which protocol.
    // None (a parallel delete won) skips promotion.
    let row: Option<(i64, String)> =
        sqlx::query_as("SELECT is_default, kind FROM download_clients WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query("UPDATE indexers SET download_client_id = NULL WHERE download_client_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE config SET nyaa_download_client_id = NULL WHERE nyaa_download_client_id = ?",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE grabbed_torrents
         SET download_client_id = NULL, client_deleted_at = CURRENT_TIMESTAMP
         WHERE download_client_id = ?",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM download_clients WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    if let Some((flag, kind)) = row
        && flag != 0
    {
        let kinds: &[&str] = match protocol_for_kind(&kind) {
            Some("torrent") => &["qbittorrent", "deluge", "transmission", "rtorrent"],
            Some("usenet") => &["sabnzbd"],
            _ => &[],
        };
        if !kinds.is_empty() {
            let placeholders = vec!["?"; kinds.len()].join(", ");
            let sql =
                format!("SELECT MIN(id) FROM download_clients WHERE kind IN ({placeholders})");
            let mut q = sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(sql));
            for k in kinds {
                q = q.bind(*k);
            }
            let next_default: Option<i64> = q.fetch_one(&mut *tx).await?;
            if let Some(next_id) = next_default {
                sqlx::query(
                    "UPDATE download_clients SET is_default = 1, updated_at = strftime('%s','now') WHERE id = ?",
                )
                .bind(next_id)
                .execute(&mut *tx)
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Make `id` the default of its protocol, clearing that protocol's
/// other default. The other protocol's default is untouched. Idempotent.
pub async fn set_default(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    // `BEGIN IMMEDIATE`, as in `delete`: a read comes before the writes.
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    // A missing row (concurrent delete) changes nothing.
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM download_clients WHERE id = ?")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(kind) = kind else {
        tx.commit().await?;
        return Ok(());
    };
    clear_other_defaults_in_protocol(&mut tx, &kind, Some(id)).await?;
    sqlx::query(
        "UPDATE download_clients SET is_default = 1, updated_at = strftime('%s','now') WHERE id = ?",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Clear `is_default` on every row of `kind`'s protocol except
/// `keep_id`. An unknown kind is a no-op.
async fn clear_other_defaults_in_protocol(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    kind: &str,
    keep_id: Option<i64>,
) -> Result<(), sqlx::Error> {
    let kinds: &[&str] = match protocol_for_kind(kind) {
        Some("torrent") => &["qbittorrent", "deluge", "transmission", "rtorrent"],
        Some("usenet") => &["sabnzbd"],
        _ => return Ok(()),
    };
    let placeholders = vec!["?"; kinds.len()].join(", ");
    let sql = match keep_id {
        Some(_) => format!(
            "UPDATE download_clients SET is_default = 0 \
             WHERE is_default = 1 AND kind IN ({placeholders}) AND id != ?"
        ),
        None => format!(
            "UPDATE download_clients SET is_default = 0 \
             WHERE is_default = 1 AND kind IN ({placeholders})"
        ),
    };
    let mut q = sqlx::query(sqlx::AssertSqlSafe(sql));
    for k in kinds {
        q = q.bind(*k);
    }
    if let Some(id) = keep_id {
        q = q.bind(id);
    }
    q.execute(&mut **tx).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::in_memory_pool;

    fn form<'a>(name: &'a str, kind: &'a str, url: &'a str) -> DownloadClientForm<'a> {
        DownloadClientForm {
            name,
            kind,
            url,
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: false,
        }
    }

    #[tokio::test]
    async fn insert_and_get_roundtrip() {
        let db = in_memory_pool().await;
        let id = insert(
            &db,
            form("Local qBit", "qbittorrent", "http://localhost:8080"),
        )
        .await
        .unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.name, "Local qBit");
        assert_eq!(row.kind, "qbittorrent");
        assert_eq!(row.url, "http://localhost:8080");
        assert!(row.enabled);
        assert!(!row.is_default);
    }

    #[tokio::test]
    async fn insert_with_is_default_clears_prior_default() {
        let db = in_memory_pool().await;
        let mut f = form("First", "qbittorrent", "http://1");
        f.is_default = true;
        let first = insert(&db, f).await.unwrap();

        let mut f2 = form("Second", "deluge", "http://2");
        f2.is_default = true;
        let second = insert(&db, f2).await.unwrap();

        let first_row = get_by_id(&db, first).await.unwrap().unwrap();
        let second_row = get_by_id(&db, second).await.unwrap().unwrap();
        assert!(!first_row.is_default, "first must lose its default flag");
        assert!(second_row.is_default);

        let default_row = get_default(&db).await.unwrap().unwrap();
        assert_eq!(default_row.id, second);
    }

    #[tokio::test]
    async fn set_default_is_idempotent_and_unique() {
        let db = in_memory_pool().await;
        let a = insert(&db, form("A", "qbittorrent", "http://a"))
            .await
            .unwrap();
        let b = insert(&db, form("B", "deluge", "http://b")).await.unwrap();

        set_default(&db, a).await.unwrap();
        set_default(&db, a).await.unwrap();
        let default_row = get_default(&db).await.unwrap().unwrap();
        assert_eq!(default_row.id, a);

        set_default(&db, b).await.unwrap();
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM download_clients WHERE is_default = 1")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn delete_nulls_out_indexer_and_nyaa_pins() {
        let db = in_memory_pool().await;
        let id = insert(&db, form("X", "qbittorrent", "http://x"))
            .await
            .unwrap();

        sqlx::query(
            "INSERT INTO indexers (name, kind, url, api_key, download_client_id) \
             VALUES ('AB', 'torznab', 'http://prowlarr/1/api', 'k', ?)",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();

        sqlx::query("INSERT INTO config (id) VALUES (1)")
            .execute(&db)
            .await
            .unwrap();
        sqlx::query("UPDATE config SET nyaa_download_client_id = ? WHERE id = 1")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();

        delete(&db, id).await.unwrap();

        let indexer_pin: Option<i64> =
            sqlx::query_scalar("SELECT download_client_id FROM indexers WHERE name = 'AB'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(
            indexer_pin.is_none(),
            "indexer pin must be NULLed on delete"
        );

        let nyaa_pin: Option<i64> =
            sqlx::query_scalar("SELECT nyaa_download_client_id FROM config WHERE id = 1")
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(nyaa_pin.is_none(), "Nyaa pin must be NULLed on delete");

        assert!(get_by_id(&db, id).await.unwrap().is_none());
    }

    /// A pending grab stamped with a deleted client would stay pending
    /// forever; the stamp must be cleared.
    #[tokio::test]
    async fn delete_nulls_out_grabbed_torrents_stamp() {
        use crate::models::series::{self, SeriesCore};

        let db = in_memory_pool().await;
        let id = insert(&db, form("X", "qbittorrent", "http://x"))
            .await
            .unwrap();

        let (series_id, _) = series::upsert(
            &db,
            SeriesCore {
                anilist_id: 1,
                mal_id: None,
                title: "Show",
                title_romaji: "Show",
                title_english: "Show",
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2024),
                end_year: Some(2024),
            },
        )
        .await
        .expect("series upsert");
        let grab_id = crate::models::grabbed_torrents::record_grab(
            &db,
            "deadbeef",
            "[Group] Show - 01.mkv",
            series_id,
            &[1],
            false,
        )
        .await
        .expect("record")
        .expect("inserted");
        crate::models::grabbed_torrents::set_download_client(&db, grab_id, Some(id))
            .await
            .expect("stamp");

        let stamped: Option<i64> =
            sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(stamped, Some(id));

        delete(&db, id).await.unwrap();

        let stamp_after: Option<i64> =
            sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
                .bind(grab_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(
            stamp_after.is_none(),
            "grabbed_torrents.download_client_id must be NULLed on delete \
             so post_processing falls through to default and reaches the \
             stale-mark path; otherwise pending grabs orphan forever"
        );
    }

    #[tokio::test]
    async fn list_enabled_filters_disabled_rows() {
        let db = in_memory_pool().await;
        insert(&db, form("On", "qbittorrent", "http://a"))
            .await
            .unwrap();
        let mut off = form("Off", "deluge", "http://b");
        off.enabled = false;
        insert(&db, off).await.unwrap();

        let enabled = list_enabled(&db).await.unwrap();
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "On");
    }

    #[tokio::test]
    async fn update_round_trip() {
        let db = in_memory_pool().await;
        let id = insert(&db, form("Initial", "qbittorrent", "http://1"))
            .await
            .unwrap();
        let mut f = form("Renamed", "deluge", "http://2");
        f.username = "u";
        f.password = "p";
        f.label = "ryokan";
        update(&db, id, f).await.unwrap();
        let row = get_by_id(&db, id).await.unwrap().unwrap();
        assert_eq!(row.name, "Renamed");
        assert_eq!(row.kind, "deluge");
        assert_eq!(row.url, "http://2");
        assert_eq!(row.username, "u");
        assert_eq!(row.password, "p");
        assert_eq!(row.label, "ryokan");
    }

    /// The client writes it, so a save of the form leaves it.
    #[tokio::test]
    async fn a_save_keeps_the_deluge_daemon() {
        let db = in_memory_pool().await;
        let id = insert(&db, form("Deluge", "deluge", "http://1"))
            .await
            .unwrap();
        let daemon = || async { get_by_id(&db, id).await.unwrap().unwrap().deluge_daemon };
        assert_eq!(daemon().await, "");
        set_deluge_daemon(&db, id, "4352a0b7").await.unwrap();
        update(&db, id, form("Renamed", "deluge", "http://1"))
            .await
            .unwrap();
        assert_eq!(daemon().await, "4352a0b7");
        set_deluge_daemon(&db, id, "").await.unwrap();
        assert_eq!(daemon().await, "");
    }

    #[tokio::test]
    async fn list_all_orders_default_first_then_alphabetical() {
        let db = in_memory_pool().await;
        insert(&db, form("zeta", "qbittorrent", "http://z"))
            .await
            .unwrap();
        insert(&db, form("alpha", "deluge", "http://a"))
            .await
            .unwrap();
        let mut def = form("middle", "transmission", "http://m");
        def.is_default = true;
        insert(&db, def).await.unwrap();

        let rows = list_all(&db).await.unwrap();
        assert_eq!(rows[0].name, "middle");
        assert_eq!(rows[1].name, "alpha");
        assert_eq!(rows[2].name, "zeta");
    }

    #[tokio::test]
    async fn delete_default_auto_promotes_lowest_id_survivor() {
        let db = in_memory_pool().await;
        let mut f = form("Default", "qbittorrent", "http://default");
        f.is_default = true;
        let default_id = insert(&db, f).await.unwrap();
        let second_id = insert(&db, form("Second", "deluge", "http://2"))
            .await
            .unwrap();
        let third_id = insert(&db, form("Third", "transmission", "http://3"))
            .await
            .unwrap();
        assert_eq!(get_default(&db).await.unwrap().unwrap().id, default_id);

        delete(&db, default_id).await.unwrap();

        let new_default = get_default(&db).await.unwrap().expect(
            "auto-promote must elect a new default when the deleted row was default and \
             survivors exist",
        );
        assert_eq!(
            new_default.id,
            second_id.min(third_id),
            "lowest-id surviving row should have been promoted to default"
        );

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM download_clients WHERE is_default = 1")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn delete_non_default_leaves_existing_default_intact() {
        let db = in_memory_pool().await;
        let mut f = form("Default", "qbittorrent", "http://default");
        f.is_default = true;
        let default_id = insert(&db, f).await.unwrap();
        let other_id = insert(&db, form("Other", "deluge", "http://other"))
            .await
            .unwrap();

        delete(&db, other_id).await.unwrap();

        let still_default = get_default(&db).await.unwrap().unwrap();
        assert_eq!(still_default.id, default_id);
    }

    #[tokio::test]
    async fn delete_only_default_leaves_empty_table_with_no_default() {
        let db = in_memory_pool().await;
        let mut f = form("Only", "qbittorrent", "http://only");
        f.is_default = true;
        let id = insert(&db, f).await.unwrap();
        delete(&db, id).await.unwrap();

        let rows = list_all(&db).await.unwrap();
        assert!(rows.is_empty());
        assert!(get_default(&db).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn torrent_and_usenet_defaults_coexist() {
        let db = in_memory_pool().await;
        let mut t = form("qBit", "qbittorrent", "http://qbit");
        t.is_default = true;
        let qbit_id = insert(&db, t).await.unwrap();
        let mut u = form("SAB", "sabnzbd", "http://sab");
        u.is_default = true;
        let sab_id = insert(&db, u).await.unwrap();

        let qbit_row = get_by_id(&db, qbit_id).await.unwrap().unwrap();
        let sab_row = get_by_id(&db, sab_id).await.unwrap().unwrap();
        assert!(
            qbit_row.is_default,
            "torrent default must survive marking a usenet row default"
        );
        assert!(
            sab_row.is_default,
            "usenet default must survive marking a torrent row default"
        );

        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM download_clients WHERE is_default = 1")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            count, 2,
            "exactly two rows carry is_default = 1 (one per protocol)"
        );
    }

    #[tokio::test]
    async fn second_torrent_default_clears_prior_torrent_default() {
        let db = in_memory_pool().await;
        let mut a = form("qBit", "qbittorrent", "http://qbit");
        a.is_default = true;
        let qbit_id = insert(&db, a).await.unwrap();
        let mut b = form("Deluge", "deluge", "http://deluge");
        b.is_default = true;
        let deluge_id = insert(&db, b).await.unwrap();

        let qbit_row = get_by_id(&db, qbit_id).await.unwrap().unwrap();
        let deluge_row = get_by_id(&db, deluge_id).await.unwrap().unwrap();
        assert!(
            !qbit_row.is_default,
            "prior torrent default must be cleared"
        );
        assert!(deluge_row.is_default, "new torrent default must take over");
    }

    #[tokio::test]
    async fn get_default_for_protocol_returns_per_protocol_row() {
        let db = in_memory_pool().await;
        let mut t = form("qBit", "qbittorrent", "http://qbit");
        t.is_default = true;
        let qbit_id = insert(&db, t).await.unwrap();
        let mut u = form("SAB", "sabnzbd", "http://sab");
        u.is_default = true;
        let sab_id = insert(&db, u).await.unwrap();

        let torrent_default = get_default_for_protocol(&db, "torrent")
            .await
            .unwrap()
            .expect("torrent default must resolve");
        assert_eq!(torrent_default.id, qbit_id);

        let usenet_default = get_default_for_protocol(&db, "usenet")
            .await
            .unwrap()
            .expect("usenet default must resolve");
        assert_eq!(usenet_default.id, sab_id);
    }

    #[tokio::test]
    async fn delete_torrent_default_promotes_torrent_survivor_not_usenet() {
        let db = in_memory_pool().await;
        // The usenet row has the lowest id, so a promotion across
        // protocols would pick it.
        let mut u = form("SAB", "sabnzbd", "http://sab");
        u.is_default = true;
        let sab_id = insert(&db, u).await.unwrap();
        let mut t = form("qBitDefault", "qbittorrent", "http://qbit-default");
        t.is_default = true;
        let qbit_default_id = insert(&db, t).await.unwrap();
        let qbit_survivor_id = insert(&db, form("qBitSurvivor", "deluge", "http://deluge"))
            .await
            .unwrap();

        delete(&db, qbit_default_id).await.unwrap();

        let promoted = get_default_for_protocol(&db, "torrent")
            .await
            .unwrap()
            .expect("a torrent survivor must be promoted");
        assert_eq!(
            promoted.id, qbit_survivor_id,
            "torrent default must auto-promote to a torrent row, not the usenet row"
        );
        let usenet_default = get_default_for_protocol(&db, "usenet")
            .await
            .unwrap()
            .expect("usenet default must remain after a torrent delete");
        assert_eq!(usenet_default.id, sab_id);
    }

    /// A save for a client deleted in another tab must not clear the
    /// protocol's real default.
    #[tokio::test]
    async fn update_of_a_row_that_is_gone_changes_nothing() {
        let db = in_memory_pool().await;
        let mut first = form("first", "qbittorrent", "http://a");
        first.is_default = true;
        let kept = insert(&db, first).await.unwrap();

        let mut ghost = form("ghost", "qbittorrent", "http://b");
        ghost.is_default = true;
        let result = update(&db, kept + 100, ghost).await;
        assert!(
            matches!(result, Err(sqlx::Error::RowNotFound)),
            "{result:?}"
        );
        let row = get_by_id(&db, kept).await.unwrap().unwrap();
        assert!(row.is_default, "the real default keeps its flag");
    }

    /// A pool on a file in WAL mode with the busy timeout `main.rs`
    /// sets, which is what makes two connections wait for each other.
    async fn wal_pool(dir: &std::path::Path) -> SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.join("clients.db"))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(6)
            .connect_with(options)
            .await
            .expect("open the database file");
        crate::models::migrations::migrate(&pool)
            .await
            .expect("run migrations");
        pool
    }

    /// Concurrent Set default and Delete calls must wait for each other
    /// rather than fail "database is locked" (see `BEGIN IMMEDIATE`).
    #[tokio::test]
    async fn set_default_and_delete_wait_for_other_writers() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let db = wal_pool(tmp.path()).await;
        let mut ids = Vec::new();
        for n in 0..8 {
            let name = format!("client {n}");
            let url = format!("http://{n}");
            ids.push(insert(&db, form(&name, "qbittorrent", &url)).await.unwrap());
        }

        let mut tasks = Vec::new();
        for id in ids.clone() {
            let db = db.clone();
            tasks.push(tokio::spawn(async move { set_default(&db, id).await }));
        }
        for task in tasks {
            task.await.unwrap().expect("set_default waits for its turn");
        }
        let defaults: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM download_clients WHERE is_default = 1")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(defaults, 1);

        let mut tasks = Vec::new();
        for id in ids {
            let db = db.clone();
            tasks.push(tokio::spawn(async move { delete(&db, id).await }));
        }
        for task in tasks {
            task.await.unwrap().expect("delete waits for its turn");
        }
        assert!(list_all(&db).await.unwrap().is_empty());
    }
}
