//! Recycle-bin tests against a `TempDir`. The cross-filesystem path runs
//! through the `force_copy` seam, since CI has no second filesystem.

use super::helpers::{
    companions, is_valid_entry_id, move_path, remove_copied, verify_size, verify_tree_size,
};
use super::*;
use crate::test_support::{self, LockedFolders};
use std::fs;
use std::path::Path;

fn write(path: &Path, bytes: &[u8]) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

/// A series folder with one episode plus companions, and a sibling
/// episode whose stem extends the first (`E07`, `E070`).
fn seed_series(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let season = root.join("media").join("Show (2020)").join("Season 01");
    let video = season.join("Show - S01E07.mkv");
    write(&video, b"video-bytes-0123456789");
    write(&season.join("Show - S01E07.nfo"), b"<nfo/>");
    write(&season.join("Show - S01E07.en.srt"), b"1\n");
    write(&season.join("Show - S01E07-thumb.jpg"), b"jpg");
    write(&season.join("Show - S01E070.mkv"), b"other-episode");
    write(&season.join("Show - S01E070.nfo"), b"<nfo/>");
    write(&season.join("Show - S01E08.mkv"), b"eight");
    (season, video)
}

#[test]
fn companions_match_stem_plus_separator_only() {
    let tmp = tempfile::tempdir().unwrap();
    let (season, video) = seed_series(tmp.path());
    let found: Vec<String> = companions(&video)
        .into_iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        found,
        vec![
            "Show - S01E07-thumb.jpg".to_string(),
            "Show - S01E07.en.srt".to_string(),
            "Show - S01E07.nfo".to_string(),
        ]
    );
    // The prefix-extension sibling and its nfo must survive untouched.
    assert!(season.join("Show - S01E070.mkv").exists());
    assert!(!found.iter().any(|f| f.contains("E070")));
    assert!(!found.iter().any(|f| f.contains("E08")));

    // The same episode in a container the library doesn't list is a video
    // of its own.
    write(&season.join("Show - S01E07.m2ts"), b"disc");
    write(&season.join("Show - S01E07.iso"), b"disc");
    assert_eq!(companions(&video).len(), 3);
}

#[test]
fn entry_id_shape_is_enforced() {
    assert!(is_valid_entry_id("a4e2f1b8"));
    assert!(!is_valid_entry_id("../../etc"));
    assert!(!is_valid_entry_id("a4e2f1b"));
    assert!(!is_valid_entry_id("A4E2F1B8Z"));
    assert!(is_valid_entry_id(&super::helpers::new_entry_id()));
}

#[tokio::test]
async fn recycle_episode_same_fs_moves_video_and_companions_with_manifest() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");

    let out = recycle(
        &db,
        bin.to_str().unwrap(),
        RecycleKind::Episode,
        Some(42),
        "Show",
        &video,
    )
    .await
    .unwrap();
    let RecycleOutcome::Recycled { entry_id } = out else {
        panic!("expected Recycled, got {out:?}");
    };
    assert!(is_valid_entry_id(&entry_id));

    // Originals gone, sibling episodes untouched.
    assert!(!video.exists());
    assert!(!season.join("Show - S01E07.nfo").exists());
    assert!(!season.join("Show - S01E07.en.srt").exists());
    assert!(!season.join("Show - S01E07-thumb.jpg").exists());
    assert!(season.join("Show - S01E070.mkv").exists());
    assert!(season.join("Show - S01E08.mkv").exists());

    let entries = list_entries(bin.to_str().unwrap()).await.unwrap();
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e.entry_id, entry_id);
    assert_eq!(e.manifest.kind, RecycleKind::Episode);
    assert_eq!(e.manifest.series_id, Some(42));
    assert_eq!(e.manifest.series_title, "Show");
    assert_eq!(e.manifest.original_path, video.display().to_string());
    assert_eq!(e.manifest.files.len(), 4);
    assert_eq!(e.manifest.files.last().unwrap(), "Show - S01E07.mkv");
    assert_eq!(e.manifest.size_bytes, 22 + 6 + 2 + 3);
    for f in &e.manifest.files {
        assert!(e.dir.join(f).is_file(), "{f} missing from entry dir");
    }
    assert!(e.dir.join(MANIFEST_FILE).is_file());
    assert!(!is_unwritable());
}

#[tokio::test]
async fn recycle_series_folder_moves_whole_directory() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (_season, _video) = seed_series(tmp.path());
    let series_root = tmp.path().join("media").join("Show (2020)");
    write(&series_root.join("poster.jpg"), b"poster");
    let bin = tmp.path().join("recycle");

    let out = recycle(
        &db,
        bin.to_str().unwrap(),
        RecycleKind::SeriesFolder,
        Some(7),
        "Show",
        &series_root,
    )
    .await
    .unwrap();
    assert!(matches!(out, RecycleOutcome::Recycled { .. }));
    assert!(!series_root.exists());

    let entries = list_entries(bin.to_str().unwrap()).await.unwrap();
    assert_eq!(entries.len(), 1);
    let e = &entries[0];
    assert_eq!(e.manifest.kind, RecycleKind::SeriesFolder);
    assert_eq!(e.manifest.files, vec!["Show (2020)".to_string()]);
    let moved = e.dir.join("Show (2020)");
    assert!(moved.join("poster.jpg").is_file());
    assert!(moved.join("Season 01").join("Show - S01E07.mkv").is_file());
    assert!(moved.join("Season 01").join("Show - S01E08.mkv").is_file());
}

#[tokio::test]
async fn empty_bin_path_falls_through_to_permanent_delete() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (season, video) = seed_series(tmp.path());
    let out = recycle(&db, "", RecycleKind::Episode, None, "Show", &video)
        .await
        .unwrap();
    assert_eq!(out, RecycleOutcome::DirectDeleted);
    assert!(!video.exists());
    // Companions go with the file on the permanent path too.
    assert!(!season.join("Show - S01E07.nfo").exists());
    assert!(!season.join("Show - S01E07.en.srt").exists());
    assert!(season.join("Show - S01E070.mkv").exists());
    assert!(!is_unwritable());
}

#[tokio::test]
async fn missing_path_reports_missing_without_touching_bin() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("recycle");
    let out = recycle(
        &db,
        bin.to_str().unwrap(),
        RecycleKind::Episode,
        None,
        "Show",
        &tmp.path().join("nope.mkv"),
    )
    .await
    .unwrap();
    assert_eq!(out, RecycleOutcome::Missing);
    assert!(!bin.exists());
}

#[test]
fn size_verification_catches_short_copies() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.mkv");
    let b = tmp.path().join("b.mkv");
    write(&a, b"0123456789");
    write(&b, b"0123456789");
    assert!(verify_size(&a, &b).is_ok());
    write(&b, b"01234");
    let err = verify_size(&a, &b).unwrap_err();
    assert!(err.to_string().contains("size mismatch"), "{err}");

    let s = tmp.path().join("src");
    let d = tmp.path().join("dst");
    write(&s.join("Season 01").join("ep.mkv"), b"abcdef");
    write(&d.join("Season 01").join("ep.mkv"), b"abcdef");
    assert!(verify_tree_size(&s, &d).is_ok());
    write(&d.join("Season 01").join("ep.mkv"), b"abc");
    assert!(verify_tree_size(&s, &d).is_err());
}

