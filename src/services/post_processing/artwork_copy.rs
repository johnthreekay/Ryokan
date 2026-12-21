//! Artwork fan-out: one cached blob, many destinations in the library.

use std::path::Path;

use crate::models::{artwork_cache, log::LogCategory};
use crate::services::{artwork, logger};

pub(super) async fn copy_artwork(
    db: &sqlx::SqlitePool,
    series_id: i64,
    cache_key: &str,
    image_kind: &str,
    source_url: Option<&str>,
    dests: &[&Path],
) -> Vec<bool> {
    if dests.is_empty() {
        return Vec::new();
    }

    // A cache miss with a source URL fetches the image now: the refresh
    // swallows fetch errors, so a transient failure would otherwise leave
    // the blob missing for good. Read the cache again after the fetch,
    // which may have written the blob but not the ref.
    let mut cached = artwork_cache::get(db, cache_key).await.ok().flatten();
    if cached.is_none()
        && let Some(url) = source_url.filter(|u| !u.trim().is_empty())
    {
        tracing::debug!(
            target: "ryokan::post_processing",
            series_id,
            cache_key,
            image_kind,
            "artwork cache miss; fetching on demand",
        );
        if let Err(err) =
            artwork::cache_image(db, cache_key, "series", Some(series_id), image_kind, url).await
        {
            logger::warn(
                db,
                LogCategory::PostProcess,
                &format!(
                    "On-demand artwork fetch failed for {image_kind} on series_id={series_id}"
                ),
                &format!("source_url={url}, error={err}"),
            )
            .await;
        }
        cached = artwork_cache::get(db, cache_key).await.ok().flatten();
    }

    let Some(entry) = cached else {
        tracing::debug!(
            target: "ryokan::post_processing",
            series_id,
            cache_key,
            image_kind,
            "artwork blob missing from cache and no recoverable source; skipping copy",
        );
        return vec![false; dests.len()];
    };

    // Read the blob once and write every dest in one `spawn_blocking`.
    // A source-read failure is kept apart so it is logged once, not once
    // per dest.
    enum CopyOutcome {
        SourceReadFailed(std::io::Error),
        PerDest(Vec<Result<(), std::io::Error>>),
    }

    // Only the cache's own copy, by file name (`blob_path_in_cache`):
    // the stored path comes from the database, and a restored one could
    // name any readable file to be copied into the media library.
    let Some(src) = crate::services::artwork::blob_path_in_cache(&entry.local_path) else {
        return vec![false; dests.len()];
    };
    let owned_dests: Vec<std::path::PathBuf> = dests.iter().map(|p| p.to_path_buf()).collect();
    let src_display = src.display().to_string();
    let copy_result = tokio::task::spawn_blocking(move || -> CopyOutcome {
        let bytes = match std::fs::read(&src) {
            Ok(b) => b,
            Err(e) => return CopyOutcome::SourceReadFailed(e),
        };
        // The first dest gets the bytes; the rest are hardlinked to it so
        // the blob takes its space once (banner + backdrop share one).
        // A failed link (cross-filesystem, FAT32 or SMB, or a failed first
        // write) falls back to writing the bytes.
        let per_dest: Vec<std::io::Result<()>> = owned_dests
            .iter()
            .enumerate()
            .map(|(i, dst)| -> std::io::Result<()> {
                if let Some(parent) = dst.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if i == 0 {
                    std::fs::write(dst, &bytes)
                } else {
                    // `hard_link` refuses an existing dst. Absent is fine.
                    let _ = std::fs::remove_file(dst);
                    let anchor = &owned_dests[0];
                    std::fs::hard_link(anchor, dst)
                        .or_else(|_hardlink_err| std::fs::write(dst, &bytes))
                }
            })
            .collect();
        CopyOutcome::PerDest(per_dest)
    })
    .await;

    match copy_result {
        Ok(CopyOutcome::SourceReadFailed(err)) => {
            logger::warn(
                db,
                LogCategory::PostProcess,
                &format!("Failed to read cached {image_kind} blob for series_id={series_id}"),
                &format!("src={}, error={}", src_display, err),
            )
            .await;
            vec![false; dests.len()]
        }
        Ok(CopyOutcome::PerDest(per_dest)) => {
            let mut results = Vec::with_capacity(dests.len());
            for (i, r) in per_dest.into_iter().enumerate() {
                match r {
                    Ok(()) => results.push(true),
                    Err(err) => {
                        logger::warn(
                            db,
                            LogCategory::PostProcess,
                            &format!(
                                "Failed to write series {image_kind} for series_id={series_id}"
                            ),
                            &format!(
                                "src={}, dst={}, error={}",
                                src_display,
                                dests[i].display(),
                                err
                            ),
                        )
                        .await;
                        results.push(false);
                    }
                }
            }
            results
        }
        Err(join_err) => {
            logger::warn(
                db,
                LogCategory::PostProcess,
                &format!("{image_kind} copy task panicked for series_id={series_id}"),
                &format!("src={}, error={}", src_display, join_err),
            )
            .await;
            vec![false; dests.len()]
        }
    }
}

