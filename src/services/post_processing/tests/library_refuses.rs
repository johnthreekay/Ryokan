//! A library that can't take a file: the grab waits and is imported once
//! it can, instead of ending on the blocklist.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::models::grabbed_torrents;
use crate::services::post_processing::{self, library_refuses};

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::landed;
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};

const TITLE: &str = "[Group] Show Title - 01 (1080p)";
const FILE: &str = "[Group] Show Title - 01 (1080p).mkv";

fn show_dir(fx: &ImportFixture) -> PathBuf {
    fx.media_root.path().join("Show Title")
}

fn chmod(dir: &Path, mode: u32) {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// (warnings that the import waits, error rows).
async fn said(fx: &ImportFixture) -> (i64, i64) {
    sqlx::query_as(
        "SELECT COALESCE(SUM(level = 'warn' AND message LIKE 'Import waiting for%'), 0), \
                COALESCE(SUM(level = 'error'), 0) FROM logs",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap()
}

/// The grab waits: not failed, not blocklisted, and with no stall clock
/// that would do both a day later.
async fn assert_waits(fx: &ImportFixture, hash: &str, case: &str) {
    let (state, reason, seen) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("pending", ""), "{case}");
    assert_eq!(seen, None, "{case}: the stall clock starts over");
    assert!(
        !grabbed_torrents::is_blocklisted(&fx.db, hash)
            .await
            .unwrap(),
        "{case}"
    );
    assert_eq!(said(fx).await, (1, 0), "{case}: said once");
}

/// A folder another program made under its own user, or a media root that
/// is not Ryokan's to write to. Every download that finished meanwhile was
/// failed and blocklisted on its first try, and stayed so once the folder
/// was fixed.
#[tokio::test]
async fn a_folder_ryokan_may_not_write_to_is_waited_for() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let pack = [
        "[Group] Show Title - 01 (1080p).mkv",
        "[Group] Show Title - 02 (1080p).mkv",
    ];
    let special = ["[Group] Show Title - OVA 01 (1080p).mkv"];
    let with_special = [special[0], pack[0], pack[1]];
    let one = [FILE];
    // (case, hash, title, episodes, files, the folder that is locked)
    type Case<'a> = (&'a str, &'a str, &'a str, &'a [i32], &'a [&'a str], &'a str);
    let cases: [Case; 5] = [
        (
            "season folder",
            "lockseason",
            TITLE,
            &[1],
            &one,
            "Season 01",
        ),
        ("new season folder", "lockshow", TITLE, &[1], &one, ""),
        (
            "pack",
            "lockpack",
            "[Group] Show Title - 01-02 (1080p)",
            &[1, 2],
            &pack,
            "Season 01",
        ),
        (
            "pack with a special",
            "lockpackspecial",
            "[Group] Show Title - 01-02 (1080p)",
            &[1, 2],
            &with_special,
            "Season 01",
        ),
        (
            "special",
            "lockspecial",
            "[Group] Show Title - OVA 01 (1080p)",
            &[1],
            &special,
            "Specials",
        ),
    ];
    for (case, hash, title, episodes, files, folder) in cases {
        let fx = seed_import_fixture(hash, title, episodes, episodes.len() > 1, files).await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12")
            .execute(&fx.db)
            .await
            .unwrap();
        write_sources(&fx, files);
        let locked = show_dir(&fx).join(folder);
        std::fs::create_dir_all(&locked).unwrap();
        chmod(&locked, 0o555);
        // Root writes anywhere, so there is nothing to refuse.
        if std::fs::write(locked.join("probe"), b"").is_ok() {
            chmod(&locked, 0o755);
            return;
        }

        for _ in 0..2 {
            post_processing::run_once(&fx.state).await;
            assert_waits(&fx, hash, case).await;
        }

        chmod(&locked, 0o755);
        post_processing::run_once(&fx.state).await;
        assert_eq!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "imported",
            "{case}"
        );
        let placed = ["Season 01", "Specials"]
            .iter()
            .filter_map(|folder| std::fs::read_dir(show_dir(&fx).join(folder)).ok())
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "mkv"))
            .count();
        assert_eq!(placed, files.len(), "{case}");
    }
}

