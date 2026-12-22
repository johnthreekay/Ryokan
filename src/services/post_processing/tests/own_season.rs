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

/// The file is the series' own episode 5, so the upgrade replaces it
/// rather than landing beside it.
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

/// A tag row reads as the episode being here, so the classify sweep writes
/// none for another season's file in the folder.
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

/// A show kept the way Sonarr, Plex and Jellyfin lay one out, every
/// season in a folder of its own under the show's folder, with files that
/// say only their number: the folder is what names the season. `Season
/// 00` is those tools' specials folder. None of these files is the first
/// season's episode 5, so a new episode 5 must leave each where it is.
#[tokio::test]
async fn an_upgrade_leaves_a_file_in_another_seasons_folder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut lost = Vec::new();
    for (hash, rel) in [
        ("h007s2", "Season 2/Show Title - 05.mkv"),
        ("h007s02", "Season 02/Episode 05.mkv"),
        ("h007s00", "Season 00/Show Title - 05.mkv"),
        ("h007s0", "Season 0/Show Title - 05 [DVD].mkv"),
    ] {
        let files = ["[New] Show Title - 05 (1080p).mkv"];
        let fx =
            seed_import_fixture(hash, "[New] Show Title - 05 (1080p)", &[5], false, &files).await;
        // A first season, known to be one (as in the test above).
        sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
            .bind(fx.series_id)
            .execute(&fx.db)
            .await
            .unwrap();
        write_sources(&fx, &files);
        let series_dir = fx.media_root.path().join("Show Title");
        let own = series_dir.join("Season 1/Show Title - 05.mkv");
        let other = series_dir.join(rel);
        for path in [&own, &other] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, OLD_BODY).unwrap();
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
        assert!(!own.exists(), "{rel}: the first season's old file stayed");
        if !other.exists() {
            lost.push(rel);
        }
    }
    assert!(
        lost.is_empty(),
        "importing the first season's episode 5 deleted another season's file: {lost:#?}"
    );
}

/// The same, for a release Ryokan chose itself (the daily upgrade search,
/// RSS): a BluRay episode 5 of the first season is an upgrade over the
/// second season's web episode 5 as well, so nobody is asked.
#[tokio::test]
async fn an_automatic_upgrade_leaves_a_file_in_another_seasons_folder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 05 (BD 1080p).mkv"];
    let title = "[New] Show Title - 05 (BD 1080p)";
    let fx = seed_import_fixture("h007auto", title, &[5], false, &files).await;
    sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    crate::models::grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    write_sources(&fx, &files);
    let series_dir = fx.media_root.path().join("Show Title");
    let own = series_dir.join("Season 1/Show Title - 05 [1080p WEB-DL].mkv");
    let other = series_dir.join("Season 2/Show Title - 05 [1080p WEB-DL].mkv");
    for path in [&own, &other] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, OLD_BODY).unwrap();
    }

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
    assert!(
        other.exists(),
        "an automatic upgrade of the first season's episode 5 deleted Season 2's"
    );
}
