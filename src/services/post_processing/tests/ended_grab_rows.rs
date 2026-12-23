//! The `grabbed` rows a pack's grab wrote end with the pack: a sibling
//! series' too, and those of files the client was told not to download.
//! Every search skips an episode that reads as downloading, so a row left
//! behind would keep the episode from being searched again.

use super::POST_PROC_TEST_SERIALIZER;
use std::sync::Arc;

use super::import_guards::{
    OLD_BODY, ScriptedClient, landed, library_bodies, seeding, write_library_episode,
};
use super::run_once::{
    ImportFixture, install_pool, seed_import_fixture, state_and_reason, write_sources,
};
use crate::models::{episode_tags, grabbed_torrents};
use crate::services::post_processing;

const PACK: &str = "[G] Show Title + Other Show (BD 1080p)";
const FILES: [&str; 2] = ["[G] Show Title - 01.mkv", "[G] Other Show - 02.mkv"];

/// The fixture's pack, routed as auto-expand routes it: file 0 is the
/// fixture series' episode 1, file 1 is Other Show's episode 2, each with
/// its grab-time `grabbed` rows. Returns Other Show's id.
async fn routed_to_a_sibling(fx: &ImportFixture) -> i64 {
    let other = crate::test_support::seed_series(&fx.db, 2, "Other Show").await;
    let route = |series_id: i64, file: usize| grabbed_torrents::GrabSeriesRoute {
        grab_id: fx.grab_id,
        series_id,
        file_indices: vec![file],
        episode_numbers: vec![1 + file as i32],
        matched_subtitle: String::new(),
        episode_offset: 0,
    };
    grabbed_torrents::record_grab_series_routes(&fx.db, &[route(fx.series_id, 0), route(other, 1)])
        .await
        .unwrap();
    fx.seed_grab_tags(PACK, &[1]).await;
    grab_row(fx, other, 2).await;
    other
}

/// A `grabbed` tag and history row for `series_id`'s `episode`, under
/// the pack's title.
async fn grab_row(fx: &ImportFixture, series_id: i64, episode: i32) {
    episode_tags::record_grab(
        &fx.db,
        series_id,
        episode,
        &crate::services::source::classify_release_sync(PACK, None),
        PACK,
        "G",
        26,
        true,
    )
    .await
    .unwrap();
}

async fn tag_state(fx: &ImportFixture, series_id: i64, episode: i32) -> Option<String> {
    sqlx::query_scalar(
        "SELECT state FROM episode_quality_tags WHERE series_id = ? AND episode_number = ?",
    )
    .bind(series_id)
    .bind(episode)
    .fetch_optional(&fx.db)
    .await
    .unwrap()
}

/// A pack that fails as a whole (here by the stall timer) fails the rows
/// of every series it fed.
#[tokio::test]
async fn a_pack_that_fails_whole_fails_its_sibling_series_rows_too() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The client lists the files; the folder they are in is not there.
    let fx = seed_import_fixture("packstall", PACK, &[1], true, &FILES).await;
    let other = routed_to_a_sibling(&fx).await;
    sqlx::query(
        "UPDATE grabbed_torrents SET completed_seen_at = datetime('now', '-25 hours') WHERE id = ?",
    )
    .bind(fx.grab_id)
    .execute(&fx.db)
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("failed", post_processing::IMPORT_STALLED_REASON)
    );
    assert_eq!(
        tag_state(&fx, fx.series_id, 1).await.as_deref(),
        Some("failed")
    );
    assert_eq!(
        tag_state(&fx, other, 2).await.as_deref(),
        Some("failed"),
        "the sibling's episode still reads as downloading, so no search looks for it again"
    );
    assert!(
        episode_tags::downloading_episodes(&fx.db, other)
            .await
            .is_empty()
    );
}