/// A copy that fills the disk. It is not made again every minute, only to
/// fill the disk again.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_full_disk_is_waited_for() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("fulldisk", TITLE, &[1], false, &[FILE]).await;
    sqlx::query("UPDATE config SET post_processing_mode = 'copy'")
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &[FILE]);
    let season = show_dir(&fx).join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    // The name the copy is written under first: every write to it is
    // ENOSPC.
    let staged = season.join("Show Title - S01E01.mkv.ryokan-tmp");
    std::os::unix::fs::symlink("/dev/full", &staged).unwrap();

    for _ in 0..2 {
        post_processing::run_once(&fx.state).await;
        assert_waits(&fx, "fulldisk", "full disk").await;
        assert_eq!(landed(&fx), Vec::<String>::new());
    }
    assert!(!staged.is_symlink(), "the copy was tried");

    library_refuses::test_seams::age(fx.grab_id, Duration::from_secs(15 * 60));
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), ["Show Title - S01E01.mkv"]);
}

async fn import_mode(fx: &ImportFixture) -> String {
    sqlx::query_scalar("SELECT COALESCE(import_mode, '') FROM grabbed_torrents WHERE id = ?")
        .bind(fx.grab_id)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

async fn logged(fx: &ImportFixture, like: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE ?")
        .bind(like)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

/// A pack of three videos, of which the library takes two. The grab ended as
/// imported in part, and nobody came back for the third.
#[tokio::test]
async fn the_rest_of_a_pack_is_imported_once_the_library_takes_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[Group] Show Title - OVA 01 (1080p).mkv",
        "[Group] Show Title - 01 (1080p).mkv",
        "[Group] Show Title - 02 (1080p).mkv",
    ];
    let title = "[Group] Show Title - 01-02 (1080p)";
    for mode in ["hardlink", "copy", "move"] {
        let hash = format!("rest{mode}");
        let mut fx = seed_import_fixture(&hash, title, &[1, 2], true, &files).await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12")
            .execute(&fx.db)
            .await
            .unwrap();
        sqlx::query("UPDATE config SET post_processing_mode = ?")
            .bind(mode)
            .execute(&fx.db)
            .await
            .unwrap();
        fx.seed_grab_tags(title, &[1, 2]).await;
        write_sources(&fx, &files);
        let locked = show_dir(&fx).join("Specials");
        std::fs::create_dir_all(&locked).unwrap();
        chmod(&locked, 0o555);
        if std::fs::write(locked.join("probe"), b"").is_ok() {
            return;
        }

        post_processing::run_once(&fx.state).await;
        assert_waits(&fx, &hash, mode).await;
        let both = ["Show Title - S01E01.mkv", "Show Title - S01E02.mkv"];
        assert_eq!(landed(&fx), both, "{mode}");

        // A custom script encodes an episode in place while the rest waits.
        let first = show_dir(&fx).join("Season 01").join(both[0]);
        std::fs::remove_file(&first).unwrap();
        std::fs::write(&first, b"smaller").unwrap();
        fx.restart_with_a_damaged_download(&hash, &files).await;
        library_refuses::test_seams::forget(fx.grab_id);
        post_processing::run_once(&fx.state).await;
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");

        chmod(&locked, 0o755);
        post_processing::run_once(&fx.state).await;
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(import_mode(&fx).await, mode, "{mode}: the pack is whole");
        assert_eq!(landed(&fx), both, "{mode}");
        assert!(locked.join("Show Title - S00E01.mkv").exists(), "{mode}");
        assert_eq!(std::fs::read(&first).unwrap(), b"smaller", "{mode}");
        assert_eq!(logged(&fx, "Imported S01E0%").await, 2, "{mode}: once each");
        let mut sources = grabbed_torrents::get_imported_source_paths(&fx.db, fx.grab_id).await;
        sources.sort();
        let mut all: Vec<String> = files
            .iter()
            .map(|name| fx.source_dir.join(name).display().to_string())
            .collect();
        all.sort();
        assert_eq!(sources, all, "{mode}");
    }
}

