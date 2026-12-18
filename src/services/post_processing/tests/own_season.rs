//! Which old file an import replaces when the library keeps a sequel
//! under its own season (`services::own_season`).

use crate::services::post_processing;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{OLD_BODY, landed};
use super::run_once::{ImportFixture, seed_import_fixture, state_and_reason, write_sources};

/// A grab of episode 5 that has finished, with `Season 02/... S02E05` in
/// the library. Returns the old file.
async fn with_a_season_2_file(hash: &str, series: &str) -> (ImportFixture, std::path::PathBuf) {
    let files = ["[New] Show Title - 05 (1080p).mkv"];
    let fx = seed_import_fixture(hash, "[New] Show Title - 05 (1080p)", &[5], false, &files).await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE series SET {series} WHERE id = ?"
    )))
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);
    let old = fx
        .media_root
        .path()
        .join("Show Title/Season 02/Show Title - S02E05.mkv");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, OLD_BODY).unwrap();
    (fx, old)
}

/// The file is the series' own episode 5, so the upgrade takes its
/// place. It was left beside the new one, and the next upgrade search
/// found it below the cutoff again.
#[tokio::test]
async fn an_upgrade_replaces_a_sequel_s_file_under_its_own_season() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, old) = with_a_season_2_file("ownseason", "tvdb_id = 9, tvdb_season = 2").await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
    assert!(!old.exists(), "the old file was left beside the new one");
}

/// A first season's folder with the second one merged in, and a series
/// whose season nothing gives: the file may be another series' only copy.
#[tokio::test]
async fn an_upgrade_leaves_a_file_that_is_or_may_be_another_seasons() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, series) in [
        ("otherseason", "cumulative_offset_known = 1"),
        ("unclearseason", "cumulative_offset_known = 0"),
    ] {
        let (fx, old) = with_a_season_2_file(hash, series).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert!(old.exists(), "{series}: the file was removed");
    }
}

/// The classify sweep writes a tag row for every file it finds, and the
/// card, Wanted and the calendar read a row as the episode being here. A
/// first season's episode 5 was downloaded for all three of them because
/// the second season's was in the folder.
#[tokio::test]
async fn the_classify_sweep_tags_no_episode_from_another_seasons_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (hash, series, tagged) in [
        (
            "sweepfirst",
            "episodes = 12, cumulative_offset_known = 1",
            false,
        ),
        (
            "sweepown",
            "episodes = 12, tvdb_id = 9, tvdb_season = 2",
            true,
        ),
    ] {
        let (fx, _) = with_a_season_2_file(hash, series).await;
        sqlx::query("UPDATE series SET folder_name = 'Show Title' WHERE id = ?")
            .bind(fx.series_id)
            .execute(&fx.db)
            .await
            .unwrap();
        post_processing::scan_series_for_unclassified(&fx.state, fx.series_id).await;
        let rows: Vec<i32> = sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags WHERE series_id = ?",
        )
        .bind(fx.series_id)
        .fetch_all(&fx.db)
        .await
        .unwrap();
        assert_eq!(rows == [5], tagged, "{series}: {rows:?}");
    }
}
