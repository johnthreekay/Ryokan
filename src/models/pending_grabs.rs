//! Interactive file-picker state, one row per open picker modal.
//!
//! 1. Grab: [`reserve`] inserts the row (hash, client, a JSON snapshot of
//!    the `SearchResult`), then [`finish_add`] records the paused add's
//!    answer. `file_list_json` stays empty until metadata arrives, which is
//!    what separates `fetching_metadata` from `ready` on
//!    `GET /api/grab/preview/{id}`.
//! 2. The modal polls that route ([`get`]) and heartbeats about every 30 s
//!    ([`bump_heartbeat`]).
//! 3. Confirm applies the selection, resumes the torrent, writes the
//!    `grabbed_torrents` row and [`delete`]s this one.
//! 4. Walkaway (the heartbeat stops): the sweep auto-commits the stored
//!    selection, or every file, and deletes the row. It never deletes the
//!    torrent: the user pressed Grab, so they want the release.
//!
//! In both the row outlives a grab whose own row could not be written: it is
//! all that says the running torrent is a grab ([`note_started`]).
//!
//! Only `handlers::grab::grab_cancel` and the sweep's "metadata never
//! arrived" fallback delete the torrent itself.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use sqlx::{FromRow, SqlitePool};

/// Seconds without a heartbeat before the sweep treats a picker as
/// abandoned and auto-commits it. The picker beats every 30 s, but a
/// browser slows a background tab's timers to once a minute, so 150 s
/// leaves room for two slowed beats to go missing. With the 1-minute sweep
/// tick, a gone browser's preview commits about 3.5 minutes later at worst.
pub const HEARTBEAT_TTL_SECS: i64 = 150;

/// Previews whose torrent runs, by id, with the files it was started with.
///
/// In memory, since it matters when the database takes no write. Lost in a
/// restart, the sweep starts the torrent over with the same files.
static STARTED: LazyLock<Mutex<HashMap<String, Vec<usize>>>> = LazyLock::new(Default::default);

#[derive(Debug, Clone, FromRow)]
// Not every loaded column has a reader outside tests.
#[allow(dead_code)]
pub struct PendingGrab {
    pub preview_id: String,
    pub info_hash: String,
    pub client_kind: String,
    pub indexer_id: Option<i64>,
    pub series_id: Option<i64>,
    pub created_at: i64,
    pub heartbeat_at: i64,
    /// JSON `Vec<DownloadFile>` once metadata has arrived, empty before.
    pub file_list_json: String,
    /// JSON `SearchResult` snapshot from the Grab click, for the modal's
    /// header before the file list arrives.
    pub release_metadata_json: String,
    /// Human-readable permanent failure of the metadata fetch, empty when
    /// none. Non-empty makes GET preview answer `status: "error"` at once
    /// instead of waiting for the sweep.
    pub error_message: String,
    /// The picker's current selection as a JSON list of file indices
    /// (`POST /api/grab/selection`), for the walkaway auto-commit. Empty
    /// when nothing was posted, which means every file.
    pub wanted_indices_json: String,
    /// `true` when this preview's `add_torrent_paused` returned `Added`,
    /// `false` for `AlreadyPresent`. `grab_cancel` deletes the torrent
    /// with its files only when true, so a cancel never removes a torrent
    /// that was already in the client.
    pub we_added_torrent: bool,
    /// The `download_clients.id` the paused add landed on, so confirm
    /// resumes on the same client. NULL on old rows: the default client.
    pub download_client_id: Option<i64>,
}

/// Insert a row unconditionally. `preview_id` is an opaque hex token from
/// the handler. The grab handler uses [`reserve`] instead.
#[allow(clippy::too_many_arguments)]
pub async fn create(
    db: &SqlitePool,
    preview_id: &str,
    info_hash: &str,
    client_kind: &str,
    indexer_id: Option<i64>,
    series_id: Option<i64>,
    release_metadata_json: &str,
    we_added_torrent: bool,
    download_client_id: Option<i64>,
) -> Result<(), String> {
    let now = now_unix();
    sqlx::query(
        "INSERT INTO pending_grabs \
         (preview_id, info_hash, client_kind, indexer_id, series_id, \
          created_at, heartbeat_at, file_list_json, release_metadata_json, \
          error_message, we_added_torrent, download_client_id, wanted_indices_json) \
         VALUES (?, ?, ?, ?, ?, ?, ?, '', ?, '', ?, ?, '')",
    )
    .bind(preview_id)
    .bind(info_hash)
    .bind(client_kind)
    .bind(indexer_id)
    .bind(series_id)
    .bind(now)
    .bind(now)
    .bind(release_metadata_json)
    .bind(if we_added_torrent { 1_i64 } else { 0_i64 })
    .bind(download_client_id)
    .execute(db)
    .await
    .map_err(|e| format!("failed to create pending grab: {}", e))?;
    Ok(())
}

