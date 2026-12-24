//! Artwork fan-out: one cached blob, many destinations in the library.
//!
//! A picture somebody else put there stays (their own cover, one the media
//! server saved). Ryokan's own is known by its content: every image it
//! writes is noted for the series (`artwork_cache::note_library_artwork`).

use std::collections::HashSet;
use std::io;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::models::{artwork_cache, log::LogCategory};
use crate::services::{artwork, logger};

/// Puts the series' cached image at each of `dests`, wherever there is no
/// file or an older image of Ryokan's own. The answer says for each whether
/// a picture is there now, whoever's it is.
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
        SourceReadFailed(io::Error),
        PerDest(String, Vec<io::Result<Placed>>),
    }

    // Only the cache's own copy, by file name (`blob_path_in_cache`):
    // the stored path comes from the database, and a restored one could
    // name any readable file to be copied into the media library.
    let Some(src) = crate::services::artwork::blob_path_in_cache(&entry.local_path) else {
        return vec![false; dests.len()];
    };
    let owned_dests: Vec<std::path::PathBuf> = dests.iter().map(|p| p.to_path_buf()).collect();
    let src_display = src.display().to_string();
    let ours: HashSet<String> = artwork_cache::library_artwork(db, series_id, image_kind)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();
    let copy_result = tokio::task::spawn_blocking(move || -> CopyOutcome {
        let bytes = match std::fs::read(&src) {
            Ok(b) => b,
            Err(e) => return CopyOutcome::SourceReadFailed(e),
        };
        // The others are hardlinks of the first dest that holds the image,
        // so it takes its space once (banner + backdrop share one).
        let mut anchor: Option<&Path> = None;
        let per_dest = owned_dests
            .iter()
            .map(|dst| {
                let placed = place_picture(dst, &bytes, anchor, &ours);
                if matches!(placed, Ok(Placed::Image)) {
                    anchor.get_or_insert(dst);
                }
                placed
            })
            .collect();
        CopyOutcome::PerDest(hex::encode(Sha256::digest(&bytes)), per_dest)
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
        Ok(CopyOutcome::PerDest(hash, per_dest)) => {
            if per_dest.iter().any(|r| matches!(r, Ok(Placed::Image)))
                && let Err(error) =
                    artwork_cache::note_library_artwork(db, series_id, image_kind, &hash).await
            {
                tracing::warn!(
                    target: "ryokan::post_processing",
                    series_id,
                    image_kind,
                    %error,
                    "could not note the copied artwork as Ryokan's own",
                );
            }
            let mut results = Vec::with_capacity(dests.len());
            for (i, r) in per_dest.into_iter().enumerate() {
                match r {
                    Ok(Placed::Image) => results.push(true),
                    Ok(Placed::Kept { a_file }) => {
                        tracing::debug!(
                            target: "ryokan::post_processing",
                            series_id,
                            dst = %dests[i].display(),
                            "left a picture that is not Ryokan's own",
                        );
                        results.push(a_file);
                    }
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

/// What [`place_picture`] left at a destination.
enum Placed {
    /// The image: written now, or there already.
    Image,
    /// Something that is not Ryokan's, left as it was. `a_file`: it can be
    /// shown (a dead link or a folder can't).
    Kept { a_file: bool },
}

/// Largest file read to see whose picture it is.
const PICTURE_CAP: u64 = 64 << 20;

/// Puts `bytes` at `dst` if nothing is there, or an image out of `ours`
/// (hashes): as a hardlink of `anchor` where that works (not across
/// filesystems, nor on FAT32 or SMB), else as a file of its own. A link is
/// somebody's own, whatever it names. Blocking.
fn place_picture(
    dst: &Path,
    bytes: &[u8],
    anchor: Option<&Path>,
    ours: &HashSet<String>,
) -> io::Result<Placed> {
    match std::fs::symlink_metadata(dst) {
        Ok(meta) if !meta.is_file() || meta.len() > PICTURE_CAP => {
            return Ok(Placed::Kept {
                a_file: dst.is_file(),
            });
        }
        Ok(_) => {
            let there = std::fs::read(dst)?;
            if there == bytes {
                return Ok(Placed::Image);
            }
            if !ours.contains(&hex::encode(Sha256::digest(&there))) {
                return Ok(Placed::Kept { a_file: true });
            }
            // `hard_link` refuses an existing name.
            if anchor.is_some() {
                std::fs::remove_file(dst)?;
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
        }
        Err(e) => return Err(e),
    }
    // Whole or not at all: half a picture would not be known as Ryokan's.
    let write = || {
        let tmp = super::temp_sibling(dst);
        let written = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, dst));
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    };
    match anchor {
        Some(anchor) => std::fs::hard_link(anchor, dst).or_else(|_| write())?,
        None => write()?,
    }
    Ok(Placed::Image)
}

/// Which of the two poster files are there: the series-root `poster.jpg`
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

/// Which of the two files filled from the AniList `bannerImage` are there.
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
        sqlx::query(
            r#"CREATE TABLE library_artwork (
                series_id INTEGER NOT NULL,
                image_kind TEXT NOT NULL,
                blob_hash TEXT NOT NULL,
                PRIMARY KEY (series_id, image_kind, blob_hash)
            )"#,
        )
        .execute(&db)
        .await
        .expect("create library_artwork");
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

    /// Copies `image` as the series' banner to both of its files.
    async fn copy_banner(db: &sqlx::SqlitePool, dir: &Path, image: &[u8]) -> Vec<bool> {
        let blob_path = test_blob_path(dir);
        std::fs::write(&blob_path, image).expect("write blob");
        let key = "series-42-banner";
        register_blob(db, key, &blob_path, "deadbeef", image.len() as i64).await;
        let (banner, backdrop) = (dir.join("banner.jpg"), dir.join("backdrop.jpg"));
        copy_artwork(db, 42, key, "banner", None, &[&banner, &backdrop]).await
    }

    /// A new image takes the place of the ones Ryokan wrote before, the one
    /// before the last included (put back from a backup of the library).
    #[tokio::test]
    async fn copy_artwork_replaces_what_it_wrote_before() {
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_overwrite");
        let read = |name: &str| std::fs::read(dir.join(name)).unwrap();
        for image in [&b"first image"[..], b"second image", b"third image"] {
            assert_eq!(copy_banner(&db, &dir, image).await, [true, true]);
            assert_eq!(read("banner.jpg"), image);
            assert_eq!(read("backdrop.jpg"), image);
        }
        std::fs::remove_file(dir.join("banner.jpg")).unwrap();
        std::fs::write(dir.join("banner.jpg"), b"first image").unwrap();
        assert_eq!(copy_banner(&db, &dir, b"fourth image").await, [true, true]);
        assert_eq!(read("banner.jpg"), b"fourth image");

        remove_test_blob(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Somebody's own picture stays and counts as there. The file beside it
    /// is still written, as a file of its own.
    #[tokio::test]
    async fn copy_artwork_keeps_a_picture_that_is_not_its_own() {
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_keep");
        let read = |name: &str| std::fs::read(dir.join(name)).unwrap();
        std::fs::write(dir.join("banner.jpg"), b"my own banner").unwrap();
        for image in [&b"first image"[..], b"second image"] {
            assert_eq!(copy_banner(&db, &dir, image).await, [true, true]);
            assert_eq!(read("banner.jpg"), b"my own banner");
            assert_eq!(read("backdrop.jpg"), image);
        }
        // Chosen after Ryokan wrote one.
        std::fs::write(dir.join("backdrop.jpg"), b"my own backdrop").unwrap();
        assert_eq!(copy_banner(&db, &dir, b"third image").await, [true, true]);
        assert_eq!(read("backdrop.jpg"), b"my own backdrop");

        remove_test_blob(&dir);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_artwork_leaves_a_link_and_the_file_it_names() {
        let db = setup_artwork_only_db().await;
        let dir = unique_test_dir("copy_link");
        let chosen = dir.join("chosen.jpg");
        std::fs::write(&chosen, b"a picture elsewhere").unwrap();
        std::os::unix::fs::symlink(&chosen, dir.join("banner.jpg")).unwrap();
        std::os::unix::fs::symlink("nowhere.jpg", dir.join("backdrop.jpg")).unwrap();
        assert_eq!(copy_banner(&db, &dir, b"image").await, [true, false]);
        assert_eq!(std::fs::read(&chosen).unwrap(), b"a picture elsewhere");
        assert!(dir.join("backdrop.jpg").is_symlink());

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
