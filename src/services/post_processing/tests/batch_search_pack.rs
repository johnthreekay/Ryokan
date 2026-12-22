//! A pack the season header's batch search found. It was asked for the
//! missing episodes, so the file of an episode that was not missing is
//! replaced only by an upgrade.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{
    OLD_BODY, library_bodies, run_recording_deletes, seed_imported_grab, tag_of_episode_1,
    write_library_episode,
};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::models::episode_tags;
use crate::models::grabbed_torrents::{self, AheadGrab, GrabAhead};
use crate::services::post_processing;

const PACK: &str = "[New] Show Title - 01-03 (BD 1080p)";
const FILES: [&str; 3] = [
    "[New] Show Title - 01 (BD 1080p).mkv",
    "[New] Show Title - 02 (BD 1080p).mkv",
    "[New] Show Title - 03 (BD 1080p).mkv",
];
const NEW_BODY: &str = "video content";
const BETTER: &str = "[Old] Show Title - 01 (BD 2160p)";
const WORSE: &str = "[Old] Show Title - 01 (480p WEB-DL)";

/// Who chose the pack.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Found {
    ByBatchSearch,
    ByOneEpisodesSearch,
    InAList,
}

/// The library holds the first `held` episodes as `release` left them, and
/// the pack of all three was grabbed after that and is downloaded.
async fn a_pack_over(hash: &str, found: Found, release: &str, held: i32) -> ImportFixture {
    let mut fx = seed_import_fixture(hash, PACK, &[1, 2, 3], true, &FILES).await;
    write_sources(&fx, &FILES);
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&fx.db)
        .await
        .unwrap();
    let episodes: Vec<i32> = (1..=held).collect();
    seed_imported_grab(&fx, "earlier", release, &episodes, "hardlink").await;
    for episode in &episodes {
        write_library_episode(&fx, *episode);
    }
    fx.seed_grab_tags(release, &episodes).await;
    episode_tags::mark_completed(&fx.db, fx.series_id, &episodes)
        .await
        .unwrap();
    sqlx::query("UPDATE episode_grab_history SET state = 'completed'")
        .execute(&fx.db)
        .await
        .unwrap();

    let grab = GrabAhead {
        hash,
        torrent_name: PACK,
        series_id: fx.series_id,
        is_batch: true,
        download_client_id: Some(1),
        source_url: "",
        automatic: false,
        indexer_id: None,
        usenet_post: None,
    };
    let ahead = AheadGrab::write(&fx.db, grab).await;
    let ahead = match found {
        Found::ByBatchSearch => ahead.found_by_batch_search().await,
        Found::ByOneEpisodesSearch => ahead.found_by_search().await,
        Found::InAList => ahead,
    };
    let sent = ahead.sent(hash, PACK, fx.series_id, &[1, 2, 3], true).await;
    fx.grab_id = sent.unwrap().unwrap();
    fx.seed_grab_tags(PACK, &[1, 2, 3]).await;
    fx
}

async fn history_of_episode_1(fx: &ImportFixture) -> Option<String> {
    sqlx::query_scalar(
        "SELECT state FROM episode_grab_history WHERE episode_number = 1 AND release_title = ?",
    )
    .bind(PACK)
    .fetch_optional(&fx.db)
    .await
    .unwrap()
}

/// Lines a person would read as something gone wrong.
async fn complaints(fx: &ImportFixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT message FROM logs WHERE level IN ('warn', 'error') AND message LIKE '%mport%'",
    )
    .fetch_all(&fx.db)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_batch_search_keeps_the_better_file_of_an_episode_that_was_not_missing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = a_pack_over("batchworse", Found::ByBatchSearch, BETTER, 1).await;

    let deleted = run_recording_deletes(&fx, "batchworse", &FILES).await;

    assert_eq!(
        library_bodies(&fx),
        vec![OLD_BODY, NEW_BODY, NEW_BODY],
        "episode 1 keeps its 2160p file, the missing ones land"
    );
    assert_eq!(deleted, Vec::<String>::new());
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        grabbed_torrents::import_mode(&fx.db, fx.grab_id)
            .await
            .as_deref(),
        Some("hardlink"),
        "nothing of it failed"
    );
    let (state, _, release) = tag_of_episode_1(&fx).await;
    assert_eq!((state.as_str(), release.as_str()), ("completed", BETTER));
    assert_eq!(history_of_episode_1(&fx).await.as_deref(), Some("removed"));
    assert_eq!(complaints(&fx).await, Vec::<String>::new());
}

/// What a person picked, and what the button of one episode found, is what
/// they asked for.
#[tokio::test]
async fn a_picked_pack_still_replaces_a_better_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, found) in [
        ("batchpicked", Found::InAList),
        ("batchofone", Found::ByOneEpisodesSearch),
    ] {
        let fx = a_pack_over(hash, found, BETTER, 1).await;
        run_recording_deletes(&fx, hash, &FILES).await;
        assert_eq!(library_bodies(&fx), vec![NEW_BODY; 3], "{found:?}");
        let (state, _, release) = tag_of_episode_1(&fx).await;
        assert_eq!((state.as_str(), release.as_str()), ("completed", PACK));
    }
}

#[tokio::test]
async fn a_batch_search_replaces_a_worse_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = a_pack_over("batchbetter", Found::ByBatchSearch, WORSE, 1).await;

    let deleted = run_recording_deletes(&fx, "batchbetter", &FILES).await;

    assert_eq!(library_bodies(&fx), vec![NEW_BODY; 3]);
    assert_eq!(deleted, vec!["earlier".to_string()]);
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
}

/// The missing episodes landed by other means while the pack downloaded.
/// Nothing of it will ever land, so it does not wait for the stall timer.
#[tokio::test]
async fn a_batch_search_whose_pack_improves_nothing_ends_there() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = a_pack_over("batchnothing", Found::ByBatchSearch, BETTER, 3).await;

    let deleted = run_recording_deletes(&fx, "batchnothing", &FILES).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY; 3]);
    assert_eq!(deleted, Vec::<String>::new());
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("failed", post_processing::NOT_AN_UPGRADE_REASON)
    );
    let completed = |episode| (episode, "completed".to_string());
    assert_eq!(fx.tag_states().await, [1, 2, 3].map(completed).to_vec());
    assert!(fx.source_dir.join(FILES[0]).is_file());
}

/// Upgrades turned off for the series while the pack downloads: its files
/// are kept, and that is not held against the release.
#[tokio::test]
async fn a_batch_search_kept_out_by_a_changed_setting_blocks_no_release() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = a_pack_over("batchswitch", Found::ByBatchSearch, WORSE, 3).await;
    sqlx::query("UPDATE series SET allow_upgrades = 0")
        .execute(&fx.db)
        .await
        .unwrap();

    run_recording_deletes(&fx, "batchswitch", &FILES).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY; 3]);
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "removed");
}
