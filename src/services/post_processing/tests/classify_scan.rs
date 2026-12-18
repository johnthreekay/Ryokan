//! The tag row and the file it describes (bug hunt 2026-12-17, second
//! round): which release a library file is classified under, and what
//! the classify scan does when the file a row describes is no longer
//! the one on disk, or is gone. Real temp folders, no download client.

use crate::models::{episode_tags, grabbed_torrents};
use crate::services::post_processing;
use crate::services::source;
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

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
        grabbed_torrents::mark_imported(&self.db, grab)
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
}

const BD_10: &str = "[BH25bd] Show Title - 10 (BD 1080p FLAC) [EEEE0001].mkv";

/// Files put in the series folder by hand, beside one episode Ryokan
/// grabbed. Each took the series' newest grab as "the torrent it came
/// from": three web episodes came out BD-1080p, confident, under
/// episode 10's release.
#[tokio::test]
async fn a_file_ryokan_did_not_grab_is_not_tagged_from_another_episodes_grab() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    lib.put("Season 01/Show Title - S01E10.mkv", 10);
    lib.imported(10, BD_10, "Show Title - S01E10.mkv", 10).await;
    let own = "[SubsPlease] Show Title - 07 (1080p) [ABCD1207].mkv";
    lib.put(own, 7);

    lib.scan().await;

    let (state, source, _, release) = lib.tag(7).await.expect("the file is tagged");
    assert_eq!(state, "completed");
    assert_eq!(release, own, "tagged under another episode's release");
    assert_ne!(source, "BluRay");
}

/// Episode 11 came from a web release. The user deleted that file and
/// put a BD remux in its place. Nothing tied the tag row to a file, so
/// it went on describing the file that was gone, and the remux read as
/// below the cutoff.
#[tokio::test]
async fn a_file_put_in_place_of_a_grabbed_one_is_tagged_for_itself() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let web = "[BH25] Show Title - 11 (WEB 1080p) [FFFF0011].mkv";
    lib.imported(11, web, "Show Title - S01E11.mkv", 11).await;
    let remux = "[Kawaiika-Raws] Show Title - 11 [BDRemux 1920x1080 HEVC FLAC].mkv";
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

/// An imported episode whose file was deleted outside Ryokan kept its
/// `completed` row for good: the library card counted it, Wanted left
/// it out, and the page said "Downloaded" over a file that was gone.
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

/// What the scan cannot tell is kept: a download that finished with
/// post-processing off has a `completed` row and no library file by
/// design, and a series folder that is not there may be a share that
/// is not mounted.
#[tokio::test]
async fn a_completed_row_is_kept_when_nothing_shows_its_file_was_deleted() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let lib = Library::new().await;
    let release = "[BH25] Show Title - 03 (1080p)";
    // Finished, never imported: the tag is completed, the history row
    // was never given a library file.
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

    // The whole folder gone: nothing is concluded from that.
    lib.imported(2, release, "Show Title - S01E02.mkv", 5).await;
    std::fs::remove_dir_all(lib.series_dir()).unwrap();
    lib.scan().await;
    assert_eq!(lib.tag(1).await.unwrap().0, "completed");
    assert_eq!(lib.tag(2).await.unwrap().0, "completed");
}

/// Delete, then Undo. The delete marked the episode's grab and history
/// row removed, and the re-tag of the restored file then borrowed the
/// series' newest imported grab: a BD episode came back tagged as its
/// neighbor's web release.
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
