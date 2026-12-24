//! The tag row and the file it describes: which release a library file is
//! classified under, and what the classify scan does when the row's file
//! was replaced or is gone. Real temp folders, no download client.

use crate::models::{episode_tags, grabbed_torrents};
use crate::services::notifications::NotificationEvent;
use crate::services::post_processing;
use crate::services::source;
use crate::test_support::{
    build_test_app_state, in_memory_pool, record_notifications, seed_series,
};

use super::POST_PROC_TEST_SERIALIZER;

struct Library {
    db: sqlx::SqlitePool,
    state: crate::AppState,
    series_id: i64,
    media_root: tempfile::TempDir,
}

/// What a tag row says: state, source, resolution, release title.
type Tag = (String, String, String, String);

impl Library {
    async fn new() -> Self {
        let media_root = tempfile::TempDir::new().unwrap();
        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO config (id, post_processing_enabled, media_root) VALUES (1, 1, ?)",
        )
        .bind(media_root.path().to_string_lossy().to_string())
        .execute(&db)
        .await
        .unwrap();
        let series_id = seed_series(&db, 1, "Show Title").await;
        Library {
            state: build_test_app_state(db.clone(), None),
            db,
            series_id,
            media_root,
        }
    }

    fn series_dir(&self) -> std::path::PathBuf {
        self.media_root.path().join("Show Title")
    }

    /// A file under the series folder holding `bytes` bytes.
    fn put(&self, rel: &str, bytes: usize) -> std::path::PathBuf {
        let path = self.series_dir().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![b'v'; bytes]).unwrap();
        path
    }

    /// What an import of `release` for `episode` leaves in the database:
    /// an imported grab, a `completed` tag row, and a history row naming
    /// the library file. The file itself is `put` by the test.
    async fn imported(&self, episode: i32, release: &str, file_name: &str, bytes: usize) {
        let hash = format!("hash{episode:02}{}", release.len());
        let grab = grabbed_torrents::record_grab(
            &self.db,
            &hash,
            release,
            self.series_id,
            &[episode],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        crate::test_support::mark_imported(&self.db, grab)
            .await
            .unwrap();
        let class = source::classify_release_sync(release, None);
        episode_tags::record_grab(
            &self.db,
            self.series_id,
            episode,
            &class,
            release,
            "",
            bytes as i64,
            false,
        )
        .await
        .unwrap();
        episode_tags::mark_completed(&self.db, self.series_id, &[episode])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(
            &self.db,
            self.series_id,
            episode,
            file_name,
            bytes as i64,
        )
        .await
        .unwrap();
    }

    async fn tag(&self, episode: i32) -> Option<Tag> {
        sqlx::query_as(
            "SELECT state, source, resolution, release_title FROM episode_quality_tags \
             WHERE series_id = ? AND episode_number = ?",
        )
        .bind(self.series_id)
        .bind(episode)
        .fetch_optional(&self.db)
        .await
        .unwrap()
    }

    async fn history(&self, episode: i32) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT state, file_name FROM episode_grab_history \
             WHERE series_id = ? AND episode_number = ? ORDER BY id",
        )
        .bind(self.series_id)
        .bind(episode)
        .fetch_all(&self.db)
        .await
        .unwrap()
    }

    async fn scan(&self) {
        post_processing::scan_series_for_unclassified(&self.state, self.series_id).await;
    }

    /// A scan during which `meanwhile` happens: after it has listed its
    /// files and before it has read any, as while a slow disk is probed.
    async fn scan_during(&self, meanwhile: impl Future<Output = ()>) -> usize {
        let probes = crate::services::source_ffprobe::hold_every_probe().await;
        let import = post_processing::POST_PROC_LOCK.lock().await;
        let (state, series_id) = (self.state.clone(), self.series_id);
        let scan = tokio::spawn(async move {
            post_processing::scan_series_for_unclassified(&state, series_id)
                .await
                .files_classified
        });
        // The scan takes its place in line for the lock. The lock goes
        // round in order, so holding it again means the listing is over.
        tokio::task::yield_now().await;
        drop(import);
        drop(post_processing::POST_PROC_LOCK.lock().await);
        assert!(!scan.is_finished(), "the scan did not wait for its probes");
        meanwhile.await;
        drop(probes);
        scan.await.unwrap()
    }

    /// Back to unclassified, as a changed group table leaves a row.
    async fn unclassify(&self, episode: i32) {
        sqlx::query(
            "UPDATE episode_quality_tags SET source = '', resolution = '', quality_tag = '',
                 classification_attempted_at = NULL
             WHERE series_id = ? AND episode_number = ?",
        )
        .bind(self.series_id)
        .bind(episode)
        .execute(&self.db)
        .await
        .unwrap();
    }

    /// The grab-time rows of a release, and its grab under way.
    async fn downloading(&self, episode: i32, release: &str) -> i64 {
        let class = source::classify_release_sync(release, None);
        let grab = grabbed_torrents::record_grab(
            &self.db,
            &format!("down{episode:02}{}", release.len()),
            release,
            self.series_id,
            &[episode],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        episode_tags::record_grab(
            &self.db,
            self.series_id,
            episode,
            &class,
            release,
            "",
            9,
            false,
        )
        .await
        .unwrap();
        grab
    }
}

