//! A download whose own file is the library's: the client saves into the
//! series folder, or the episode is a link into the download folder. The
//! client drops the download and leaves its files.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    ScriptedClient, grab_state, library_bodies, seed_imported_grab, seeding,
};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, write_sources};
use crate::models::grabbed_torrents;
use crate::services::download_client::{DownloadItem, DownloadItemState};
use crate::services::post_processing;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const FILE: &str = "[Group] Show Title - 01 (1080p).mkv";
const TITLE: &str = "[Group] Show Title - 01 (1080p)";

async fn fixture(hash: &str, mode: &str) -> ImportFixture {
    let fx = seed_import_fixture(hash, TITLE, &[1], false, &[FILE]).await;
    sqlx::query("UPDATE config SET post_processing_mode = ? WHERE id = 1")
        .bind(mode)
        .execute(&fx.db)
        .await
        .unwrap();
    fx
}

fn series_dir(fx: &ImportFixture) -> PathBuf {
    let dir = fx.media_root.path().join("Show Title");
    std::fs::create_dir_all(dir.join("Season 01")).unwrap();
    dir
}

/// A download whose seeding rules are met.
fn seeded(hash: &str, save_path: &Path) -> DownloadItem {
    DownloadItem {
        state_kind: DownloadItemState::PausedComplete,
        seeding_done: true,
        ..seeding(hash, save_path)
    }
}

async fn client_with(fx: &ImportFixture, items: Vec<DownloadItem>) -> Arc<ScriptedClient> {
    let hash = items[0].hash.clone();
    let client = Arc::new(ScriptedClient::new(items).with_files(&hash, &[FILE]));
    install_pool(&fx.state, vec![(1, client.clone(), true)]).await;
    client
}

/// Imports the download, then runs the sweep that removes it once it has
/// seeded. What the client was asked to delete.
async fn import_and_sweep(fx: &ImportFixture, hash: &str, save_path: &Path) -> Vec<(String, bool)> {
    let client = client_with(fx, vec![seeded(hash, save_path)]).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(fx, fx.grab_id).await, "imported");
    post_processing::sweep_finished_seeds_now(&fx.state)
        .await
        .unwrap();
    assert!(
        grabbed_torrents::client_removed_at(&fx.db, fx.grab_id)
            .await
            .is_some(),
        "the download is done with"
    );
    client.deletes()
}

#[tokio::test]
async fn a_download_in_the_series_folder_leaves_the_client_without_its_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, mode) in [("insidemove", "move"), ("insidelink", "hardlink")] {
        let fx = fixture(hash, mode).await;
        let dir = series_dir(&fx);
        std::fs::write(dir.join(FILE), b"video content").unwrap();

        let deletes = import_and_sweep(&fx, hash, &dir).await;

        assert_eq!(deletes, vec![(hash.to_string(), false)], "{mode}");
        assert!(dir.join(FILE).is_file());
        let said: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM logs WHERE message LIKE 'Kept the files of %'",
        )
        .fetch_one(&fx.db)
        .await
        .unwrap();
        assert_eq!(said, 1, "the log says why the files are still there");
    }
}

#[tokio::test]
async fn a_download_the_library_links_to_leaves_the_client_without_its_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, mode) in [("linkedmove", "move"), ("linkedlink", "hardlink")] {
        let fx = fixture(hash, mode).await;
        write_sources(&fx, &[FILE]);
        let link = series_dir(&fx).join("Season 01/Show Title - S01E01.mkv");
        std::os::unix::fs::symlink(fx.source_dir.join(FILE), &link).unwrap();

        let save_path = fx.source_dir.clone();
        let deletes = import_and_sweep(&fx, hash, &save_path).await;

        assert_eq!(deletes, vec![(hash.to_string(), false)], "{mode}");
        assert!(link.is_symlink());
        assert_eq!(library_bodies(&fx), vec!["video content"]);
    }
}

/// With its share not mounted the library is an empty folder, which says
/// nothing about the link in it: the download stays until it can be asked.
#[tokio::test]
async fn an_unmounted_library_does_not_give_up_the_file_it_links_to() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let hash = "linkedaway";
    let fx = fixture(hash, "hardlink").await;
    write_sources(&fx, &[FILE]);
    let link = series_dir(&fx).join("Season 01/Show Title - S01E01.mkv");
    std::os::unix::fs::symlink(fx.source_dir.join(FILE), &link).unwrap();
    let client = client_with(&fx, vec![seeding(hash, &fx.source_dir)]).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    let as_dyn: Arc<dyn crate::services::download_client::DownloadClient> = client.clone();
    let delete = async || {
        post_processing::library_use::delete_download(&fx.db, fx.grab_id, hash, &as_dyn, None).await
    };

    let root = fx.media_root.path();
    let away = root.with_extension("nas");
    std::fs::rename(root, &away).unwrap();
    std::fs::create_dir(root).unwrap();
    delete().await.unwrap_err();
    assert!(client.deletes().is_empty());

    std::fs::remove_dir(root).unwrap();
    std::fs::rename(&away, root).unwrap();
    delete().await.unwrap();
    assert_eq!(client.deletes(), vec![(hash.to_string(), false)]);
}

/// The library has a file of its own, so the client's goes.
#[tokio::test]
async fn an_ordinary_download_leaves_the_client_with_its_files() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, mode) in [
        ("ownmove", "move"),
        ("ownlink", "hardlink"),
        ("owncopy", "copy"),
    ] {
        let fx = fixture(hash, mode).await;
        write_sources(&fx, &[FILE]);

        let save_path = fx.source_dir.clone();
        let deletes = import_and_sweep(&fx, hash, &save_path).await;

        assert_eq!(deletes, vec![(hash.to_string(), true)], "{mode}");
        assert_eq!(library_bodies(&fx), vec!["video content"]);
    }
}

/// The replaced download's folder is the series folder, and a client that
/// removes a download's folder whole would take the new episode in it.
#[tokio::test]
async fn an_upgrade_does_not_have_the_series_folder_deleted_with_the_old_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = fixture("insidenew", "hardlink").await;
    write_sources(&fx, &[FILE]);
    let dir = series_dir(&fx);
    let old = dir.join("[Old] Show Title - 01 (720p).mkv");
    std::fs::write(&old, b"the old file").unwrap();
    seed_imported_grab(
        &fx,
        "insideold",
        "[Old] Show Title - 01 (720p)",
        &[1],
        "hardlink",
    )
    .await;
    let items = vec![
        seeding("insidenew", &fx.source_dir),
        seeding("insideold", &dir),
    ];
    let client = client_with(&fx, items).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert!(!old.exists(), "the old file was replaced");
    assert_eq!(client.deletes(), vec![("insideold".to_string(), false)]);
}