const SELECT_COLUMNS: &str = "preview_id, info_hash, client_kind, indexer_id, series_id, \
     created_at, heartbeat_at, file_list_json, release_metadata_json, \
     error_message, we_added_torrent, download_client_id, wanted_indices_json";

/// [`create`] unless another live (non-error) preview holds `info_hash`,
/// as one statement. Returns whether this call got the row. It must be
/// atomic and come before the paused add (up to 10 s): a second row made
/// in that window would go unheartbeated and the sweep would commit it
/// with every file, overriding the user's pick. `we_added_torrent`
/// starts false until [`finish_add`].
#[allow(clippy::too_many_arguments)]
pub async fn reserve(
    db: &SqlitePool,
    preview_id: &str,
    info_hash: &str,
    client_kind: &str,
    indexer_id: Option<i64>,
    series_id: Option<i64>,
    release_metadata_json: &str,
    download_client_id: Option<i64>,
) -> Result<bool, String> {
    let now = now_unix();
    let res = sqlx::query(
        "INSERT INTO pending_grabs \
         (preview_id, info_hash, client_kind, indexer_id, series_id, \
          created_at, heartbeat_at, file_list_json, release_metadata_json, \
          error_message, we_added_torrent, download_client_id, wanted_indices_json) \
         SELECT ?, ?, ?, ?, ?, ?, ?, '', ?, '', 0, ?, '' \
          WHERE NOT EXISTS (SELECT 1 FROM pending_grabs \
                             WHERE info_hash = ? AND error_message = '')",
    )
    .bind(preview_id)
    .bind(info_hash)
    .bind(client_kind)
    .bind(indexer_id)
    .bind(series_id)
    .bind(now)
    .bind(now)
    .bind(release_metadata_json)
    .bind(download_client_id)
    .bind(info_hash)
    .execute(db)
    .await
    .map_err(|e| format!("failed to reserve pending grab: {}", e))?;
    Ok(res.rows_affected() == 1)
}

/// Record the add's answer on the row [`reserve`] made, with a fresh
/// heartbeat: an add can outlast the TTL (rTorrent waits up to 60 s for
/// metadata), and the sweep would otherwise take the row before the
/// modal's first beat. Returns `false` when the row is already gone.
pub async fn finish_add(db: &SqlitePool, preview_id: &str, we_added: bool) -> Result<bool, String> {
    let result = sqlx::query(
        "UPDATE pending_grabs SET we_added_torrent = ?, heartbeat_at = ? WHERE preview_id = ?",
    )
    .bind(if we_added { 1_i64 } else { 0_i64 })
    .bind(now_unix())
    .bind(preview_id)
    .execute(db)
    .await
    .map_err(|e| format!("failed to record the pending grab's add: {}", e))?;
    Ok(result.rows_affected() > 0)
}

pub async fn get(db: &SqlitePool, preview_id: &str) -> Result<Option<PendingGrab>, String> {
    sqlx::query_as::<_, PendingGrab>(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM pending_grabs WHERE preview_id = ?"
    )))
    .bind(preview_id)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("failed to read pending grab: {}", e))
}

/// The newest live preview for `info_hash` ("is this release already open
/// in another tab?"). Error rows are skipped so a retry after a failed
/// metadata fetch starts a fresh add instead of showing the old failure
/// until the sweep drops it.
pub async fn get_by_hash(db: &SqlitePool, info_hash: &str) -> Result<Option<PendingGrab>, String> {
    if info_hash.is_empty() {
        return Ok(None);
    }
    sqlx::query_as::<_, PendingGrab>(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM pending_grabs WHERE info_hash = ? \
         AND error_message = '' \
         ORDER BY created_at DESC LIMIT 1"
    )))
    .bind(info_hash)
    .fetch_optional(db)
    .await
    .map_err(|e| format!("failed to read pending grab by hash: {}", e))
}

/// Every preview open for a series, error rows included: what a
/// removal of the series has to close.
pub async fn list_for_series(db: &SqlitePool, series_id: i64) -> Result<Vec<PendingGrab>, String> {
    sqlx::query_as::<_, PendingGrab>(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM pending_grabs WHERE series_id = ?"
    )))
    .bind(series_id)
    .fetch_all(db)
    .await
    .map_err(|e| format!("failed to list a series' pending grabs: {}", e))
}