const BD_10: &str = "[BH25bd] Show Title - 10 (BD 1080p FLAC) [EEEE0001].mkv";

/// Files put in the series folder by hand, beside one episode Ryokan
/// grabbed, are classified by their own names, not under that grab.
#[tokio::test]
async fn a_file_ryokan_did_not_grab_is_not_tagged_from_another_episodes_grab() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put("Season 01/Show Title - S01E10.mkv", 10);
    lib.imported(10, BD_10, "Show Title - S01E10.mkv", 10).await;
    let own = "[Group] Show Title - 07 (1080p) [ABCD1207].mkv";
    lib.put(own, 7);

    lib.scan().await;

    let (state, source, _, release) = lib.tag(7).await.expect("the file is tagged");
    assert_eq!(state, "completed");
    assert_eq!(release, own, "tagged under another episode's release");
    assert_ne!(source, "BluRay");
}

/// Episode 11's web file was replaced by hand with a BD remux. The row is
/// written again from the remux, not left describing the gone file.
#[tokio::test]
async fn a_file_put_in_place_of_a_grabbed_one_is_tagged_for_itself() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let web = "[BH25] Show Title - 11 (WEB 1080p) [FFFF0011].mkv";
    lib.imported(11, web, "Show Title - S01E11.mkv", 11).await;
    let remux = "[Group] Show Title - 11 [BDRemux 1920x1080 HEVC FLAC].mkv";
    lib.put(&format!("Season 01/{remux}"), 40);

    lib.scan().await;

    let (state, source, _, release) = lib.tag(11).await.expect("still tagged");
    assert_eq!(state, "completed");
    assert_eq!(
        release, remux,
        "the row still describes the file that is gone"
    );
    assert_eq!(source, "BluRay");
    assert_eq!(
        lib.history(11).await,
        vec![
            ("removed".to_string(), "Show Title - S01E11.mkv".to_string()),
            ("completed".to_string(), remux.to_string()),
        ]
    );
}

/// The same file under another name, or in another container, is the
/// same file: its row is left alone.
#[tokio::test]
async fn a_renamed_or_remuxed_file_keeps_its_tag() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let web = "[BH25] Show Title - 11 (WEB 1080p) [FFFF0011].mkv";
    lib.imported(11, web, "Show Title - S01E11.mkv", 11).await;
    lib.imported(12, web, "Show Title - S01E12.mkv", 12).await;
    // Renamed by hand: another name, the same bytes.
    lib.put("Season 01/Show Title - 11 - Renamed.mkv", 11);
    // Rewritten by a script: the same name, another container and size.
    lib.put("Season 01/Show Title - S01E12.mp4", 30);

    lib.scan().await;

    for episode in [11, 12] {
        let (state, source, _, release) = lib.tag(episode).await.unwrap();
        assert_eq!((state.as_str(), release.as_str()), ("completed", web));
        assert_eq!(source, "Web", "episode {episode}");
    }
}

/// An imported episode whose file was deleted outside Ryokan loses its
/// `completed` row, so it counts as missing again.
#[tokio::test]
async fn an_imported_episode_whose_file_is_gone_stops_counting_as_downloaded() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let release = "[BH25] Show Title - 01-02 (1080p)";
    lib.put("Season 01/Show Title - S01E01.mkv", 5);
    lib.imported(1, release, "Show Title - S01E01.mkv", 5).await;
    lib.imported(2, release, "Show Title - S01E02.mkv", 5).await;

    lib.scan().await;

    assert_eq!(lib.tag(1).await.unwrap().0, "completed");
    assert_eq!(lib.tag(2).await, None, "the gone file still counts");
    assert_eq!(lib.history(2).await[0].0, "removed");
}

