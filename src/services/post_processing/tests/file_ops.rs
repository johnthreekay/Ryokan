//! `do_file_op` coverage — the hardlink/copy/move orchestrator that
//! actually touches user media files. Each test runs against
//! `tempfile::TempDir` scratch space so no production data is
//! involved and the teardown is automatic. Every case here stays
//! within one filesystem (the tempdir) so the paths exercised are
//! the same-fs happy paths; cross-fs `EXDEV` / cross-fs move-tmp
//! paths require a second mounted FS and are skipped per the
//! module docstring.

use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use tempfile::TempDir;

use crate::services::post_processing::{
    CONTENT_COMPARE_CHUNK, create_dirs_below, do_file_op, do_file_op_below, do_file_op_reporting,
    files_same_content, mode_used, staging_path,
};

fn write_src(dir: &TempDir, name: &str, body: &[u8]) -> PathBuf {
    let path = dir.path().join(name);
    let mut f = fs::File::create(&path).expect("create src");
    f.write_all(body).expect("write src body");
    path
}

// ─── Hardlink mode ─────────────────────────────────────────────────

#[tokio::test]
async fn hardlink_mode_lands_file_at_destination() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("subdir/dst.mkv");
    do_file_op("hardlink", &src, &dst).await.expect("hardlink");
    assert!(dst.exists(), "destination file should exist after hardlink");
    assert_eq!(
        fs::read(&dst).unwrap(),
        b"payload",
        "destination content should match source"
    );
}

#[tokio::test]
async fn hardlink_mode_produces_shared_inode() {
    // A true hardlink means src and dst share the same inode number.
    // If the function silently copied instead, the inodes would differ
    // — which would mean every subsequent release-import doubles the
    // user's disk usage compared to the documented "hardlink seeds"
    // contract.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    do_file_op("hardlink", &src, &dst).await.unwrap();
    let src_ino = fs::metadata(&src).unwrap().ino();
    let dst_ino = fs::metadata(&dst).unwrap().ino();
    assert_eq!(
        src_ino, dst_ino,
        "hardlink mode should share inode; got {src_ino} vs {dst_ino}"
    );
}

#[tokio::test]
async fn hardlink_mode_leaves_source_intact() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"seeding-payload");
    let dst = dir.path().join("dst.mkv");
    do_file_op("hardlink", &src, &dst).await.unwrap();
    assert!(
        src.exists(),
        "hardlink mode must not remove source (torrent client still seeds it)"
    );
}

// ─── Copy mode ─────────────────────────────────────────────────────

#[tokio::test]
async fn copy_mode_lands_file_at_destination() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"copied-payload");
    let dst = dir.path().join("dst.mkv");
    do_file_op("copy", &src, &dst).await.unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"copied-payload");
}

#[tokio::test]
async fn copy_mode_produces_distinct_inodes() {
    // Opposite of the hardlink assertion: `copy` must produce a
    // physically separate file so a later edit to the source
    // (e.g., qBittorrent finalizing a partial download) doesn't
    // perturb what the library saw at import time.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    do_file_op("copy", &src, &dst).await.unwrap();
    let src_ino = fs::metadata(&src).unwrap().ino();
    let dst_ino = fs::metadata(&dst).unwrap().ino();
    assert_ne!(
        src_ino, dst_ino,
        "copy mode must produce a distinct inode; got {src_ino} for both"
    );
}

#[tokio::test]
async fn copy_mode_leaves_source_intact() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"seeding");
    let dst = dir.path().join("dst.mkv");
    do_file_op("copy", &src, &dst).await.unwrap();
    assert!(src.exists(), "copy must not remove source");
}

// ─── Move mode ─────────────────────────────────────────────────────

#[tokio::test]
async fn move_mode_lands_file_at_destination() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"moved-payload");
    let dst = dir.path().join("dst.mkv");
    do_file_op("move", &src, &dst).await.unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"moved-payload");
}

#[tokio::test]
async fn move_mode_removes_source_after_same_fs_rename() {
    // Same-fs `fs::rename` atomically relocates the file — the
    // source path must no longer exist after the op. Cross-fs move
    // (where rename fails with EXDEV and the fallback copies +
    // removes separately) is documented but not simulated here.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    do_file_op("move", &src, &dst).await.unwrap();
    assert!(
        !src.exists(),
        "move must remove source after successful rename"
    );
    assert!(dst.exists(), "destination must exist after move");
}