#[tokio::test]
async fn unwritable_bin_refuses_delete_sets_flag_and_next_success_clears_it() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (_season, video) = seed_series(tmp.path());
    // A bin whose parent is a regular file can't be created, even by root.
    let blocker = tmp.path().join("blocker");
    write(&blocker, b"not a dir");
    let bad_bin = blocker.join("recycle");

    let err = recycle(
        &db,
        bad_bin.to_str().unwrap(),
        RecycleKind::Episode,
        None,
        "Show",
        &video,
    )
    .await
    .unwrap_err();
    assert!(err.contains("not writable"), "{err}");
    assert!(
        video.exists(),
        "a refused delete must leave the file in place"
    );
    assert!(is_unwritable(), "unwritable flag must be raised");

    let other = tmp
        .path()
        .join("media/Show (2020)/Season 01/Show - S01E08.mkv");
    let good_bin = tmp.path().join("recycle");
    let out = recycle(
        &db,
        good_bin.to_str().unwrap(),
        RecycleKind::Episode,
        None,
        "Show",
        &other,
    )
    .await
    .unwrap();
    assert!(matches!(out, RecycleOutcome::Recycled { .. }));
    assert!(!is_unwritable(), "successful recycle must clear the flag");
}

#[test]
fn forced_copy_path_leaves_no_tmp_and_moves_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("a").join("file.mkv");
    write(&src, b"payload");
    let dst = tmp.path().join("b").join("file.mkv");
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    move_path(&src, &dst, true).unwrap();
    assert!(!src.exists());
    assert_eq!(fs::read(&dst).unwrap(), b"payload");
    let leftovers: Vec<_> = fs::read_dir(dst.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, vec!["file.mkv".to_string()]);

    // Directory: recursive copy through a tmp dir, then rename.
    let sdir = tmp.path().join("series");
    write(&sdir.join("Season 01").join("ep.mkv"), b"ep");
    write(&sdir.join("poster.jpg"), b"p");
    let ddir = tmp.path().join("bin").join("series");
    fs::create_dir_all(ddir.parent().unwrap()).unwrap();
    move_path(&sdir, &ddir, true).unwrap();
    assert!(!sdir.exists());
    assert_eq!(
        fs::read(ddir.join("Season 01").join("ep.mkv")).unwrap(),
        b"ep"
    );
    assert!(!tmp.path().join("bin").join("series.ryokan-tmp").exists());
}

#[test]
fn forced_copy_failure_leaves_nothing_at_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("file.mkv");
    write(&src, b"payload");
    // Destination parent is a file: the copy fails, the source survives.
    let blocker = tmp.path().join("blocker");
    write(&blocker, b"x");
    let dst = blocker.join("file.mkv");
    assert!(move_path(&src, &dst, true).is_err());
    assert_eq!(fs::read(&src).unwrap(), b"payload");
    assert!(!dst.exists());
}

#[test]
fn recycle_blocking_force_copy_matches_rename_path() {
    let tmp = tempfile::tempdir().unwrap();
    let (season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");
    let out = recycle_blocking(
        bin.to_str().unwrap(),
        RecycleKind::Episode,
        Some(1),
        "Show",
        &video,
        None,
        true,
    );
    let Ok(Inner::Recycled { manifest, .. }) = out else {
        panic!("expected Recycled");
    };
    assert_eq!(manifest.files.len(), 4);
    assert!(!video.exists());
    assert!(!season.join("Show - S01E07.nfo").exists());
    // No stray tmp files anywhere under the bin.
    let mut stack = vec![bin.clone()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".ryokan-tmp"), "tmp leftover: {name}");
            if e.file_type().unwrap().is_dir() {
                stack.push(e.path());
            }
        }
    }
}

#[tokio::test]
async fn refuses_to_recycle_a_folder_that_contains_the_bin() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let series_root = tmp.path().join("media").join("Show");
    write(&series_root.join("ep.mkv"), b"x");
    let bin = series_root.join(".recycle");
    fs::create_dir_all(&bin).unwrap();
    let err = recycle(
        &db,
        bin.to_str().unwrap(),
        RecycleKind::SeriesFolder,
        None,
        "Show",
        &series_root,
    )
    .await
    .unwrap_err();
    assert!(err.contains("into itself"), "{err}");
    assert!(series_root.join("ep.mkv").exists());
}

#[tokio::test]
async fn restore_episode_puts_files_back_and_drops_entry() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let media_root = tmp.path().join("media");
    let (season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &video)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };
    // Simulate the season dir having been pruned after it emptied.
    fs::remove_dir_all(&season).unwrap();
    assert!(!season.exists());

    let out = restore(bin_s, &entry_id, media_root.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        out,
        RestoreOutcome::Restored {
            final_path: video.clone()
        }
    );
    assert_eq!(fs::read(&video).unwrap(), b"video-bytes-0123456789");
    assert!(season.join("Show - S01E07.nfo").is_file());
    assert!(season.join("Show - S01E07.en.srt").is_file());
    assert!(season.join("Show - S01E07-thumb.jpg").is_file());
    assert!(list_entries(bin_s).await.unwrap().is_empty());
    // Date bucket tidied away once empty.
    assert!(fs::read_dir(&bin).unwrap().next().is_none());
}

#[tokio::test]
async fn restore_conflict_and_missing_location_outcomes() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let media_root = tmp.path().join("media");
    let (_season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &video)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };

    // Something is back at the original path.
    write(&video, b"new grab");
    assert_eq!(
        restore(bin_s, &entry_id, media_root.to_str().unwrap())
            .await
            .unwrap(),
        RestoreOutcome::ConflictAtTarget
    );
    assert_eq!(fs::read(&video).unwrap(), b"new grab");
    assert_eq!(
        list_entries(bin_s).await.unwrap().len(),
        1,
        "entry must survive a refused restore"
    );

    fs::remove_dir_all(tmp.path().join("media").join("Show (2020)")).unwrap();
    assert_eq!(
        restore(bin_s, &entry_id, media_root.to_str().unwrap())
            .await
            .unwrap(),
        RestoreOutcome::OriginalLocationMissing
    );
    assert_eq!(list_entries(bin_s).await.unwrap().len(), 1);

    assert!(
        restore(bin_s, "deadbeef", media_root.to_str().unwrap())
            .await
            .is_err()
    );
    assert!(
        restore(bin_s, "../x", media_root.to_str().unwrap())
            .await
            .is_err()
    );
}

/// The entry then still holds what its manifest says, and nothing is in
/// the way of the next try.
#[tokio::test]
async fn a_restore_that_fails_part_way_puts_the_files_back_in_the_bin() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let media_root = tmp.path().join("media");
    let (season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &video)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };
    let entry = find_entry(bin_s, &entry_id).await.unwrap().unwrap();
    let (last, moved_first) = entry.manifest.files.split_last().unwrap();
    assert!(!moved_first.is_empty());
    fs::remove_file(entry.dir.join(last)).unwrap();

    let err = restore(bin_s, &entry_id, media_root.to_str().unwrap())
        .await
        .unwrap_err();

    assert!(err.contains("restore move"), "{err}");
    for file in moved_first {
        assert!(entry.dir.join(file).is_file(), "{file} left the bin");
        assert!(!season.join(file).exists(), "{file} is in the library");
    }
}