/// Which of the two poster files landed: the series-root `poster.jpg`
/// (series card) and the season folder's `folder.jpg` (season card).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct PosterOutcome {
    pub series_root: bool,
    pub season_folder: bool,
}

/// Copy the cached series cover to `poster.jpg` and the season folder's
/// `folder.jpg`, fetching it from `source_url` on a cache miss.
pub(super) async fn copy_series_and_season_poster(
    db: &sqlx::SqlitePool,
    series_id: i64,
    source_url: Option<&str>,
    series_poster_dest: &Path,
    season_folder_dest: &Path,
) -> PosterOutcome {
    let cache_key = format!("series-{}-cover", series_id);
    let results = copy_artwork(
        db,
        series_id,
        &cache_key,
        "cover",
        source_url,
        &[series_poster_dest, season_folder_dest],
    )
    .await;
    // Results are index-aligned with `dests`.
    PosterOutcome {
        series_root: results.first().copied().unwrap_or(false),
        season_folder: results.get(1).copied().unwrap_or(false),
    }
}

/// Which of the two files filled from the AniList `bannerImage` landed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct BannerOutcome {
    /// `banner.jpg`: Jellyfin's Banner slot, shown only in Banner layouts.
    pub series_banner: bool,
    /// `backdrop.jpg`: the hero image behind the series page header.
    pub series_backdrop: bool,
}

