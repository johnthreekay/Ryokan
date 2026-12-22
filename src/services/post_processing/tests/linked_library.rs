//! Upgrades in a library whose episode files are symlinks (into a seeding
//! folder or a mount), and upgrades that can't retire every old file.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, grab_state, run_recording_deletes, seed_imported_grab};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::services::{post_processing, recycle};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

const LINKED: &str = "[denisplay] Seitokai ni mo Ana wa Aru! - S01E02 (720p) [AV1].mkv";
const BESIDE_IT: &str = "[denisplay] Seitokai ni mo Ana wa Aru! - S01E02 (720p) [AV1] V2.mkv";
const NEW_FILE: &str = "[denisplay] Seitokai ni mo Ana wa Aru! - S01E02 (1080p) [AV1].mkv";
const NEW_TITLE: &str = "[denisplay] Seitokai ni mo Ana wa Aru! - 02 [1080p] [AV1] (Even the Student Council Has Its Holes) (Uncensored) V2";

fn season_dir(fx: &ImportFixture) -> PathBuf {
    let dir = fx.media_root.path().join("Show Title").join("Season 01");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The names of the videos in `dir`, links included, target or not.
fn videos(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".mkv"))
        .collect();
    names.sort();
    names
}

async fn use_recycle_bin(fx: &ImportFixture, bin: &Path) {
    sqlx::query("UPDATE config SET recycle_bin_path = ? WHERE id = 1")
        .bind(bin.to_string_lossy().into_owned())
        .execute(&fx.db)
        .await
        .unwrap();
}

/// Episode 2 is a link into a seeding folder with an ordinary copy beside
/// it, and its 1080p release is downloaded.
async fn linked_episode(hash: &str, seeding: &Path) -> (ImportFixture, PathBuf) {
    let fx = seed_import_fixture(hash, NEW_TITLE, &[2], false, &[NEW_FILE]).await;
    write_sources(&fx, &[NEW_FILE]);
    // The release's own show, or it reads as a misgrab.
    sqlx::query("UPDATE series SET title = ?1, title_romaji = ?1 WHERE id = ?2")
        .bind("Seitokai ni mo Ana wa Aru!")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    let season = season_dir(&fx);
    let target = seeding.join(LINKED);
    std::fs::write(&target, "seeding").unwrap();
    symlink(&target, season.join(LINKED)).unwrap();
    std::fs::write(season.join(BESIDE_IT), OLD_BODY).unwrap();
    (fx, target)
}

#[tokio::test]
async fn an_upgrade_replaces_a_linked_episode_and_the_copy_beside_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let seeding = tempfile::TempDir::new().unwrap();
    let (fx, target) = linked_episode("linkednobin", seeding.path()).await;

    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("imported", ""));
    let season = season_dir(&fx);
    let left = videos(&season);
    assert_eq!(left.len(), 1, "one file for the episode: {left:?}");
    let landed = season.join(&left[0]);
    assert!(!landed.is_symlink(), "the new release is a file of its own");
    assert_eq!(std::fs::read(&landed).unwrap(), b"video content");
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "seeding",
        "the file the link named is not the library's to touch"
    );
}

#[tokio::test]
async fn a_replaced_link_can_be_restored_from_the_recycle_bin() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let seeding = tempfile::TempDir::new().unwrap();
    let bin = tempfile::TempDir::new().unwrap();
    let (fx, target) = linked_episode("linkedbin", seeding.path()).await;
    use_recycle_bin(&fx, bin.path()).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let bin_path = bin.path().to_str().unwrap();
    let entries = recycle::list_entries(bin_path).await.unwrap();
    assert_eq!(entries.len(), 2);
    let link = entries
        .iter()
        .find(|e| e.manifest.links == [LINKED])
        .expect("the link has an entry of its own");
    let media_root = fx.media_root.path().to_str().unwrap();
    recycle::restore(bin_path, &link.entry_id, media_root)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_link(season_dir(&fx).join(LINKED)).unwrap(),
        target
    );
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "seeding");
}

/// The link names the file of the download it was made from. Taking that
/// download out of the client would delete the file with it.
#[tokio::test]
async fn an_upgrade_of_a_link_leaves_the_old_download_in_the_client() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let seeding = tempfile::TempDir::new().unwrap();
    let (fx, target) = linked_episode("linkednew", seeding.path()).await;
    let old = seed_imported_grab(
        &fx,
        "linkedold",
        "[denisplay] Seitokai ni mo Ana wa Aru! - 02 [720p] [AV1]",
        &[2],
        "hardlink",
    )
    .await;

    let deleted = run_recording_deletes(&fx, "linkednew", &[NEW_FILE]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(deleted, Vec::<String>::new());
    assert!(target.exists());
    // Not `imported`, which the finished-seed sweep would still remove.
    assert_eq!(grab_state(&fx, old).await, "replaced");
}

/// A double episode over two single files, the second in a folder that
/// isn't Ryokan's to write: with nothing replaced, nothing may be gone.
async fn a_double_episode_over_a_locked_folder(hash: &str, bin: Option<&Path>) {
    use std::os::unix::fs::PermissionsExt;
    let files = ["[New] Show Title - S01E05-E06 (1080p).mkv"];
    let fx = seed_import_fixture(
        hash,
        "[New] Show Title - S01E05-E06 (1080p)",
        &[5, 6],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    if let Some(bin) = bin {
        use_recycle_bin(&fx, bin).await;
    }
    let season = season_dir(&fx);
    let five = season.join("[Old] Show Title - 05 (720p).mkv");
    let its_subtitles = season.join("[Old] Show Title - 05 (720p).en.ass");
    let locked = fx.media_root.path().join("Show Title").join("Season 1");
    let six = locked.join("[Old] Show Title - 06 (720p).mkv");
    std::fs::create_dir(&locked).unwrap();
    for path in [&five, &its_subtitles, &six] {
        std::fs::write(path, OLD_BODY).unwrap();
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Root writes anywhere, so there is nothing to refuse.
    let refuses = std::fs::write(locked.join("probe"), b"").is_err();

    if refuses {
        post_processing::run_once(&fx.state).await;
    }

    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !refuses {
        return;
    }
    // A lock can be lifted, so the release is not to blame.
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    for path in [&five, &its_subtitles, &six] {
        assert_eq!(
            std::fs::read_to_string(path).unwrap_or_default(),
            OLD_BODY,
            "{}",
            path.display()
        );
    }
    let mut names: Vec<_> = std::fs::read_dir(&season)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    names.sort();
    assert_eq!(names, vec![its_subtitles, five], "nothing else is left");
    if let Some(bin) = bin {
        let entries = recycle::list_entries(bin.to_str().unwrap()).await.unwrap();
        assert!(entries.is_empty(), "{entries:?}");
    }
}

#[tokio::test]
async fn an_upgrade_that_cannot_retire_every_file_deletes_none() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    a_double_episode_over_a_locked_folder("lockednobin", None).await;
}

#[tokio::test]
async fn an_upgrade_that_cannot_retire_every_file_puts_the_recycled_ones_back() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let bin = tempfile::TempDir::new().unwrap();
    a_double_episode_over_a_locked_folder("lockedbin", Some(bin.path())).await;
}
