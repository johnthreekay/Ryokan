use super::*;
use crate::models::grabbed_torrents;
use crate::services::source;
use crate::test_support::{in_memory_pool, seed_series};

const TITLE: &str = "Yoru no Kurage wa Oyogenai";
const RELEASE: &str = "[SubsPlease] Yoru no Kurage wa Oyogenai - 01 (1080p) [D98B8FB9].mkv";

/// A mount point with the library's folder under it, and one series.
struct Library {
    db: SqlitePool,
    cfg: config::Config,
    series_id: i64,
    disk: tempfile::TempDir,
}

impl Library {
    async fn new() -> Self {
        let db = in_memory_pool().await;
        let disk = tempfile::tempdir().unwrap();
        let root = disk.path().join("anime");
        std::fs::create_dir(&root).unwrap();
        let cfg = config::Config {
            media_root: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        config::save_config(&db, &cfg).await.unwrap();
        let series_id = seed_series(&db, 1, TITLE).await;
        Library {
            db,
            cfg,
            series_id,
            disk,
        }
    }

    fn root(&self) -> std::path::PathBuf {
        self.disk.path().join("anime")
    }

    fn away(&self) -> std::path::PathBuf {
        self.disk.path().join("anime.nas")
    }

    /// The share is gone: an empty folder is where it was.
    fn unmount(&self) {
        std::fs::rename(self.root(), self.away()).unwrap();
        std::fs::create_dir(self.root()).unwrap();
    }

    fn mount_again(&self) {
        std::fs::remove_dir_all(self.root()).unwrap();
        std::fs::rename(self.away(), self.root()).unwrap();
    }

    /// Episode 1 in the library and on record, as an import leaves it.
    async fn import_the_first_episode(&self) {
        let folder = self.root().join(TITLE);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(RELEASE), b"video").unwrap();
        let grab = grabbed_torrents::record_grab(
            &self.db,
            &"a1".repeat(20),
            RELEASE,
            self.series_id,
            &[1],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        crate::test_support::mark_imported(&self.db, grab)
            .await
            .unwrap();
        episode_tags::record_grab(
            &self.db,
            self.series_id,
            1,
            &source::classify_release_sync(RELEASE, None),
            RELEASE,
            "",
            5,
            false,
        )
        .await
        .unwrap();
        episode_tags::mark_completed(&self.db, self.series_id, &[1])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(&self.db, self.series_id, 1, RELEASE, 5)
            .await
            .unwrap();
    }

    /// Folders for `count` more series.
    fn add_folders(&self, count: usize) {
        for n in 1..=count {
            std::fs::create_dir(self.root().join(format!("Show {n}"))).unwrap();
        }
    }

    async fn is_there(&self) -> bool {
        media_root_is_there(&self.db, &self.cfg).await
    }

    async fn held(&self) -> (Vec<i32>, bool) {
        let held = held_files(&self.db, &self.cfg, self.series_id, TITLE, 12).await;
        let mut episodes: Vec<i32> = held.files.present_episodes().into_iter().collect();
        episodes.sort_unstable();
        assert_eq!(
            held.unseen.is_some(),
            !held.files.unclear_episodes().is_empty()
        );
        (episodes, held.unseen.is_some())
    }
}

#[tokio::test]
async fn an_empty_folder_in_the_librarys_place_is_not_the_library() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    assert!(lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], false));

    lib.unmount();
    assert!(!lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], true));

    // The bin Ryokan makes inside the root does not fill it.
    for bin in [".recycle", "Recycle Bin/ryokan"] {
        let bin = lib.root().join(bin);
        std::fs::create_dir_all(&bin).unwrap();
        let cfg = config::Config {
            recycle_bin_path: bin.to_string_lossy().into_owned(),
            ..lib.cfg.clone()
        };
        assert!(!media_root_is_there(&lib.db, &cfg).await, "{bin:?}");
        std::fs::remove_dir_all(&bin).unwrap();
    }
    let _ = std::fs::remove_dir(lib.root().join("Recycle Bin"));

    lib.mount_again();
    assert!(lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], false));
}

/// An install that has not looked at its root before, started while the
/// share is away.
#[tokio::test]
async fn an_empty_root_never_seen_before_is_not_the_library_either() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.unmount();
    assert!(!lib.is_there().await);
    // The way out for a library that is empty on purpose.
    std::fs::create_dir(lib.root().join("New")).unwrap();
    assert!(lib.is_there().await);
    std::fs::remove_dir(lib.root().join("New")).unwrap();
    assert!(lib.is_there().await);
}

/// The same install, and a backup that runs before the share is back makes
/// its folder in the mount point.
#[tokio::test]
async fn a_backup_made_while_the_share_is_away_does_not_fill_the_root() {
    let mut lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.unmount();
    let backups = lib.root().join("backups");
    lib.cfg.backup_directory = backups.to_string_lossy().into_owned();
    crate::services::backup::make_backup_dir(&backups, &lib.cfg.media_root).unwrap();
    std::fs::write(backups.join("ryokan-backup.zip"), b"zip").unwrap();
    assert!(!lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], true));

    lib.mount_again();
    assert!(lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], false));
}

