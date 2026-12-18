//! Where an import lands and which files it replaces (bug hunt
//! 2026-12-17, second round). Like `import_guards.rs`, each test
//! drives `run_once` over a real temp filesystem with only the
//! download client mocked:
//!
//!   * a media root that is not there is never created;
//!   * an upgrade retires the episode's old file wherever it sits in
//!     the series folder, and nothing that is not that episode's.

use crate::services::post_processing;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, landed, library_bodies, write_library_episode};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};

async fn set_media_root(fx: &ImportFixture, root: &std::path::Path) {
    sqlx::query("UPDATE config SET media_root = ? WHERE id = 1")
        .bind(root.to_string_lossy().to_string())
        .execute(&fx.db)
        .await
        .unwrap();
}

fn series_dir(fx: &ImportFixture) -> std::path::PathBuf {
    fx.media_root.path().join("Show Title")
}

/// Writes `rel` (a path below the series folder) with the body of a
/// file an earlier import left.
fn write_in_series(fx: &ImportFixture, rel: &str) -> std::path::PathBuf {
    let path = series_dir(fx).join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, OLD_BODY).unwrap();
    path
}

// ── The media root ───────────────────────────────────────────────────

/// The library share was not mounted: the mount point was there, the
/// folder under it was not. The import made the whole path on the
/// local disk and landed the episode in it.
#[tokio::test]
async fn a_missing_media_root_is_never_created() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01.mkv"];
    let fx = seed_import_fixture("norootmount", "[G] Show Title - 01", &[1], false, &files).await;
    write_sources(&fx, &files);
    let root = fx.media_root.path().join("nas").join("anime");
    std::fs::create_dir_all(root.parent().unwrap()).unwrap();
    set_media_root(&fx, &root).await;

    post_processing::run_once(&fx.state).await;

    assert!(!root.exists(), "the import created the media root");
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    let said: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message LIKE 'Import waiting for%media root%'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(said, 1, "the wait is not explained in the log");

    // Mounted again, the same grab imports, and the series folder is
    // made inside the root.
    std::fs::create_dir(&root).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(
        root.join("Show Title")
            .join("Season 01")
            .join("Show Title - S01E01.mkv")
            .is_file()
    );
}

// ── What an upgrade replaces ─────────────────────────────────────────

async fn import_episode_5(hash: &str) -> ImportFixture {
    let files = ["[New] Show Title - 05 (1080p).mkv"];
    let fx = seed_import_fixture(hash, "[New] Show Title - 05 (1080p)", &[5], false, &files).await;
    write_sources(&fx, &files);
    fx
}

/// A library kept flat: the episode's file sits in the series folder
/// itself. The import looked for the old file in the season folder
/// only, found none, and left two files for one episode.
#[tokio::test]
async fn an_upgrade_replaces_the_old_file_in_the_series_folder_itself() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = import_episode_5("upgradeflat").await;
    let old = write_in_series(&fx, "[OldGrp] Show Title - 05 (720p).mkv");

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
    assert!(!old.exists(), "the old file was left beside the new one");
}

/// A season folder named another way than the template renders it now
/// (Sonarr's `Season 1`, or a template edited after the first imports).
#[tokio::test]
async fn an_upgrade_replaces_the_old_file_in_a_season_folder_of_another_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = import_episode_5("upgradeseason").await;
    let old = write_in_series(&fx, "Season 1/Show Title - S01E05 - Old Name.mkv");
    let nfo = write_in_series(&fx, "Season 1/Show Title - S01E05 - Old Name.nfo");

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
    assert!(!old.exists(), "the old file was left in its own folder");
    assert!(!nfo.exists(), "the old file's sidecar was left behind");
}