/// Set `file_list_json` alone, so the metadata task's write doesn't race
/// the modal's heartbeat write.
pub async fn set_file_list(
    db: &SqlitePool,
    preview_id: &str,
    file_list_json: &str,
) -> Result<(), String> {
    sqlx::query("UPDATE pending_grabs SET file_list_json = ? WHERE preview_id = ?")
        .bind(file_list_json)
        .bind(preview_id)
        .execute(db)
        .await
        .map_err(|e| format!("failed to update file list: {}", e))?;
    Ok(())
}

/// Record a permanent metadata-fetch failure (see `error_message`).
pub async fn set_error(
    db: &SqlitePool,
    preview_id: &str,
    error_message: &str,
) -> Result<(), String> {
    sqlx::query("UPDATE pending_grabs SET error_message = ? WHERE preview_id = ?")
        .bind(error_message)
        .bind(preview_id)
        .execute(db)
        .await
        .map_err(|e| format!("failed to update error_message: {}", e))?;
    Ok(())
}

/// Store the picker's current selection (a JSON list of file indices)
/// for the walkaway auto-commit. Returns `false` when no row matched.
pub async fn set_wanted_indices(
    db: &SqlitePool,
    preview_id: &str,
    wanted_indices_json: &str,
) -> Result<bool, String> {
    let result =
        sqlx::query("UPDATE pending_grabs SET wanted_indices_json = ? WHERE preview_id = ?")
            .bind(wanted_indices_json)
            .bind(preview_id)
            .execute(db)
            .await
            .map_err(|e| format!("failed to store the selection: {}", e))?;
    Ok(result.rows_affected() > 0)
}

/// The stored selection: `None` when nothing was posted or it doesn't
/// parse (the walkaway commit takes every file), `Some(empty)` when the
/// user left with nothing ticked (a cancel).
pub fn wanted_indices(row: &PendingGrab) -> Option<Vec<usize>> {
    if row.wanted_indices_json.is_empty() {
        return None;
    }
    serde_json::from_str::<Vec<usize>>(&row.wanted_indices_json).ok()
}

/// Set `heartbeat_at` to now. `false` when no row matched (the grab was
/// already committed).
pub async fn bump_heartbeat(db: &SqlitePool, preview_id: &str) -> Result<bool, String> {
    let now = now_unix();
    let result = sqlx::query("UPDATE pending_grabs SET heartbeat_at = ? WHERE preview_id = ?")
        .bind(now)
        .bind(preview_id)
        .execute(db)
        .await
        .map_err(|e| format!("failed to bump heartbeat: {}", e))?;
    Ok(result.rows_affected() > 0)
}

/// The client took `wanted` and runs the torrent: until the row is gone, a
/// sweep that finds it has only the grab to record.
pub fn note_started(preview_id: &str, wanted: &[usize]) {
    STARTED
        .lock()
        .unwrap()
        .insert(preview_id.to_string(), wanted.to_vec());
}

/// Whether the torrent was started with exactly these files. A picker opened
/// on the preview since may have left others.
pub fn was_started(preview_id: &str, wanted: &[usize]) -> bool {
    STARTED
        .lock()
        .unwrap()
        .get(preview_id)
        .is_some_and(|files| files == wanted)
}

/// The torrent is taken out of the client: a sweep that still finds the row
/// has no running torrent to record a grab for.
pub fn forget_started(preview_id: &str) {
    STARTED.lock().unwrap().remove(preview_id);
}

/// Drop the row, once the confirm, cancel or sweep outcome has landed.
pub async fn delete(db: &SqlitePool, preview_id: &str) -> Result<(), String> {
    sqlx::query("DELETE FROM pending_grabs WHERE preview_id = ?")
        .bind(preview_id)
        .execute(db)
        .await
        .map_err(|e| format!("failed to delete pending grab: {}", e))?;
    forget_started(preview_id);
    Ok(())
}

/// Every row whose heartbeat is older than [`HEARTBEAT_TTL_SECS`].
pub async fn list_expired(db: &SqlitePool) -> Result<Vec<PendingGrab>, String> {
    let cutoff = now_unix() - HEARTBEAT_TTL_SECS;
    sqlx::query_as::<_, PendingGrab>(sqlx::AssertSqlSafe(format!(
        "SELECT {SELECT_COLUMNS} FROM pending_grabs \
         WHERE heartbeat_at < ? ORDER BY heartbeat_at ASC"
    )))
    .bind(cutoff)
    .fetch_all(db)
    .await
    .map_err(|e| format!("failed to list expired pending grabs: {}", e))
}