#[tokio::test]
async fn restore_series_folder_round_trips() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let media_root = tmp.path().join("media");
    let (_season, video) = seed_series(tmp.path());
    let series_root = tmp.path().join("media").join("Show (2020)");
    // The series NFO and Plex's dot-file go and come back with the folder.
    write(&series_root.join("tvshow.nfo"), b"<tvshow/>");
    write(&series_root.join(".plexmatch"), b"tmdbid: 1\n");
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } = recycle(
        &db,
        bin_s,
        RecycleKind::SeriesFolder,
        Some(1),
        "Show",
        &series_root,
    )
    .await
    .unwrap() else {
        panic!("expected Recycled");
    };
    assert!(!series_root.exists());

    let out = restore(bin_s, &entry_id, media_root.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        out,
        RestoreOutcome::Restored {
            final_path: series_root.clone()
        }
    );
    assert_eq!(fs::read(&video).unwrap(), b"video-bytes-0123456789");
    assert_eq!(
        fs::read(series_root.join("tvshow.nfo")).unwrap(),
        b"<tvshow/>"
    );
    assert_eq!(
        fs::read(series_root.join(".plexmatch")).unwrap(),
        b"tmdbid: 1\n"
    );

    // Folder present again: a second entry for the same folder refuses.
    let RecycleOutcome::Recycled { entry_id } = recycle(
        &db,
        bin_s,
        RecycleKind::SeriesFolder,
        Some(1),
        "Show",
        &series_root,
    )
    .await
    .unwrap() else {
        panic!("expected Recycled");
    };
    write(&series_root.join("tvshow.nfo"), b"<new/>");
    assert_eq!(
        restore(bin_s, &entry_id, media_root.to_str().unwrap())
            .await
            .unwrap(),
        RestoreOutcome::ConflictAtTarget
    );
}

fn seed_entry(bin: &Path, date: &str, id: &str, bytes: u64) {
    let dir = bin.join(date).join(id);
    fs::create_dir_all(&dir).unwrap();
    let m = RecycleManifest {
        kind: RecycleKind::Episode,
        series_id: None,
        series_title: "X".into(),
        original_path: "/nowhere/x.mkv".into(),
        recycled_at: 0,
        size_bytes: bytes,
        files: vec!["x.mkv".into()],
        links: vec![],
        release: None,
    };
    fs::write(dir.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
    fs::write(dir.join("x.mkv"), vec![0u8; bytes as usize]).unwrap();
}

#[test]
fn purge_respects_age_and_ignores_non_date_dirs() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path();
    let today = time::macros::date!(2026 - 08 - 28);
    seed_entry(bin, "2026-01-01", "aaaaaaaa", 10);
    seed_entry(bin, "2026-01-01", "bbbbbbbb", 5);
    seed_entry(bin, "2026-07-29", "cccccccc", 7); // exactly 30 days: kept
    seed_entry(bin, "2026-07-28", "dddddddd", 1); // 31 days: purged
    seed_entry(bin, "2026-08-28", "eeeeeeee", 3);
    fs::create_dir_all(bin.join("not-a-date").join("stuff")).unwrap();
    fs::write(bin.join("stray.txt"), b"x").unwrap();

    let report = purge_blocking(bin, today, Some(30)).unwrap();
    assert_eq!(
        report,
        PurgeReport {
            entries: 3,
            bytes: 16,
            date_dirs: 2,
            left: None
        }
    );
    assert!(!bin.join("2026-01-01").exists());
    assert!(!bin.join("2026-07-28").exists());
    assert!(bin.join("2026-07-29").exists());
    assert!(bin.join("2026-08-28").exists());
    assert!(bin.join("not-a-date").exists());
    assert!(bin.join("stray.txt").exists());

    // age = None empties everything date-shaped.
    let report = purge_blocking(bin, today, None).unwrap();
    assert_eq!(report.entries, 2);
    assert_eq!(report.date_dirs, 2);
    assert!(bin.join("not-a-date").exists());
}

#[tokio::test]
async fn purge_old_with_zero_age_is_a_no_op_and_delete_entry_frees_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path();
    let bin_s = bin.to_str().unwrap();
    seed_entry(bin, "2000-01-01", "aaaaaaaa", 10);
    seed_entry(bin, "2000-01-01", "bbbbbbbb", 4);
    assert_eq!(purge_old(bin_s, 0).await.unwrap(), PurgeReport::default());
    assert!(bin.join("2000-01-01").exists());

    assert_eq!(summary(bin_s).await.unwrap(), (2, 14));
    assert_eq!(delete_entry(bin_s, "aaaaaaaa").await.unwrap().bytes, 10);
    assert!(!bin.join("2000-01-01").join("aaaaaaaa").exists());
    assert!(bin.join("2000-01-01").join("bbbbbbbb").exists());
    assert_eq!(delete_entry(bin_s, "bbbbbbbb").await.unwrap().bytes, 4);
    assert!(!bin.join("2000-01-01").exists(), "empty date bucket tidied");
    assert!(delete_entry(bin_s, "aaaaaaaa").await.is_err());

    seed_entry(bin, "2000-01-01", "cccccccc", 1);
    let report = empty(bin_s).await.unwrap();
    assert_eq!(report.entries, 1);
    assert_eq!(summary(bin_s).await.unwrap(), (0, 0));
}

#[tokio::test]
async fn list_entries_orders_newest_first_and_skips_broken_manifests() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path();
    let bin_s = bin.to_str().unwrap();
    seed_entry(bin, "2026-01-01", "aaaaaaaa", 1);
    seed_entry(bin, "2026-02-01", "bbbbbbbb", 1);
    // Ordering is by recycled_at, not by name.
    let dir = bin.join("2026-02-01").join("bbbbbbbb");
    let mut m: RecycleManifest =
        serde_json::from_slice(&fs::read(dir.join(MANIFEST_FILE)).unwrap()).unwrap();
    m.recycled_at = 100;
    fs::write(dir.join(MANIFEST_FILE), serde_json::to_vec(&m).unwrap()).unwrap();
    let broken = bin.join("2026-03-01").join("cccccccc");
    fs::create_dir_all(&broken).unwrap();
    fs::write(broken.join(MANIFEST_FILE), b"{not json").unwrap();

    let entries = list_entries(bin_s).await.unwrap();
    let ids: Vec<&str> = entries.iter().map(|e| e.entry_id.as_str()).collect();
    assert_eq!(ids, vec!["bbbbbbbb", "aaaaaaaa"]);
    assert_eq!(entries[0].date, "2026-02-01");
    assert!(find_entry(bin_s, "aaaaaaaa").await.unwrap().is_some());
    assert!(find_entry(bin_s, "cccccccc").await.unwrap().is_none());
    assert!(list_entries("").await.unwrap().is_empty());
    assert!(
        list_entries(bin.join("absent").to_str().unwrap())
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn probe_writable_reports_both_ways() {
    let tmp = tempfile::tempdir().unwrap();
    let good = tmp.path().join("bin");
    assert!(probe_writable(good.to_str().unwrap(), "").await.is_ok());
    assert!(good.is_dir());
    assert!(!good.join(".ryokan-write-probe").exists());
    let blocker = tmp.path().join("blocker");
    fs::write(&blocker, b"x").unwrap();
    assert!(
        probe_writable(blocker.join("bin").to_str().unwrap(), "")
            .await
            .is_err()
    );
    assert!(probe_writable("", "").await.is_err());
}

#[tokio::test]
async fn restore_refuses_paths_outside_the_media_root() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (_season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &video)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };
    // A different media root: the manifest path is not under it.
    let other_root = tmp.path().join("elsewhere");
    assert_eq!(
        restore(bin_s, &entry_id, other_root.to_str().unwrap())
            .await
            .unwrap(),
        RestoreOutcome::OutsideMediaRoot
    );
    // An empty media root can't vouch for anything.
    assert_eq!(
        restore(bin_s, &entry_id, "").await.unwrap(),
        RestoreOutcome::OutsideMediaRoot
    );
    assert_eq!(list_entries(bin_s).await.unwrap().len(), 1);
    // The real root restores.
    let media_root = tmp.path().join("media");
    assert!(matches!(
        restore(bin_s, &entry_id, media_root.to_str().unwrap())
            .await
            .unwrap(),
        RestoreOutcome::Restored { .. }
    ));
    assert!(video.is_file());
}