/// Backups can go to the media root itself. Their archives lie among the
/// series then, one more a day.
#[tokio::test]
async fn backups_in_the_root_itself_do_not_fill_it() {
    use crate::services::backup::{BackupKind, backup_file_name, make_backup_dir};
    for seen_before in [false, true] {
        let mut lib = Library::new().await;
        lib.cfg.backup_directory = lib.cfg.media_root.clone();
        lib.import_the_first_episode().await;
        lib.add_folders(2);
        if seen_before {
            assert!(lib.is_there().await);
        }

        lib.unmount();
        make_backup_dir(&lib.root(), &lib.cfg.media_root).unwrap();
        let day = 24 * 60 * 60;
        for name in [
            backup_file_name(BackupKind::Scheduled, 1_797_900_000),
            backup_file_name(BackupKind::Scheduled, 1_797_900_000 + day),
            backup_file_name(BackupKind::PreRestore, 1_797_900_000 + day + 60),
            // The one being written.
            backup_file_name(BackupKind::Scheduled, 1_797_900_000 + 2 * day) + ".partial",
        ] {
            std::fs::write(lib.root().join(name), b"archive").unwrap();
            assert!(!lib.is_there().await, "seen before: {seen_before}");
        }
        assert_eq!(lib.held().await, (vec![1], true));

        lib.mount_again();
        assert!(lib.is_there().await);
        assert_eq!(lib.held().await, (vec![1], false));
    }
}

/// The backup folder and the recycle bin can be set by a path that does not
/// start with the media root's and still leads into it.
#[cfg(unix)]
#[tokio::test]
async fn an_own_folder_in_the_root_is_known_by_any_path() {
    use std::os::unix::fs::symlink;
    for below in ["backups", "ryokan/backups"] {
        for by in ["a link", "dots", "the root is the link"] {
            for is_bin in [false, true] {
                let what = format!("{below}, {by}, bin: {is_bin}");
                let mut lib = Library::new().await;
                lib.import_the_first_episode().await;
                lib.unmount();
                let link = lib.disk.path().join("nas");
                symlink(lib.root(), &link).unwrap();
                let own = match by {
                    "a link" => link.join(below),
                    "dots" => lib.root().join("../anime").join(below),
                    _ => {
                        lib.cfg.media_root = link.to_string_lossy().into_owned();
                        lib.root().join(below)
                    }
                };
                // The folder is not made yet.
                let set = own.to_string_lossy().into_owned();
                if is_bin {
                    lib.cfg.recycle_bin_path = set;
                } else {
                    lib.cfg.backup_directory = set;
                }
                assert!(!lib.is_there().await, "{what}");

                crate::services::backup::make_backup_dir(&own, &lib.cfg.media_root).unwrap();
                assert!(!lib.is_there().await, "{what}");
                assert_eq!(lib.held().await, (vec![1], true), "{what}");

                // A series beside it is a library.
                std::fs::create_dir(lib.root().join("New")).unwrap();
                assert!(lib.is_there().await, "{what}");
            }
        }
    }
}

/// A library of one show, kept on the disk the backups go to and linked
/// into the root.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_show_beside_the_backups_is_not_an_own_folder() {
    let mut lib = Library::new().await;
    lib.import_the_first_episode().await;
    let other_disk = lib.disk.path().join("other-disk");
    std::fs::rename(lib.root().join(TITLE), &other_disk).unwrap();
    std::os::unix::fs::symlink(&other_disk, lib.root().join(TITLE)).unwrap();
    let backups = other_disk.join("backups");
    std::fs::create_dir(&backups).unwrap();
    lib.cfg.backup_directory = backups.to_string_lossy().into_owned();
    assert!(lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], false));
}

#[tokio::test]
async fn a_library_emptied_by_hand_is_still_the_library() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    assert!(lib.is_there().await);
    std::fs::remove_dir_all(lib.root().join(TITLE)).unwrap();
    assert!(lib.is_there().await);
    assert_eq!(lib.held().await, (vec![], false));
}

#[tokio::test]
async fn an_empty_folder_set_as_the_new_media_root_is_the_library() {
    let mut lib = Library::new().await;
    lib.import_the_first_episode().await;
    assert!(lib.is_there().await);
    let moved_to = lib.disk.path().join("new");
    std::fs::create_dir(&moved_to).unwrap();
    lib.cfg.media_root = moved_to.to_string_lossy().into_owned();
    assert!(lib.is_there().await);
}

#[tokio::test]
async fn an_empty_root_with_nothing_on_record_is_a_new_library() {
    let lib = Library::new().await;
    assert!(lib.is_there().await);
    lib.unmount();
    assert!(lib.is_there().await);
}

#[tokio::test]
async fn a_missing_root_is_not_the_library() {
    let lib = Library::new().await;
    std::fs::remove_dir(lib.root()).unwrap();
    assert!(!lib.is_there().await);
    assert!(!lib.root().exists());
}