/// A partial import: the sibling's file fails to land, and since the grab
/// is never tried again, the sibling's row fails with it.
#[tokio::test]
async fn a_partial_import_fails_the_sibling_file_that_did_not_land() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("packpartial", PACK, &[1], true, &FILES).await;
    write_sources(&fx, &FILES);
    let other = routed_to_a_sibling(&fx).await;
    // A folder at the sibling's destination makes its file op fail.
    std::fs::create_dir_all(
        fx.media_root
            .path()
            .join("Other Show/Season 01/Other Show - S01E02.mkv"),
    )
    .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx).len(), 1, "the pack's own series landed");
    assert_eq!(
        grabbed_torrents::import_mode(&fx.db, fx.grab_id)
            .await
            .as_deref(),
        Some("partial")
    );
    assert_eq!(
        tag_state(&fx, fx.series_id, 1).await.as_deref(),
        Some("completed")
    );
    assert_eq!(tag_state(&fx, other, 2).await.as_deref(), Some("failed"));
}

/// A pack imported in full can still have named a sibling episode it did
/// not hold. That row fails, judged from the sibling's own folder, and the
/// sibling episode that landed stays completed.
#[tokio::test]
async fn a_full_import_fails_the_sibling_episode_the_pack_did_not_hold() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("packshort", PACK, &[1], true, &FILES).await;
    write_sources(&fx, &FILES);
    let other = routed_to_a_sibling(&fx).await;
    grab_row(&fx, other, 3).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_ne!(
        grabbed_torrents::import_mode(&fx.db, fx.grab_id)
            .await
            .as_deref(),
        Some("partial")
    );
    assert_eq!(tag_state(&fx, other, 2).await.as_deref(), Some("completed"));
    assert_eq!(tag_state(&fx, other, 3).await.as_deref(), Some("failed"));
}

/// One pass over the fixture's download with only `wanted` of its files
/// ticked in the client.
async fn import_with_only(fx: &ImportFixture, hash: &str, files: &[&str], wanted: &[usize]) {
    let client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)])
        .with_files(hash, files)
        .with_only_wanted(hash, wanted);
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;
    post_processing::run_once(&fx.state).await;
}

const SEASON: &str = "[G] Show Title - 01-03 (BD 1080p)";
const SEASON_FILES: [&str; 3] = [
    "[G] Show Title - 01.mkv",
    "[G] Show Title - 02.mkv",
    "[G] Show Title - 03.mkv",
];

/// Lines naming episodes the download is said not to have held.
async fn missing_lines(fx: &ImportFixture) -> Vec<String> {
    sqlx::query_scalar("SELECT detail FROM logs WHERE detail LIKE '%missing_episodes=%'")
        .fetch_all(&fx.db)
        .await
        .unwrap()
}

/// Episode 1 was on disk, so its file was unticked in the client. The row
/// describes the file on disk again, and an upgrade search may look for it.
#[tokio::test]
async fn an_episode_unticked_in_the_client_gets_its_files_row_back() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let earlier = "[Old] Show Title - 01 (480p WEB-DL)";
    let fx = seed_import_fixture("unticked", SEASON, &[1, 2, 3], true, &SEASON_FILES).await;
    write_sources(&fx, &SEASON_FILES[1..]);
    write_library_episode(&fx, 1);
    fx.seed_grab_tags(earlier, &[1]).await;
    sqlx::query("UPDATE episode_grab_history SET state = 'completed'")
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query("UPDATE episode_quality_tags SET state = 'completed'")
        .execute(&fx.db)
        .await
        .unwrap();
    fx.seed_grab_tags(SEASON, &[1, 2, 3]).await;

    import_with_only(&fx, "unticked", &SEASON_FILES, &[1, 2]).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(library_bodies(&fx)[0], OLD_BODY);
    let completed = |episode| (episode, "completed".to_string());
    assert_eq!(fx.tag_states().await, [1, 2, 3].map(completed).to_vec());
    let release: String = sqlx::query_scalar(
        "SELECT release_title FROM episode_quality_tags WHERE episode_number = 1",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(release, earlier);
    let of_the_pack: String = sqlx::query_scalar(
        "SELECT state FROM episode_grab_history WHERE episode_number = 1 AND release_title = ?",
    )
    .bind(SEASON)
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(of_the_pack, "removed");
}

