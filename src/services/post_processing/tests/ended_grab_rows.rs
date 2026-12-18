//! What becomes of the `grabbed` rows a pack wrote for a sibling series
//! when the pack ends without filling them. Auto-expand writes a tag and
//! a history row for every sibling episode at grab time, and every
//! search, Wanted and the upgrade sweep skip an episode that reads as
//! downloading. The paths that fail a grab ended the rows of the series
//! it was recorded for and no other, so the sibling's episodes read as
//! downloading for good.

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::landed;
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};
use crate::models::{episode_tags, grabbed_torrents};
use crate::services::post_processing;

const PACK: &str = "[G] Show Title + Other Show (BD 1080p)";
const FILES: [&str; 2] = ["[G] Show Title - 01.mkv", "[G] Other Show - 02.mkv"];

/// The fixture's pack, routed as auto-expand routes it: file 0 is the
/// fixture series' episode 1, file 1 is Other Show's episode 2. Both
/// series carry the `grabbed` rows written at grab time. Answers Other
/// Show's id.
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

/// A pack that fails as a whole (here the stall timer gives up on a
/// download Ryokan cannot see; an import error, a failed download and a
/// refused upgrade end the same way) fails the rows of every series it
/// fed.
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

/// A partial import: the pack's own series lands, the sibling's file
/// does not. The grab is imported and never tried again, so the
/// sibling's row fails with the files that failed.
#[tokio::test]
async fn a_partial_import_fails_the_sibling_file_that_did_not_land() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("packpartial", PACK, &[1], true, &FILES).await;
    write_sources(&fx, &FILES);
    let other = routed_to_a_sibling(&fx).await;
    // A folder where the sibling's file would land makes its file
    // operation fail.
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

/// A pack imported in full can still have named a sibling episode it
/// did not hold. That row fails too, read from the sibling's own
/// folder; the sibling episode that landed stays completed.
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