#[tokio::test]
async fn move_mode_preserves_content_byte_for_byte() {
    // Non-trivial payload so a silent truncation bug would show up.
    let dir = TempDir::new().unwrap();
    let payload: Vec<u8> = (0..=255).cycle().take(16_384).collect();
    let src = write_src(&dir, "src.mkv", &payload);
    let dst = dir.path().join("dst.mkv");
    do_file_op("move", &src, &dst).await.unwrap();
    assert_eq!(fs::read(&dst).unwrap(), payload);
}

// ─── Parent-directory creation ────────────────────────────────────

#[tokio::test]
async fn hardlink_mode_creates_missing_parent_directories() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"x");
    // Destination nested under two unseen directories.
    let dst = dir.path().join("a/b/c/dst.mkv");
    assert!(
        !dst.parent().unwrap().exists(),
        "precondition: parent must not exist yet"
    );
    do_file_op("hardlink", &src, &dst).await.unwrap();
    assert!(dst.exists());
    assert!(dst.parent().unwrap().is_dir());
}

#[tokio::test]
async fn copy_mode_creates_missing_parent_directories() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"x");
    let dst = dir.path().join("a/b/dst.mkv");
    do_file_op("copy", &src, &dst).await.unwrap();
    assert!(dst.exists());
}

#[tokio::test]
async fn move_mode_creates_missing_parent_directories() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"x");
    let dst = dir.path().join("a/b/dst.mkv");
    do_file_op("move", &src, &dst).await.unwrap();
    assert!(dst.exists());
    assert!(!src.exists());
}

/// A file placed in the library makes the folders it is missing below
/// the media root, and the root itself never: one that is not there is
/// a share that is not mounted.
#[tokio::test]
async fn a_library_file_op_makes_folders_below_the_root_only() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"x");
    let root = dir.path().join("nas").join("anime");
    fs::create_dir_all(&root).unwrap();
    let dst = root
        .join("Show")
        .join("Season 01")
        .join("Show - S01E01.mkv");

    do_file_op_below(&root, "hardlink", &src, &dst)
        .await
        .unwrap();
    assert!(dst.is_file(), "the series and season folders were made");

    // The share drops: the mount point stays, the root under it goes.
    fs::rename(&root, dir.path().join("nas").join("unmounted")).unwrap();
    for mode in ["hardlink", "copy", "move"] {
        let placed = do_file_op_below(&root, mode, &src, &dst).await;
        assert_eq!(
            placed.unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
            "{mode}"
        );
        assert!(!root.exists(), "{mode} made the media root again");
    }
    assert!(src.exists(), "a move that placed nothing kept its source");
}

#[test]
fn folders_are_made_below_a_root_and_nowhere_else() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("library");
    let inside = root.join("Show").join("Specials");
    // No root: nothing is made, the root least of all.
    assert_eq!(
        create_dirs_below(&root, &inside).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(!root.exists());

    fs::create_dir(&root).unwrap();
    create_dirs_below(&root, &inside).unwrap();
    assert!(inside.is_dir());
    // Again, over folders that are there, and for the root itself.
    create_dirs_below(&root, &inside).unwrap();
    create_dirs_below(&root, &root).unwrap();

    // A file where a folder goes is an error, not "already there".
    fs::write(root.join("Other"), b"not a folder").unwrap();
    assert!(create_dirs_below(&root, &root.join("Other").join("Season 01")).is_err());
    // A folder outside the root is not this function's to make.
    let outside = dir.path().join("elsewhere").join("Show");
    assert_eq!(
        create_dirs_below(&root, &outside).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert!(!outside.exists());
}

// ─── Unknown mode falls through to hardlink default ────────────────

#[tokio::test]
async fn unknown_mode_string_falls_back_to_hardlink_default() {
    // `do_file_op`'s `match mode` dispatches "move" / "copy" and
    // everything else falls through to hardlink. Settings-save
    // validation constrains the enum on the write side; on the read
    // side, an unexpected string (migrating from older config, manual
    // DB edit) should not panic or drop data — it should import.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"unknown-mode-payload");
    let dst = dir.path().join("dst.mkv");
    do_file_op("garbage-never-seen-before", &src, &dst)
        .await
        .unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"unknown-mode-payload");
    // Source still exists — fallback is hardlink, not move.
    assert!(src.exists());
    assert_eq!(
        fs::metadata(&src).unwrap().ino(),
        fs::metadata(&dst).unwrap().ino(),
        "hardlink default should share inode"
    );
}

