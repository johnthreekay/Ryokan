//! An upgrade whose old file can't leave the library now: a recycle bin on
//! a share that is down, one set to the library itself, a folder that isn't
//! Ryokan's to write. The release did nothing wrong, so the download waits
//! and is imported once the old file can go.

use std::path::{Path, PathBuf};

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, landed, library_bodies, write_library_episode};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::models::grabbed_torrents;
use crate::services::post_processing::{self, retire};
use crate::services::recycle;

const NEW_BODY: &str = "video content";

async fn use_bin(fx: &ImportFixture, bin: &Path) {
    sqlx::query("UPDATE config SET recycle_bin_path = ? WHERE id = 1")
        .bind(bin.to_string_lossy().into_owned())
        .execute(&fx.db)
        .await
        .unwrap();
}

/// A bin that can't be made, since its path runs through a file. Returns
/// the file: with it gone the bin works.
async fn use_broken_bin(fx: &ImportFixture) -> PathBuf {
    let blocker = fx.media_root.path().join("not-a-folder");
    std::fs::write(&blocker, b"x").unwrap();
    use_bin(fx, &blocker.join("recycle")).await;
    blocker
}

async fn lines(fx: &ImportFixture, like: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE ?")
        .bind(like)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

async fn assert_waiting(fx: &ImportFixture, hash: &str) {
    let (state, reason, seen) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("pending", ""));
    assert_eq!(seen, None, "this wait is no stall of the download's");
    assert!(
        !grabbed_torrents::is_blocklisted(&fx.db, hash)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn an_upgrade_waits_for_the_recycle_bin_and_then_lands() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01 (1080p).mkv"];
    let title = "[G] Show Title - 01 (1080p)";
    let fx = seed_import_fixture("binwaits", title, &[1], false, &files).await;
    write_sources(&fx, &files);
    let old = write_library_episode(&fx, 1);
    let blocker = use_broken_bin(&fx).await;

    post_processing::run_once(&fx.state).await;
    assert_eq!(std::fs::read_to_string(&old).unwrap(), OLD_BODY);
    assert_waiting(&fx, "binwaits").await;

    // A disk that failed takes longer to replace than a stalled download is
    // given.
    sqlx::query("UPDATE grabbed_torrents SET completed_seen_at = datetime('now', '-48 hours')")
        .execute(&fx.db)
        .await
        .unwrap();
    post_processing::run_once(&fx.state).await;
    assert_waiting(&fx, "binwaits").await;
    assert_eq!(
        lines(&fx, "Import waiting for%can't be moved out%").await,
        1,
        "said once, not on every pass"
    );

    std::fs::remove_file(&blocker).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![NEW_BODY]);
    let entries = recycle::list_entries(blocker.join("recycle").to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(entries.len(), 1, "the old file is in the bin");
}

/// Episode 1 has no file yet. Filed alone it would leave the pack imported
/// in part, and episode 2 is then never come back for.
#[tokio::test]
async fn a_pack_waits_whole_for_the_recycle_bin() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - 01 (1080p).mkv",
        "[G] Show Title - 02 (1080p).mkv",
    ];
    let title = "[G] Show Title - 01-02 (1080p)";
    let fx = seed_import_fixture("binpack", title, &[1, 2], true, &files).await;
    write_sources(&fx, &files);
    write_library_episode(&fx, 2);
    let blocker = use_broken_bin(&fx).await;

    post_processing::run_once(&fx.state).await;
    assert_waiting(&fx, "binpack").await;
    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);

    std::fs::remove_file(&blocker).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![NEW_BODY, NEW_BODY]);
}