/// The same when the pack never had the episode, as one shorter than its
/// name says.
#[tokio::test]
async fn an_episode_a_short_pack_lacks_gets_its_files_row_back() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("shortpack", SEASON, &[1, 2, 3], true, &SEASON_FILES[1..]).await;
    write_sources(&fx, &SEASON_FILES[1..]);
    write_library_episode(&fx, 1);
    fx.seed_grab_tags("[Old] Show Title - 01 (480p WEB-DL)", &[1])
        .await;
    sqlx::query("UPDATE episode_quality_tags SET state = 'completed'")
        .execute(&fx.db)
        .await
        .unwrap();
    fx.seed_grab_tags(SEASON, &[1, 2, 3]).await;

    post_processing::run_once(&fx.state).await;

    let completed = |episode| (episode, "completed".to_string());
    assert_eq!(fx.tag_states().await, [1, 2, 3].map(completed).to_vec());
}

/// With no file on disk either, an unticked episode did not fail: the grab
/// leaves nothing of it. One the download was to hold and did not still
/// fails, and so does one that would not land.
#[tokio::test]
async fn an_unticked_episode_with_no_file_leaves_no_failure() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, third_lands) in [("untickednew", true), ("untickedpart", false)] {
        let title = "[G] Show Title - 01-04 (BD 1080p)";
        let fx = seed_import_fixture(hash, title, &[1, 2, 3, 4], true, &SEASON_FILES).await;
        write_sources(&fx, &SEASON_FILES);
        fx.seed_grab_tags(title, &[1, 2, 3, 4]).await;
        if !third_lands {
            // A folder at its destination makes its file op fail.
            let taken = "Show Title/Season 01/Show Title - S01E03.mkv";
            std::fs::create_dir_all(fx.media_root.path().join(taken)).unwrap();
        }

        import_with_only(&fx, hash, &SEASON_FILES, &[0, 2]).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        let third = if third_lands { "completed" } else { "failed" };
        assert_eq!(
            fx.tag_states().await,
            [(1, "completed"), (3, third), (4, "failed")].map(|(n, state)| (n, state.to_string())),
            "{hash}"
        );
        if third_lands {
            let lines = missing_lines(&fx).await;
            assert_eq!(lines.len(), 1);
            assert!(lines[0].contains("missing_episodes=[4]"), "{lines:?}");
        }
    }
}

/// The ticked episode's file was no upgrade, so the grab ends refused. That
/// says nothing of the ones nobody asked the client for.
#[tokio::test]
async fn an_unticked_episode_of_a_refused_pack_leaves_no_failure() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("untickedref", SEASON, &[1, 2, 3], true, &SEASON_FILES).await;
    write_sources(&fx, &SEASON_FILES);
    write_library_episode(&fx, 1);
    sqlx::query("UPDATE series SET allow_upgrades = 0")
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query("UPDATE grabbed_torrents SET automatic = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    fx.seed_grab_tags(SEASON, &[1, 2, 3]).await;

    import_with_only(&fx, "untickedref", &SEASON_FILES, &[0]).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("failed", post_processing::NOT_AN_UPGRADE_REASON)
    );
    assert_eq!(library_bodies(&fx), [OLD_BODY]);
    let history: Vec<(i32, String)> = sqlx::query_as(
        "SELECT episode_number, state FROM episode_grab_history ORDER BY episode_number",
    )
    .fetch_all(&fx.db)
    .await
    .unwrap();
    assert!(
        history
            .iter()
            .all(|(episode, state)| *episode == 1 || state == "removed"),
        "{history:?}"
    );
    assert!(
        fx.tag_states()
            .await
            .iter()
            .all(|(episode, _)| *episode == 1)
    );
}

#[tokio::test]
async fn a_siblings_unticked_file_leaves_no_row_there() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("untickedsib", PACK, &[1], true, &FILES).await;
    write_sources(&fx, &FILES);
    let other = routed_to_a_sibling(&fx).await;

    import_with_only(&fx, "untickedsib", &FILES, &[0]).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        tag_state(&fx, fx.series_id, 1).await.as_deref(),
        Some("completed")
    );
    assert_eq!(tag_state(&fx, other, 2).await, None);
}