#[tokio::test]
async fn restore_refuses_a_manifest_naming_files_outside_the_entry() {
    // A planted `files` entry must not move anything into the library.
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (_season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &video)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };
    let outside = tmp.path().join("outside.txt");
    std::fs::write(&outside, b"not the bin's").unwrap();
    let entry = find_entry(bin_s, &entry_id).await.unwrap().unwrap();
    let manifest_path = entry.dir.join("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    for bad in ["../../../outside.txt", "/etc/hostname"] {
        manifest["files"] = serde_json::json!([bad]);
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let media_root = tmp.path().join("media");
        let err = restore(bin_s, &entry_id, media_root.to_str().unwrap())
            .await
            .unwrap_err();
        assert!(err.contains("not a file name"), "{bad}: {err}");
    }
    assert!(outside.is_file(), "nothing was moved");
}

#[cfg(unix)]
#[tokio::test]
async fn restore_refuses_a_link_planted_in_the_entry() {
    // A cross-filesystem restore's `fs::copy` follows a link, so a recycled
    // file swapped for a link to the key would copy the key into the library.
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (_season, video) = seed_series(tmp.path());
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &video)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };
    let secret = tmp.path().join(".ryokan-key");
    std::fs::write(&secret, b"not for the library").unwrap();
    let entry = find_entry(bin_s, &entry_id).await.unwrap().unwrap();
    let recycled = entry.dir.join(video.file_name().unwrap());
    std::fs::remove_file(&recycled).unwrap();
    std::os::unix::fs::symlink(&secret, &recycled).unwrap();

    let media_root = tmp.path().join("media");
    let err = restore(bin_s, &entry_id, media_root.to_str().unwrap())
        .await
        .unwrap_err();
    assert!(err.contains("symbolic link"), "{err}");
    assert!(!video.exists(), "nothing was put back");
    assert!(
        std::fs::symlink_metadata(&recycled)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the entry is left as it was"
    );
    assert!(secret.is_file());
}

#[cfg(unix)]
#[tokio::test]
async fn restore_works_when_the_media_root_is_reached_through_a_link() {
    // The manifest names the resolved folder while the configured media
    // root is the link: compared as text, every entry was outside the root.
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (_season, video) = seed_series(tmp.path());
    let linked_root = tmp.path().join("medialink");
    std::os::unix::fs::symlink(tmp.path().join("media"), &linked_root).unwrap();
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let resolved = fs::canonicalize(&video).unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &resolved)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };

    let out = restore(bin_s, &entry_id, linked_root.to_str().unwrap())
        .await
        .unwrap();

    assert_eq!(
        out,
        RestoreOutcome::Restored {
            final_path: resolved.clone()
        }
    );
    assert!(resolved.is_file());
}

#[test]
fn another_video_is_never_a_companion() {
    // Under plain names, episode 6 must not take the `06.5` recap, nor
    // `S01E05` the `S01E05-E06` file.
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for name in [
        "DEATH NOTE - 06.mkv",
        "DEATH NOTE - 06.5.mkv",
        "DEATH NOTE - 06-E07.mp4",
        "DEATH NOTE - 06.strm",
        "DEATH NOTE - 06.en.ass",
        "DEATH NOTE - 06-thumb.jpg",
    ] {
        write(&dir.join(name), b"x");
    }
    let found: Vec<String> = companions(&dir.join("DEATH NOTE - 06.mkv"))
        .into_iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        found,
        vec![
            "DEATH NOTE - 06-thumb.jpg".to_string(),
            "DEATH NOTE - 06.en.ass".to_string(),
        ]
    );
}

#[tokio::test]
async fn restore_never_recreates_a_series_folder_that_is_gone() {
    // An episode directly in its series folder: the pruned-season
    // allowance must not find the media root one level up and recreate the
    // removed series' folder.
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let media_root = tmp.path().join("media");
    let series = media_root.join("Show (2020)");
    let video = series.join("Show - 07.mkv");
    write(&video, b"video");
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &video)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };
    fs::remove_dir_all(&series).unwrap();

    let out = restore(bin_s, &entry_id, media_root.to_str().unwrap())
        .await
        .unwrap();

    assert_eq!(out, RestoreOutcome::OriginalLocationMissing);
    assert!(!series.exists());
}

/// A library whose episode is a relative link to a file outside it, with a
/// linked subtitle and a linked folder beside it. Returns the media root,
/// the link and its target.
#[cfg(unix)]
fn seed_linked_episode(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::symlink;
    let media = root.join("media");
    let season = media.join("Show (2020)").join("Season 01");
    let target = root.join("seeding").join("ep7.mkv");
    write(&target, b"the seeding copy");
    write(&root.join("seeding").join("ep7.ass"), b"subs");
    fs::create_dir_all(&season).unwrap();
    let link = season.join("Show - S01E07.mkv");
    symlink("../../../seeding/ep7.mkv", &link).unwrap();
    symlink("../../../seeding/ep7.ass", season.join("Show - S01E07.ass")).unwrap();
    symlink("../../../seeding", season.join("Show - S01E07-more")).unwrap();
    (media, link, target)
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_episode_is_recycled_and_restored_as_the_link() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (media, link, target) = seed_linked_episode(tmp.path());
    let subtitle = link.with_extension("ass");
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();

    let RecycleOutcome::Recycled { entry_id } =
        recycle(&db, bin_s, RecycleKind::Episode, Some(1), "Show", &link)
            .await
            .unwrap()
    else {
        panic!("expected Recycled");
    };

    assert!(!link.is_symlink() && !subtitle.is_symlink());
    assert!(
        link.with_file_name("Show - S01E07-more").is_symlink(),
        "a linked folder is no sidecar"
    );
    assert_eq!(fs::read(&target).unwrap(), b"the seeding copy");
    let entry = find_entry(bin_s, &entry_id).await.unwrap().unwrap();
    assert_eq!(
        entry.manifest.links,
        ["Show - S01E07.ass", "Show - S01E07.mkv"]
    );
    assert_eq!(entry.manifest.size_bytes, 0, "a link frees nothing");

    let out = restore(bin_s, &entry_id, media.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(
        out,
        RestoreOutcome::Restored {
            final_path: link.clone()
        }
    );
    assert_eq!(
        fs::read_link(&link).unwrap(),
        Path::new("../../../seeding/ep7.mkv")
    );
    assert_eq!(fs::read(&link).unwrap(), b"the seeding copy");
    assert!(subtitle.is_symlink());
}

#[cfg(unix)]
#[test]
fn a_link_crosses_filesystems_as_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let (_media, link, target) = seed_linked_episode(tmp.path());
    let bin = tmp.path().join("recycle");

    let Ok(Inner::Recycled {
        entry_id, manifest, ..
    }) = recycle_blocking(
        bin.to_str().unwrap(),
        RecycleKind::Episode,
        None,
        "Show",
        &link,
        None,
        true,
    )
    else {
        panic!("expected Recycled");
    };

    let date = datetime::format_date(datetime::today());
    let stored = bin.join(date).join(entry_id).join("Show - S01E07.mkv");
    assert_eq!(
        fs::read_link(stored).unwrap(),
        Path::new("../../../seeding/ep7.mkv"),
        "the target is neither copied nor rewritten"
    );
    assert_eq!(manifest.links.len(), 2);
    assert!(!link.is_symlink());
    assert_eq!(fs::read(&target).unwrap(), b"the seeding copy");
}