/// `02.mkv` says nothing alone, and is episode 2 where the template gives it
/// that name. The pack replaces it, so it waits for the bin before episode 1
/// is filed.
#[tokio::test]
async fn a_pack_waits_for_an_old_file_only_the_template_names() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (i, (template, old)) in [
        ("{episode.number:00}{ext}", "02.mkv"),
        (
            "{episode.number:00} [{quality.full}]{ext}",
            "02 [480p WEB-DL].mkv",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let hash = format!("binunread{i}");
        let title = "[G] Show Title - 01-02 (1080p)";
        let fx = seed_import_fixture(&hash, title, &[1, 2], true, &PACK).await;
        write_sources(&fx, &PACK);
        sqlx::query("UPDATE config SET episode_file_format = ? WHERE id = 1")
            .bind(template)
            .execute(&fx.db)
            .await
            .unwrap();
        let held = write_library_episode(&fx, 2);
        std::fs::rename(&held, held.with_file_name(old)).unwrap();
        let blocker = use_broken_bin(&fx).await;

        post_processing::run_once(&fx.state).await;
        assert_waiting(&fx, &hash).await;
        assert_eq!(library_bodies(&fx), vec![OLD_BODY], "{old}");

        std::fs::remove_file(&blocker).unwrap();
        post_processing::run_once(&fx.state).await;
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(library_bodies(&fx), vec![NEW_BODY, NEW_BODY], "{old}");
    }
}

#[tokio::test]
async fn a_new_episode_needs_no_recycle_bin() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - 02 (1080p).mkv",
        "[G] Show Title - 03 (1080p).mkv",
    ];
    let title = "[G] Show Title - 02-03 (1080p)";
    let fx = seed_import_fixture("binnotneeded", title, &[2, 3], true, &files).await;
    write_sources(&fx, &files);
    write_library_episode(&fx, 1);
    use_broken_bin(&fx).await;

    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![OLD_BODY, NEW_BODY, NEW_BODY]);
}

const PACK: [&str; 2] = [
    "[G] Show Title - 01 (1080p).mkv",
    "[G] Show Title - 02 (1080p).mkv",
];

/// A finished pack of episodes 1 and 2, with a file of episode 1 in the
/// library and a bin that is down. Returns that file.
async fn half_new_pack(hash: &str) -> (ImportFixture, PathBuf) {
    let title = "[G] Show Title - 01-02 (1080p)";
    let fx = seed_import_fixture(hash, title, &[1, 2], true, &PACK).await;
    write_sources(&fx, &PACK);
    let held = write_library_episode(&fx, 1);
    use_broken_bin(&fx).await;
    (fx, held)
}

async fn run_sql(fx: &ImportFixture, sql: &'static str) {
    sqlx::query(sql).execute(&fx.db).await.unwrap();
}

/// Episode 1 stays as it is whatever the bin does, so episode 2 does not
/// wait for the bin.
async fn assert_only_the_new_episode_lands(fx: &ImportFixture, held: &str) {
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(fx), vec![held, NEW_BODY]);
    assert_eq!(lines(fx, "Import waiting for%").await, 0);
}

#[tokio::test]
async fn a_pack_with_an_episode_that_is_there_already_needs_no_bin() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, held) = half_new_pack("binlinked").await;
    std::fs::remove_file(&held).unwrap();
    std::fs::hard_link(fx.source_dir.join(PACK[0]), &held).unwrap();
    assert_only_the_new_episode_lands(&fx, NEW_BODY).await;

    // The same bytes in a file of its own, as between two disks.
    let (fx, held) = half_new_pack("bincopied").await;
    std::fs::copy(fx.source_dir.join(PACK[0]), &held).unwrap();
    assert_only_the_new_episode_lands(&fx, NEW_BODY).await;
}

