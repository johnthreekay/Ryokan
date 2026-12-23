//! Where an import lands and which files it replaces. Each test drives
//! `run_once` over a real temp filesystem with only the download client
//! mocked.

use crate::services::download_client::{DownloadClient, DownloadItemState};
use crate::services::{anibridge, post_processing};
use crate::test_support::{THE_OUTCAST_2, make_sequel};
use std::sync::Arc;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, ScriptedClient, cache_detail, import_whole_episodes, landed, library_bodies,
    run_recording_deletes, seeding, write_library_episode,
};
use super::run_once::{
    ImportFixture, install_pool, seed_import_fixture, state_and_reason, write_sources,
};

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

#[tokio::test]
async fn the_import_and_series_sidecars_check_the_last_regular_episode_for_tmdb() {
    use crate::services::anibridge;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    let files = ["[G] Show Title - S01E01-E02.mkv"];
    let fx = seed_import_fixture("nfomix", "[G] Show Title - 01-02", &[1, 2], false, &files).await;
    write_sources(&fx, &files);
    write_in_series(&fx, "Specials/Show Title - 90.mkv");
    write_in_series(&fx, "Show Title - S00E91.mkv");
    anibridge::seed_tmdb_episode_spans_for_tests(&[(500, 1, 1, 2, 1, 1)]).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let show = || std::fs::read_to_string(series_dir(&fx).join("tvshow.nfo")).unwrap();
    let matched = show();
    assert!(matched.contains("<uniqueid type=\"anilist\" default=\"true\">1</uniqueid>"));
    assert!(matched.contains("<uniqueid type=\"tmdb\">500</uniqueid>"));
    assert!(!matched.contains("lockdata"));

    let rewrite = || post_processing::write_series_sidecars(&fx.state, fx.series_id);
    rewrite().await.unwrap();
    assert_eq!(show(), matched);
    // Episode 2 is held by the same file. The row alone still says 1.
    sqlx::query("UPDATE series SET episodes = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    anibridge::seed_tmdb_episode_spans_for_tests(&[(500, 1, 1, 1, 1, 1)]).await;
    rewrite().await.unwrap();
    assert!(show().contains("<lockdata>true</lockdata>"));
    assert!(!show().contains("tmdb"));
    anibridge::clear_cache_for_tests().await;
}

// ── The media root ───────────────────────────────────────────────────

/// An unmounted library share (the mount point there, the folder under it
/// not): the import waits rather than making the path on the local disk.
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

/// A library unmounted for longer than the stall timer allows: the wait
/// never counts toward the stall, since the release did nothing wrong.
#[tokio::test]
async fn a_missing_media_root_never_fails_what_waits_for_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01.mkv"];
    let fx = seed_import_fixture("rootgone", "[G] Show Title - 01", &[1], false, &files).await;
    write_sources(&fx, &files);
    let root = fx.media_root.path().join("nas").join("anime");
    set_media_root(&fx, &root).await;
    let complete_for_days = || async {
        sqlx::query(
            "UPDATE grabbed_torrents SET completed_seen_at = datetime('now', '-72 hours') \
             WHERE id = ?",
        )
        .bind(fx.grab_id)
        .execute(&fx.db)
        .await
        .unwrap();
    };

    complete_for_days().await;
    post_processing::run_once(&fx.state).await;
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!((state.as_str(), reason.as_str()), ("pending", ""));

    // The download folder is on the same server, and is gone with it.
    complete_for_days().await;
    let moved = fx.source_dir.with_extension("away");
    std::fs::rename(&fx.source_dir, &moved).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");

    // The library is back a moment before the downloads are: the wait
    // for those is counted from now.
    std::fs::create_dir_all(&root).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");

    std::fs::rename(&moved, &fx.source_dir).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
}

/// "Show Title" with episodes 1 and 2 in the library and on record, and a
/// finished download of episode 3. The media root is a folder that can be
/// moved away. Returns it and the season folder.
async fn library_with_a_waiting_download(
    label: &str,
) -> (ImportFixture, std::path::PathBuf, std::path::PathBuf) {
    use crate::models::{episode_tags, grabbed_torrents};

    let files = ["[G] Show Title - 03.mkv"];
    let fx = seed_import_fixture(label, "[G] Show Title - 03", &[3], false, &files).await;
    write_sources(&fx, &files);
    let root = fx.media_root.path().join("nas").join("anime");
    let season = root.join("Show Title").join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    set_media_root(&fx, &root).await;
    for episode in [1, 2] {
        let release = format!("[G] Show Title - {episode:02}");
        let name = format!("Show Title - S01E{episode:02}.mkv");
        std::fs::write(season.join(&name), OLD_BODY).unwrap();
        let size = OLD_BODY.len() as i64;
        let class = crate::services::source::classify_release_sync(&release, None);
        let grab =
            grabbed_torrents::record_grab(&fx.db, &name, &release, fx.series_id, &[episode], false)
                .await
                .unwrap()
                .unwrap();
        crate::test_support::mark_imported(&fx.db, grab)
            .await
            .unwrap();
        episode_tags::record_grab(
            &fx.db,
            fx.series_id,
            episode,
            &class,
            &release,
            "",
            size,
            false,
        )
        .await
        .unwrap();
        episode_tags::mark_completed(&fx.db, fx.series_id, &[episode])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(&fx.db, fx.series_id, episode, &name, size)
            .await
            .unwrap();
    }
    (fx, root, season)
}

/// An unmounted share that leaves an empty folder where the media root was:
/// the import waits rather than landing there, and the classify scan does
/// not take the episodes on record for gone.
#[tokio::test]
async fn an_empty_folder_in_the_librarys_place_takes_no_import() {
    use crate::models::episode_tags;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, root, season) = library_with_a_waiting_download("rootempty").await;
    let away = root.with_extension("nas");
    std::fs::rename(&root, &away).unwrap();
    std::fs::create_dir(&root).unwrap();

    post_processing::run_once(&fx.state).await;
    post_processing::scan_series_for_unclassified(&fx.state, fx.series_id).await;

    assert_eq!(
        std::fs::read_dir(&root).unwrap().count(),
        0,
        "the import wrote under the mount point"
    );
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    for episode in [1, 2] {
        assert!(
            episode_tags::is_completed(&fx.db, fx.series_id, episode).await,
            "episode {episode} was written off"
        );
    }

    std::fs::remove_dir(&root).unwrap();
    std::fs::rename(&away, &root).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(season.join("Show Title - S01E03.mkv").is_file());
}

/// A library started over on a new, empty disk. What waits for the library
/// goes on waiting until the user says the folder is right, then lands in it.
#[tokio::test]
async fn a_download_waits_until_an_empty_media_root_is_accepted() {
    use crate::models::config;
    use crate::services::library_root;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, root, season) = library_with_a_waiting_download("rootsetagain").await;
    std::fs::rename(&root, root.with_extension("old")).unwrap();
    std::fs::create_dir(&root).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");

    let cfg = config::get_config(&fx.db).await.unwrap().unwrap();
    let shown = library_root::doubted(&fx.db, &cfg).await.unwrap();
    library_root::accept(&fx.db, &cfg, &shown).await.unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(season.join("Show Title - S01E03.mkv").is_file());
}

/// The root is looked for before each file. A share that drops mid-pack is
/// not made again on the local disk, and the rest of the pack is imported
/// once it is back. Here the root goes away once the first file has landed.
#[tokio::test]
async fn a_pack_whose_media_root_goes_away_midway_waits_for_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let names: Vec<String> = (1..=40)
        .map(|n| format!("[G] Show Title - {n:02}.mkv"))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let episodes: Vec<i32> = (1..=40).collect();
    let fx =
        seed_import_fixture("rootdrops", "[G] Show Title 01-40", &episodes, true, &files).await;
    write_sources(&fx, &files);
    // The mount point stays, the share under it is the media root.
    let root = fx.media_root.path().join("nas").join("anime");
    std::fs::create_dir_all(&root).unwrap();
    set_media_root(&fx, &root).await;
    let unmounted = fx.media_root.path().join("nas").join("anime-unmounted");
    let watcher = {
        let (root, unmounted) = (root.clone(), unmounted.clone());
        let season = root.join("Show Title").join("Season 01");
        std::thread::spawn(move || {
            for _ in 0..200_000 {
                let landed = std::fs::read_dir(&season)
                    .map(|dir| {
                        dir.flatten()
                            .any(|e| e.file_name().to_string_lossy().ends_with(".mkv"))
                    })
                    .unwrap_or(false);
                if landed {
                    return std::fs::rename(&root, &unmounted).is_ok();
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            false
        })
    };

    post_processing::run_once(&fx.state).await;

    assert!(watcher.join().unwrap(), "the share went away mid-pack");
    assert!(
        !root.exists(),
        "the media root was made again on the local disk and the rest of the pack landed in it"
    );
    let placed = std::fs::read_dir(unmounted.join("Show Title").join("Season 01"))
        .map(|dir| {
            dir.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".mkv"))
                .count()
        })
        .unwrap_or(0);
    assert!(placed > 0);
    if placed < files.len() {
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    }

    std::fs::rename(&unmounted, &root).unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let mode = crate::models::grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_ne!(mode.as_deref(), Some("partial"));
    let season = root.join("Show Title").join("Season 01");
    for n in 1..=40 {
        assert!(
            season
                .join(format!("Show Title - S01E{n:02}.mkv"))
                .is_file()
        );
    }
}