/// What the scan can't tell is kept: a download finished with
/// post-processing off has no library file by design, a folder that can't
/// be looked at is not one that is gone, and a season or series folder that
/// is a link to nowhere is on a disk that went away.
#[cfg(unix)]
#[tokio::test]
async fn a_completed_row_is_kept_when_nothing_shows_its_file_was_deleted() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let release = "[BH25] Show Title - 03 (1080p)";
    // Finished, never imported: no library file on the history row.
    let class = source::classify_release_sync(release, None);
    episode_tags::record_grab(&lib.db, lib.series_id, 3, &class, release, "", 5, false)
        .await
        .unwrap();
    episode_tags::mark_completed(&lib.db, lib.series_id, &[3])
        .await
        .unwrap();
    lib.put("Season 01/Show Title - S01E01.mkv", 5);
    lib.imported(1, release, "Show Title - S01E01.mkv", 5).await;

    lib.scan().await;
    assert_eq!(lib.tag(3).await.unwrap().0, "completed");

    // Listed, but not entered.
    let set_mode = |mode| {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(lib.media_root.path(), mode).unwrap();
    };
    set_mode(0o600);
    lib.scan().await;
    set_mode(0o755);
    assert_eq!(lib.tag(1).await.unwrap().0, "completed");

    for folder in [lib.series_dir().join("Season 01"), lib.series_dir()] {
        std::fs::remove_dir_all(&folder).unwrap();
        std::os::unix::fs::symlink(lib.media_root.path().join("gone"), &folder).unwrap();
        lib.scan().await;
        for episode in [1, 3] {
            assert_eq!(lib.tag(episode).await.unwrap().0, "completed");
        }
    }
}

/// A series whose whole folder was deleted outside Ryokan, or that a restored
/// backup brought back without its files, counts as missing. The files are
/// known as the release they were when the folder is put back.
#[tokio::test]
async fn a_series_whose_folder_is_gone_counts_as_missing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let release = "[BH25] Show Title - 01-02 (1080p)";
    std::fs::create_dir(lib.media_root.path().join("Another Show")).unwrap();
    for (episode, name) in [
        (1, "Show Title - S01E01.mkv"),
        (2, "Show Title - S01E02.mkv"),
    ] {
        lib.put(&format!("Season 01/{name}"), 5);
        lib.imported(episode, release, name, 5).await;
    }
    let away = lib.media_root.path().join("away");
    std::fs::rename(lib.series_dir(), &away).unwrap();

    lib.scan().await;
    for episode in [1, 2] {
        assert_eq!(lib.tag(episode).await, None, "episode {episode}");
        assert_eq!(lib.history(episode).await[0].0, "removed");
    }

    std::fs::rename(&away, lib.series_dir()).unwrap();
    lib.scan().await;
    for episode in [1, 2] {
        let (state, _, _, title) = lib.tag(episode).await.unwrap();
        assert_eq!((state.as_str(), title.as_str()), ("completed", release));
    }
}

/// Delete, then Undo: the restored file is tagged under its own release,
/// not the series' newest imported grab.
#[tokio::test]
async fn a_restored_file_is_tagged_as_the_release_it_came_from() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let web = "[BH25] Show Title - 02 (1080p) [GGGG0002].mkv";
    let bd = "[BH25] Show Title - 03 (BD 1080p FLAC) [GGGG0003].mkv";
    lib.put("Season 01/Show Title - S01E02.mkv", 5);
    lib.imported(2, web, "Show Title - S01E02.mkv", 5).await;
    lib.put("Season 01/Show Title - S01E03.mkv", 6);
    lib.imported(3, bd, "Show Title - S01E03.mkv", 6).await;
    // What the delete does to episode 3's rows; Undo put the file back.
    episode_tags::clear_episode_tag(&lib.db, lib.series_id, 3)
        .await
        .unwrap();
    episode_tags::mark_grab_history_removed(&lib.db, lib.series_id, 3)
        .await
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET state = 'removed' WHERE torrent_name = ?")
        .bind(bd)
        .execute(&lib.db)
        .await
        .unwrap();

    crate::handlers::library::crud::reclassify_on_disk_episode(&lib.state, lib.series_id, 3)
        .await
        .expect("reclassified");

    let (_, source, _, release) = lib.tag(3).await.unwrap();
    assert_eq!(release, bd);
    assert_eq!(source, "BluRay");
}