/// The commentary kept beside an episode is not among the files a pack
/// replaces, so the pack does not wait to retire it. The episode's own file
/// stays too here: `01.mkv` does not say which show it is of.
#[tokio::test]
async fn a_pack_waits_for_no_commentary_beside_its_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    const COPY: &str = "Show Title - S01E01 [Commentary].mkv";
    let commentary = "the commentary";

    let (fx, held) = half_new_pack("bincommentary").await;
    std::fs::rename(&held, held.with_file_name("01.mkv")).unwrap();
    std::fs::write(held.with_file_name(COPY), commentary).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        library_bodies(&fx),
        vec![OLD_BODY, commentary, NEW_BODY, NEW_BODY]
    );

    // The pack holds the commentary, and the library has it already.
    let (fx, held) = half_new_pack("bincommentaryagain").await;
    std::fs::hard_link(fx.source_dir.join(PACK[0]), held.with_file_name(COPY)).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![NEW_BODY, OLD_BODY, NEW_BODY]);

    // Alone it is the episode's file: the pack replaces it, once it can go.
    let (fx, held) = half_new_pack("binlonecommentary").await;
    std::fs::rename(&held, held.with_file_name(COPY)).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_waiting(&fx, "binlonecommentary").await;
    use_bin(&fx, &fx.media_root.path().join("bin")).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(library_bodies(&fx), vec![NEW_BODY, NEW_BODY]);
}

/// The bin gets the episode's old file and not its commentary, also where
/// the old file has another name than the new one.
#[tokio::test]
async fn a_pack_leaves_the_commentary_beside_the_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, old) in [
        ("packcommentary1", "Show Title - S01E01.mkv"),
        ("packcommentary2", "Show Title - S01E01 [DVD 480p].mkv"),
    ] {
        let (fx, held) = half_new_pack(hash).await;
        std::fs::rename(&held, held.with_file_name(old)).unwrap();
        let copy = held.with_file_name("Show Title - S01E01 - Commentary.mkv");
        std::fs::write(&copy, "the commentary").unwrap();
        let bin = fx.media_root.path().join("bin");
        use_bin(&fx, &bin).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert!(copy.exists(), "the commentary went with {old}");
        assert_eq!(
            library_bodies(&fx),
            vec!["the commentary", NEW_BODY, NEW_BODY]
        );
        let entries = recycle::list_entries(bin.to_str().unwrap()).await.unwrap();
        assert_eq!(entries.len(), 1);
    }
}

#[tokio::test]
async fn an_automatic_pack_that_may_not_replace_the_file_needs_no_bin() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _) = half_new_pack("binnoupgrades").await;
    run_sql(&fx, "UPDATE grabbed_torrents SET automatic = 1").await;
    run_sql(&fx, "UPDATE series SET allow_upgrades = 0").await;
    assert_only_the_new_episode_lands(&fx, OLD_BODY).await;

    let (fx, _) = half_new_pack("binpinned").await;
    run_sql(&fx, "UPDATE grabbed_torrents SET automatic = 1").await;
    run_sql(
        &fx,
        "INSERT INTO episode_quality_tags (series_id, episode_number, quality_tag, \
         release_title, state, manual_override) \
         SELECT id, 1, 'BD-1080p', '', 'completed', 1 FROM series",
    )
    .await;
    assert_only_the_new_episode_lands(&fx, OLD_BODY).await;

    // Nor does one the batch search found.
    let (fx, _) = half_new_pack("binbatchsearch").await;
    let found = "UPDATE grabbed_torrents SET automatic = 3";
    run_sql(&fx, found).await;
    assert!(grabbed_torrents::is_found_by_batch_search(&fx.db, fx.grab_id).await);
    run_sql(&fx, "UPDATE series SET allow_upgrades = 0").await;
    assert_only_the_new_episode_lands(&fx, OLD_BODY).await;

    // A person's pick replaces it, so it does wait.
    let (fx, _) = half_new_pack("binpicked").await;
    run_sql(&fx, "UPDATE series SET allow_upgrades = 0").await;
    post_processing::run_once(&fx.state).await;
    assert_waiting(&fx, "binpicked").await;
}

#[tokio::test]
async fn a_pack_that_covers_less_than_the_file_needs_no_bin() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - 02 (1080p).mkv",
        "[G] Show Title - 03 (1080p).mkv",
    ];
    let title = "[G] Show Title - 02-03 (1080p)";
    let fx = seed_import_fixture("binwider", title, &[2, 3], true, &files).await;
    write_sources(&fx, &files);
    let season = fx.media_root.path().join("Show Title/Season 01");
    std::fs::create_dir_all(&season).unwrap();
    std::fs::write(season.join("Show Title - S01E01-E02.mkv"), OLD_BODY).unwrap();
    use_broken_bin(&fx).await;
    assert_only_the_new_episode_lands(&fx, OLD_BODY).await;
}