// ── What an upgrade replaces ─────────────────────────────────────────

async fn import_episode_5(hash: &str) -> ImportFixture {
    let files = ["[New] Show Title - 05 (1080p).mkv"];
    let fx = seed_import_fixture(hash, "[New] Show Title - 05 (1080p)", &[5], false, &files).await;
    write_sources(&fx, &files);
    fx
}

/// A library kept flat: the old file in the series folder itself is found
/// and replaced, not left beside the new one.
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

/// A pack holding a sibling's episodes (auto-expand's routes) whose own
/// series is removed: the row goes to the sibling, and files no route
/// names were the removed series'. They are not filed under the sibling.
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

// ── A pack that feeds two series, and a file that is filed nowhere ───

const TWO_SERIES_PACK: &str = "[G] Show Title + Other Show (BD 1080p)";
const TWO_SERIES_FILES: [&str; 2] = ["[G] Show Title - 01.mkv", "[G] Other Show - 02.mkv"];

/// A pack of the fixture's series that auto-expand also routes to "Other
/// Show": file 0 is Show Title's episode 1, file 1 Other Show's episode 2.
/// Move mode with Remove Completed on, so a whole import leaves the client
/// with its data at once. Returns Other Show's id.
async fn two_series_pack(hash: &str) -> (ImportFixture, i64) {
    use crate::models::grabbed_torrents::{GrabSeriesRoute, record_grab_series_routes};

    let fx = seed_import_fixture(hash, TWO_SERIES_PACK, &[1], true, &TWO_SERIES_FILES).await;
    write_sources(&fx, &TWO_SERIES_FILES);
    let other = crate::test_support::seed_series(&fx.db, 2, "Other Show").await;
    let route = |series_id, file: usize| GrabSeriesRoute {
        grab_id: fx.grab_id,
        series_id,
        file_indices: vec![file],
        episode_numbers: vec![1 + file as i32],
        matched_subtitle: String::new(),
        episode_offset: 0,
    };
    record_grab_series_routes(&fx.db, &[route(fx.series_id, 0), route(other, 1)])
        .await
        .unwrap();
    sqlx::query("UPDATE download_clients SET remove_completed = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    (fx, other)
}

fn other_show_landed(fx: &ImportFixture) -> bool {
    fx.media_root
        .path()
        .join("Other Show/Season 01/Other Show - S01E02.mkv")
        .is_file()
}

async fn import_mode(fx: &ImportFixture) -> Option<String> {
    crate::models::grabbed_torrents::import_mode(&fx.db, fx.grab_id).await
}

/// The baseline: both series present and writable, the pack imports
/// whole and leaves the client.
#[tokio::test]
async fn a_pack_of_two_series_is_imported_whole_when_every_file_is_filed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _other) = two_series_pack("bothland").await;

    let deleted = run_recording_deletes(&fx, "bothland", &TWO_SERIES_FILES).await;

    assert_eq!(landed(&fx), vec!["Show Title - S01E01.mkv".to_string()]);
    assert!(other_show_landed(&fx));
    assert_eq!(import_mode(&fx).await.as_deref(), Some("move"));
    assert_eq!(deleted, vec!["bothland".to_string()]);
}

/// A pack routed at import has rows with no release group. The import knows
/// it, and only its rows have one (`ReleaseNames::imported_for_sure`).
#[tokio::test]
async fn an_import_fills_in_the_group_a_routed_grab_left_out() {
    use crate::models::episode_tags::record_grab;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, other) = two_series_pack("nogroup").await;
    let unknown = crate::services::source::ClassificationResult::unknown();
    record_grab(&fx.db, other, 2, &unknown, TWO_SERIES_PACK, "", 0, true)
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    assert!(other_show_landed(&fx));
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT state, release_group, file_name FROM episode_grab_history WHERE series_id = ?",
    )
    .bind(other)
    .fetch_all(&fx.db)
    .await
    .unwrap();
    let landed = "Other Show - S01E02.mkv";
    assert_eq!(rows, [("completed".into(), "G".into(), landed.into())]);
}

/// The pack's own series is removed while it downloads. Its file is
/// filed nowhere, so the import is partial and the download stays.
#[tokio::test]
async fn a_pack_handed_to_a_sibling_keeps_its_download() {
    use crate::models::{episode_tags, grabbed_torrents, series};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, other) = two_series_pack("handedkept").await;
    episode_tags::record_grab(
        &fx.db,
        other,
        2,
        &crate::services::source::classify_release_sync(TWO_SERIES_PACK, None),
        TWO_SERIES_PACK,
        "G",
        26,
        true,
    )
    .await
    .unwrap();
    series::remove(&fx.db, fx.series_id).await.unwrap();
    assert!(grabbed_torrents::imports_routed_files_only(&fx.db, fx.grab_id).await);

    let deleted = run_recording_deletes(&fx, "handedkept", &TWO_SERIES_FILES).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(other_show_landed(&fx), "the sibling's episode landed");
    assert_eq!(
        episode_tags::get_for_series(&fx.db, other).await.unwrap()[&2].state,
        "completed"
    );
    assert!(
        fx.source_dir.join(TWO_SERIES_FILES[0]).exists(),
        "the removed series' file stays in the download folder"
    );
    assert_eq!(import_mode(&fx).await.as_deref(), Some("partial"));
    assert_eq!(
        deleted,
        Vec::<String>::new(),
        "the pack was deleted with a file that was filed nowhere"
    );
}

/// A sibling's series folder can't be made (a file sits at its path). The
/// grab waits with the sibling's file, and files it once the folder can be
/// made.
#[tokio::test]
async fn a_pack_whose_siblings_folder_cannot_be_made_waits_for_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _other) = two_series_pack("siblingfolder").await;
    let in_the_way = fx.media_root.path().join("Other Show");
    std::fs::write(&in_the_way, b"not a folder").unwrap();

    let deleted = run_recording_deletes(&fx, "siblingfolder", &TWO_SERIES_FILES).await;

    assert_eq!(
        landed(&fx),
        vec!["Show Title - S01E01.mkv".to_string()],
        "the grab's own series landed"
    );
    assert!(
        fx.source_dir.join(TWO_SERIES_FILES[1]).exists(),
        "the sibling's file is still only in the download folder"
    );
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(deleted, Vec::<String>::new());

    std::fs::remove_file(&in_the_way).unwrap();
    post_processing::run_once(&fx.state).await;

    assert!(other_show_landed(&fx), "the sibling's episode landed");
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_ne!(import_mode(&fx).await.as_deref(), Some("partial"));
}

/// A TV season's grab whose files are in `files`, in a client that is told
/// to remove what is imported.
async fn season_grab(
    hash: &str,
    title: &str,
    is_batch: bool,
    files: &[&str],
    mode: &str,
) -> ImportFixture {
    let fx = seed_import_fixture(hash, title, &[1, 2], is_batch, files).await;
    for file in files {
        std::fs::create_dir_all(fx.source_dir.join(file).parent().unwrap()).unwrap();
    }
    write_sources(&fx, files);
    for sql in [
        "UPDATE series SET format = 'TV', episodes = 2",
        "UPDATE download_clients SET remove_completed = 1",
    ] {
        sqlx::query(sql).execute(&fx.db).await.unwrap();
    }
    sqlx::query("UPDATE config SET post_processing_mode = ? WHERE id = 1")
        .bind(mode)
        .execute(&fx.db)
        .await
        .unwrap();
    fx
}

/// `Movie 01` comes with its season. Only the download holds the film, so the
/// episodes land and the download stays, whether the pack was grabbed as one
/// or for its episodes.
#[tokio::test]
async fn a_numbered_film_packed_with_its_season_stays_in_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let film = "[Group] Show Title - Movie 01 - Second Title.mkv";
    let files = [
        film,
        "[Group] Show Title - S01E01.mkv",
        "[Group] Show Title - S01E02.mkv",
    ];
    for (mode, is_batch) in [("move", true), ("move", false), ("hardlink", true)] {
        let hash = format!("seasonfilm{mode}{is_batch}");
        let title = "[Group] Show Title (Season 1 + Movie) [BD 1080p]";
        let fx = season_grab(&hash, title, is_batch, &files, mode).await;

        let deleted = run_recording_deletes(&fx, &hash, &files).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(
            landed(&fx),
            ["Show Title - S01E01.mkv", "Show Title - S01E02.mkv"],
            "{hash}"
        );
        assert_eq!(
            import_mode(&fx).await.as_deref(),
            Some("partial"),
            "{hash}: counted whole, the client's copy is removed later"
        );
        assert_eq!(deleted, Vec::<String>::new(), "{hash}");
        assert!(fx.source_dir.join(film).is_file(), "{hash}");
    }
}