// ─── Copies are staged ─────────────────────────────────────────────
//
// A copy written in place and killed midway left a truncated file
// under the episode's final name. Every copy now goes to
// `<dst>.ryokan-tmp` and is renamed into place.

fn temp_of(dst: &std::path::Path) -> PathBuf {
    PathBuf::from(format!("{}.ryokan-tmp", dst.display()))
}

/// A folder on another filesystem than the test's tempdir, for the
/// paths a hardlink or a rename cannot take. `/dev/shm` is a tmpfs of
/// its own on Linux; `None` where it is missing or is the same device,
/// and the test that asked passes without running.
fn other_filesystem(than: &TempDir) -> Option<TempDir> {
    let other = tempfile::tempdir_in("/dev/shm").ok()?;
    let same = fs::metadata(other.path()).ok()?.dev() == fs::metadata(than.path()).ok()?.dev();
    (!same).then_some(other)
}

#[tokio::test]
async fn a_copy_lands_whole_and_leaves_no_temp_file() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("Season 01/dst.mkv");
    do_file_op("copy", &src, &dst).await.unwrap();
    assert_eq!(fs::read(&dst).unwrap(), b"payload");
    assert!(!temp_of(&dst).exists());
    assert!(src.exists(), "copy leaves the source");
}

#[tokio::test]
async fn a_copy_is_renamed_into_place_not_written_in_place() {
    // The destination already exists and has a second hard link. A copy
    // written in place would truncate the inode both names share; a
    // staged copy replaces the name and leaves the other link alone.
    // This is what shows the bytes went somewhere else first.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "new.mkv", b"the new release");
    let dst = write_src(&dir, "dst.mkv", b"the old file");
    let other_link = dir.path().join("still-seeding.mkv");
    fs::hard_link(&dst, &other_link).unwrap();

    do_file_op("copy", &src, &dst).await.unwrap();

    assert_eq!(fs::read(&dst).unwrap(), b"the new release");
    assert_eq!(fs::read(&other_link).unwrap(), b"the old file");
    assert!(!temp_of(&dst).exists());
}

#[tokio::test]
async fn the_leftover_of_a_killed_copy_is_written_over() {
    // What a kill mid-copy leaves now: a partial `.ryokan-tmp`, and no
    // file at the destination. The retry is an ordinary import.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"the whole episode");
    let dst = dir.path().join("dst.mkv");
    fs::write(temp_of(&dst), b"the who").unwrap();

    do_file_op("copy", &src, &dst).await.unwrap();

    assert_eq!(fs::read(&dst).unwrap(), b"the whole episode");
    assert!(!temp_of(&dst).exists());
}

#[tokio::test]
async fn a_copy_that_cannot_be_placed_cleans_up_after_itself() {
    // The destination is a folder with something in it, so the rename
    // onto it fails. The staged bytes must not be left beside it.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    fs::create_dir_all(dst.join("inside")).unwrap();

    assert!(do_file_op("copy", &src, &dst).await.is_err());
    assert!(!temp_of(&dst).exists());
    assert!(dst.join("inside").is_dir(), "what was there is untouched");
    assert!(src.exists());
}

#[tokio::test]
async fn a_hardlink_that_falls_back_to_copying_is_staged_too() {
    let dir = TempDir::new().unwrap();
    let Some(elsewhere) = other_filesystem(&dir) else {
        return;
    };
    let src = write_src(&elsewhere, "src.mkv", b"across filesystems");
    let dst = dir.path().join("dst.mkv");
    // A killed earlier attempt's leftover, to show the fallback writes
    // through the staging name.
    fs::write(temp_of(&dst), b"acro").unwrap();

    let link_error = do_file_op_reporting("hardlink", &src, &dst).await.unwrap();

    assert!(link_error.is_some(), "the link could not be made");
    assert_eq!(fs::read(&dst).unwrap(), b"across filesystems");
    assert!(!temp_of(&dst).exists());
    assert!(src.exists());
}