/// Episode 5's imported file is gone. A sequel's `S02E05` in the folder of
/// a known first season is another season's (`own_season`), so it doesn't
/// keep the gone file's row.
#[tokio::test]
async fn another_seasons_file_does_not_keep_a_gone_episodes_row() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    sqlx::query("UPDATE series SET episodes = 12, format = 'TV', cumulative_offset_known = 1")
        .execute(&lib.db)
        .await
        .unwrap();
    let release = "[BH25] Show Title - 05 (1080p)";
    lib.imported(5, release, "Show Title - S01E05.mkv", 5).await;
    lib.put("Season 02/Show Title - S02E05.mkv", 6);

    lib.scan().await;

    assert_eq!(lib.tag(5).await, None, "still counted as downloaded");
    assert_eq!(lib.history(5).await[0].0, "removed");
}

/// The same folder under a series whose season is not known: the file may
/// be its own episode 5, so the row stays.
#[tokio::test]
async fn a_file_whose_season_is_unclear_keeps_the_episodes_row() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let release = "[BH25] Show Title - 05 (1080p)";
    lib.imported(5, release, "Show Title - S01E05.mkv", 5).await;
    lib.put("Season 02/Show Title - S02E05.mkv", 6);

    lib.scan().await;

    assert_eq!(lib.tag(5).await.unwrap().0, "completed");
}

/// A tag row reads as the episode being here, so a file that may yet turn
/// out to be another season's writes none until its season is known. One
/// that stays unclear (a later season under another name) then does.
#[tokio::test]
async fn a_file_of_an_unknown_season_writes_no_row_until_the_season_is_known() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _guard = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
    crate::services::anibridge::seed_tvdb_placements_for_tests(&[]).await;
    for (offset, third_is_here) in [(0, false), (12, true)] {
        let lib = Library::new().await;
        sqlx::query("UPDATE series SET episodes = 12, format = 'TV'")
            .execute(&lib.db)
            .await
            .unwrap();
        lib.put("Season 01/Show Title - S01E05.mkv", 5);
        lib.put("Season 02/Show Title - S02E03.mkv", 6);

        lib.scan().await;
        assert!(lib.tag(5).await.is_some());
        assert_eq!(lib.tag(3).await, None);

        sqlx::query("UPDATE series SET cumulative_offset_known = 1, cumulative_prior_episodes = ?")
            .bind(offset)
            .execute(&lib.db)
            .await
            .unwrap();
        lib.scan().await;
        assert_eq!(lib.tag(3).await.is_some(), third_is_here, "offset {offset}");
    }
    crate::services::anibridge::clear_cache_for_tests().await;
}

/// A special numbered like the episode is not the episode's file: it
/// writes no row, and it does not keep one whose file is gone.
#[tokio::test]
async fn a_special_is_no_file_of_the_episode_it_is_numbered_as() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(lib.series_id)
        .execute(&lib.db)
        .await
        .unwrap();
    let release = "[BH25] Show Title - 05 (1080p)";
    lib.imported(5, release, "Show Title - S01E05.mkv", 5).await;
    lib.put("[BH25] Show Title - Special 5 (1080p).mkv", 6);
    lib.put("[BH25] Show Title - Special 6 (1080p).mkv", 6);

    lib.scan().await;

    assert_eq!(lib.tag(5).await, None);
    assert_eq!(lib.tag(6).await, None);
}

// ── `grabbed` rows with nothing downloading ──────────────────────────
//
// Every search skips an episode whose row is `grabbed`. With no download
// behind it, only the folder says what the row should read instead.

const PACK: &str = "[BH25] Show Title [BD 1080p]";

impl Library {
    /// The grab-time rows of a grab of `PACK` for `episodes`, written
    /// long ago.
    async fn grabbed(&self, episodes: &[i32]) {
        let class = source::classify_release_sync(PACK, None);
        for ep in episodes {
            episode_tags::record_grab(&self.db, self.series_id, *ep, &class, PACK, "BH25", 9, true)
                .await
                .unwrap();
        }
        self.age_rows().await;
    }

    async fn age_rows(&self) {
        sqlx::query("UPDATE episode_quality_tags SET updated_at = datetime('now', '-1 hour')")
            .execute(&self.db)
            .await
            .unwrap();
    }