/// A pack's `Specials/` holds what its folder says, each under its own
/// number: an extra's label before the number does not make it number 1.
#[tokio::test]
async fn a_labeled_special_keeps_its_number() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[Group] Show Title - S01E01.mkv",
        "[Group] Show Title - S01E02.mkv",
        "Specials/[Group] Show Title - Mini Anime 02.mkv",
        "Specials/[Group] Show Title - Mini Anime 03.mkv",
    ];
    let title = "[Group] Show Title (Season 1 + Specials) [BD 1080p]";
    let fx = season_grab("labeledspecials", title, true, &files, "hardlink").await;

    run_recording_deletes(&fx, "labeledspecials", &files).await;

    let mut specials: Vec<String> = std::fs::read_dir(series_dir(&fx).join("Specials"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".mkv"))
        .collect();
    specials.sort();
    assert_eq!(
        specials,
        ["Show Title - S00E02.mkv", "Show Title - S00E03.mkv"]
    );
}

/// A partial import is recorded in the same statement that marks the grab
/// imported. As two writes, a failure between them left `imported` with
/// no mode, which the finished-seed sweep reads as whole.
#[tokio::test]
async fn a_partial_import_is_never_on_record_as_a_whole_one() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _other) = two_series_pack("cutpartial").await;
    sqlx::query("UPDATE config SET post_processing_mode = 'hardlink' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    // The sibling's episode cannot be written: a folder has its name.
    std::fs::create_dir_all(
        fx.media_root
            .path()
            .join("Other Show/Season 01/Other Show - S01E02.mkv"),
    )
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER cut BEFORE UPDATE OF import_mode ON grabbed_torrents \
         WHEN new.import_mode = 'partial' BEGIN SELECT RAISE(ABORT, 'cut'); END",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    let mut item = seeding("cutpartial", &fx.source_dir);
    item.seeding_done = true;
    let client =
        Arc::new(ScriptedClient::new(vec![item]).with_files("cutpartial", &TWO_SERIES_FILES));
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx).len(), 1, "the pack's own episode landed");
    assert!(fx.source_dir.join(TWO_SERIES_FILES[1]).is_file());
    assert_eq!(
        state_and_reason(&fx.db, fx.grab_id).await.0,
        "pending",
        "half of the outcome was written"
    );
    let _ = post_processing::sweep_finished_seeds_now(&fx.state).await;
    assert_eq!(client.deleted(), Vec::<String>::new());

    // The next pass finds the landed file in place and records the whole
    // outcome.
    sqlx::query("DROP TRIGGER cut")
        .execute(&fx.db)
        .await
        .unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(import_mode(&fx).await.as_deref(), Some("partial"));
    let _ = post_processing::sweep_finished_seeds_now(&fx.state).await;
    assert_eq!(
        client.deleted(),
        Vec::<String>::new(),
        "the sweep deleted a download with a file that was never filed"
    );
}

/// The sibling is removed while the pack downloads. Its file must not
/// fall back to the grab's series and replace that series' episode 2.
#[tokio::test]
async fn a_removed_siblings_file_does_not_replace_the_packs_own_series_episode() {
    use crate::models::{grabbed_torrents, series};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, other) = two_series_pack("siblinggone").await;
    let own_episode_2 = write_library_episode(&fx, 2);

    series::remove(&fx.db, other).await.unwrap();
    let routes = grabbed_torrents::get_series_routes(&fx.db, fx.grab_id)
        .await
        .unwrap();
    assert_eq!(routes.len(), 1, "the pack's own route is what is left");
    let deleted = run_recording_deletes(&fx, "siblinggone", &TWO_SERIES_FILES).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        std::fs::read_to_string(own_episode_2).unwrap(),
        OLD_BODY,
        "the removed sibling's file replaced episode 2 of the series that stayed"
    );
    assert_eq!(
        landed(&fx),
        vec![
            "Show Title - S01E01.mkv".to_string(),
            "Show Title - S01E02.mkv".to_string()
        ],
        "the pack's own episode landed beside the one that was there"
    );
    assert!(fx.source_dir.join(TWO_SERIES_FILES[1]).exists());
    assert_eq!(
        deleted,
        Vec::<String>::new(),
        "the sibling's file is filed nowhere, so the download stays"
    );
}

/// The same removal where both files read as episode 1: the departed
/// sibling's file must not tie with the series' own and fail the pack.
#[tokio::test]
async fn a_removed_sibling_does_not_fail_the_pack_that_also_fed_it() {
    use crate::models::{grabbed_torrents, series};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Other Show - 01.mkv", "[G] Show Title - 01.mkv"];
    let fx = seed_import_fixture(
        "siblingsame",
        "[G] Show Title + Other Show",
        &[1],
        true,
        &files,
    )
    .await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(files[0]), b"the other show's episode").unwrap();
    std::fs::write(fx.source_dir.join(files[1]), b"this show's episode one").unwrap();
    let sibling = crate::test_support::seed_series(&fx.db, 2, "Other Show").await;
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
        &[route(sibling, 0), route(fx.series_id, 1)],
    )
    .await
    .unwrap();

    series::remove(&fx.db, sibling).await.unwrap();
    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), library_bodies(&fx)),
        ("imported", vec!["this show's episode one".to_string()]),
        "the pack's own episode, and nothing of the removed sibling's (failure reason {reason:?})"
    );
}

/// A pack every file of which went to a sibling that has since left the
/// library has nothing to file. Siblings are not looked for a second
/// time: that would add the removed series back.
#[tokio::test]
async fn a_pack_whose_only_sibling_left_does_not_add_it_back() {
    use crate::models::{grabbed_torrents, series};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Other Show - 01.mkv", "[G] Other Show - 02.mkv"];
    let fx = seed_import_fixture("onlysibling", "[G] Other Show (BD)", &[], true, &files).await;
    write_sources(&fx, &files);
    cache_detail(&fx, 12).await;
    // Judged when it was grabbed, with the sibling's names in hand.
    grabbed_torrents::stamp_verification(&fx.db, fx.grab_id, "verified", "{}")
        .await
        .unwrap();
    let sibling = crate::test_support::seed_series(&fx.db, 2, "Other Show").await;
    grabbed_torrents::record_grab_series_routes(
        &fx.db,
        &[grabbed_torrents::GrabSeriesRoute {
            grab_id: fx.grab_id,
            series_id: sibling,
            file_indices: vec![0, 1],
            episode_numbers: vec![1, 2],
            matched_subtitle: String::new(),
            episode_offset: 0,
        }],
    )
    .await
    .unwrap();

    series::remove(&fx.db, sibling).await.unwrap();
    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(landed(&fx), Vec::<String>::new());
    let expanded: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Auto-expand:%'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert_eq!(expanded, 0, "siblings were looked for again");
    let series_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&fx.db)
        .await
        .unwrap();
    assert_eq!(series_left, 1);
}