#[tokio::test]
async fn a_move_across_filesystems_is_a_staged_copy_then_the_source_goes() {
    let dir = TempDir::new().unwrap();
    let Some(elsewhere) = other_filesystem(&dir) else {
        return;
    };
    let src = write_src(&elsewhere, "src.mkv", b"across filesystems");
    let dst = dir.path().join("dst.mkv");

    do_file_op("move", &src, &dst).await.unwrap();

    assert_eq!(fs::read(&dst).unwrap(), b"across filesystems");
    assert!(!temp_of(&dst).exists());
    assert!(
        !src.exists(),
        "a move removes the source once the copy is in place"
    );
}

// ─── Missing source surfaces the error ─────────────────────────────

#[tokio::test]
async fn missing_source_returns_error_not_panic() {
    let dir = TempDir::new().unwrap();
    let src = dir.path().join("does-not-exist.mkv");
    let dst = dir.path().join("dst.mkv");
    let err = do_file_op("copy", &src, &dst).await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    assert!(!dst.exists());
}

// ─── Re-import safety: src and dst already share an inode ──────────
//
// All three of these tests exercise the same scenario from a
// different angle: the user re-runs an import where dst is already
// a hardlink to src (the steady-state result of every prior
// "hardlink" mode import). Without the same-inode guard, hardlink
// mode falls through to `fs::copy` on EEXIST, and `fs::copy` on a
// dst that points to the same inode as src truncates the shared
// inode to zero — wiping both the user's media file and the seeding
// source the torrent client still references.

#[tokio::test]
async fn hardlink_mode_is_noop_when_dst_already_hardlinked_to_src() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"important-payload");
    let dst = dir.path().join("dst.mkv");

    // Pre-link to mirror the steady state after a prior import.
    fs::hard_link(&src, &dst).expect("seed hardlink");
    let pre_ino = fs::metadata(&src).unwrap().ino();
    assert_eq!(fs::metadata(&dst).unwrap().ino(), pre_ino);

    // Re-run the import. The bug: without the guard, `fs::copy`'s
    // O_TRUNC on the shared inode would empty both files.
    do_file_op("hardlink", &src, &dst)
        .await
        .expect("re-import must succeed");

    assert_eq!(
        fs::read(&src).unwrap(),
        b"important-payload",
        "src bytes must survive a re-import"
    );
    assert_eq!(
        fs::read(&dst).unwrap(),
        b"important-payload",
        "dst bytes must survive a re-import (regression: would have been empty)"
    );
    assert_eq!(
        fs::metadata(&src).unwrap().ino(),
        fs::metadata(&dst).unwrap().ino(),
        "src and dst should still share an inode"
    );
}

#[tokio::test]
async fn copy_mode_is_noop_when_paths_resolve_to_same_inode() {
    // Misconfiguration variant: user's per-client download path and
    // their media root resolve to the same file via hardlink. Copy
    // mode would truncate the shared inode the same way.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    fs::hard_link(&src, &dst).expect("seed hardlink");

    do_file_op("copy", &src, &dst).await.expect("copy noop");

    assert_eq!(fs::read(&src).unwrap(), b"payload");
    assert_eq!(fs::read(&dst).unwrap(), b"payload");
}

#[tokio::test]
async fn move_mode_is_noop_when_paths_resolve_to_same_inode() {
    // Move mode's cross-fs fallback path is `copy → rename → remove(src)`.
    // If src and dst share an inode, the `remove_file(src)` after the
    // rename would delete the only surviving copy. The same-inode
    // guard short-circuits to a no-op so neither path runs.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    fs::hard_link(&src, &dst).expect("seed hardlink");

    do_file_op("move", &src, &dst).await.expect("move noop");

    // Both paths still resolve to the file with the original bytes.
    assert!(src.exists(), "src must not be deleted when same-inode");
    assert!(dst.exists(), "dst must still exist when same-inode");
    assert_eq!(fs::read(&src).unwrap(), b"payload");
}