/// Copy the cached AniList banner to `banner.jpg` and `backdrop.jpg`.
/// AniList's `bannerImage` is a wide hero image, which Jellyfin shows from
/// the Backdrop slot; its Banner slot is barely rendered.
pub(super) async fn copy_series_banner_and_backdrop(
    db: &sqlx::SqlitePool,
    series_id: i64,
    source_url: Option<&str>,
    banner_dest: &Path,
    backdrop_dest: &Path,
) -> BannerOutcome {
    let cache_key = format!("series-{}-banner", series_id);
    let results = copy_artwork(
        db,
        series_id,
        &cache_key,
        "banner",
        source_url,
        &[banner_dest, backdrop_dest],
    )
    .await;
    // Results are index-aligned with `dests`.
    BannerOutcome {
        series_banner: results.first().copied().unwrap_or(false),
        series_backdrop: results.get(1).copied().unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The artwork tables and `logs` alone. Foreign keys are off here, so
    /// the missing `series` parent row is harmless.
    async fn setup_artwork_only_db() -> sqlx::SqlitePool {
        let db = sqlx::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("open in-memory db");
        sqlx::query(
            r#"CREATE TABLE image_blobs (
                blob_hash TEXT PRIMARY KEY,
                local_path TEXT NOT NULL DEFAULT '',
                content_type TEXT NOT NULL DEFAULT '',
                byte_size INTEGER NOT NULL DEFAULT 0,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP
            )"#,
        )
        .execute(&db)
        .await
        .expect("create image_blobs");
        sqlx::query(
            r#"CREATE TABLE image_refs (
                cache_key TEXT PRIMARY KEY,
                parent_kind TEXT NOT NULL DEFAULT '',
                parent_id INTEGER,
                image_kind TEXT NOT NULL DEFAULT '',
                source_url TEXT NOT NULL DEFAULT '',
                blob_hash TEXT NOT NULL,
                last_write INTEGER NOT NULL DEFAULT 0,
                cached_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                etag TEXT NOT NULL DEFAULT '',
                last_modified TEXT NOT NULL DEFAULT '',
                ask_after INTEGER NOT NULL DEFAULT 0
            )"#,
        )
        .execute(&db)
        .await
        .expect("create image_refs");
        // For `logger::warn` on the failure paths.
        sqlx::query(
            r#"CREATE TABLE logs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                level TEXT NOT NULL DEFAULT '',
                category TEXT NOT NULL DEFAULT '',
                message TEXT NOT NULL DEFAULT '',
                detail TEXT NOT NULL DEFAULT ''
            )"#,
        )
        .execute(&db)
        .await
        .expect("create logs");
        db
    }

    /// A blob path inside the real artwork cache: copies read only from
    /// there (`blob_path_in_cache`). Named after the test's own temp dir
    /// so parallel tests never share one; removed with `remove_test_blob`.
    fn test_blob_path(dir: &std::path::Path) -> std::path::PathBuf {
        let blobs = crate::services::artwork::media_cache_dir().join("blobs");
        std::fs::create_dir_all(&blobs).expect("create blob dir");
        blobs.join(format!(
            "{}.jpg",
            dir.file_name().unwrap().to_string_lossy()
        ))
    }

    fn remove_test_blob(dir: &std::path::Path) {
        let _ = std::fs::remove_file(test_blob_path(dir));
    }

    fn unique_test_dir(label: &str) -> std::path::PathBuf {
        let nonce = format!(
            "ryokan_pp_test_{}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            label,
        );
        let dir = std::env::temp_dir().join(nonce);
        std::fs::create_dir_all(&dir).expect("create tempdir");
        dir
    }

    async fn register_blob(
        db: &sqlx::SqlitePool,
        cache_key: &str,
        blob_path: &std::path::Path,
        blob_hash: &str,
        byte_size: i64,
    ) {
        artwork_cache::upsert_blob(
            db,
            blob_hash,
            &blob_path.to_string_lossy(),
            "image/jpeg",
            byte_size,
        )
        .await
        .expect("upsert_blob");
        artwork_cache::upsert_ref(
            db,
            artwork_cache::RefUpsert {
                cache_key,
                parent_kind: "series",
                parent_id: Some(42),
                image_kind: "cover",
                source_url: "",
                blob_hash,
                last_write: 0,
                etag: "",
                last_modified: "",
                unasked_secs: 0,
            },
        )
        .await
        .expect("upsert_ref");
    }

    #[tokio::test]
    async fn a_blob_path_outside_the_cache_is_never_read() {
        // A restored database can set `local_path` to any file. Only the
        // cache's own copy (same file name under `blobs/`) is read.
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_outside");
        let outside = dir.join("secret.key");
        std::fs::write(&outside, b"\xFF\xD8\xFF not really a key").unwrap();
        register_blob(&db, "series-42-cover", &outside, "deadbeef", 8).await;
        let dst = dir.join("poster.jpg");
        let results = copy_artwork(&db, 42, "series-42-cover", "cover", None, &[&dst]).await;
        assert_eq!(results, vec![false]);
        assert!(
            !dst.exists(),
            "the outside file was not copied into the library"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn copy_artwork_fans_out_single_blob_to_multiple_dests() {
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_fanout");
        let blob_path = test_blob_path(&dir);
        let payload = b"\xFF\xD8\xFF\xE0test jpeg body".to_vec();
        std::fs::write(&blob_path, &payload).expect("write blob");
        register_blob(
            &db,
            "series-42-cover",
            &blob_path,
            "deadbeef",
            payload.len() as i64,
        )
        .await;

        let dst_a = dir.join("poster.jpg");
        let dst_b = dir.join("season/folder.jpg");

        let results =
            copy_artwork(&db, 42, "series-42-cover", "cover", None, &[&dst_a, &dst_b]).await;

        assert_eq!(results, vec![true, true], "both dests must report success");
        assert_eq!(
            std::fs::read(&dst_a).expect("read dst_a"),
            payload,
            "dst_a bytes must match source",
        );
        assert_eq!(
            std::fs::read(&dst_b).expect("read dst_b"),
            payload,
            "dst_b bytes must match source (nested dir must be created)",
        );

        remove_test_blob(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Later dests are hardlinks of the first, not second copies. Unix
    /// only for the inode check; the code path itself is cross-platform.
    #[cfg(unix)]
    #[tokio::test]
    async fn copy_artwork_hardlinks_subsequent_dests_to_the_first() {
        use std::os::unix::fs::MetadataExt;

        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_hardlink");
        let blob_path = test_blob_path(&dir);
        let payload = b"\xFF\xD8\xFF\xE0anchor-inode-test".to_vec();
        std::fs::write(&blob_path, &payload).expect("write blob");
        register_blob(
            &db,
            "series-42-banner",
            &blob_path,
            "deadbeef",
            payload.len() as i64,
        )
        .await;

        // Same directory, so the link cannot fall back to a write.
        let banner_dst = dir.join("banner.jpg");
        let backdrop_dst = dir.join("backdrop.jpg");

        let results = copy_artwork(
            &db,
            42,
            "series-42-banner",
            "banner",
            None,
            &[&banner_dst, &backdrop_dst],
        )
        .await;

        assert_eq!(results, vec![true, true]);

        let banner_meta = std::fs::metadata(&banner_dst).expect("stat banner");
        let backdrop_meta = std::fs::metadata(&backdrop_dst).expect("stat backdrop");
        assert_eq!(
            banner_meta.ino(),
            backdrop_meta.ino(),
            "backdrop.jpg must be hardlinked to banner.jpg, not a separate copy",
        );
        assert!(
            banner_meta.nlink() >= 2,
            "banner.jpg nlink must reflect the hardlinked backdrop; got {}",
            banner_meta.nlink(),
        );

        remove_test_blob(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An existing dest is replaced, so a refresh never keeps old art.
    #[tokio::test]
    async fn copy_artwork_overwrites_preexisting_dest_files() {
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_overwrite");
        let blob_path = test_blob_path(&dir);
        let new_payload = b"new artwork blob".to_vec();
        std::fs::write(&blob_path, &new_payload).expect("write blob");
        register_blob(
            &db,
            "series-42-banner",
            &blob_path,
            "deadbeef",
            new_payload.len() as i64,
        )
        .await;

        let banner_dst = dir.join("banner.jpg");
        let backdrop_dst = dir.join("backdrop.jpg");
        std::fs::write(&banner_dst, b"stale banner").expect("seed banner");
        std::fs::write(&backdrop_dst, b"stale backdrop").expect("seed backdrop");

        let results = copy_artwork(
            &db,
            42,
            "series-42-banner",
            "banner",
            None,
            &[&banner_dst, &backdrop_dst],
        )
        .await;

        assert_eq!(results, vec![true, true]);
        assert_eq!(std::fs::read(&banner_dst).unwrap(), new_payload);
        assert_eq!(std::fs::read(&backdrop_dst).unwrap(), new_payload);

        remove_test_blob(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn copy_artwork_returns_all_false_when_cache_entry_missing_and_no_source() {
        // Neither a cache row nor a source URL.
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_nocache");
        let dst_a = dir.join("poster.jpg");
        let dst_b = dir.join("folder.jpg");

        let results =
            copy_artwork(&db, 42, "series-42-cover", "cover", None, &[&dst_a, &dst_b]).await;

        assert_eq!(results, vec![false, false]);
        assert!(!dst_a.exists(), "dst_a must not exist on cache miss");
        assert!(!dst_b.exists(), "dst_b must not exist on cache miss");

        remove_test_blob(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn copy_artwork_source_read_failure_fans_false_to_all_dests() {
        // A cache row whose blob file is gone.
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_srcgone");
        let blob_path = test_blob_path(&dir);
        std::fs::write(&blob_path, b"stub").expect("write stub");
        register_blob(&db, "series-42-cover", &blob_path, "deadbeef", 4).await;
        std::fs::remove_file(&blob_path).expect("unlink blob");

        let dst_a = dir.join("poster.jpg");
        let dst_b = dir.join("folder.jpg");

        let results =
            copy_artwork(&db, 42, "series-42-cover", "cover", None, &[&dst_a, &dst_b]).await;

        assert_eq!(results, vec![false, false]);
        assert!(!dst_a.exists());
        assert!(!dst_b.exists());

        remove_test_blob(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }
}