#[cfg(unix)]
#[tokio::test]
async fn without_a_bin_only_the_link_is_deleted() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (_media, link, target) = seed_linked_episode(tmp.path());

    let out = recycle(&db, "", RecycleKind::Episode, Some(1), "Show", &link)
        .await
        .unwrap();
    assert_eq!(out, RecycleOutcome::DirectDeleted);
    assert!(!link.is_symlink());
    assert_eq!(fs::read(&target).unwrap(), b"the seeding copy");

    // A dead link (the mount it leads to is down) goes the same way.
    std::os::unix::fs::symlink("/nowhere/ep7.mkv", &link).unwrap();
    let out = recycle(&db, "", RecycleKind::Episode, Some(1), "Show", &link)
        .await
        .unwrap();
    assert_eq!(out, RecycleOutcome::DirectDeleted);
    assert!(!link.is_symlink());

    // A link to a folder is no episode file.
    std::os::unix::fs::symlink(target.parent().unwrap(), &link).unwrap();
    let err = recycle(&db, "", RecycleKind::Episode, Some(1), "Show", &link)
        .await
        .unwrap_err();
    assert!(err.contains("not a regular file"), "{err}");
    assert!(link.is_symlink());
}

#[tokio::test]
async fn a_set_of_episode_files_is_retired_whole_or_not_at_all() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (season, seven) = seed_series(tmp.path());
    let eight = season.join("Show - S01E08.mkv");
    let refused = season.join("Show - S01E09.mkv");
    fs::create_dir(&refused).unwrap();
    let names = || {
        let mut names: Vec<_> = fs::read_dir(&season)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = names();
    let bin = tmp.path().join("recycle");

    for bin in ["", bin.to_str().unwrap()] {
        let set = [seven.clone(), eight.clone(), refused.clone()];
        let err = recycle_episode_files(&db, bin, Some(1), "Show", &set)
            .await
            .unwrap_err();
        assert!(err.contains("S01E09.mkv is not a regular file"), "{err}");
        assert_eq!(names(), before, "bin {bin:?}");
        assert_eq!(fs::read(&seven).unwrap(), b"video-bytes-0123456789");
        assert!(list_entries(bin).await.unwrap().is_empty());
    }

    // One that is gone already is no obstacle.
    let set = [seven.clone(), season.join("Show - S01E10.mkv"), eight];
    recycle_episode_files(&db, "", Some(1), "Show", &set)
        .await
        .unwrap();
    assert_eq!(
        names(),
        [
            "Show - S01E070.mkv",
            "Show - S01E070.nfo",
            "Show - S01E09.mkv"
        ]
    );
}

const ITEM_EPISODES: [&str; 3] = [
    "[SubsPlease] Toaru Anbu no Item - 01 (1080p) [80C4B32D].mkv",
    "[SubsPlease] Toaru Anbu no Item - 02 (1080p) [1E91703F].mkv",
    "[SubsPlease] Toaru Anbu no Item - 03 (1080p) [60F29250].mkv",
];

/// A season with a trickplay folder beside its first episode, made before
/// the later episodes came. Returns the series folder, the season folder
/// and the folder that holds the images.
fn seed_trickplay(media: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let series = media.join("A Certain Dark Item");
    let season = series.join("Season 01");
    let images = season
        .join(ITEM_EPISODES[0].replace(".mkv", ".trickplay"))
        .join("320 - 10x10");
    write(&series.join("tvshow.nfo"), b"<tvshow/>");
    write(&season.join(ITEM_EPISODES[0]), b"episode 1");
    write(&images.join("0.jpg"), b"jpg");
    write(&images.join("1.jpg"), b"jpg");
    write(&season.join(ITEM_EPISODES[1]), b"episode 2");
    write(&season.join(ITEM_EPISODES[2]), b"episode 3");
    (series, season, images)
}

#[tokio::test]
async fn a_folder_that_only_goes_in_part_keeps_its_copy_in_the_bin() {
    let tmp = tempfile::tempdir().unwrap();
    let media = tmp.path().join("media");
    let (series, season, images) = seed_trickplay(&media);
    let Some(_locked) = LockedFolders::new(&[&images]) else {
        return;
    };
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();

    let out = recycle_blocking(
        bin_s,
        RecycleKind::SeriesFolder,
        Some(1),
        "A Certain Dark Item",
        &series,
        None,
        true,
    );

    let entries = list_entries(bin_s).await.unwrap();
    assert_eq!(entries.len(), 1, "the entry is on the Recycle Bin page");
    let copy = entries[0].dir.join("A Certain Dark Item");
    for name in ITEM_EPISODES {
        assert!(copy.join("Season 01").join(name).is_file(), "{name}");
        assert!(
            !season.join(name).exists(),
            "{name}: one folder that stays must not keep the rest"
        );
    }
    assert!(copy.join("tvshow.nfo").is_file());
    assert!(images.join("0.jpg").is_file());

    let Ok(Inner::Recycled { left, .. }) = out else {
        panic!("expected Recycled");
    };
    let left = left.expect("the outcome says what stayed");
    assert!(left.contains(images.to_str().unwrap()), "{left}");
    assert!(left.contains("Permission denied"), "{left}");
    assert!(left.ends_with(", and 1 more"), "{left}");

    // What stayed is in the way of a restore, which touches neither side.
    assert_eq!(
        restore(bin_s, &entries[0].entry_id, media.to_str().unwrap())
            .await
            .unwrap(),
        RestoreOutcome::ConflictAtTarget
    );
    assert!(copy.join("Season 01").join(ITEM_EPISODES[2]).is_file());
    assert!(images.join("0.jpg").is_file());
}

#[test]
fn a_folder_nothing_can_be_removed_from_stays_whole_and_leaves_no_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let (series, season, images) = seed_trickplay(&tmp.path().join("media"));
    let trickplay = images.parent().unwrap();
    let Some(_locked) = LockedFolders::new(&[&images, trickplay, &season, &series]) else {
        return;
    };
    let bin = tmp.path().join("recycle");

    let out = recycle_blocking(
        bin.to_str().unwrap(),
        RecycleKind::SeriesFolder,
        Some(1),
        "A Certain Dark Item",
        &series,
        None,
        true,
    );

    let Err(InnerErr::Io(error)) = out else {
        panic!("expected the recycle to be refused");
    };
    assert!(error.contains("Permission denied"), "{error}");
    for name in ITEM_EPISODES {
        assert!(season.join(name).is_file(), "{name}");
    }
    assert!(
        fs::read_dir(&bin).unwrap().next().is_none(),
        "no second copy stays in the bin"
    );
}