#[tokio::test]
async fn hardlink_mode_replaces_unrelated_preexisting_dst() {
    // Distinct from the same-inode case: dst exists but points at a
    // different file (e.g. a stale leftover from a prior failed
    // import). `fs::hard_link` returns EEXIST without overwriting,
    // so the function must clean dst first to land a fresh hardlink
    // rather than silently fall through to `fs::copy` and lose the
    // shared-inode property.
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"new-payload");
    let dst = dir.path().join("dst.mkv");
    fs::write(&dst, b"stale-unrelated-bytes").expect("seed unrelated dst");

    do_file_op("hardlink", &src, &dst).await.expect("relink");

    assert_eq!(fs::read(&dst).unwrap(), b"new-payload");
    assert_eq!(
        fs::metadata(&src).unwrap().ino(),
        fs::metadata(&dst).unwrap().ino(),
        "dst must share src's inode after the relink, not be a copy"
    );
}

// ─── Symlinked sources ─────────────────────────────────────────────

/// A download holding `Show/real/ep.mkv` and `Show/ep.mkv`, a relative
/// symlink to it, plus a library folder. Returns (tempdir, real file,
/// link, destination).
fn download_with_symlinked_episode() -> (TempDir, PathBuf, PathBuf, PathBuf) {
    let dir = TempDir::new().unwrap();
    let show = dir.path().join("downloads/Show");
    fs::create_dir_all(show.join("real")).unwrap();
    let real = show.join("real/ep.mkv");
    fs::write(&real, b"payload").unwrap();
    let link = show.join("ep.mkv");
    std::os::unix::fs::symlink("real/ep.mkv", &link).unwrap();
    let dst = dir.path().join("library/Show/Season 01/Show - S01E01.mkv");
    (dir, real, link, dst)
}

#[tokio::test]
async fn a_symlinked_source_lands_as_the_file_it_names() {
    // `hard_link` links a symlink's own inode and `rename` moves the
    // link, so the library used to get `real/ep.mkv` as a relative
    // link that resolves to nothing from the season folder.
    for mode in ["hardlink", "copy", "move"] {
        let (_dir, real, link, dst) = download_with_symlinked_episode();
        do_file_op(mode, &link, &dst).await.expect(mode);
        let meta = fs::symlink_metadata(&dst).unwrap();
        assert!(meta.is_file(), "{mode}: a regular file, not a link");
        assert_eq!(fs::read(&dst).unwrap(), b"payload", "{mode}");
        assert_eq!(
            fs::read(&real).unwrap(),
            b"payload",
            "{mode}: the link's target stays in place"
        );
        match mode {
            "hardlink" => {
                assert_eq!(
                    meta.ino(),
                    fs::metadata(&real).unwrap().ino(),
                    "hardlink: shares the target's inode, so seeding is safe"
                );
                assert!(
                    fs::symlink_metadata(&link).is_ok(),
                    "hardlink keeps the link"
                );
            }
            "move" => assert!(
                fs::symlink_metadata(&link).is_err(),
                "move consumes the link"
            ),
            _ => {}
        }
    }
}

#[tokio::test]
async fn a_dangling_symlinked_source_fails_without_landing() {
    for mode in ["hardlink", "copy", "move"] {
        let (_dir, real, link, dst) = download_with_symlinked_episode();
        fs::remove_file(&real).unwrap();
        assert!(do_file_op(mode, &link, &dst).await.is_err(), "{mode}");
        assert!(
            fs::symlink_metadata(&dst).is_err(),
            "{mode}: nothing lands at the destination"
        );
    }
}

// ─── files_same_content ────────────────────────────────────────────

#[test]
fn same_content_accepts_a_byte_identical_copy() {
    let dir = TempDir::new().unwrap();
    let a = write_src(&dir, "a.mkv", b"same bytes");
    let b = write_src(&dir, "b.mkv", b"same bytes");
    assert!(files_same_content(&a, &b));
}

#[test]
fn same_content_rejects_another_file_of_the_same_length() {
    // The case the old length-only check let through.
    let dir = TempDir::new().unwrap();
    let a = write_src(&dir, "a.mkv", b"ova");
    let b = write_src(&dir, "b.mkv", b"OVA");
    assert!(!files_same_content(&a, &b));
}

#[test]
fn same_content_rejects_a_difference_past_the_first_chunk() {
    let dir = TempDir::new().unwrap();
    let mut body = vec![7_u8; CONTENT_COMPARE_CHUNK as usize + 10];
    let a = write_src(&dir, "a.mkv", &body);
    *body.last_mut().unwrap() = 8;
    let b = write_src(&dir, "b.mkv", &body);
    assert!(!files_same_content(&a, &b));
}