/// The disk fills up in the middle of a pack, one file of which is damaged.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_disk_that_fills_up_in_a_pack_is_waited_for() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files: Vec<String> = (1..=4)
        .map(|n| format!("[Group] Show Title - 0{n} (1080p).mkv"))
        .collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let title = "[Group] Show Title - 01-04 (1080p)";
    let fx = seed_import_fixture("fullpack", title, &[1, 2, 3, 4], true, &files).await;
    sqlx::query("UPDATE config SET post_processing_mode = 'copy'")
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);
    // Episode 2 can't be copied, wherever to.
    std::fs::remove_file(fx.source_dir.join(files[1])).unwrap();
    std::fs::create_dir(fx.source_dir.join(files[1])).unwrap();
    let season = show_dir(&fx).join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    let staged = season.join("Show Title - S01E03.mkv.ryokan-tmp");
    std::os::unix::fs::symlink("/dev/full", &staged).unwrap();

    for _ in 0..2 {
        post_processing::run_once(&fx.state).await;
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
        assert_eq!(landed(&fx), ["Show Title - S01E01.mkv"]);
        assert_eq!(said(&fx).await, (1, 1), "the full disk and the bad file");
    }
    let full = format!("the disk with {} is full", season.display());
    assert_eq!(
        logged(&fx, &format!("Import waiting for '{title}': {full}")).await,
        1
    );
    let waiting = library_refuses::waiting(&fx.db).await;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].torrent_name, title);
    assert_eq!(waiting[0].why, full);
    let page = crate::handlers::downloads::downloads_queue(axum::extract::State(fx.state.clone()));
    assert!(page.await.0.contains(&format!("Import waiting: {full}.")));

    library_refuses::test_seams::age(fx.grab_id, Duration::from_secs(15 * 60));
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(import_mode(&fx).await, "partial", "episode 2 is not there");
    assert_eq!(
        landed(&fx),
        [
            "Show Title - S01E01.mkv",
            "Show Title - S01E03.mkv",
            "Show Title - S01E04.mkv"
        ]
    );
    assert_eq!(logged(&fx, "Imported S01E0%").await, 3);
    assert_eq!(logged(&fx, "File op failed%").await, 1);
    assert!(library_refuses::waiting(&fx.db).await.is_empty());
}

/// A download Ryokan can't read is the download's fault, whatever the
/// error: it fails as before.
#[tokio::test]
async fn a_source_that_cannot_be_read_still_fails() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("lockedsource", TITLE, &[1], false, &[FILE]).await;
    sqlx::query("UPDATE config SET post_processing_mode = 'copy'")
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &[FILE]);
    let source = fx.source_dir.join(FILE);
    chmod(&source, 0o000);
    if std::fs::read(&source).is_ok() {
        return;
    }

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "failed");
    assert_eq!(landed(&fx), Vec::<String>::new());
}

/// The user answers "the library can't take it" by pointing the
/// media root at a folder that works.
#[tokio::test]
async fn a_new_media_root_ends_the_wait() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("newroot", TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);
    let locked = show_dir(&fx).join("Season 01");
    std::fs::create_dir_all(&locked).unwrap();
    chmod(&locked, 0o555);
    post_processing::run_once(&fx.state).await;
    assert_waits(&fx, "newroot", "locked").await;

    let new_root = tempfile::TempDir::new().unwrap();
    sqlx::query("UPDATE config SET media_root = ?")
        .bind(new_root.path().to_str().unwrap())
        .execute(&fx.db)
        .await
        .unwrap();
    for _ in 0..3 {
        post_processing::run_once(&fx.state).await;
    }
    let in_new = new_root.path().join("Show Title").join("Season 01");
    let state = state_and_reason(&fx.db, fx.grab_id).await;
    chmod(&locked, 0o755);
    assert_eq!(state.0, "imported", "{state:?} in_new={}", in_new.exists());
}

/// Copy found the disk full, and the user switches to a new disk.
#[tokio::test]
async fn a_new_media_root_ends_the_wait_for_room() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("newdisk", TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);
    library_refuses::test_seams::found_no_room(fx.grab_id, &show_dir(&fx).join("Season 01")).await;
    let new_root = tempfile::TempDir::new().unwrap();
    sqlx::query("UPDATE config SET media_root = ?")
        .bind(new_root.path().to_str().unwrap())
        .execute(&fx.db)
        .await
        .unwrap();
    library_refuses::test_seams::age(fx.grab_id, Duration::from_secs(3600));
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
}

/// The season folder's template changed, so the file goes to a
/// folder that works. Hours pass, as aged below.
#[tokio::test]
async fn a_new_season_folder_name_ends_the_wait() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("newseason", TITLE, &[1], false, &[FILE]).await;
    write_sources(&fx, &[FILE]);
    let locked = show_dir(&fx).join("Season 01");
    std::fs::create_dir_all(&locked).unwrap();
    chmod(&locked, 0o555);
    post_processing::run_once(&fx.state).await;
    assert_waits(&fx, "newseason", "locked").await;
    sqlx::query("UPDATE config SET season_folder_format = 'S{season.number:00}'")
        .execute(&fx.db)
        .await
        .unwrap();
    for _ in 0..3 {
        library_refuses::test_seams::age(fx.grab_id, Duration::from_secs(15 * 60));
        post_processing::run_once(&fx.state).await;
        if state_and_reason(&fx.db, fx.grab_id).await.0 == "imported" {
            break;
        }
    }
    let state = state_and_reason(&fx.db, fx.grab_id).await;
    chmod(&locked, 0o755);
    assert_eq!(state.0, "imported", "{state:?}");
}
