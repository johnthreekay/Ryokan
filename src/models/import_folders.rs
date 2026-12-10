//! Folders Library Import has scanned, remembered so the next scan of
//! one is a click (Sonarr's root folder list on its Library Import
//! page). A row is written when a scan of the folder starts and
//! removed only by the user. The options the scan ran with are kept
//! with it; how files reach the media root is not, since that is
//! chosen on the review.

use sqlx::SqlitePool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportFolder {
    pub id: i64,
    pub path: String,
    pub follow_symlinks: bool,
    pub include_hidden: bool,
    /// SQLite `CURRENT_TIMESTAMP` text of the last scan started.
    pub last_scanned_at: String,
}

/// Remember a scan of `path`, or refresh the row it already has. A
/// trailing slash is not part of the folder's name: `/mnt/anime/` and
/// `/mnt/anime` were two rows for one folder.
pub async fn remember(
    db: &SqlitePool,
    path: &str,
    follow_symlinks: bool,
    include_hidden: bool,
) -> Result<(), sqlx::Error> {
    let path = match path.trim_end_matches('/') {
        "" if path.starts_with('/') => "/",
        trimmed => trimmed,
    };
    sqlx::query(
        "INSERT INTO import_folders (path, follow_symlinks, include_hidden) VALUES (?, ?, ?) \
         ON CONFLICT(path) DO UPDATE SET follow_symlinks = excluded.follow_symlinks, \
         include_hidden = excluded.include_hidden, last_scanned_at = CURRENT_TIMESTAMP",
    )
    .bind(path)
    .bind(follow_symlinks)
    .bind(include_hidden)
    .execute(db)
    .await?;
    Ok(())
}

/// Every remembered folder, most recently scanned first.
pub async fn list(db: &SqlitePool) -> Result<Vec<ImportFolder>, sqlx::Error> {
    let rows: Vec<(i64, String, bool, bool, String)> = sqlx::query_as(
        "SELECT id, path, follow_symlinks, include_hidden, last_scanned_at FROM import_folders \
         ORDER BY last_scanned_at DESC, id DESC",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, path, follow_symlinks, include_hidden, last_scanned_at)| ImportFolder {
                id,
                path,
                follow_symlinks,
                include_hidden,
                last_scanned_at,
            },
        )
        .collect())
}

/// Forget a folder. `Ok(false)` when there was no such row.
pub async fn forget(db: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM import_folders WHERE id = ?")
        .bind(id)
        .execute(db)
        .await?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The root is the one path whose name is its slash.
    #[tokio::test]
    async fn the_root_folder_keeps_its_slash() {
        let db = crate::test_support::in_memory_pool().await;
        remember(&db, "/", false, false).await.unwrap();
        remember(&db, "//", false, false).await.unwrap();
        let rows = list(&db).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].path, "/");
    }

    #[tokio::test]
    async fn a_folder_is_remembered_once_and_its_options_follow_the_last_scan() {
        let db = crate::test_support::in_memory_pool().await;
        assert!(list(&db).await.unwrap().is_empty());

        remember(&db, "/mnt/anime", false, false).await.unwrap();
        remember(&db, "/mnt/other", true, false).await.unwrap();
        remember(&db, "/mnt/anime", false, true).await.unwrap();
        // A trailing slash is the same folder (it was a second row),
        // and the root keeps its one.
        remember(&db, "/mnt/anime/", false, true).await.unwrap();
        remember(&db, "/mnt/other//", true, false).await.unwrap();

        let rows = list(&db).await.unwrap();
        assert_eq!(rows.len(), 2, "one row per path: {rows:?}");
        let anime = rows.iter().find(|r| r.path == "/mnt/anime").unwrap();
        assert!(!anime.follow_symlinks);
        assert!(anime.include_hidden, "the last scan's options are kept");
        let other = rows.iter().find(|r| r.path == "/mnt/other").unwrap();
        assert!(other.follow_symlinks);

        assert!(forget(&db, anime.id).await.unwrap());
        assert!(!forget(&db, anime.id).await.unwrap());
        let rows = list(&db).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/mnt/other");
    }
}