/// A two-series pack through the file picker with a README unticked ahead
/// of the sibling's files. Route indices are the client's, so auto-expand
/// must get the whole list with unticked files as empty names, or every
/// route is one off.
#[tokio::test]
async fn a_picker_pack_with_a_file_left_out_routes_by_the_clients_indices() {
    use crate::handlers::grab::{GrabConfirmForm, grab_confirm};
    use crate::models::{grabbed_torrents, pending_grabs};
    use axum::{Json, extract::State};
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let anilist = MockServer::start().await;
    let sibling = json!({"id": 2, "type": "ANIME",
        "title": {"romaji": "Show Title: Alpha Beta", "english": "Show Title: Alpha Beta"},
        "format": "TV", "status": "FINISHED", "episodes": 12});
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": {
            "Media": {"id": 1, "title": {"romaji": "Show Title", "english": "Show Title"},
                "format": "TV", "status": "FINISHED", "episodes": 12,
                "relations": {"edges": [{"relationType": "SEQUEL", "node": sibling}]}},
            "Page": {"media": [sibling]}
        }})))
        .mount(&anilist)
        .await;
    let _anilist = crate::services::anilist::api_for_test(anilist.uri());

    let hash = "0123456789abcdef0123456789abcdef01234567";
    let title = "[Group] Show Title + Alpha Beta [BD 1080p]";
    let files = [
        "README.txt",
        "[Group] Show Title - 01.mkv",
        "[Group] Show Title - 02.mkv",
        "[Group] Show Title - Alpha Beta - 03.mkv",
        "[Group] Show Title - Alpha Beta - 04.mkv",
    ];
    let fx = seed_import_fixture(hash, title, &[], true, &files).await;
    grabbed_torrents::remove(&fx.db, fx.grab_id).await.unwrap();
    let other = crate::test_support::seed_series(&fx.db, 2, "Show Title: Alpha Beta").await;
    sqlx::query(
        "UPDATE series SET episodes = 12, format = 'TV', status = 'FINISHED', \
         cumulative_offset_known = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files[1..]);
    let own_episode_4 = write_library_episode(&fx, 4);
    let client =
        Arc::new(ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]).with_files(hash, &files));
    install_pool(
        &fx.state,
        vec![(1, client as Arc<dyn DownloadClient>, true)],
    )
    .await;
    pending_grabs::create(
        &fx.db,
        "pick",
        hash,
        "qbittorrent",
        None,
        Some(fx.series_id),
        &json!({"title": title, "is_batch": true}).to_string(),
        true,
        Some(1),
    )
    .await
    .unwrap();
    let preview: Vec<_> = files
        .iter()
        .map(|name| json!({"name": name, "size": 13}))
        .collect();
    pending_grabs::set_file_list(&fx.db, "pick", &json!(preview).to_string())
        .await
        .unwrap();

    // Everything but the README.
    let _ = grab_confirm(
        State(fx.state.clone()),
        Json(GrabConfirmForm {
            preview_id: "pick".into(),
            wanted_indices: vec![1, 2, 3, 4],
            unblock: false,
        }),
    )
    .await
    .unwrap();
    let grab_id: i64 = sqlx::query_scalar("SELECT id FROM grabbed_torrents WHERE hash = ?")
        .bind(hash)
        .fetch_one(&fx.db)
        .await
        .unwrap();
    // Auto-expand runs in a task of its own after the confirm.
    let routes = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let routes = grabbed_torrents::get_series_routes(&fx.db, grab_id)
                .await
                .unwrap();
            if routes.len() == 2 {
                break routes;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    let routes = routes.expect("the pack is routed to both series");
    let route_of = |series_id| {
        routes
            .iter()
            .find(|r| r.series_id == series_id)
            .map(|r| r.file_indices.clone())
    };
    assert_eq!(route_of(other), Some(vec![3, 4]), "the sibling's files");
    assert_eq!(route_of(fx.series_id), Some(vec![1, 2]), "the pack's own");

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, grab_id).await.0, "imported");
    assert_eq!(
        std::fs::read_to_string(own_episode_4).unwrap(),
        OLD_BODY,
        "the sibling's episode 4 was filed over the pack's own series' episode 4"
    );
    let sibling_season = fx
        .media_root
        .path()
        .join("Show Title: Alpha Beta")
        .join("Season 01");
    let mut sibling_files: Vec<String> = std::fs::read_dir(&sibling_season)
        .map(|dir| {
            dir.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".mkv"))
                .collect()
        })
        .unwrap_or_default();
    sibling_files.sort();
    assert_eq!(sibling_files.len(), 2, "{sibling_files:?}");
}

// ── A verdict given without a file list ──────────────────────────────

/// A pack of a second and third season numbered through from the first
/// (`13` on), grabbed for the second with the third in the library: the
/// third's files go to the third, not past the second's end. Of another length
/// than its episodes, they stay in the download and the second's import.
#[tokio::test]
async fn a_pack_of_two_seasons_numbered_through_lands_in_both() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, minutes, routed, lands) in [
        ("twoseasons", 24, false, true),
        ("routedbefore", 24, true, true),
        ("longerfiles", 5, false, false),
    ] {
        two_seasons_numbered_through(hash, minutes, routed, lands).await;
    }
}

/// `minutes` is how long AniList says the third season's episodes are, and
/// `routed` whether the grab wrote a route for the second's.
async fn two_seasons_numbered_through(hash: &str, minutes: i32, routed: bool, lands: bool) {
    use crate::models::{grabbed_torrents, metadata_cache, series};
    use crate::services::anilist::{AnimeDetail, RelatedEntry};

    let names: Vec<String> = (13..=24)
        .map(|n| format!("[G] Show Title - {n} [1080p].mkv"))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let fx = seed_import_fixture(hash, "[G] Show Title II + III [1080p]", &[], true, &files).await;
    write_sources(&fx, &files);
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = 6, cumulative_prior_episodes = 12 \
         WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    let third = crate::test_support::seed_series(&fx.db, 3, "Show Title III").await;
    cache_detail(&fx, 6).await;
    let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    detail.relations = vec![RelatedEntry {
        id: 3,
        id_mal: None,
        title_romaji: "Show Title III".to_string(),
        title_english: "Show Title III".to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(6),
        relation_type: "SEQUEL".to_string(),
        season_year: Some(2022),
        media_type: "ANIME".to_string(),
    }];
    metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
        .await
        .unwrap();
    let of_third = AnimeDetail {
        id: 3,
        duration: Some(minutes),
        relations: Vec::new(),
        ..detail
    };
    metadata_cache::upsert_provider(&fx.db, 3, None, &of_third)
        .await
        .unwrap();
    if routed {
        let second = grabbed_torrents::GrabSeriesRoute {
            grab_id: fx.grab_id,
            series_id: fx.series_id,
            file_indices: (0..6).collect(),
            episode_numbers: (1..=6).collect(),
            matched_subtitle: String::new(),
            episode_offset: 12,
        };
        grabbed_torrents::record_grab_series_routes(&fx.db, &[second])
            .await
            .unwrap();
    }

    import_whole_episodes(&fx).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let of = |title: &str| -> Vec<String> {
        (1..=6)
            .map(|n| format!("{title} - S01E{n:02}.mkv"))
            .collect()
    };
    assert_eq!(landed(&fx), of("Show Title"));
    let folder = series::get_by_id(&fx.db, third)
        .await
        .unwrap()
        .unwrap()
        .folder_name;
    let mut in_third: Vec<String> =
        std::fs::read_dir(fx.media_root.path().join(folder).join("Season 01"))
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".mkv"))
            .collect();
    in_third.sort();
    if lands {
        assert_eq!(in_third, of("Show Title III"));
        return;
    }
    assert_eq!(in_third, Vec::<String>::new());
    assert!(files.iter().all(|name| fx.source_dir.join(name).exists()));
    assert_eq!(import_mode(&fx).await.as_deref(), Some("partial"));
    let said: String = sqlx::query_scalar(
        "SELECT detail FROM logs WHERE message = 'Auto-expand: 6 file(s) in batch \
         ''[G] Show Title II + III [1080p]'' are numbered as ''Show Title III'' but stay in \
         the download'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert!(
        said.starts_with("they are about 24 minutes long and its episodes 5;"),
        "{said}"
    );
}

/// A pack of a whole season that AniList has as two entries, grabbed for the
/// first: each gets its files. This is why the automatic paths take such a
/// pack (`identify::holds_the_target_and_the_next`).
#[tokio::test]
async fn a_pack_of_a_season_in_two_entries_lands_in_both() {
    use crate::models::metadata_cache;
    use crate::services::anilist::RelatedEntry;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The entry, the season before it, the season's other half, and the
    // episodes before that in the show and in the season where it is in the
    // library already.
    let cases = [
        (
            "mushoku",
            "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]",
            "[SubsPlease] Mushoku Tensei S2 - {}v2 (1080p).mkv",
            ("Mushoku Tensei: Jobless Reincarnation Season 2", 12, 23),
            ("Mushoku Tensei: Jobless Reincarnation Cour 2", 12),
            (
                "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
                12,
                None,
            ),
        ),
        (
            "jojo",
            "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders (1-48) [720p] (Unofficial Batch)",
            "[G] JoJo's Bizarre Adventure - Stardust Crusaders - {} [720p].mkv",
            ("JoJo's Bizarre Adventure: Stardust Crusaders", 24, 26),
            ("JoJo's Bizarre Adventure (TV)", 26),
            (
                "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
                24,
                None,
            ),
        ),
        (
            "rezero",
            "[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 (01-25) (1080p) [Batch]",
            "[Group] Re Zero kara Hajimeru Isekai Seikatsu S2 - {} (1080p).mkv",
            ("Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season", 13, 25),
            ("Re:Zero kara Hajimeru Isekai Seikatsu", 25),
            (
                "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2",
                12,
                Some((38, 13)),
            ),
        ),
    ];
    // A push records the title's numbers as they stand, and a usenet job gets no
    // routes before its import.
    for (case, as_titled) in cases
        .into_iter()
        .flat_map(|case| [(case, false), (case, true)])
    {
        let (hash, pack, file, (title, count, offset), before, (after, rest, in_library)) = case;
        let hash = format!("{hash}{as_titled}");
        let names: Vec<String> = (1..=count + rest)
            .map(|n| file.replace("{}", &format!("{n:02}")))
            .collect();
        let files: Vec<&str> = names.iter().map(String::as_str).collect();
        let recorded: Vec<i32> = (1..=if as_titled { count + rest } else { count }).collect();
        let fx = seed_import_fixture(&hash, pack, &recorded, true, &files).await;
        write_sources(&fx, &files);
        sqlx::query(
            "UPDATE series SET format = 'TV', episodes = ?, title = ?, title_romaji = ?, \
             title_english = ?, cumulative_prior_episodes = ?, cumulative_offset_known = 1, \
             cumulative_offset_source = 'walk' WHERE id = ?",
        )
        .bind(count)
        .bind(title)
        .bind(title)
        .bind(title)
        .bind(offset)
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
        cache_detail(&fx, count).await;
        let mut detail = metadata_cache::get_by_series_id(&fx.db, fx.series_id)
            .await
            .unwrap()
            .unwrap()
            .detail;
        detail.title_romaji = title.into();
        detail.title_english = title.into();
        let related = |id: i64, title: &str, episodes: i32, relation: &str| RelatedEntry {
            id,
            id_mal: None,
            title_romaji: title.to_string(),
            title_english: title.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: "Finished".to_string(),
            episodes: Some(episodes),
            relation_type: relation.to_string(),
            season_year: Some(2020),
            media_type: "ANIME".to_string(),
        };
        detail.relations = vec![
            related(2, before.0, before.1, "PREQUEL"),
            related(3, after, rest, "SEQUEL"),
        ];
        metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
            .await
            .unwrap();
        detail.id = 3;
        metadata_cache::upsert_provider(&fx.db, 3, None, &detail)
            .await
            .unwrap();

        if let Some((in_show, in_season)) = in_library {
            let second = crate::test_support::seed_series(&fx.db, 3, after).await;
            sqlx::query(
                "UPDATE series SET format = 'TV', episodes = ?, cumulative_prior_episodes = ?, \
                 cumulative_offset_known = 1, cumulative_offset_source = 'walk', \
                 cumulative_offset_season = 2, cumulative_offset_season_prior = ? WHERE id = ?",
            )
            .bind(rest)
            .bind(in_show)
            .bind(in_season)
            .bind(second)
            .execute(&fx.db)
            .await
            .unwrap();
        }

        import_whole_episodes(&fx).await;

        assert_eq!(
            state_and_reason(&fx.db, fx.grab_id).await.0,
            "imported",
            "{pack}"
        );
        for (anilist_id, count) in [(1, count), (3, rest)] {
            let landed: Vec<i32> = sqlx::query_scalar(
                "SELECT t.episode_number FROM episode_quality_tags t \
                 JOIN series s ON s.id = t.series_id \
                 WHERE s.anilist_id = ? AND t.state = 'completed' ORDER BY t.episode_number",
            )
            .bind(anilist_id)
            .fetch_all(&fx.db)
            .await
            .unwrap();
            let whole: Vec<i32> = (1..=count).collect();
            assert_eq!(landed, whole, "{pack}: entry {anilist_id}, {recorded:?}");
        }
    }
}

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