    /// A grab of `PACK` for the series in `state`.
    async fn pack_grab(&self, hash: &str, episodes: &[i32], state: &str) -> i64 {
        let id =
            grabbed_torrents::record_grab(&self.db, hash, PACK, self.series_id, episodes, true)
                .await
                .unwrap()
                .unwrap();
        sqlx::query("UPDATE grabbed_torrents SET state = ? WHERE id = ?")
            .bind(state)
            .bind(id)
            .execute(&self.db)
            .await
            .unwrap();
        id
    }
}

/// A disc volume whose title names no range: the grab-time rows cover the
/// series, and the pack held episodes 1 and 2. Episode 3's row is settled.
/// Episode 4's file gets back the row the grab took over.
#[tokio::test]
async fn a_row_behind_an_imported_pack_that_never_held_the_episode_is_settled() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let web = "[BH25] Show Title - 04 (WEB 1080p) [FFFF0004].mkv";
    lib.put("Season 01/Show Title - S01E04.mkv", 4);
    lib.imported(4, web, "Show Title - S01E04.mkv", 4).await;
    lib.grabbed(&[1, 2, 3, 4]).await;
    lib.pack_grab("packhash", &[1, 2, 3, 4], "imported").await;
    for ep in [1, 2] {
        let name = format!("Show Title - S01E{ep:02}.mkv");
        lib.put(&format!("Season 01/{name}"), 9);
        episode_tags::mark_completed(&lib.db, lib.series_id, &[ep])
            .await
            .unwrap();
        episode_tags::mark_grab_history_completed(&lib.db, lib.series_id, ep, &name, 9)
            .await
            .unwrap();
    }

    lib.scan().await;

    assert_eq!(lib.tag(1).await.unwrap().0, "completed");
    assert_eq!(lib.tag(2).await.unwrap().0, "completed");
    assert_eq!(
        lib.tag(3).await.map(|tag| tag.0).as_deref(),
        Some("failed"),
        "episode 3 still reads as downloading, with nothing downloading"
    );
    let (state, source, _, release) = lib.tag(4).await.unwrap();
    assert_eq!(
        (state.as_str(), source.as_str(), release.as_str()),
        ("completed", "Web", web),
        "the file on disk is the web release's"
    );
    assert!(
        episode_tags::downloading_episodes(&lib.db, lib.series_id)
            .await
            .is_empty()
    );
}

/// The same with the episode pinned: the user's quality stays, and the row
/// names the release the file came from.
#[tokio::test]
async fn a_pinned_row_with_no_download_gets_its_files_release_back() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let web = "[BH25] Show Title - 04 (WEB 1080p) [FFFF0004].mkv";
    // 5 has a file Ryokan had no record of when the pack was grabbed.
    for ep in [4, 5] {
        lib.put(&format!("Season 01/Show Title - S01E{ep:02}.mkv"), 4);
    }
    lib.imported(4, web, "Show Title - S01E04.mkv", 4).await;
    lib.grabbed(&[4, 5]).await;
    lib.pack_grab("packhash", &[4, 5], "removed").await;
    for ep in [4, 5] {
        episode_tags::set_manual_override(
            &lib.db,
            lib.series_id,
            ep,
            "Web",
            "720p",
            false,
            false,
            "",
        )
        .await
        .unwrap();
    }
    lib.age_rows().await;

    lib.scan().await;

    let tag = |state: &str, release: &str| {
        Some((
            state.to_string(),
            "Web".to_string(),
            "720p".to_string(),
            release.to_string(),
        ))
    };
    assert_eq!(lib.tag(4).await, tag("completed", web));
    assert_eq!(lib.tag(5).await.unwrap().0, "completed");
    assert!(
        episode_tags::downloading_episodes(&lib.db, lib.series_id)
            .await
            .is_empty()
    );
}

/// Unpinned while a release picked by hand downloads for it, a file is
/// what its own release says. That names no source here, so the scan reads
/// the file again although it did before the pin.
#[tokio::test]
async fn an_unpinned_file_is_read_again_and_not_for_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let own = "[SubsPlease] Rilakkuma - 37 (1080p) [352CD88B].mkv";
    let picked = "RILAKKUMA S01E37 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG";
    lib.put("Season 01/Show Title - S01E37.mkv", 37);
    lib.imported(37, own, "Show Title - S01E37.mkv", 37).await;
    sqlx::query(
        "UPDATE episode_quality_tags SET source = 'Web', quality_tag = 'WEB-1080p',
             classification_attempted_at = CURRENT_TIMESTAMP",
    )
    .execute(&lib.db)
    .await
    .unwrap();
    sqlx::query("UPDATE episode_grab_history SET grabbed_at = datetime('now', '-1 day')")
        .execute(&lib.db)
        .await
        .unwrap();
    let pin = |source: &'static str, resolution: &'static str| {
        episode_tags::set_manual_override(
            &lib.db,
            lib.series_id,
            37,
            source,
            resolution,
            false,
            false,
            "",
        )
    };
    let quality = || async {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT release_title, source, web_kind FROM episode_quality_tags",
        )
        .fetch_one(&lib.db)
        .await
        .unwrap()
    };
    let expected = |source: &str| (own.to_string(), source.to_string(), String::new());
    pin("Web", "720p").await.unwrap();
    lib.downloading(37, picked).await;

    pin("", "").await.unwrap();
    assert_eq!(quality().await, expected("Unknown"));

    lib.scan().await;
    assert_eq!(quality().await, expected("Web"));
}