#[test]
fn an_episode_that_cannot_be_removed_keeps_its_companions() {
    let tmp = tempfile::tempdir().unwrap();
    let (season, video) = seed_series(tmp.path());
    let Some(_locked) = LockedFolders::new(&[&season]) else {
        return;
    };
    let bin = tmp.path().join("recycle");

    let out = recycle_blocking(
        bin.to_str().unwrap(),
        RecycleKind::Episode,
        Some(1),
        "Show",
        &video,
        None,
        true,
    );

    assert!(matches!(out, Err(InnerErr::Io(_))));
    assert!(video.is_file());
    assert!(season.join("Show - S01E07.nfo").is_file());
    assert!(season.join("Show - S01E07.en.srt").is_file());
    assert!(fs::read_dir(&bin).unwrap().next().is_none());
}

/// What fails here is the copy, on a bin on another disk: the companions
/// are in the bin by then.
#[test]
fn an_episode_that_cannot_be_copied_leaves_nothing_in_the_bin() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (season, video) = seed_series(tmp.path());
    fs::set_permissions(&video, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&video).is_ok() {
        return; // root reads it all the same
    }
    let bin = tmp.path().join("recycle");

    let out = recycle_blocking(
        bin.to_str().unwrap(),
        RecycleKind::Episode,
        Some(1),
        "Show",
        &video,
        None,
        true,
    );

    assert!(matches!(out, Err(InnerErr::Io(_))));
    assert!(video.is_file());
    assert!(season.join("Show - S01E07.nfo").is_file());
    assert!(fs::read_dir(&bin).unwrap().next().is_none());
}

/// An entry with no manifest is one the page can't list or restore. The
/// folder's name is the manifest's own temp name, so writing it fails.
#[tokio::test]
async fn a_folder_the_bin_cannot_record_goes_back() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let series = tmp.path().join("media").join("manifest.json.tmp");
    let video = series.join("Season 01").join("Show - S01E07.mkv");
    write(&video, b"video-bytes-0123456789");
    let bin = tmp.path().join("recycle");

    let out = recycle(
        &db,
        bin.to_str().unwrap(),
        RecycleKind::SeriesFolder,
        Some(1),
        "Show",
        &series,
    )
    .await;

    let error = out.unwrap_err();
    assert!(error.contains("write manifest failed"), "{error}");
    assert_eq!(fs::read(&video).unwrap(), b"video-bytes-0123456789");
    assert!(fs::read_dir(&bin).unwrap().next().is_none());
}

#[test]
fn a_file_written_after_the_copy_is_not_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("Show");
    let copy = tmp.path().join("bin").join("Show");
    for root in [&src, &copy] {
        write(&root.join("Season 01").join("ep1.mkv"), b"one");
        write(&root.join("Season 01").join("ep2.mkv"), b"two");
    }
    let new = src.join("Season 01").join("ep3.mkv");
    write(&new, b"three");
    let grown = src.join("Season 01").join("ep2.mkv");
    write(&grown, b"two, and more of it");

    let left = remove_copied(&src, &copy).unwrap().expect("two files stay");

    assert!(left.contains("changed after it was copied"), "{left}");
    assert!(left.ends_with(", and 1 more"), "{left}");
    assert!(new.is_file() && grown.is_file());
    assert!(!src.join("Season 01").join("ep1.mkv").exists());
}

#[tokio::test]
async fn a_permanent_delete_that_stops_half_way_says_so() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let (series, season, images) = seed_trickplay(&tmp.path().join("media"));
    let trickplay = images.parent().unwrap().to_path_buf();
    // The images can go and their folder can't, so something is always
    // gone by the time the delete stops, whatever order it reads in.
    let Some(_locked) = LockedFolders::new(&[&trickplay]) else {
        return;
    };
    let delete = || recycle(&db, "", RecycleKind::SeriesFolder, None, "Item", &series);

    let out = delete().await.unwrap();

    let RecycleOutcome::DeletedPartly { left } = out else {
        panic!("expected DeletedPartly, got {out:?}");
    };
    assert!(left.contains("Permission denied"), "{left}");
    assert!(!images.join("0.jpg").exists());
    assert!(trickplay.is_dir());

    for name in ITEM_EPISODES {
        let _ = fs::remove_file(season.join(name));
    }
    let _ = fs::remove_file(series.join("tvshow.nfo"));
    assert!(
        delete().await.is_err(),
        "nothing more could go, so nothing did"
    );
}

/// One folder that refuses to go keeps nothing else. `fs::remove_dir_all`
/// stops there, with the episodes it had not come to yet still on disk.
#[tokio::test]
async fn a_permanent_delete_goes_on_past_a_folder_it_cannot_empty() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let series = tmp.path().join("media").join("A Certain Dark Item");
    let mut episodes = Vec::new();
    let mut tiles = Vec::new();
    for season in ["Season 01", "Season 02"] {
        for name in ITEM_EPISODES {
            let episode = series.join(season).join(name);
            write(&episode, b"episode");
            tiles.push(episode.with_extension("trickplay"));
            write(&tiles.last().unwrap().join("0.jpg"), b"jpg");
            episodes.push(episode);
        }
    }
    let tiles: Vec<&Path> = tiles.iter().map(PathBuf::as_path).collect();
    let Some(_locked) = LockedFolders::new(&tiles) else {
        return;
    };

    let out = recycle(&db, "", RecycleKind::SeriesFolder, None, "Item", &series)
        .await
        .unwrap();

    for episode in &episodes {
        assert!(!episode.exists(), "{}", episode.display());
    }
    let RecycleOutcome::DeletedPartly { left } = out else {
        panic!("expected DeletedPartly, got {out:?}");
    };
    assert!(left.contains("Permission denied"), "{left}");
    assert!(left.ends_with(", and 5 more"), "{left}");
}

/// A recycled series folder with a folder in it that another user made.
/// Returns the folder that can't be emptied.
fn seed_stuck_entry(bin: &Path, date: &str, id: &str) -> PathBuf {
    seed_entry(bin, date, id, 1000);
    let tiles = bin
        .join(date)
        .join(id)
        .join("Show")
        .join("Show - S01E01.trickplay");
    write(&tiles.join("0.jpg"), b"tile");
    tiles
}

#[tokio::test]
async fn an_entry_that_cannot_be_deleted_does_not_stop_the_purge() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path();
    let bin_s = bin.to_str().unwrap();
    let today = time::macros::date!(2026 - 12 - 21);
    let dates = [
        ("2026-11-01", "aaaaaaaa"),
        ("2026-11-02", "bbbbbbbb"),
        ("2026-11-03", "cccccccc"),
        ("2026-11-04", "dddddddd"),
        ("2026-11-05", "eeeeeeee"),
    ];
    for (date, id) in dates {
        seed_entry(bin, date, id, 1000);
    }
    seed_entry(bin, "2026-11-03", "ffffffff", 1000);
    let tiles = seed_stuck_entry(bin, "2026-11-03", "cccccccc");
    let Some(_locked) = LockedFolders::new(&[&tiles]) else {
        return;
    };

    let report = purge_blocking(bin, today, Some(7)).unwrap();

    let mut left: Vec<String> = fs::read_dir(bin)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left, ["2026-11-03"]);
    assert!(!bin.join("2026-11-03/ffffffff").exists());
    assert!(!bin.join("2026-11-03/cccccccc/x.mkv").exists());
    assert_eq!(report.entries, 6);
    assert_eq!(report.date_dirs, 4);
    let stayed = report.left.expect("the report says what stayed");
    assert!(stayed.contains("S01E01.trickplay/0.jpg"), "{stayed}");
    // What is left can't be restored, so the page doesn't offer it.
    assert!(list_entries(bin_s).await.unwrap().is_empty());

    // The next hour finds only that, frees nothing and says so again.
    let again = purge_blocking(bin, today, Some(7)).unwrap();
    assert_eq!((again.entries, again.bytes, again.date_dirs), (0, 0, 0));
    assert_eq!(again.left, Some(stayed));
}