/// A magnet whose metadata outlasted the sweep's wait. That "no metadata"
/// outcome is not a verdict, so the import still judges the files.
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

/// A season 2 release grabbed for a first season (a pack, and a lone
/// file): `S02E01` is not its episode 1.
#[tokio::test]
async fn a_later_seasons_files_never_land_on_a_first_seasons_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let pack = [
        "[Group] Show Title - S02E01.mkv",
        "[Group] Show Title - S02E02.mkv",
    ];
    for (hash, files, batch) in [
        ("seasontwopack", &pack[..], true),
        ("seasontwofile", &pack[..1], false),
    ] {
        let episodes: Vec<i32> = (1..=files.len() as i32).collect();
        let fx = seed_import_fixture(
            hash,
            "[Group] Show Title (Season 2)",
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

/// A series that may be a later season (offset not worked out yet) reads
/// a tag within its season.
#[tokio::test]
async fn a_tag_still_counts_within_its_season_for_a_series_that_may_be_a_sequel() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[Group] Show Title - S02E01.mkv"];
    let fx = seed_import_fixture(
        "maybesequel",
        "[Group] Show Title - S02E01",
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

/// Made in Abyss: Retsujitsu no Ougonkyou is season 2, after a film. Its
/// names don't say so and its offset (TV seasons only) is 0, but its
/// PREQUEL or its TVDB place keeps it from reading as a first season.
#[tokio::test]
async fn a_season_that_follows_a_film_keeps_its_own_season_tag() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["Made in Abyss S02E01 1080p WEB-DL.mkv"];
    let grabbed = |hash: &'static str| async move {
        let title = "Made in Abyss S02E01 1080p WEB-DL";
        let fx = seed_import_fixture(hash, title, &[1], false, &files).await;
        sqlx::query(
            "UPDATE series SET title_romaji = 'Made in Abyss: Retsujitsu no Ougonkyou', \
                 title_english = 'Made in Abyss: The Golden City of the Scorching Sun', \
                 format = 'TV', episodes = 12 WHERE id = ?",
        )
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
        mark_first_season(&fx).await;
        write_sources(&fx, &files);
        fx
    };

    let fx = grabbed("afterafilm").await;
    sqlx::query(
        "INSERT INTO provider_relations_cache \
             (provider_id, related_provider_id, episodes, format, relation_type, media_type) \
         VALUES (1, 2, 1, 'MOVIE', 'PREQUEL', 'ANIME')",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx).len(), 1);

    // With no relations to say so, its place on TVDB does.
    let fx = grabbed("ontvdb").await;
    crate::models::series::set_tvdb_ids_if_unset(&fx.db, fx.series_id, 326109, 2)
        .await
        .unwrap();
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");

    // With neither it is a first season, and the file is left, logged
    // once rather than every tick.
    let fx = grabbed("nothingbefore").await;
    post_processing::run_once(&fx.state).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    let said: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE message LIKE 'Skipping %later season%'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(said, 1);
}

/// A complete collection grabbed for the first season, each later season
/// counted from 1 behind a marker that is no tag. The first season lands,
/// the rest stays in the download, and the release is not blocklisted.
#[tokio::test]
async fn a_complete_packs_first_season_lands_and_the_rest_stays() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - 01 [720p].mkv",
        "[G] Show Title - 02 [720p].mkv",
        "[G] Show Title S2 - 01 [720p].mkv",
        "[G] Show Title S2 - 02 [720p].mkv",
        "[G] Show Title S2 - 03 [720p].mkv",
        "[G] Show Title III - 1 [720p].mkv",
    ];
    let title = "[G] Show Title Complete [S01-S03] [720p]";
    let fx = seed_import_fixture("completepack", title, &[1, 2], true, &files).await;
    mark_first_season(&fx).await;
    write_sources(&fx, &files);

    let deleted = run_recording_deletes(&fx, "completepack", &files).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        landed(&fx),
        vec![
            "Show Title - S01E01.mkv".to_string(),
            "Show Title - S01E02.mkv".to_string()
        ]
    );
    assert_eq!(deleted, Vec::<String>::new());
    for file in files {
        assert!(fx.source_dir.join(file).exists(), "{file}");
    }
}

/// Another season's files are left in the download folder, their only
/// copy, so the import is partial and the torrent stays.
#[tokio::test]
async fn a_pack_with_another_seasons_files_keeps_its_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[J] Show Title - S01E01.mkv",
        "[J] Show Title - S01E02.mkv",
        "[J] Show Title - S02E01.mkv",
        "[J] Show Title - S02E02.mkv",
    ];
    let title = "[J] Show Title (Season 1 + 2)";
    let fx = seed_import_fixture("twoinone", title, &[1, 2], true, &files).await;
    mark_first_season(&fx).await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);

    let deleted = run_recording_deletes(&fx, "twoinone", &files).await;

    assert_eq!(landed(&fx).len(), 2, "its own season landed");
    assert_eq!(deleted, Vec::<String>::new());
    assert!(fx.source_dir.join(files[2]).exists());
    assert!(fx.source_dir.join(files[3]).exists());
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    // Nothing failed, and the log does not say so.
    let levels: Vec<(String, String)> = sqlx::query_as(
        "SELECT level, message FROM logs WHERE message LIKE 'Imported ''[J]%' \
             OR message LIKE 'Partial import%'",
    )
    .fetch_all(&fx.db)
    .await
    .unwrap();
    assert_eq!(levels.len(), 1, "{levels:?}");
    assert_eq!(levels[0].0, "info");
    assert!(levels[0].1.contains("without 2 of its files"), "{levels:?}");
}

/// The same through the finished-seed sweep: a run of files numbered
/// past the series' last episode.
#[tokio::test]
async fn a_pack_holding_the_next_seasons_run_outlives_its_seeding() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let names: Vec<String> = (1..=8)
        .map(|n| format!("[J] Show Title - {n:02}.mkv"))
        .collect();
    let files: Vec<&str> = names.iter().map(String::as_str).collect();
    let title = "[J] Show Title 1-8";
    let fx = seed_import_fixture("nextrun", title, &[1, 2, 3, 4], true, &files).await;
    sqlx::query("UPDATE series SET episodes = 4 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);
    let mut item = seeding("nextrun", &fx.source_dir);
    item.seeding_done = true;
    let client = Arc::new(ScriptedClient::new(vec![item]).with_files("nextrun", &files));
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&fx.state).await;
    let _ = post_processing::sweep_finished_seeds_now(&fx.state).await;

    assert_eq!(landed(&fx).len(), 4);
    assert_eq!(client.deleted(), Vec::<String>::new());
}

// ── Which release the file came from ─────────────────────────────────