#[tokio::test]
async fn an_upgrade_waits_while_the_bin_is_the_library_itself() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01 (1080p).mkv"];
    let title = "[G] Show Title - 01 (1080p)";
    let fx = seed_import_fixture("binisroot", title, &[1], false, &files).await;
    write_sources(&fx, &files);
    write_library_episode(&fx, 1);
    use_bin(&fx, fx.media_root.path()).await;

    post_processing::run_once(&fx.state).await;
    assert_waiting(&fx, "binisroot").await;
    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);

    use_bin(&fx, Path::new("")).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![NEW_BODY]);
}

/// A refusal that shows only once the new file is staged. The next pass
/// does not stage it again: that can be a copy of gigabytes, each minute.
#[cfg(unix)]
#[tokio::test]
async fn an_old_file_in_a_locked_folder_is_not_tried_on_every_pass() {
    use std::os::unix::fs::PermissionsExt;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01 (1080p).mkv"];
    let title = "[G] Show Title - 01 (1080p)";
    let fx = seed_import_fixture("binlocked", title, &[1], false, &files).await;
    write_sources(&fx, &files);
    let series = fx.media_root.path().join("Show Title");
    let locked = series.join("Season 1");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::create_dir_all(series.join("Season 01")).unwrap();
    let old = locked.join("Show Title - 01.mkv");
    std::fs::write(&old, OLD_BODY).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Root writes anywhere, so there is nothing to refuse.
    let refuses = std::fs::write(locked.join("probe"), b"").is_err();

    if refuses {
        post_processing::run_once(&fx.state).await;
        post_processing::run_once(&fx.state).await;
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !refuses {
        return;
    }

    assert_waiting(&fx, "binlocked").await;
    assert_eq!(std::fs::read_to_string(&old).unwrap(), OLD_BODY);
    assert_eq!(landed(&fx), Vec::<String>::new());
    assert_eq!(
        std::fs::read_dir(series.join("Season 01")).unwrap().count(),
        0,
        "nothing staged is left"
    );
    assert_eq!(
        lines(&fx, "Upgrade for%the old file could not be recycled").await,
        1,
        "tried once"
    );
}

/// The first two of three old files are locked. The pack stops at the first
/// one: going on would land episode 3 alone, or copy a whole season on each
/// try when all of them are locked.
#[cfg(unix)]
#[tokio::test]
async fn a_pack_stops_at_the_first_old_file_that_will_not_go() {
    use std::os::unix::fs::PermissionsExt;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [PACK[0], PACK[1], "[G] Show Title - 03 (1080p).mkv"];
    let title = "[G] Show Title - 01-03 (1080p)";
    let fx = seed_import_fixture("binlockedpack", title, &[1, 2, 3], true, &files).await;
    write_sources(&fx, &files);
    write_library_episode(&fx, 3);
    let locked = fx.media_root.path().join("Show Title/Season 1");
    std::fs::create_dir_all(&locked).unwrap();
    for name in ["Show Title - 01.mkv", "Show Title - 02.mkv"] {
        std::fs::write(locked.join(name), OLD_BODY).unwrap();
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    // Root writes anywhere, so there is nothing to refuse.
    let refuses = std::fs::write(locked.join("probe"), b"").is_err();

    if refuses {
        post_processing::run_once(&fx.state).await;
        post_processing::run_once(&fx.state).await;
    }
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !refuses {
        return;
    }
    assert_waiting(&fx, "binlockedpack").await;
    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);
    assert_eq!(
        lines(&fx, "Upgrade for%the old file could not be recycled").await,
        1,
        "one file staged, once"
    );

    retire::retry_all();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![NEW_BODY, NEW_BODY, NEW_BODY]);
    assert_eq!(std::fs::read_dir(&locked).unwrap().count(), 0);
}