#[cfg(test)]
pub async fn count(db: &SqlitePool) -> Result<i64, String> {
    use sqlx::Row;
    let row = sqlx::query("SELECT COUNT(*) AS n FROM pending_grabs")
        .fetch_one(db)
        .await
        .map_err(|e| format!("count failed: {}", e))?;
    Ok(row.try_get::<i64, _>("n").unwrap_or(0))
}

fn now_unix() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_one_preview_reserves_a_hash_at_a_time() {
        let db = crate::test_support::in_memory_pool().await;
        let hash = "aabbccddeeff00112233445566778899aabbccdd";
        let reserve_as = |id: &'static str| {
            let db = db.clone();
            async move {
                reserve(&db, id, hash, "qbittorrent", None, None, "{}", Some(1))
                    .await
                    .unwrap()
            }
        };
        assert!(reserve_as("first").await);
        assert!(
            !reserve_as("second").await,
            "a second click joins the first session"
        );
        assert!(!get(&db, "first").await.unwrap().unwrap().we_added_torrent);
        // Once the first one failed, a fresh preview may start.
        set_error(&db, "first", "metadata fetch failed")
            .await
            .unwrap();
        assert!(reserve_as("third").await);
    }
    use crate::test_support::in_memory_pool;

    #[tokio::test]
    async fn create_then_get_roundtrips() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            Some(42),
            "{\"title\":\"test\"}",
            true,
            None,
        )
        .await
        .expect("create");
        let row = get(&db, "pid-1").await.expect("get").expect("row present");
        assert_eq!(row.preview_id, "pid-1");
        assert_eq!(row.info_hash, "abc");
        assert_eq!(row.client_kind, "qbittorrent");
        assert_eq!(row.series_id, Some(42));
        assert_eq!(row.file_list_json, "");
        assert_eq!(row.release_metadata_json, "{\"title\":\"test\"}");
        assert_eq!(row.error_message, "");
        assert!(row.we_added_torrent);
        assert_eq!(row.created_at, row.heartbeat_at);
    }

    /// Confirm and cancel must reach the client the preview landed on,
    /// not the default, so the column has to survive the SELECT list.
    #[tokio::test]
    async fn download_client_id_round_trips() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-pinned",
            "ab",
            "deluge",
            Some(7),
            Some(42),
            "{}",
            true,
            Some(2),
        )
        .await
        .expect("create");
        let row = get(&db, "pid-pinned")
            .await
            .expect("get")
            .expect("row present");
        assert_eq!(row.download_client_id, Some(2));
        assert_eq!(row.indexer_id, Some(7));

        // NULL still reads back.
        create(
            &db,
            "pid-legacy",
            "cd",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .expect("create");
        let row = get(&db, "pid-legacy")
            .await
            .expect("get")
            .expect("row present");
        assert_eq!(row.download_client_id, None);
    }

    #[tokio::test]
    async fn we_added_false_roundtrips() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            None,
            "{}",
            false,
            None,
        )
        .await
        .unwrap();
        let row = get(&db, "pid-1").await.unwrap().unwrap();
        assert!(!row.we_added_torrent);
    }

    #[tokio::test]
    async fn set_error_flips_column() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        assert!(
            get(&db, "pid-1")
                .await
                .unwrap()
                .unwrap()
                .error_message
                .is_empty()
        );
        set_error(&db, "pid-1", "metadata fetch timed out")
            .await
            .unwrap();
        let row = get(&db, "pid-1").await.unwrap().unwrap();
        assert_eq!(row.error_message, "metadata fetch timed out");
        assert_eq!(row.file_list_json, "");
    }

    #[tokio::test]
    async fn bump_heartbeat_updates_heartbeat_at() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        let before = get(&db, "pid-1").await.unwrap().unwrap().heartbeat_at;
        // Unix-second resolution: wait for the clock to move.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let updated = bump_heartbeat(&db, "pid-1").await.unwrap();
        assert!(updated, "should have updated the row");
        let after = get(&db, "pid-1").await.unwrap().unwrap().heartbeat_at;
        assert!(
            after > before,
            "heartbeat_at should advance: before={} after={}",
            before,
            after
        );
    }

    #[tokio::test]
    async fn bump_heartbeat_returns_false_for_missing_row() {
        let db = in_memory_pool().await;
        let result = bump_heartbeat(&db, "nope").await.unwrap();
        assert!(!result, "missing preview_id should return false");
    }

    #[tokio::test]
    async fn set_file_list_preserves_other_columns() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            Some(7),
            "{\"title\":\"t\"}",
            true,
            None,
        )
        .await
        .unwrap();
        set_file_list(&db, "pid-1", "[{\"name\":\"a.mkv\"}]")
            .await
            .unwrap();
        let row = get(&db, "pid-1").await.unwrap().unwrap();
        assert_eq!(row.file_list_json, "[{\"name\":\"a.mkv\"}]");
        assert_eq!(row.release_metadata_json, "{\"title\":\"t\"}");
        assert_eq!(row.info_hash, "abc");
        assert_eq!(row.series_id, Some(7));
        // Nothing posted ("every file") and a posted empty list (a cancel)
        // must stay apart.
        assert_eq!(row.wanted_indices_json, "");
        assert!(wanted_indices(&row).is_none());
        assert!(set_wanted_indices(&db, "pid-1", "[0,2]").await.unwrap());
        let row = get(&db, "pid-1").await.unwrap().unwrap();
        assert_eq!(wanted_indices(&row), Some(vec![0, 2]));
        assert!(set_wanted_indices(&db, "pid-1", "[]").await.unwrap());
        let row = get(&db, "pid-1").await.unwrap().unwrap();
        assert_eq!(wanted_indices(&row), Some(Vec::new()));
        assert!(!set_wanted_indices(&db, "missing", "[0]").await.unwrap());
    }

    #[tokio::test]
    async fn delete_removes_the_row() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-1",
            "abc",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        delete(&db, "pid-1").await.unwrap();
        assert!(get(&db, "pid-1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn get_by_hash_returns_most_recent() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-old",
            "deadbeef",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        create(
            &db,
            "pid-new",
            "deadbeef",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        let row = get_by_hash(&db, "deadbeef")
            .await
            .unwrap()
            .expect("row present");
        assert_eq!(row.preview_id, "pid-new", "most recent row should win");
    }

    #[tokio::test]
    async fn get_by_hash_ignores_empty_hash() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-1",
            "",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        assert!(
            get_by_hash(&db, "").await.unwrap().is_none(),
            "empty hash lookup should never return a row"
        );
    }

    #[tokio::test]
    async fn get_by_hash_skips_rows_with_error_message_set() {
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-errored",
            "deadbeef",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        set_error(&db, "pid-errored", "metadata fetch timed out")
            .await
            .unwrap();
        assert!(
            get_by_hash(&db, "deadbeef").await.unwrap().is_none(),
            "rows with error_message set must be invisible to dedup lookup"
        );
    }

    #[tokio::test]
    async fn get_by_hash_skips_error_row_but_returns_healthy_newer_row() {
        // An errored row must not hide a healthy one on the same hash.
        let db = in_memory_pool().await;
        create(
            &db,
            "pid-err",
            "deadbeef",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        set_error(&db, "pid-err", "failure").await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        create(
            &db,
            "pid-ok",
            "deadbeef",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        let row = get_by_hash(&db, "deadbeef")
            .await
            .unwrap()
            .expect("healthy row must be returned");
        assert_eq!(row.preview_id, "pid-ok");
    }

    #[tokio::test]
    async fn list_expired_returns_stale_rows_only() {
        let db = in_memory_pool().await;
        create(
            &db,
            "fresh",
            "h1",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        create(
            &db,
            "stale",
            "h2",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        let stale_heartbeat = now_unix() - HEARTBEAT_TTL_SECS - 5;
        sqlx::query("UPDATE pending_grabs SET heartbeat_at = ? WHERE preview_id = 'stale'")
            .bind(stale_heartbeat)
            .execute(&db)
            .await
            .unwrap();
        let expired = list_expired(&db).await.unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].preview_id, "stale");
    }

    #[tokio::test]
    async fn count_reflects_creates_and_deletes() {
        let db = in_memory_pool().await;
        assert_eq!(count(&db).await.unwrap(), 0);
        create(
            &db,
            "pid-1",
            "a",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        create(
            &db,
            "pid-2",
            "b",
            "qbittorrent",
            None,
            None,
            "{}",
            true,
            None,
        )
        .await
        .unwrap();
        assert_eq!(count(&db).await.unwrap(), 2);
        delete(&db, "pid-1").await.unwrap();
        assert_eq!(count(&db).await.unwrap(), 1);
    }
}