#[tokio::test]
async fn an_entry_nothing_can_be_deleted_from_stays_listed_and_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path();
    let bin_s = bin.to_str().unwrap();
    let tiles = seed_stuck_entry(bin, "2026-11-03", "cccccccc");
    let entry = bin.join("2026-11-03/cccccccc");
    fs::remove_file(entry.join("x.mkv")).unwrap();
    let Some(_locked) = LockedFolders::new(&[&tiles]) else {
        return;
    };

    let refused = delete_entry(bin_s, "cccccccc").await.unwrap_err();
    assert!(refused.contains("S01E01.trickplay/0.jpg"), "{refused}");
    assert!(empty(bin_s).await.unwrap().left.is_some());
    assert_eq!(list_entries(bin_s).await.unwrap().len(), 1);
    assert!(tiles.join("0.jpg").is_file());

    // Beside a file that can go, "Delete now" deletes what it can.
    write(&entry.join("x.mkv"), b"video");
    let report = delete_entry(bin_s, "cccccccc").await.unwrap();
    assert_eq!(report.entries, 1);
    assert!(report.left.is_some());
    assert!(!entry.join("x.mkv").exists());
    assert!(list_entries(bin_s).await.unwrap().is_empty());
}

/// What a series folder that only went in part leaves behind once its last
/// files are gone too.
#[tokio::test]
async fn empty_folders_are_not_in_the_way_of_a_restore() {
    let db = test_support::in_memory_pool().await;
    let tmp = tempfile::tempdir().unwrap();
    let media = tmp.path().join("media");
    let (series, season, images) = seed_trickplay(&media);
    let bin = tmp.path().join("recycle");
    let bin_s = bin.to_str().unwrap();
    let out = recycle(
        &db,
        bin_s,
        RecycleKind::SeriesFolder,
        Some(1),
        "Item",
        &series,
    )
    .await
    .unwrap();
    let RecycleOutcome::Recycled { entry_id } = out else {
        panic!("expected Recycled, got {out:?}");
    };
    fs::create_dir_all(&images).unwrap();
    let in_the_way = images.join("0.jpg");
    write(&in_the_way, b"still here");
    let restore = || restore(bin_s, &entry_id, media.to_str().unwrap());

    assert_eq!(restore().await.unwrap(), RestoreOutcome::ConflictAtTarget);
    assert_eq!(fs::read(&in_the_way).unwrap(), b"still here");

    fs::remove_file(&in_the_way).unwrap();
    assert!(matches!(
        restore().await.unwrap(),
        RestoreOutcome::Restored { .. }
    ));
    for name in ITEM_EPISODES {
        assert!(season.join(name).is_file(), "{name}");
    }
    assert_eq!(fs::read(&in_the_way).unwrap(), b"jpg");
}

/// A season's episodes and the rest of its folder are entries of their own,
/// and either can be put back first.
#[tokio::test]
async fn the_rest_of_a_season_folder_goes_back_before_or_after_its_episodes() {
    let db = test_support::in_memory_pool().await;
    for episode_first in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let media = tmp.path().join("media");
        let (_, season, images) = seed_trickplay(&media);
        for name in &ITEM_EPISODES[1..] {
            fs::remove_file(season.join(name)).unwrap();
        }
        write(&season.join("season.nfo"), b"<season/>");
        let bin = tmp.path().join("recycle");
        let bin_s = bin.to_str().unwrap();
        let episode = season.join(ITEM_EPISODES[0]);
        let mut entries = Vec::new();
        for (kind, path) in [
            (RecycleKind::Episode, &episode),
            (RecycleKind::SeasonFolder, &season),
        ] {
            let out = recycle(&db, bin_s, kind, Some(1), "Item", path)
                .await
                .unwrap();
            let RecycleOutcome::Recycled { entry_id } = out else {
                panic!("expected Recycled, got {out:?}");
            };
            entries.push(entry_id);
        }
        assert!(!season.exists());
        if !episode_first {
            entries.reverse();
        }

        for entry in &entries {
            let out = restore(bin_s, entry, media.to_str().unwrap())
                .await
                .unwrap();
            assert!(
                matches!(out, RestoreOutcome::Restored { .. }),
                "episode_first={episode_first}: {out:?}"
            );
        }
        assert!(episode.is_file());
        assert!(season.join("season.nfo").is_file());
        assert!(images.join("1.jpg").is_file());
        assert!(list_entries(bin_s).await.unwrap().is_empty());
        assert!(fs::read_dir(&bin).unwrap().next().is_none());
    }
}