/// `[G] Show - 01` and its `01v2` downloading side by side (RSS allows
/// it). The `v1` lands first and completes its own rows, not the newest
/// grab's, so the `v2` is still judged against the right release.
#[tokio::test]
async fn a_v2_replaces_the_v1_that_finished_first() {
    use crate::models::{episode_tags, grabbed_torrents};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let v1 = "[G] Show Title - 01 (1080p WEB-DL)";
    let v2 = "[G] Show Title - 01v2 (1080p WEB-DL)";
    let (file_1, file_2) = (format!("{v1}.mkv"), format!("{v2}.mkv"));
    let fx = seed_import_fixture("firstcut", v1, &[1], false, &[&file_1]).await;
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    fx.seed_grab_tags(v1, &[1]).await;
    sqlx::query("UPDATE episode_grab_history SET grabbed_at = datetime('now', '-1 hour')")
        .execute(&fx.db)
        .await
        .unwrap();
    let second = grabbed_torrents::record_grab(&fx.db, "revised", v2, fx.series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&fx.db, second, Some(1))
        .await
        .unwrap();
    for id in [fx.grab_id, second] {
        grabbed_torrents::mark_automatic(&fx.db, id).await.unwrap();
    }
    fx.seed_grab_tags(v2, &[1]).await;
    let run = |v2_done: bool| {
        let mut other = seeding("revised", &fx.source_dir);
        if !v2_done {
            other.state_kind = DownloadItemState::Downloading;
        }
        let client = ScriptedClient::new(vec![seeding("firstcut", &fx.source_dir), other])
            .with_files("firstcut", &[&file_1])
            .with_files("revised", &[&file_2]);
        let state = &fx.state;
        async move {
            install_pool(state, vec![(1, Arc::new(client), true)]).await;
            post_processing::run_once(state).await;
        }
    };
    let history = || async {
        sqlx::query_as::<_, (String, String)>(
            "SELECT release_title, state FROM episode_grab_history ORDER BY id",
        )
        .fetch_all(&fx.db)
        .await
        .unwrap()
    };
    let row = |title: &str, state: &str| (title.to_string(), state.to_string());
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(&file_1), b"v1 content").unwrap();

    run(false).await;

    assert_eq!(library_bodies(&fx), vec!["v1 content"]);
    assert_eq!(
        history().await,
        vec![row(v1, "completed"), row(v2, "grabbed")]
    );
    // The episode's one tag row is still the download's, and keeps the
    // landed file's for when that ends.
    let tag = episode_tags::get_for_series(&fx.db, fx.series_id)
        .await
        .unwrap()
        .remove(&1)
        .unwrap();
    assert_eq!(
        (tag.state.as_str(), tag.release_title.as_str()),
        ("grabbed", v2)
    );

    std::fs::write(fx.source_dir.join(&file_2), b"v2 content!").unwrap();
    run(true).await;

    assert_eq!(library_bodies(&fx), vec!["v2 content!"]);
    assert_eq!(state_and_reason(&fx.db, second).await.0, "imported");
    assert_eq!(
        history().await,
        vec![row(v1, "replaced"), row(v2, "completed")]
    );
    let tag = episode_tags::get_for_series(&fx.db, fx.series_id)
        .await
        .unwrap()
        .remove(&1)
        .unwrap();
    assert_eq!(
        (tag.state.as_str(), tag.release_title.as_str()),
        ("completed", v2)
    );
}

/// The same two with the `v2` given up after the `v1` landed: the tag
/// row goes back to the file that did land.
#[tokio::test]
async fn a_failed_grab_gives_the_tag_back_to_a_file_that_landed_meanwhile() {
    use crate::models::{episode_tags, grabbed_torrents};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (first, other) = (
        "[G] Show Title - 01 (720p WEB-DL)",
        "[H] Show Title - 01 (BD 1080p)",
    );
    let file = format!("{first}.mkv");
    let fx = seed_import_fixture("landsfirst", first, &[1], false, &[&file]).await;
    write_sources(&fx, &[&file]);
    fx.seed_grab_tags(first, &[1]).await;
    grabbed_torrents::record_grab(&fx.db, "stillcoming", other, fx.series_id, &[1], false)
        .await
        .unwrap();
    fx.seed_grab_tags(other, &[1]).await;

    run_recording_deletes(&fx, "landsfirst", &[&file]).await;
    episode_tags::mark_grab_failed_for_release(&fx.db, fx.series_id, other)
        .await
        .unwrap();

    let tag = episode_tags::get_for_series(&fx.db, fx.series_id)
        .await
        .unwrap()
        .remove(&1)
        .unwrap();
    assert_eq!(
        (
            tag.state.as_str(),
            tag.release_title.as_str(),
            tag.quality_tag.as_str()
        ),
        ("completed", first, "WEB-720p")
    );
}

/// A picker pack writes no grab-time row for an episode with a file on
/// disk. The import still records the new file's release, so Reclassify
/// and Undo don't tag it as the release it replaced.
#[tokio::test]
async fn a_picked_packs_file_is_the_packs_and_not_the_one_it_replaced() {
    use crate::models::episode_tags;
    use crate::services::media;
    use crate::services::source::classify_release_sync;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[New] Show Title - 01 (BD 1080p).mkv",
        "[New] Show Title - 02 (BD 1080p).mkv",
    ];
    let title = "[New] Show Title (01-02) (BD 1080p)";
    let old_title = "[Old] Show Title - 01 (720p WEB-DL)";
    let fx = seed_import_fixture("pickedpack", title, &[1, 2], true, &files).await;
    write_sources(&fx, &files);
    write_library_episode(&fx, 1);
    let web = classify_release_sync(old_title, None);
    episode_tags::record_grab(&fx.db, fx.series_id, 1, &web, old_title, "Old", 13, false)
        .await
        .unwrap();
    episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();
    let on_disk = "Show Title - S01E01.mkv";
    episode_tags::mark_grab_history_completed(&fx.db, fx.series_id, 1, on_disk, 13)
        .await
        .unwrap();
    // The picker's commit: a row for the episode with no file only.
    fx.seed_grab_tags(title, &[2]).await;

    run_recording_deletes(&fx, "pickedpack", &files).await;

    let tag = || async {
        let tag = episode_tags::get_for_series(&fx.db, fx.series_id)
            .await
            .unwrap()
            .remove(&1)
            .unwrap();
        (tag.state, tag.release_title, tag.quality_tag)
    };
    let the_packs = (
        "completed".to_string(),
        title.to_string(),
        "BD-1080p".to_string(),
    );
    assert_eq!(tag().await, the_packs);
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT release_title, state, file_name FROM episode_grab_history \
         WHERE episode_number = 1 ORDER BY id",
    )
    .fetch_all(&fx.db)
    .await
    .unwrap();
    let row =
        |title: &str, state: &str| (title.to_string(), state.to_string(), on_disk.to_string());
    assert_eq!(
        rows,
        vec![row(old_title, "replaced"), row(title, "completed")]
    );
    let root = fx.media_root.path().to_string_lossy().to_string();
    let disk = media::scan_series_folder(&root, "Show Title").await;
    let names = post_processing::ReleaseNames::load(&fx.db, fx.series_id).await;
    let episode_1 = disk.iter().find(|f| f.holds(1)).unwrap();
    assert_eq!(names.release_of(episode_1), Some(title));

    // Undo and Reclassify build the row again from the file.
    episode_tags::clear_episode_tag(&fx.db, fx.series_id, 1)
        .await
        .unwrap();
    crate::handlers::library::crud::reclassify_on_disk_episode(&fx.state, fx.series_id, 1)
        .await
        .unwrap();
    assert_eq!(tag().await, the_packs);
}

/// Two releases of one episode that landed under the same file name,
/// the one grabbed first landing last. The file is the one whose row is
/// `completed`, not the newer grab's that it replaced.
#[tokio::test]
async fn a_file_is_named_after_the_release_that_is_on_disk_now() {
    use crate::models::episode_tags;
    use crate::services::media;
    use crate::services::source::ClassificationResult;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("landedlast", "x", &[1], false, &[]).await;
    write_library_episode(&fx, 1);
    for (title, state, hours_ago) in [
        ("[A] Show - 01", "completed", 2),
        ("[B] Show - 01", "replaced", 1),
    ] {
        let id = episode_tags::record_grab(
            &fx.db,
            fx.series_id,
            1,
            &ClassificationResult::unknown(),
            title,
            "",
            1,
            false,
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE episode_grab_history SET state = ?, file_name = 'Show Title - S01E01.mkv', \
                 grabbed_at = datetime('now', ? || ' hours') WHERE id = ?",
        )
        .bind(state)
        .bind(format!("-{hours_ago}"))
        .bind(id)
        .execute(&fx.db)
        .await
        .unwrap();
    }
    let root = fx.media_root.path().to_string_lossy().to_string();
    let disk = media::scan_series_folder(&root, "Show Title").await;
    let names = post_processing::ReleaseNames::load(&fx.db, fx.series_id).await;
    assert_eq!(names.release_of(&disk[0]), Some("[A] Show - 01"));
}