/// Only the episode's own file goes: not a special with the same
/// number, another season's episode, an extra, or a neighbor.
#[tokio::test]
async fn an_upgrade_leaves_every_file_that_is_not_the_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = import_episode_5("upgradekeeps").await;
    let kept = [
        write_in_series(&fx, "Specials/Show Title - S00E05.mkv"),
        write_in_series(&fx, "Season 02/Show Title - S02E05.mkv"),
        write_in_series(&fx, "Extras/Show Title - 05 Preview.mkv"),
        write_in_series(&fx, "[OldGrp] Show Title - 04 (720p).mkv"),
        write_in_series(&fx, "[OldGrp] Show Title - 06 (720p).mkv"),
    ];

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
    for path in kept {
        assert!(path.exists(), "{} was removed", path.display());
    }
}

// ── A pack handed to a sibling series ────────────────────────────────

/// A pack grabbed for one series that also holds a sibling's episodes
/// (auto-expand's routes). The series it was grabbed for is removed,
/// and the grab's row goes to the sibling. The files no route names
/// any more were the removed series': they are not filed under the
/// sibling, where they used to fall back to as "the grab's series".
#[tokio::test]
async fn a_pack_handed_to_a_sibling_imports_only_the_siblings_files() {
    use crate::models::{grabbed_torrents, series};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Parent Show - 01.mkv", "[G] Show Title - 01.mkv"];
    let fx = seed_import_fixture(
        "handedover",
        "[G] Parent Show + Show Title",
        &[1],
        true,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    let parent = crate::test_support::seed_series(&fx.db, 2, "Parent Show").await;
    sqlx::query("UPDATE grabbed_torrents SET series_id = ? WHERE id = ?")
        .bind(parent)
        .bind(fx.grab_id)
        .execute(&fx.db)
        .await
        .unwrap();
    let route = |series_id, file: usize| grabbed_torrents::GrabSeriesRoute {
        grab_id: fx.grab_id,
        series_id,
        file_indices: vec![file],
        episode_numbers: vec![1],
        matched_subtitle: String::new(),
        episode_offset: 0,
    };
    grabbed_torrents::record_grab_series_routes(
        &fx.db,
        &[route(parent, 0), route(fx.series_id, 1)],
    )
    .await
    .unwrap();

    series::remove(&fx.db, parent).await.unwrap();
    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E01.mkv".to_string()]);
    assert!(
        !fx.media_root.path().join("Parent Show").exists(),
        "the removed series' file was imported"
    );
}

// ── A verdict given without a file list ──────────────────────────────

async fn stamp_unverifiable(fx: &ImportFixture, reason: &str, file_count: usize) {
    let detail = serde_json::json!({"reason": reason, "files": [], "file_count": file_count});
    crate::models::grabbed_torrents::stamp_verification(
        &fx.db,
        fx.grab_id,
        "unverifiable",
        &detail.to_string(),
    )
    .await
    .unwrap();
}

/// A magnet whose metadata took longer than the sweep waits for. The
/// sweep's "no metadata within the grace period" was stored like any
/// verdict, the import judges only a grab nobody has judged, and so
/// the files were never looked at: another show's episode was imported.
#[tokio::test]
async fn a_grab_the_sweep_gave_up_on_is_judged_when_its_files_are_there() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for reason in [
        "no metadata within the grace period",
        "download client error",
        "no download client for this grab",
    ] {
        let files = ["[X] Grisaia Phantom Trigger - 01 (BD 1080p).mkv"];
        let fx =
            seed_import_fixture("slowmagnet", "[G] Show Title - 01", &[1], false, &files).await;
        write_sources(&fx, &files);
        stamp_unverifiable(&fx, reason, 0).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(
            landed(&fx),
            Vec::<String>::new(),
            "{reason}: imported unjudged"
        );
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
        assert_eq!(
            crate::models::grabbed_torrents::get_verification(&fx.db, fx.grab_id)
                .await
                .as_deref(),
            Some("misgrab"),
            "{reason}"
        );
    }
}