/// A pack that failed or was removed after writing rows for a series with
/// no folder yet: the rows end as the grab did.
#[tokio::test]
async fn rows_of_a_grab_that_is_over_are_settled_for_a_series_with_no_folder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.grabbed(&[1, 2]).await;
    lib.pack_grab("failedpack", &[1, 2], "failed").await;

    lib.scan().await;

    assert_eq!(lib.tag(1).await.unwrap().0, "failed");
    assert_eq!(lib.history(2).await[0].0, "failed");

    // Removed, not failed: undone, as a cancelled grab's rows are.
    let other = "[Other] Show Title - 03 (1080p)";
    let class = source::classify_release_sync(other, None);
    episode_tags::record_grab(&lib.db, lib.series_id, 3, &class, other, "Other", 9, false)
        .await
        .unwrap();
    lib.age_rows().await;

    lib.scan().await;

    assert_eq!(lib.tag(3).await, None);
    assert_eq!(lib.history(3).await[0].0, "removed");
}

/// What the scan must not touch: a row a download stands behind, one
/// written a moment ago, and anything while the folder can't be read.
#[tokio::test]
async fn a_grabbed_row_is_left_alone_while_anything_may_stand_behind_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put("Season 01/Show Title - S01E09.mkv", 9);
    lib.imported(9, BD_10, "Show Title - S01E09.mkv", 9).await;
    let states = |lib: &Library| {
        let db = lib.db.clone();
        async move {
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM episode_quality_tags WHERE episode_number < 9 \
                 ORDER BY episode_number",
            )
            .fetch_all(&db)
            .await
            .unwrap()
        }
    };

    // Its grab is under way.
    lib.grabbed(&[1, 2]).await;
    let pack = lib.pack_grab("livepack", &[1], "pending").await;
    lib.scan().await;
    assert_eq!(states(&lib).await, ["grabbed", "grabbed"]);

    // Another release under way names the episode, or names none yet (a
    // row written ahead of the client's answer). Episode 2, which it does
    // not name, is undone.
    sqlx::query("UPDATE grabbed_torrents SET torrent_name = 'another title' WHERE id = ?")
        .bind(pack)
        .execute(&lib.db)
        .await
        .unwrap();
    lib.scan().await;
    assert_eq!(states(&lib).await, ["grabbed"]);
    sqlx::query("UPDATE grabbed_torrents SET episode_numbers = '[]' WHERE id = ?")
        .bind(pack)
        .execute(&lib.db)
        .await
        .unwrap();
    lib.grabbed(&[2]).await;
    lib.scan().await;
    assert_eq!(states(&lib).await, ["grabbed", "grabbed"]);

    // Written a moment ago: the scan and Library Import write `grabbed`
    // and complete it a statement later.
    sqlx::query("UPDATE grabbed_torrents SET state = 'removed' WHERE id = ?")
        .bind(pack)
        .execute(&lib.db)
        .await
        .unwrap();
    sqlx::query("UPDATE episode_quality_tags SET updated_at = CURRENT_TIMESTAMP")
        .execute(&lib.db)
        .await
        .unwrap();
    lib.scan().await;
    assert_eq!(states(&lib).await, ["grabbed", "grabbed"]);

    // Old enough, but the media root is missing: the folder says nothing.
    lib.age_rows().await;
    let away = lib.media_root.path().with_extension("away");
    std::fs::rename(lib.media_root.path(), &away).unwrap();
    lib.scan().await;
    assert_eq!(states(&lib).await, ["grabbed", "grabbed"]);
    std::fs::rename(&away, lib.media_root.path()).unwrap();

    // Behind an imported grab with post-processing off: no library file
    // by design.
    sqlx::query("UPDATE grabbed_torrents SET state = 'imported' WHERE id = ?")
        .bind(pack)
        .execute(&lib.db)
        .await
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET torrent_name = ? WHERE id = ?")
        .bind(PACK)
        .bind(pack)
        .execute(&lib.db)
        .await
        .unwrap();
    sqlx::query("UPDATE config SET post_processing_enabled = 0")
        .execute(&lib.db)
        .await
        .unwrap();
    lib.scan().await;
    assert_eq!(states(&lib).await, ["grabbed", "grabbed"]);

    // And with it on, they are settled.
    sqlx::query("UPDATE config SET post_processing_enabled = 1")
        .execute(&lib.db)
        .await
        .unwrap();
    lib.scan().await;
    assert_eq!(states(&lib).await, ["failed", "failed"]);
}