// ── Samples ──────────────────────────────────────────────────────────

/// A sample beside the episode is left out, or the two would tie on one
/// slot and fail the grab.
#[tokio::test]
async fn a_sample_beside_the_episode_is_left_out_of_the_import() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, sample) in [
        (
            "samplefolder",
            "Sample/[Group] Show Title - 02 (BD 1080p).sample.mkv",
        ),
        (
            "samplename",
            "[Group] Show Title - 02 (BD 1080p)-sample.mkv",
        ),
        (
            "samplefolderonly",
            "Sample/[Group] Show Title - 02 (BD 1080p).mkv",
        ),
    ] {
        let files = ["[Group] Show Title - 02 (BD 1080p).mkv", sample];
        let fx = seed_import_fixture(
            hash,
            "[Group] Show Title - 02 (BD 1080p)",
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

/// The same release grabbed again while its file (a hard link of the
/// download) is still in the library: no upgrade of itself, so nothing
/// is recycled.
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

/// `Show - OVA` picked from episode 3's list takes episode 3's tag row
/// over. Filed under Specials, it clears only its own rows, so episode 3's
/// file keeps its row.
#[tokio::test]
async fn a_special_grabbed_from_an_episodes_row_gives_the_episode_its_tag_back() {
    use crate::models::episode_tags;
    use crate::services::source;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let ova = "[A] Show Title - OVA (1080p) [BH10K001].mkv";
    let fx = seed_import_fixture("ovafromrow", ova, &[3], false, &[ova]).await;
    write_sources(&fx, &[ova]);
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    // Episode 3 as an earlier import left it.
    write_library_episode(&fx, 3);
    let own = "[B] Show Title - 03 [1080p HEVC][BH10D003].mkv";
    let class = source::classify_release_sync(own, Some("1080p"));
    episode_tags::record_grab(&fx.db, fx.series_id, 3, &class, own, "B", 13, false)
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
    episode_tags::record_grab(&fx.db, fx.series_id, 3, &ova_class, ova, "A", 13, false)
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
    // The special's grab no longer lists the episode, or a later upgrade
    // of episode 3 would remove its torrent.
    let of_episode_3 =
        crate::models::grabbed_torrents::find_imported_for_episode(&fx.db, fx.series_id, 3)
            .await
            .unwrap();
    assert!(of_episode_3.is_empty(), "{of_episode_3:?}");
}

/// The `.mkv` names in the Specials folder, sorted.
fn specials_in(fx: &ImportFixture) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(series_dir(fx).join("Specials"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".mkv"))
        .collect();
    names.sort();
    names
}

/// Erai-raws name the OADs of a show `<Show> OAD - 08`. A batch of them
/// picked by hand for the TV series landed as episodes 1 to 8, over the
/// episode 8 on disk.
#[tokio::test]
async fn a_pack_of_oads_named_after_the_show_replaces_no_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title OAD - 01 ~ 08 [1080p][BATCH]";
    let files = [
        "[Group] Show Title OAD - 07 [1080p].mkv",
        "[Group] Show Title OAD - 08 [1080p].mkv",
    ];
    // The list a grab made before the pack read as specials holds.
    let list: Vec<i32> = (1..=8).collect();
    let fx = seed_import_fixture("oadbatch", title, &list, true, &files).await;
    write_sources(&fx, &files);
    sqlx::query("UPDATE series SET format = 'TV', episodes = 25 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_library_episode(&fx, 8);
    fx.seed_grab_tags(title, &list).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()]);
    let specials = specials_in(&fx);
    assert!(
        specials.len() == 2 && specials[0].contains("S00E07") && specials[1].contains("S00E08"),
        "{specials:?}"
    );
    // No episode reads as downloading or downloaded by the pack.
    assert!(fx.tag_states().await.is_empty());
}

/// One of those OADs, picked from episode 8's own list.
#[tokio::test]
async fn an_oad_picked_from_an_episodes_row_is_filed_as_a_special() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let oad = "[Group] Show Title OAD - 08 END [1080p].mkv";
    let fx = seed_import_fixture("oadfromrow", oad, &[8], false, &[oad]).await;
    write_sources(&fx, &[oad]);
    sqlx::query("UPDATE series SET format = 'TV', episodes = 25 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_library_episode(&fx, 8);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()]);
    let specials = specials_in(&fx);
    assert!(
        specials.len() == 1 && specials[0].contains("S00E08"),
        "{specials:?}"
    );
}

/// Two OVAs in one file, `OVA 01 - 02`, picked from episode 2's own list.
#[tokio::test]
async fn an_ova_range_across_a_spaced_dash_replaces_no_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let ova = "[Group] Show Title OVA 01 - 02 [480p].mkv";
    let fx = seed_import_fixture("ovarange", ova, &[2], false, &[ova]).await;
    write_sources(&fx, &[ova]);
    sqlx::query("UPDATE series SET format = 'TV', episodes = 13 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_library_episode(&fx, 2);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx), vec![OLD_BODY.to_string()]);
    let specials = specials_in(&fx);
    assert!(
        specials.len() == 1 && specials[0].contains("S00E01"),
        "{specials:?}"
    );
}

/// A special's grab lists no episode. A file with no history is
/// classified under the newest grab that lists none, which is meant for
/// old batches: the special is not the release it came from.
#[tokio::test]
async fn a_file_with_no_history_is_not_taken_for_a_specials() {
    use crate::models::grabbed_torrents;
    use crate::services::media;
    use post_processing::ReleaseNames;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let ova = "[A] Show Title - OVA (1080p) [BH10K001].mkv";
    let fx = seed_import_fixture("ovanolist", ova, &[], false, &[]).await;
    crate::test_support::mark_imported(&fx.db, fx.grab_id)
        .await
        .unwrap();
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    // A pack of specials whose marker ends the show's name.
    let oads = "[B] Show Title OAD - 01 ~ 08 [1080p][BATCH]";
    let id = grabbed_torrents::record_grab(&fx.db, "oadnolist", oads, fx.series_id, &[], true)
        .await
        .unwrap()
        .unwrap();
    crate::test_support::mark_imported(&fx.db, id)
        .await
        .unwrap();
    write_library_episode(&fx, 4);
    let root = fx.media_root.path().to_string_lossy().to_string();
    let files = media::scan_series_folder(&root, "Show Title").await;
    let names = ReleaseNames::load(&fx.db, fx.series_id).await;
    assert_eq!(names.release_of(&files[0]), None);

    let batch = "[Old] Show Title (BD 1080p)";
    let id = grabbed_torrents::record_grab(&fx.db, "oldbatch", batch, fx.series_id, &[], true)
        .await
        .unwrap()
        .unwrap();
    crate::test_support::mark_imported(&fx.db, id)
        .await
        .unwrap();
    let names = ReleaseNames::load(&fx.db, fx.series_id).await;
    assert_eq!(names.release_of(&files[0]), Some(batch));
}

/// A library that existed before Ryokan, its files named `<Name with a
/// number> (<year>) <NN>.mkv` (`Cyborg 009 (1979) 31.mkv` in the
/// AnimeTosho corpus). The scan read every one as the name's number, so an
/// upgrade of that one episode retired the whole season.
#[tokio::test]
async fn an_upgrade_of_one_episode_keeps_the_other_files_of_a_show_named_with_a_number() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Golgo 13 - 13 (1080p).mkv"];
    let fx = seed_import_fixture(
        "golgo13",
        "[New] Golgo 13 - 13 (1080p)",
        &[13],
        false,
        &files,
    )
    .await;
    sqlx::query(
        "UPDATE series SET title_romaji = 'Golgo 13', title_english = 'Golgo 13' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);
    let old: Vec<std::path::PathBuf> = (1..=14)
        .map(|n| write_in_series(&fx, &format!("Golgo 13 (2008) {n:02}.mkv")))
        .collect();

    post_processing::run_once(&fx.state).await;

    let gone: Vec<String> = old
        .iter()
        .filter(|p| !p.exists())
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        gone,
        vec!["Golgo 13 (2008) 13.mkv".to_string()],
        "importing episode 13 removed {} files (state {:?})",
        gone.len(),
        state_and_reason(&fx.db, fx.grab_id).await
    );
}