/// A verdict reached by reading the files stays as it is: once judged,
/// a grab is not judged again.
#[tokio::test]
async fn a_verdict_reached_from_the_files_is_not_reopened() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[X] Grisaia Phantom Trigger - 01 (BD 1080p).mkv"];
    let fx = seed_import_fixture("judgedonce", "[G] Show Title - 01", &[1], false, &files).await;
    write_sources(&fx, &files);
    stamp_unverifiable(
        &fx,
        "file names share words with the series but do not match it",
        1,
    )
    .await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        crate::models::grabbed_torrents::get_verification(&fx.db, fx.grab_id)
            .await
            .as_deref(),
        Some("unverifiable")
    );
}

// ── Another season's files ───────────────────────────────────────────

/// A first season: its offset was worked out and is 0.
async fn mark_first_season(fx: &ImportFixture) {
    sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
}

/// A season 2 release grabbed for the first season (a pack, and a lone
/// file). `S02E01` was read as episode 1 of the series the grab named
/// and replaced the first season's own episode 1.
#[tokio::test]
async fn a_later_seasons_files_never_land_on_a_first_seasons_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let pack = [
        "[Judas] Show Title - S02E01.mkv",
        "[Judas] Show Title - S02E02.mkv",
    ];
    for (hash, files, batch) in [
        ("seasontwopack", &pack[..], true),
        ("seasontwofile", &pack[..1], false),
    ] {
        let episodes: Vec<i32> = (1..=files.len() as i32).collect();
        let fx = seed_import_fixture(
            hash,
            "[Judas] Show Title (Season 2)",
            &episodes,
            batch,
            files,
        )
        .await;
        mark_first_season(&fx).await;
        write_sources(&fx, files);
        write_library_episode(&fx, 1);

        post_processing::run_once(&fx.state).await;

        assert_eq!(
            landed(&fx),
            vec!["Show Title - S01E01.mkv".to_string()],
            "{hash}"
        );
        assert_eq!(
            library_bodies(&fx),
            vec![OLD_BODY.to_string()],
            "{hash}: replaced"
        );
    }
}

/// A series that may be a later season (its offset is not worked out
/// yet) reads a tag within its season, as before.
#[tokio::test]
async fn a_tag_still_counts_within_its_season_for_a_series_that_may_be_a_sequel() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[Judas] Show Title - S02E01.mkv"];
    let fx = seed_import_fixture(
        "maybesequel",
        "[Judas] Show Title - S02E01",
        &[1],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E01.mkv".to_string()]);
}

// ── Samples ──────────────────────────────────────────────────────────

/// A release that ships a sample beside its episode. Two videos made
/// even a one-episode grab a pack, both names read as the same episode,
/// and the tie failed the grab and blocklisted the release.
#[tokio::test]
async fn a_sample_beside_the_episode_is_left_out_of_the_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, sample) in [
        (
            "samplefolder",
            "Sample/[Okay-Subs] Show Title - 02 (BD 1080p).sample.mkv",
        ),
        (
            "samplename",
            "[Okay-Subs] Show Title - 02 (BD 1080p)-sample.mkv",
        ),
        (
            "samplefolderonly",
            "Sample/[Okay-Subs] Show Title - 02 (BD 1080p).mkv",
        ),
    ] {
        let files = ["[Okay-Subs] Show Title - 02 (BD 1080p).mkv", sample];
        let fx = seed_import_fixture(
            hash,
            "[Okay-Subs] Show Title - 02 (BD 1080p)",
            &[2],
            false,
            &files,
        )
        .await;
        for name in files {
            let path = fx.source_dir.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"video content").unwrap();
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "imported",
            "{hash}"
        );
        assert_eq!(
            landed(&fx),
            vec!["Show Title - S01E02.mkv".to_string()],
            "{hash}"
        );
    }
}

/// A download that is nothing but a file called a sample is not
/// second-guessed: there is no episode beside it to prefer.
#[tokio::test]
async fn a_lone_file_named_sample_still_imports() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 02 sample.mkv"];
    let fx = seed_import_fixture("lonesample", "[G] Show Title - 02", &[2], false, &files).await;
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
}

// ── A file that is in the library already ────────────────────────────