#[test]
fn same_content_rejects_a_length_mismatch_and_a_missing_file() {
    let dir = TempDir::new().unwrap();
    let a = write_src(&dir, "a.mkv", b"ova");
    let b = write_src(&dir, "b.mkv", b"ova-two");
    assert!(!files_same_content(&a, &b));
    assert!(!files_same_content(&a, &dir.path().join("missing.mkv")));
}

#[test]
fn same_content_accepts_two_empty_files() {
    let dir = TempDir::new().unwrap();
    let a = write_src(&dir, "a.mkv", b"");
    let b = write_src(&dir, "b.mkv", b"");
    assert!(files_same_content(&a, &b));
}

#[test]
fn the_import_log_says_copy_when_a_hardlink_fell_back() {
    assert_eq!(mode_used("hardlink", None), "hardlink");
    let cross_device = std::io::Error::from(std::io::ErrorKind::CrossesDevices);
    let msg = mode_used("hardlink", Some(&cross_device));
    assert!(msg.starts_with("copy"), "{msg}");
    assert!(msg.contains("different filesystems"), "{msg}");
    // Any other failure is quoted, not explained: EPERM is also what
    // `fs.protected_hardlinks` returns for a file Ryokan's user
    // doesn't own, which says nothing about filesystems.
    let eperm = std::io::Error::from_raw_os_error(1);
    let msg = mode_used("hardlink", Some(&eperm));
    assert!(msg.starts_with("copy"), "{msg}");
    assert!(msg.contains("os error 1"), "{msg}");
    assert!(!msg.contains("filesystems"), "{msg}");
    // Other modes are reported as configured.
    assert_eq!(mode_used("copy", None), "copy");
}

#[tokio::test]
async fn a_hardlink_on_one_filesystem_reports_no_fallback() {
    let dir = TempDir::new().unwrap();
    let src = write_src(&dir, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    let link_error = do_file_op_reporting("hardlink", &src, &dst)
        .await
        .expect("hardlink");
    assert!(link_error.is_none(), "{link_error:?}");
}

#[tokio::test]
async fn a_hardlink_across_filesystems_reports_why_it_copied() {
    // `/dev/shm` is its own tmpfs on Linux; skip where it is missing or
    // shares the temp dir's filesystem.
    let Ok(other_fs) = TempDir::new_in("/dev/shm") else {
        return;
    };
    let dir = TempDir::new().unwrap();
    if fs::metadata(other_fs.path()).unwrap().dev() == fs::metadata(dir.path()).unwrap().dev() {
        return;
    }
    let src = write_src(&other_fs, "src.mkv", b"payload");
    let dst = dir.path().join("dst.mkv");
    let link_error = do_file_op_reporting("hardlink", &src, &dst)
        .await
        .expect("copied");
    assert_eq!(fs::read(&dst).unwrap(), b"payload");
    let link_error = link_error.expect("the link failed, so it copied");
    assert_eq!(link_error.kind(), std::io::ErrorKind::CrossesDevices);
    assert!(mode_used("hardlink", Some(&link_error)).contains("different filesystems"));
}

/// An episode name cut to fit leaves room for the longest name an
/// import makes from it: the temp copy of an upgrade's staged file
/// (`.<name>.ryokan-new.ryokan-tmp`). A copied upgrade of one failed
/// with "File name too long", and its release was blocklisted.
#[tokio::test]
async fn a_copied_upgrade_of_a_shortened_name_fits() {
    use crate::services::naming;
    let name = naming::episode_file(
        naming::DEFAULT_EPISODE_FILE_FORMAT,
        &naming::NameContext {
            series_title: "A".repeat(300),
            series_year: None,
            season_number: 1,
            episode_number: 1,
            episode_last: 1,
            episode_absolute: None,
            episode_title: "B".repeat(200),
            quality_resolution: String::new(),
            quality_source: String::new(),
            release_group: String::new(),
            ext: "mkv".to_string(),
        },
    );
    assert!(name.truncated);
    let dir = tempfile::TempDir::new().unwrap();
    let src = dir.path().join("src.mkv");
    std::fs::write(&src, b"x").unwrap();
    let landing = staging_path(&dir.path().join(&name.file_name));
    do_file_op("copy", &src, &landing)
        .await
        .expect("the staged copy of a shortened name");
}