/// Run the test `name` again in a mount namespace of its own, with `dirs`
/// made below a folder and `mounts` run on it (`$1`). The inner run finds
/// that folder in [`NAMESPACE_ROOT`]. Passes without checking where the
/// machine gives no namespace.
#[cfg(target_os = "linux")]
fn rerun_with_mounts(name: &str, dirs: &[&str], mounts: &str) {
    let tmp = tempfile::tempdir().unwrap();
    for dir in dirs {
        fs::create_dir_all(tmp.path().join(dir)).unwrap();
    }
    let script = format!("{{ {mounts}; }} || exit 77; exec \"$2\" --exact \"$3\"");
    let Ok(out) = std::process::Command::new("unshare")
        .args([
            "--user",
            "--map-root-user",
            "--mount",
            "sh",
            "-c",
            script.as_str(),
            "sh",
        ])
        .arg(tmp.path())
        .arg(std::env::current_exe().unwrap())
        .arg(format!("services::recycle::tests::{name}"))
        .env(NAMESPACE_ROOT, tmp.path())
        .output()
    else {
        return;
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    // libtest exits 101 for a failed test. Anything else is no namespace.
    assert_ne!(out.status.code(), Some(101), "{stdout}");
    if out.status.success() {
        assert!(stdout.contains("1 passed"), "{stdout}");
    } else {
        eprintln!("skipped: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// The Settings placeholder puts the bin inside the media root
/// (`/media/anime/.recycle`). With the library share not mounted the root
/// is missing, which an import reads as "wait". A probe must not make it
/// again on the local disk.
#[tokio::test]
async fn a_probe_makes_no_bin_while_the_media_root_is_missing() {
    let tmp = tempfile::tempdir().unwrap();
    let share = tmp.path().join("nas");
    let media_root = share.join("anime");
    let root = media_root.to_str().unwrap();
    let inside = media_root.join(".recycle");
    let beside = share.join("recycle");
    for bin in [&inside, &beside] {
        let err = probe_writable(bin.to_str().unwrap(), root)
            .await
            .unwrap_err();
        assert!(err.contains("media root"), "{err}");
        invalidate_probe_cache();
        assert!(check_unwritable(bin.to_str().unwrap(), root).await);
        assert!(
            !share.exists(),
            "{} made {}",
            bin.display(),
            share.display()
        );
    }

    // The share is back: the first probe makes the bin.
    fs::create_dir_all(&media_root).unwrap();
    for bin in [&inside, &beside] {
        assert_eq!(probe_writable(bin.to_str().unwrap(), root).await, Ok(()));
        assert!(bin.is_dir());
    }
    // A bin on another disk works without the media root.
    fs::remove_dir_all(&media_root).unwrap();
    assert_eq!(probe_writable(beside.to_str().unwrap(), root).await, Ok(()));
    assert!(!media_root.exists());
}

#[cfg(target_os = "linux")]
const NAMESPACE_ROOT: &str = "RYOKAN_TEST_MOUNTS";

/// Two volume lines of one disk in Docker are two bind mounts.
#[cfg(target_os = "linux")]
#[test]
fn two_mounts_of_one_disk_are_not_an_instant_move() {
    use std::os::unix::fs::MetadataExt;
    let Some(root) = std::env::var_os(NAMESPACE_ROOT) else {
        return rerun_with_mounts(
            "two_mounts_of_one_disk_are_not_an_instant_move",
            &["data/media/anime", "data/recycle", "recycle"],
            "mount --bind \"$1/data\" \"$1/data\" && mount --bind \"$1/recycle\" \"$1/recycle\"",
        );
    };
    let root = Path::new(&root);
    let media = root.join("data/media/anime");
    let own_volume = root.join("recycle");
    let device = |dir: &Path| fs::metadata(dir).unwrap().dev();
    assert_eq!(device(&own_volume), device(&media));
    assert_eq!(same_filesystem(&own_volume, &media), Some(false));
    assert_eq!(
        same_filesystem(&root.join("data/recycle"), &media),
        Some(true)
    );
    for dir in [&own_volume, &media] {
        assert!(fs::read_dir(dir).unwrap().next().is_none(), "{dir:?}");
    }
}

/// Three old episodes, each more than half of what the disk has free. Their
/// length is all there is to them.
#[cfg(target_os = "linux")]
fn three_large_episodes(media: &Path, bin: &Path) -> Vec<PathBuf> {
    let free = crate::services::backup::free_bytes(bin).unwrap();
    let episode = |n: u8| {
        let path = media.join(format!("Show - S01E0{n}.mkv"));
        let file = fs::File::create(&path).unwrap();
        file.set_len(free / 5 * 3).unwrap();
        path
    };
    (1..=3).map(episode).collect()
}

/// A bin on a volume line of its own, on the library's disk: each copy's
/// room comes back when its original goes, so a season needs one episode's.
/// An original that still seeds holds on to its own.
#[cfg(target_os = "linux")]
#[test]
fn a_bin_on_the_librarys_disk_needs_room_for_one_file_at_a_time() {
    let Some(root) = std::env::var_os(NAMESPACE_ROOT) else {
        return rerun_with_mounts(
            "a_bin_on_the_librarys_disk_needs_room_for_one_file_at_a_time",
            &["disk", "bin"],
            "mount -t tmpfs -o size=8m tmpfs \"$1/disk\" && mkdir \"$1/disk/media\" \"$1/disk/bin\" \
             && mount --bind \"$1/disk/bin\" \"$1/bin\"",
        );
    };
    let (media, bin) = (
        Path::new(&root).join("disk/media"),
        Path::new(&root).join("bin"),
    );
    assert_eq!(same_filesystem(&bin, &media), Some(false));
    let episodes = three_large_episodes(&media, &bin);
    assert_eq!(refusal_blocking(&bin, &episodes), None);

    fs::hard_link(&episodes[0], media.join("seeding")).unwrap();
    let reason = refusal_blocking(&bin, &episodes).unwrap();
    assert!(reason.contains("what is replaced needs"), "{reason}");
}

/// Two datasets of one ZFS pool, or two btrfs subvolumes: a device number
/// each, and one free size.
#[cfg(target_os = "linux")]
#[test]
fn a_bin_in_the_librarys_pool_needs_room_for_one_file_at_a_time() {
    use std::os::unix::fs::MetadataExt;
    let Some(root) = std::env::var_os(NAMESPACE_ROOT) else {
        return rerun_with_mounts(
            "a_bin_in_the_librarys_pool_needs_room_for_one_file_at_a_time",
            &["media", "bin", "smaller"],
            "mount -t tmpfs -o size=200m tmpfs \"$1/media\" && mount -t tmpfs -o size=200m tmpfs \"$1/bin\" \
             && mount -t tmpfs -o size=130m tmpfs \"$1/smaller\"",
        );
    };
    let root = Path::new(&root);
    let (media, bin) = (root.join("media"), root.join("bin"));
    let device = |dir: &Path| fs::metadata(dir).unwrap().dev();
    assert_ne!(device(&media), device(&bin));
    let episodes = three_large_episodes(&media, &bin);
    assert_eq!(refusal_blocking(&bin, &episodes), None);

    // A disk of its own keeps every copy.
    assert!(refusal_blocking(&root.join("smaller"), &episodes).is_some());
}

// ── Asking before an upgrade is placed ───────────────────────────────

#[tokio::test]
async fn a_bin_that_can_take_the_files_refuses_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, video) = seed_series(tmp.path());
    let root = tmp.path().join("media");
    let root = root.to_str().unwrap();
    let bin = tmp.path().join("bin");
    let bin = bin.to_str().unwrap();
    let videos = [video.clone()];
    assert_eq!(refusal(bin, root, &videos).await, None);
    assert!(video.exists(), "asking moves nothing");
    assert_eq!(list_entries(bin).await.unwrap(), vec![]);

    // With the bin off, or nothing to retire, there is nothing to ask.
    assert_eq!(refusal("", root, &videos).await, None);
    let blocked = video.join("bin");
    assert_eq!(refusal(blocked.to_str().unwrap(), root, &[]).await, None);
}

#[tokio::test]
async fn a_bin_that_cannot_be_written_or_holds_the_library_says_why() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, video) = seed_series(tmp.path());
    let root = tmp.path().join("media");
    let root = root.to_str().unwrap();
    let blocker = tmp.path().join("not-a-folder");
    write(&blocker, b"x");
    let bin = blocker.join("bin");
    let reason = refusal(bin.to_str().unwrap(), root, std::slice::from_ref(&video)).await;
    assert!(reason.unwrap().contains("not writable"));

    let bin = tmp.path().join("media");
    let reason = refusal(bin.to_str().unwrap(), root, std::slice::from_ref(&video)).await;
    assert!(reason.unwrap().contains("contains the library file"));
}

/// A bin on another disk needs room for a copy. One on the library's disk
/// needs none, however large the file.
#[tokio::test]
async fn a_bin_on_another_disk_needs_room_for_the_old_file() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, video) = seed_series(tmp.path());
    let root = tmp.path().join("media");
    let root = root.to_str().unwrap();
    let Ok(other_disk) = tempfile::TempDir::new_in("/dev/shm") else {
        return;
    };
    if same_filesystem(other_disk.path(), tmp.path()) != Some(false) {
        return;
    }
    let other_bin = other_disk.path().to_str().unwrap();
    assert_eq!(
        refusal(other_bin, root, std::slice::from_ref(&video)).await,
        None
    );

    // Sparse: a terabyte by its length, nothing on the disk.
    let large = fs::OpenOptions::new().write(true).open(&video).unwrap();
    large.set_len(1 << 40).unwrap();
    let reason = refusal(other_bin, root, std::slice::from_ref(&video)).await;
    assert!(reason.unwrap().contains("1.0 TiB"));
    let near = tmp.path().join("bin");
    assert_eq!(
        refusal(near.to_str().unwrap(), root, std::slice::from_ref(&video)).await,
        None
    );
}
