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

/// Season 2's second part, 12 episodes after 12: its old files count on
/// from the first part's. The new episode 5 takes the place of `S2 - 17`,
/// whether or not a tag gives the season, and of nothing else.
#[tokio::test]
async fn an_upgrade_replaces_a_second_part_s_counted_on_file() {
    use crate::services::anibridge;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(1, 9, 2, Some(12))]).await;
    for (hash, old, beside) in [
        (
            "countedmarker",
            "[Old] Show Title S2 - 17.mkv",
            "[Old] Show Title S2 - 18.mkv",
        ),
        (
            "countedtag",
            "Show Title S02E17.mkv",
            "Show Title S02E18.mkv",
        ),
    ] {
        let files = ["[New] Show Title - 05 (1080p).mkv"];
        let fx =
            seed_import_fixture(hash, "[New] Show Title - 05 (1080p)", &[5], false, &files).await;
        sqlx::query(
            "UPDATE series SET format = 'TV', episodes = 12, cumulative_prior_episodes = 12, \
             cumulative_offset_known = 1, cumulative_offset_source = 'rule', \
             cumulative_offset_season = 2 WHERE id = ?",
        )
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
        write_sources(&fx, &files);
        let dir = fx.media_root.path().join("Show Title");
        std::fs::create_dir_all(&dir).unwrap();
        // The first part's episode 5, merged in.
        let first_part = "[Other] Show Title S02E05.mkv";
        for name in [old, beside, first_part] {
            std::fs::write(dir.join(name), OLD_BODY).unwrap();
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert_eq!(landed(&fx), vec!["Show Title - S01E05.mkv".to_string()]);
        assert!(!dir.join(old).exists(), "{old} stayed beside the new file");
        assert!(dir.join(beside).exists(), "{beside} was removed");
        assert!(dir.join(first_part).exists(), "{first_part} was removed");
    }
    anibridge::clear_cache_for_tests().await;
}

/// TVDB keeps the part in season 1 after 11 episodes, so the `S01E12` in
/// its folder is its episode 1. The new episode 12 lands beside it.
#[tokio::test]
async fn an_import_of_the_last_episode_leaves_a_second_part_s_first() {
    use crate::services::anibridge;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[(1, 9, 1, Some(11))]).await;
    let files = ["[New] Show Title - 23 (1080p).mkv"];
    let fx = seed_import_fixture(
        "countedlast",
        "[New] Show Title - 23 (1080p)",
        &[12],
        false,
        &files,
    )
    .await;
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = 12, cumulative_prior_episodes = 11, \
         cumulative_offset_known = 1, cumulative_offset_source = 'rule', \
         cumulative_offset_season = 1 WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);
    let dir = fx.media_root.path().join("Show Title");
    std::fs::create_dir_all(&dir).unwrap();
    let old = ["[Old] Show Title S01E12.mkv", "[Old] Show Title S01E13.mkv"];
    for name in old {
        std::fs::write(dir.join(name), OLD_BODY).unwrap();
    }

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E12.mkv".to_string()]);
    for name in old {
        assert!(dir.join(name).exists(), "{name} was removed");
    }
    anibridge::clear_cache_for_tests().await;
}