/// The same release grabbed again while its file is still in the
/// library (a hard link of the download). The import took the library
/// file for an old one to replace: it went to the recycle bin as a
/// "deleted" episode and the same file was linked in again.
#[tokio::test]
async fn a_file_the_library_already_holds_is_not_upgraded_over_itself() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01 (1080p).mkv"];
    let fx = seed_import_fixture(
        "regrabself",
        "[G] Show Title - 01 (1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    let bin = tempfile::TempDir::new().unwrap();
    sqlx::query("UPDATE config SET recycle_bin_path = ? WHERE id = 1")
        .bind(bin.path().to_string_lossy().to_string())
        .execute(&fx.db)
        .await
        .unwrap();
    // Named as an earlier template named it: the file stays where it is.
    let in_library = series_dir(&fx).join("Season 01/Show Title - 01.mkv");
    std::fs::create_dir_all(in_library.parent().unwrap()).unwrap();
    std::fs::hard_link(fx.source_dir.join(files[0]), &in_library).unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - 01.mkv".to_string()]);
    assert_eq!(
        std::fs::read_dir(bin.path()).unwrap().count(),
        0,
        "the library's own file was sent to the recycle bin"
    );
    let tag: (String,) = sqlx::query_as(
        "SELECT state FROM episode_quality_tags WHERE series_id = ? AND episode_number = 1",
    )
    .bind(fx.series_id)
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(tag.0, "completed");
}

// ── A special grabbed from an episode's row ──────────────────────────

/// `Show - OVA` picked from episode 3's interactive list. The grab
/// took episode 3's tag row over, the OVA was filed under Specials, and
/// the cleanup of "rows a special never fills" then deleted the row:
/// episode 3's file was still on disk with no quality left.
#[tokio::test]
async fn a_special_grabbed_from_an_episodes_row_gives_the_episode_its_tag_back() {
    use crate::models::episode_tags;
    use crate::services::source;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let ova = "[SubsPlease] Show Title - OVA (1080p) [BH10K001].mkv";
    let fx = seed_import_fixture("ovafromrow", ova, &[3], false, &[ova]).await;
    write_sources(&fx, &[ova]);
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    // Episode 3 as an earlier import left it.
    write_library_episode(&fx, 3);
    let own = "[ASW] Show Title - 03 [1080p HEVC][BH10D003].mkv";
    let class = source::classify_release_sync(own, Some("1080p"));
    episode_tags::record_grab(&fx.db, fx.series_id, 3, &class, own, "ASW", 13, false)
        .await
        .unwrap();
    episode_tags::mark_completed(&fx.db, fx.series_id, &[3])
        .await
        .unwrap();
    episode_tags::mark_grab_history_completed(
        &fx.db,
        fx.series_id,
        3,
        "Show Title - S01E03.mkv",
        13,
    )
    .await
    .unwrap();
    // The grab-time write of the interactive grab.
    let ova_class = source::classify_release_sync(ova, Some("1080p"));
    episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        3,
        &ova_class,
        ova,
        "SubsPlease",
        13,
        false,
    )
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(
        series_dir(&fx)
            .join("Specials")
            .read_dir()
            .is_ok_and(|mut d| d.next().is_some()),
        "the special was not filed"
    );
    let tag: Option<(String, String)> = sqlx::query_as(
        "SELECT state, release_title FROM episode_quality_tags \
         WHERE series_id = ? AND episode_number = 3",
    )
    .bind(fx.series_id)
    .fetch_optional(&fx.db)
    .await
    .unwrap();
    assert_eq!(tag, Some(("completed".to_string(), own.to_string())));
    let history: Vec<(String, String)> = sqlx::query_as(
        "SELECT release_title, state FROM episode_grab_history \
         WHERE series_id = ? AND episode_number = 3 ORDER BY id",
    )
    .bind(fx.series_id)
    .fetch_all(&fx.db)
    .await
    .unwrap();
    assert_eq!(
        history,
        vec![
            (own.to_string(), "completed".to_string()),
            (ova.to_string(), "removed".to_string()),
        ]
    );
}