/// A disc volume's pack titled `21-24` that carries the disc's
/// mini-anime `09` and `10` in a folder of its own: the shorts are not
/// filed as the series' episodes 9 and 10 over the real ones, and the
/// download stays for them.
#[tokio::test]
async fn a_volume_packs_mini_anime_folder_never_replaces_earlier_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "～●●的魔法/[Group][Show Title][～●●的魔法][09][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "～●●的魔法/[Group][Show Title][～●●的魔法][10][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "[Group][Show Title][21][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "[Group][Show Title][22][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "[Group][Show Title][23][1080P][BDRip][HEVC-10bit][FLAC].mkv",
        "[Group][Show Title][24][1080P][BDRip][HEVC-10bit][FLACx2].mkv",
    ];
    let title = "[Group][Show Title][21-24TV][BOX6][1080P][BDRip][HEVC-10bit][FLAC][MKV]";
    let fx = seed_import_fixture("box6", title, &[21, 22, 23, 24], true, &files).await;
    sqlx::query("UPDATE series SET episodes = 28 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    for ep in [9, 10, 21, 22, 23, 24] {
        write_library_episode(&fx, ep);
    }
    for name in files {
        let path = fx.source_dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"video content").unwrap();
    }

    let deleted = run_recording_deletes(&fx, "box6", &files).await;
    assert!(
        deleted.is_empty(),
        "the shorts' only copy left: {deleted:?}"
    );
    let import_mode: String =
        sqlx::query_scalar("SELECT import_mode FROM grabbed_torrents WHERE hash = 'box6'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert_eq!(import_mode, "partial", "the download stays for the shorts");

    let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
    let body_of = |ep: i32| -> String {
        let name = landed(&fx)
            .into_iter()
            .find(|n| n.contains(&format!("S01E{ep:02}")))
            .unwrap_or_else(|| panic!("episode {ep} has no file: {:?}", landed(&fx)));
        std::fs::read_to_string(season_dir.join(name)).unwrap()
    };
    assert_eq!(
        body_of(21),
        "video content",
        "the volume's own episodes land"
    );
    assert_eq!(
        (body_of(9), body_of(10)),
        (OLD_BODY.to_string(), OLD_BODY.to_string()),
        "the mini-anime shorts replaced the real episodes 9 and 10: {:?}",
        landed(&fx)
    );
}

/// A template the settings page accepts, whose names the scan reads as
/// episode 8 for this show, and the show set up with it.
const YEAR_TEMPLATE: &str = "{series.title} ({series.year}) {episode.number:00}{ext}";
const TEAM_08: &str = "Kidou Senshi Gundam: Dai 08 MS Shoutai";

async fn seed_team_08(hash: &str, episode: i32) -> ImportFixture {
    use crate::services::naming::{TemplateKind, validate};

    validate(TemplateKind::EpisodeFile, YEAR_TEMPLATE).expect("the template is accepted");
    let title = format!("[New] {TEAM_08} - {episode:02} (1080p)");
    let file = format!("{title}.mkv");
    let fx = seed_import_fixture(hash, &title, &[episode], false, &[&file]).await;
    sqlx::query(
        "UPDATE series SET title = ?1, title_romaji = ?1, season_year = 1996, episodes = 12 \
         WHERE id = ?2",
    )
    .bind(TEAM_08)
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    sqlx::query("UPDATE config SET episode_file_format = ? WHERE id = 1")
        .bind(YEAR_TEMPLATE)
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &[&file]);
    fx
}

/// The series folder's files by the episode the scan reads each as.
async fn episodes_on_disk(fx: &ImportFixture) -> Vec<(i32, String)> {
    let root = fx.media_root.path().to_string_lossy().into_owned();
    let mut found: Vec<(i32, String)> =
        crate::services::media::scan_series_folder(&root, "Show Title")
            .await
            .into_iter()
            .map(|f| (f.episode_number, f.filename))
            .collect();
    found.sort();
    found
}

#[tokio::test]
async fn an_import_is_read_back_as_its_episode_whatever_number_the_title_has() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_team_08("team08e3", 3).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let on_disk = episodes_on_disk(&fx).await;
    assert_eq!(on_disk.len(), 1, "{on_disk:?}");
    assert_eq!(on_disk[0].0, 3, "{on_disk:?}");
}

/// The names the template gave this show's files before, each read as
/// episode 8. Importing episode 8 takes none of them for an old copy.
#[tokio::test]
async fn an_import_keeps_other_episodes_whose_names_read_as_its_own() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_team_08("team08e8", 8).await;
    let earlier: Vec<std::path::PathBuf> = (1..=7)
        .map(|n| {
            let name = format!("Kidou Senshi Gundam_ Dai 08 MS Shoutai (1996) {n:02}.mkv");
            write_in_series(&fx, &format!("Season 01/{name}"))
        })
        .collect();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    for path in &earlier {
        assert_eq!(
            std::fs::read_to_string(path).unwrap_or_default(),
            OLD_BODY,
            "{}",
            path.display()
        );
    }
    let on_disk = episodes_on_disk(&fx).await;
    assert_eq!(on_disk.len(), 8, "{on_disk:?}");
}

/// A library can keep its files as links to another drive. While that
/// drive is offline the link still has the special's name, and a new
/// special does not take its place. That is no fault of the release, which
/// stays off the blocklist.
#[cfg(unix)]
#[tokio::test]
async fn a_special_does_not_replace_a_link_whose_target_is_offline() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (i, mode) in ["hardlink", "copy", "move"].into_iter().enumerate() {
        let file = "[Group] Show Title - OVA 01 (1080p).mkv";
        let title = "[Group] Show Title - OVA 01 (1080p)";
        let hash = format!("offlinespecial{i}");
        let fx = seed_import_fixture(&hash, title, &[3], false, &[file]).await;
        sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
            .bind(fx.series_id)
            .execute(&fx.db)
            .await
            .unwrap();
        sqlx::query("UPDATE config SET post_processing_mode = ? WHERE id = 1")
            .bind(mode)
            .execute(&fx.db)
            .await
            .unwrap();
        write_sources(&fx, &[file]);
        let specials = series_dir(&fx).join(post_processing::SPECIALS_FOLDER);
        std::fs::create_dir_all(&specials).unwrap();
        let link = specials.join("Show Title - S00E01.mkv");
        let offline = std::path::Path::new("/mnt/offline-drive/Show Title - S00E01.mkv");
        std::os::unix::fs::symlink(offline, &link).unwrap();

        let deleted = run_recording_deletes(&fx, &hash, &[file]).await;

        assert_eq!(std::fs::read_link(&link).unwrap(), offline, "{mode}");
        assert_eq!(std::fs::read_dir(&specials).unwrap().count(), 1, "{mode}");
        let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("removed", "given_up"),
            "{mode}"
        );
        assert_eq!(deleted, Vec::<String>::new(), "{mode}");
        assert!(fx.source_dir.join(file).exists(), "{mode}");
    }
}

/// Under templates the settings page accepts, an episode whose title no
/// provider has yet is still found in the library after its import.
#[tokio::test]
async fn an_import_without_an_episode_title_is_read_back_as_its_episode() {
    use crate::services::naming::{TemplateKind, validate};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, template, want) in [
        (
            "untitlednumber",
            "{episode.number:00} - {episode.title} [{quality.full}]{ext}",
            "Season 01/05 - [1080p BluRay].mkv",
        ),
        (
            "untitledseries",
            "{series.title} {episode.number:00} - {episode.title} [{quality.full}]{ext}",
            "Season 01/Show Title - S01E05.mkv",
        ),
    ] {
        validate(TemplateKind::EpisodeFile, template).expect("the template is accepted");
        let title = "[Group] Show Title - 05 (BD 1080p)";
        let file = format!("{title}.mkv");
        let fx = seed_import_fixture(hash, title, &[5], false, &[&file]).await;
        sqlx::query("UPDATE config SET episode_file_format = ? WHERE id = 1")
            .bind(template)
            .execute(&fx.db)
            .await
            .unwrap();
        write_sources(&fx, &[&file]);

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(episodes_on_disk(&fx).await, [(5, want.to_string())]);
    }
}

/// Releases under the season the series' title only numbers ("The Outcast
/// 2"), which is longer than the season before it: `S2 - 14` is no episode 2.
#[tokio::test]
async fn a_release_of_the_season_the_title_only_numbers_lands_as_its_own_episodes() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let show = "[Group] Hitori no Shita - The Outcast S2";
    let mapped = [(THE_OUTCAST_2.anilist_id, 1, 2, Some(0))];
    for placements in [&mapped[..], &[]] {
        anibridge::seed_tvdb_placements_for_tests(placements).await;
        for (title, episodes) in [
            (format!("{show} - 14 (1080p)"), 14..=14),
            (format!("{show} (13-24) (1080p) [Batch]"), 13..=24),
        ] {
            let episodes: Vec<i32> = episodes.collect();
            let files: Vec<String> = episodes
                .iter()
                .map(|n| format!("{show} - {n:02} (1080p).mkv"))
                .collect();
            let files: Vec<&str> = files.iter().map(String::as_str).collect();
            let is_pack = files.len() > 1;
            let fx = seed_import_fixture("numbered", &title, &episodes, is_pack, &files).await;
            make_sequel(&fx.db, fx.series_id, &THE_OUTCAST_2).await;
            write_sources(&fx, &files);

            post_processing::run_once(&fx.state).await;

            let state = state_and_reason(&fx.db, fx.grab_id).await;
            assert_eq!(state.0, "imported", "{title}: {state:?}");
            let landed = landed(&fx);
            let missing = |n: &&i32| !landed.iter().any(|f| f.ends_with(&format!("E{n:02}.mkv")));
            assert_eq!(
                (landed.len(), episodes.iter().find(missing)),
                (episodes.len(), None),
                "{title}: {landed:#?}"
            );
        }
    }
}