/// A series folder deleted by hand beside others is missing episodes. A
/// link in its place that leads nowhere is a disk that went away.
#[cfg(unix)]
#[tokio::test]
async fn only_a_series_folder_that_is_gone_says_its_episodes_are() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    std::fs::create_dir(lib.root().join("Another Show")).unwrap();
    std::fs::remove_dir_all(lib.root().join(TITLE)).unwrap();
    assert_eq!(lib.held().await, (vec![], false));

    let other_disk = lib.disk.path().join("other-disk").join(TITLE);
    std::os::unix::fs::symlink(&other_disk, lib.root().join(TITLE)).unwrap();
    assert_eq!(lib.held().await, (vec![1], true));

    std::fs::create_dir_all(&other_disk).unwrap();
    assert_eq!(lib.held().await, (vec![], false));
}

/// The mount point still holds a series that was imported into it while the
/// share was away once before.
#[tokio::test]
async fn a_leftover_under_the_mount_point_is_not_the_library() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.add_folders(5);
    assert!(lib.is_there().await);

    lib.unmount();
    std::fs::create_dir(lib.root().join("Leftover")).unwrap();
    assert!(!lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], true));

    lib.mount_again();
    assert!(lib.is_there().await);
    assert_eq!(lib.held().await, (vec![1], false));
}

/// The first look of all was at the leftover. The library it is taken for
/// then does not lock the real one out.
#[tokio::test]
async fn the_library_is_taken_over_a_leftover_that_was_seen_first() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.add_folders(5);
    lib.unmount();
    std::fs::create_dir(lib.root().join("Leftover")).unwrap();
    assert!(lib.is_there().await);
    lib.mount_again();
    assert!(lib.is_there().await);
    lib.unmount();
    std::fs::create_dir(lib.root().join("Leftover")).unwrap();
    assert!(!lib.is_there().await);
}

/// Another disk at the same path that holds most of the library, and most
/// of a library deleted by hand.
#[tokio::test]
async fn a_moved_or_a_tidied_library_is_still_the_library() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.add_folders(5);
    assert!(lib.is_there().await);
    lib.unmount();
    lib.add_folders(4);
    assert!(lib.is_there().await);

    for n in 1..=3 {
        std::fs::remove_dir(lib.root().join(format!("Show {n}"))).unwrap();
    }
    assert!(lib.is_there().await);
}

/// Only the folder that was shown is accepted, unless the library is back.
#[tokio::test]
async fn accepting_a_doubted_root_takes_the_folder_that_was_shown() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.add_folders(5);
    assert!(lib.is_there().await);
    assert_eq!(doubted(&lib.db, &lib.cfg).await, None);

    lib.unmount();
    lib.add_folders(2);
    let shown = doubted(&lib.db, &lib.cfg).await.unwrap();
    assert_eq!(shown.entries, 2);
    assert!(!lib.is_there().await, "asking takes nothing");
    std::fs::create_dir(lib.root().join("Another")).unwrap();
    assert!(accept(&lib.db, &lib.cfg, &shown).await.is_err());
    assert!(!lib.is_there().await);

    lib.mount_again();
    accept(&lib.db, &lib.cfg, &shown).await.unwrap();
    assert!(lib.is_there().await);

    lib.unmount();
    lib.add_folders(2);
    assert!(!lib.is_there().await);
    let shown = doubted(&lib.db, &lib.cfg).await.unwrap();
    accept(&lib.db, &lib.cfg, &shown).await.unwrap();
    assert!(lib.is_there().await);
    assert_eq!(lib.held().await, (vec![], false), "episode 1 is missing");
}

/// Another path saved in between says the folder is right too.
#[tokio::test]
async fn a_media_root_that_was_set_again_is_the_library() {
    let lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.add_folders(5);
    assert!(lib.is_there().await);
    lib.unmount();
    assert!(!lib.is_there().await);

    // A save that leaves the path as it is changes nothing.
    config::save_config(&lib.db, &lib.cfg).await.unwrap();
    assert!(!lib.is_there().await);

    for other in ["", "/none"] {
        let away = config::Config {
            media_root: other.to_string(),
            ..lib.cfg.clone()
        };
        config::save_config(&lib.db, &away).await.unwrap();
        config::save_config(&lib.db, &lib.cfg).await.unwrap();
        assert!(lib.is_there().await, "{other:?}");
        // The library as it was, and the empty folder again.
        lib.mount_again();
        assert!(lib.is_there().await);
        lib.unmount();
        assert!(!lib.is_there().await);
    }
}

/// With no media root a finished download stays in its client. It is not
/// downloaded again, and nothing is said about a mount.
#[tokio::test]
async fn no_media_root_is_no_unmounted_library() {
    let mut lib = Library::new().await;
    lib.import_the_first_episode().await;
    lib.cfg.media_root = String::new();
    config::save_config(&lib.db, &lib.cfg).await.unwrap();
    let held = held_files(&lib.db, &lib.cfg, lib.series_id, TITLE, 12).await;
    assert!(held.files.present_episodes().contains(&1));
    assert_eq!(held.unseen, None);
    let warned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE level = 'warn'")
        .fetch_one(&lib.db)
        .await
        .unwrap();
    assert_eq!(warned, 0);
}
