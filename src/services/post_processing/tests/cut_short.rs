//! A move-mode upgrade a hard kill cut short between "the new file has its
//! staging name" and "it has the episode's": the next pass finishes it.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, grab_state, library_bodies, write_library_episode};
use super::run_once::{ImportFixture, seed_import_fixture, write_sources};
use crate::services::{post_processing, recycle};
use std::path::{Path, PathBuf};

const PACK: &str = "[Group] Show Title - 01-02 (BD 1080p)";
const FILES: [&str; 2] = [
    "[Group] Show Title - 01 (BD 1080p).mkv",
    "[Group] Show Title - 02 (BD 1080p).mkv",
];
const NEW_BODY: &str = "video content";

async fn use_move_mode_and(fx: &ImportFixture, bin: &Path) {
    sqlx::query(
        "UPDATE config SET post_processing_mode = 'move', recycle_bin_path = ? WHERE id = 1",
    )
    .bind(bin.to_string_lossy().into_owned())
    .execute(&fx.db)
    .await
    .unwrap();
}

/// The killed pass's staged file for episode 1.
fn stage(fx: &ImportFixture, body: &str) -> PathBuf {
    let season = fx.media_root.path().join("Show Title").join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let staged = post_processing::staging_path(&season.join("Show Title - S01E01.mkv"));
    std::fs::write(&staged, body).unwrap();
    staged
}

async fn recycled(bin: &Path) -> usize {
    let entries = recycle::list_entries(bin.to_str().unwrap()).await.unwrap();
    entries.len()
}

#[tokio::test]
async fn a_pack_upgrade_cut_short_is_finished_by_the_next_pass() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("cutpack", PACK, &[1, 2], true, &FILES).await;
    let bin = tempfile::TempDir::new().unwrap();
    use_move_mode_and(&fx, bin.path()).await;
    write_library_episode(&fx, 1);
    write_library_episode(&fx, 2);
    write_sources(&fx, &FILES[1..]);
    let staged = stage(&fx, NEW_BODY);

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(library_bodies(&fx), vec![NEW_BODY, NEW_BODY]);
    assert!(!staged.exists());
    assert_eq!(recycled(bin.path()).await, 2, "both old files");
}

/// With its one file gone from the download, nothing of a single is there
/// to import, and the release would be failed as stalled.
#[tokio::test]
async fn a_single_upgrade_cut_short_is_finished_by_the_next_pass() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Killed before the old file went to the bin, and after.
    for (hash, old_is_there) in [("cutsingle", true), ("cutafter", false)] {
        let title = "[Group] Show Title - 01 (BD 1080p)";
        let fx = seed_import_fixture(hash, title, &[1], false, &FILES[..1]).await;
        let bin = tempfile::TempDir::new().unwrap();
        use_move_mode_and(&fx, bin.path()).await;
        if old_is_there {
            write_library_episode(&fx, 1);
        }
        std::fs::create_dir_all(&fx.source_dir).unwrap();
        let staged = stage(&fx, NEW_BODY);

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{hash}");
        assert_eq!(library_bodies(&fx), vec![NEW_BODY], "{hash}");
        assert!(!staged.exists(), "{hash}");
        assert_eq!(recycled(bin.path()).await, usize::from(old_is_there));
    }
}

/// A staged file that is not the missing one by its size is left where it
/// is, for the temp file sweep to recycle.
#[tokio::test]
async fn a_staged_file_that_is_not_the_downloads_is_left_alone() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("cutother", PACK, &[1, 2], true, &FILES).await;
    let bin = tempfile::TempDir::new().unwrap();
    use_move_mode_and(&fx, bin.path()).await;
    write_library_episode(&fx, 1);
    write_library_episode(&fx, 2);
    write_sources(&fx, &FILES[1..]);
    let other = "a staged file of some other download";
    let staged = stage(&fx, other);

    post_processing::run_once(&fx.state).await;

    assert_eq!(std::fs::read_to_string(&staged).unwrap_or_default(), other);
    assert_eq!(library_bodies(&fx), vec![OLD_BODY, NEW_BODY]);
}