/// The classifier is unsure about a file named with two source tags. Its
/// confidence is a fraction and the event's a percent, from the scan and
/// from Reclassify alike.
#[tokio::test]
async fn a_needs_review_event_carries_the_confidence_as_a_percent() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let events = record_notifications(&lib.state).await;
    lib.put("Season 01/[Group] Show Title - 07 [BDRip][HDTV].mkv", 10);

    lib.scan().await;
    crate::handlers::library::crud::reclassify_on_disk_episode(&lib.state, lib.series_id, 7)
        .await
        .unwrap();

    let (stored, needs_review): (f64, bool) = sqlx::query_as(
        "SELECT classification_confidence, needs_review FROM episode_quality_tags \
         WHERE series_id = ? AND episode_number = 7",
    )
    .bind(lib.series_id)
    .fetch_one(&lib.db)
    .await
    .unwrap();
    assert!(needs_review, "the file is one to review");
    let percent = (stored * 100.0).round() as i32;
    assert!((1..=100).contains(&percent), "stored {stored}");

    let sent: Vec<i32> = events
        .wait_for(2)
        .await
        .into_iter()
        .map(|event| match event {
            NotificationEvent::ClassifierNeedsReview { confidence, .. } => confidence,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        sent,
        vec![percent, percent],
        "one each, scan and Reclassify"
    );
}

// ── What happens while the scan reads its files ──────────────────────

const WEB_480: &str = "[BH25] Show Title - 10 (WEB 480p) [AAAA0480].mkv";
const WEB_720: &str = "[BH25] Show Title - 10 (WEB 720p) [AAAA0720].mkv";

fn tag_of(state: &str, resolution: &str, release: &str) -> Option<Tag> {
    let own = str::to_string;
    Some((own(state), own("Web"), own(resolution), own(release)))
}

/// An upgrade is grabbed while the old file is read. The row is the
/// download's by then, and the import names the new file by it.
#[tokio::test]
async fn a_grab_during_the_scan_keeps_its_own_quality() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put("Season 01/Show Title - S01E10.mkv", 10);
    lib.imported(10, WEB_480, "Show Title - S01E10.mkv", 10)
        .await;
    lib.unclassify(10).await;

    let classified = lib
        .scan_during(async {
            lib.downloading(10, WEB_720).await;
        })
        .await;

    assert_eq!(lib.tag(10).await, tag_of("grabbed", "720p", WEB_720));
    assert_eq!(classified, 0);

    // Nor does a later scan read the old file onto it.
    sqlx::query("UPDATE episode_quality_tags SET source = 'Unknown', resolution = '720p'")
        .execute(&lib.db)
        .await
        .unwrap();
    lib.scan().await;
    assert_eq!(lib.tag(10).await.unwrap().1, "Unknown");
}

/// The upgrade is imported before the old file is read. The row says what
/// is on disk now.
#[tokio::test]
async fn an_import_during_the_scan_keeps_its_own_quality() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Under a name of its own, and under the old file's.
    for new_name in ["Show Title - S01E10 [720p].mkv", "Show Title - S01E10.mkv"] {
        let lib = Library::new().await;
        let old = lib.put("Season 01/Show Title - S01E10.mkv", 10);
        lib.imported(10, WEB_480, "Show Title - S01E10.mkv", 10)
            .await;
        lib.unclassify(10).await;

        lib.scan_during(async {
            let grab = lib.downloading(10, WEB_720).await;
            std::fs::remove_file(&old).unwrap();
            lib.put(&format!("Season 01/{new_name}"), 20);
            crate::test_support::mark_imported(&lib.db, grab)
                .await
                .unwrap();
            let class = source::classify_release_sync(WEB_720, None);
            episode_tags::record_landed(&lib.db, lib.series_id, 10, &class, WEB_720, "")
                .await
                .unwrap();
        })
        .await;

        assert_eq!(
            lib.tag(10).await,
            tag_of("completed", "720p", WEB_720),
            "{new_name}"
        );
    }
}