/// A new episode 2 of a 12-episode season after 13, in a folder that also
/// holds the next part's files under a name with no season. `15` is the
/// next part's episode 3: only `S2 - 02` gives way, whether a person or
/// Ryokan picked the release. The same where nothing says whose `15` is.
#[tokio::test]
async fn an_import_leaves_the_next_part_s_unmarked_files() {
    use crate::services::anibridge;
    // No metadata provider is reachable from here.
    for var in [
        "RYOKAN_ANILIST_API_BASE",
        "JIKAN_API_BASE",
        "RYOKAN_KITSU_API_BASE",
    ] {
        unsafe { std::env::set_var(var, "http://127.0.0.1:9") };
    }
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    // The last id is in no mapping and no rule.
    for (hash, anilist_id, mapped, automatic) in [
        ("nextpartpicked", 130_592, true, false),
        ("nextpartauto", 130_592, true, true),
        ("nextpartunmapped", 7_100_095, false, true),
    ] {
        if mapped {
            anibridge::seed_tvdb_ranges_for_tests(&[
                (130_592, 267_441, 2, 1, 12),
                (155_168, 267_441, 2, 13, 24),
            ])
            .await;
        } else {
            anibridge::clear_cache_for_tests().await;
        }
        let title = "[New] Hataraku Maou-sama!! - 02 (BD 1080p)";
        let files = ["[New] Hataraku Maou-sama!! - 02 (BD 1080p).mkv"];
        let fx = seed_import_fixture(hash, title, &[2], false, &files).await;
        sqlx::query(
            "UPDATE series SET anilist_id = ?, title = 'Hataraku Maou-sama!!', \
             title_romaji = 'Hataraku Maou-sama!!', \
             title_english = 'The Devil is a Part-Timer! Season 2', folder_name = 'Show Title', \
             format = 'TV', episodes = 12, cumulative_prior_episodes = 13, \
             cumulative_offset_known = 1, cumulative_offset_source = 'walk' WHERE id = ?",
        )
        .bind(anilist_id)
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
        if automatic {
            sqlx::query(
                "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' \
                 WHERE id = 1",
            )
            .execute(&fx.db)
            .await
            .unwrap();
            crate::models::grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
                .await
                .unwrap();
        }
        write_sources(&fx, &files);
        let dir = fx.media_root.path().join("Show Title");
        std::fs::create_dir_all(&dir).unwrap();
        let mut names: Vec<String> = (1..=12)
            .map(|n| format!("[SubsPlease] Hataraku Maou-sama S2 - {n:02} (1080p).mkv"))
            .collect();
        names.extend(
            (13..=24).map(|n| format!("[Chihiro] Hataraku Maou-sama!! {n} [1080p Hi10P AAC].mkv")),
        );
        for name in &names {
            std::fs::write(dir.join(name), OLD_BODY).unwrap();
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        let gone: Vec<&String> = names.iter().filter(|n| !dir.join(n).exists()).collect();
        assert_eq!(
            gone,
            ["[SubsPlease] Hataraku Maou-sama S2 - 02 (1080p).mkv"],
            "{hash}"
        );
    }
    anibridge::clear_cache_for_tests().await;
}

/// Packs put the show's name, a year or an arc in the folder beside the
/// season (`[ShafinKun] K-On!`), or tell their seasons apart by the name
/// alone (`K-On!` and `K-On!!`). Episode 1 of K-ON! replaces its own old
/// file, never K-ON!!'s in the folder next to it.
#[tokio::test]
async fn an_upgrade_leaves_a_file_in_a_folder_named_for_another_season() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let mut lost = Vec::new();
    for (hash, own, other) in [
        (
            "f282year",
            "K-ON! Season 1 (2009)/[Trix] K-ON! - 01 (BD 1080p AV1) [5062F898].mkv",
            "K-ON! Season 2 (2010)/[Trix] K-ON!! - 01 (BD 1080p AV1) [FD600E1A].mkv",
        ),
        (
            "f282short",
            "K-ON! S1/[Trix] K-ON! - 01 (BD 1080p AV1) [5062F898].mkv",
            "K-ON! S2/[Trix] K-ON!! - 01 (BD 1080p AV1) [FD600E1A].mkv",
        ),
        (
            "f282marks",
            "K-On!/K-ON! Ep 01 - Dissolution!.mkv",
            "K-On!!/K-ON!! Ep 01 - Seniors!.mkv",
        ),
    ] {
        let files = ["[MTBB] K-ON! - 01 (BD 1080p) [D923AA0B].mkv"];
        let title = "[MTBB] K-ON! - 01 (BD 1080p)";
        let fx = seed_import_fixture(hash, title, &[1], false, &files).await;
        crate::test_support::make_k_on(&fx.db, fx.series_id).await;
        write_sources(&fx, &files);
        let series_dir = fx.media_root.path().join("K-ON!");
        let (own, other) = (series_dir.join(own), series_dir.join(other));
        for path in [&own, &other] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, OLD_BODY).unwrap();
        }

        post_processing::run_once(&fx.state).await;

        assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
        assert!(!own.exists(), "{}: the old file stayed", own.display());
        if !other.exists() {
            lost.push(other);
        }
    }
    assert!(
        lost.is_empty(),
        "importing K-ON!'s episode 1 deleted K-ON!!'s: {lost:#?}"
    );
}

/// A sequel's own files in the folder packs ship them in, under its
/// English title: a better episode 1 takes the old one's place, and does
/// not land beside it. The mappings have K-ON!! in season 2 twice, so the
/// season alone would not say whose the file is.
#[tokio::test]
async fn an_upgrade_replaces_a_sequel_s_file_in_a_folder_of_its_own_title() {
    use crate::services::anibridge;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
    anibridge::seed_tvdb_placements_for_tests(&[
        (7791, 87501, 2, Some(-2)),
        (7791, 87501, 2, Some(0)),
    ])
    .await;
    let files = ["[MTBB] K-ON!! - 01 (BD 1080p).mkv"];
    let title = "[MTBB] K-ON!! - 01 (BD 1080p)";
    let fx = seed_import_fixture("f282sequel", title, &[1], false, &files).await;
    sqlx::query(
        "UPDATE series SET anilist_id = 7791, title = 'K-ON!!', title_romaji = 'K-ON!!', \
         title_english = 'K-ON! Season 2', folder_name = 'K-ON!!', episodes = 26, \
         cumulative_prior_episodes = 13, cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);
    let old = fx
        .media_root
        .path()
        .join("K-ON!!/K-ON! Season 2 (2010)/[Trix] K-ON!! - 01 (BD 1080p AV1) [FD600E1A].mkv");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, OLD_BODY).unwrap();

    post_processing::run_once(&fx.state).await;
    anibridge::clear_cache_for_tests().await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert!(!old.exists(), "the old file was left beside the new one");
}

/// A tag row would put K-ON!!'s episode on K-ON!'s page as downloaded.
#[tokio::test]
async fn the_classify_sweep_tags_no_episode_from_a_folder_named_for_another_entry() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("f282sweep", "[MTBB] K-ON! - 09", &[9], false, &[]).await;
    crate::test_support::make_k_on(&fx.db, fx.series_id).await;
    let folder = fx.media_root.path().join("K-ON!");
    for rel in [
        "K-On!/K-ON! Ep 01 - Dissolution!.mkv",
        "K-On!!/K-ON!! Ep 01 - Seniors!.mkv",
        "K-On!!/K-ON!! Ep 02 - Clean Up!.mkv",
    ] {
        let path = folder.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, OLD_BODY).unwrap();
    }

    post_processing::scan_series_for_unclassified(&fx.state, fx.series_id).await;

    let rows: Vec<i32> = sqlx::query_scalar(
        "SELECT episode_number FROM episode_quality_tags WHERE series_id = ? \
         AND state = 'completed' ORDER BY episode_number",
    )
    .bind(fx.series_id)
    .fetch_all(&fx.db)
    .await
    .unwrap();
    assert_eq!(rows, [1]);
}