/// A file with no row yet: the grab that came first keeps the row, and no
/// second history entry is made up.
#[tokio::test]
async fn a_grab_during_the_scan_of_an_unlisted_file_keeps_the_row() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put(WEB_480, 10);

    lib.scan_during(async {
        lib.downloading(10, WEB_720).await;
    })
    .await;

    assert_eq!(lib.tag(10).await, tag_of("grabbed", "720p", WEB_720));
    assert_eq!(
        lib.history(10).await,
        vec![("grabbed".to_string(), WEB_720.to_string())]
    );
}

/// The file was swapped by hand while it was read: the verdict is about
/// bytes that are gone, so the next scan reads the new ones.
#[tokio::test]
async fn a_file_swapped_during_the_scan_is_read_again() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put(WEB_480, 10);

    let classified = lib
        .scan_during(async {
            lib.put(WEB_480, 30);
        })
        .await;
    assert_eq!((lib.tag(10).await, classified), (None, 0));

    lib.scan().await;
    assert_eq!(lib.tag(10).await, tag_of("completed", "480p", WEB_480));
    assert_eq!(
        lib.history(10).await,
        vec![("completed".to_string(), WEB_480.to_string())]
    );
}

/// Reclassify while an upgrade downloads: the verdict is about the file,
/// so the download's row keeps its quality and the file's comes back with
/// it when the download fails.
#[tokio::test]
async fn reclassify_during_a_download_is_about_the_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put("Season 01/Show Title - S01E10.mkv", 10);
    lib.imported(10, WEB_480, "Show Title - S01E10.mkv", 10)
        .await;
    lib.unclassify(10).await;
    lib.downloading(10, WEB_720).await;

    crate::handlers::library::crud::reclassify_on_disk_episode(&lib.state, lib.series_id, 10)
        .await
        .expect("reclassified");
    assert_eq!(lib.tag(10).await, tag_of("grabbed", "720p", WEB_720));

    episode_tags::mark_grab_failed_for_release(&lib.db, lib.series_id, WEB_720)
        .await
        .unwrap();
    assert_eq!(lib.tag(10).await, tag_of("completed", "480p", WEB_480));
}

/// The file was deleted outside Ryokan and its upgrade failed. A restart
/// must not give the row back to a file that is not there.
#[tokio::test]
async fn a_settled_row_with_no_file_stays_failed_over_a_restart() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put("Season 01/Show Title - S01E01.mkv", 5);
    lib.imported(3, WEB_480, "Show Title - S01E03.mkv", 5).await;
    lib.grabbed(&[3]).await;
    lib.pack_grab("failedpack", &[3], "failed").await;

    lib.scan().await;
    assert_eq!(lib.tag(3).await.unwrap().0, "failed");
    crate::models::migrate(&lib.db).await.unwrap();
    assert_eq!(lib.tag(3).await.unwrap().0, "failed");
}

/// An empty media root is what a share that is not mounted leaves. Nothing
/// is settled over it, and the file has its tag again once it is back.
#[tokio::test]
async fn a_row_over_an_empty_media_root_keeps_the_files_release() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    // An episode on record tells the empty root from a new library's.
    let other = "[Group] Show Title - 01 [WEB 480p].mkv";
    lib.imported(1, other, "Show Title - S01E01.mkv", 5).await;
    lib.imported(3, WEB_480, "Show Title - S01E03.mkv", 5).await;
    lib.grabbed(&[3]).await;
    lib.pack_grab("failedpack", &[3], "failed").await;

    lib.scan().await;
    assert_eq!(lib.tag(3).await.unwrap().0, "grabbed");
    lib.put("Season 01/Show Title - S01E01.mkv", 5);
    lib.put("Season 01/Show Title - S01E03.mkv", 5);
    crate::models::migrate(&lib.db).await.unwrap();
    lib.scan().await;
    let (state, source, _, release) = lib.tag(3).await.unwrap();
    assert_eq!(
        (state.as_str(), source.as_str(), release.as_str()),
        ("completed", "Web", WEB_480)
    );
}
