//! `ratings_from_score` and `map_status`, which feed every series payload
//! Seerr sees. A wrong `map_status` breaks Seerr's "ended" detection.

use crate::handlers::sonarr_compat::helpers::{map_status, ratings_from_score};

// ── ratings_from_score ───────────────────────────────────────────────

#[test]
fn ratings_from_score_none_renders_zeroed() {
    // Sonarr sends this shape for new entries.
    let r = ratings_from_score(None);
    assert_eq!(r.votes, 0);
    assert_eq!(r.value, 0.0);
}

#[test]
fn ratings_from_score_zero_or_negative_renders_zeroed() {
    // 0 (AniList's null after the parser's default) and negatives read as
    // no rating, not a real bottom score.
    assert_eq!(ratings_from_score(Some(0)).value, 0.0);
    assert_eq!(ratings_from_score(Some(-5)).value, 0.0);
}

#[test]
fn ratings_from_score_divides_by_ten_for_zero_to_ten_scale() {
    // AniList 0-100 to Sonarr 0-10.
    assert_eq!(ratings_from_score(Some(85)).value, 8.5);
    assert_eq!(ratings_from_score(Some(100)).value, 10.0);
    assert_eq!(ratings_from_score(Some(1)).value, 0.1);
}

#[test]
fn ratings_from_score_votes_always_zero() {
    // Neither provider has a vote count that maps onto Sonarr's.
    for s in [None, Some(0), Some(50), Some(100)] {
        assert_eq!(ratings_from_score(s).votes, 0, "score {:?}", s);
    }
}

// ── map_status ───────────────────────────────────────────────────────

#[test]
fn map_status_releasing_to_continuing() {
    // Still airing or not started: "continuing" to Sonarr.
    assert_eq!(map_status("RELEASING"), "continuing");
    assert_eq!(map_status("NOT_YET_RELEASED"), "continuing");
}

#[test]
fn map_status_finished_to_ended() {
    // Sonarr has no "cancelled", so it is "ended" like finished.
    assert_eq!(map_status("FINISHED"), "ended");
    assert_eq!(map_status("FINISHED_AIRING"), "ended");
    assert_eq!(map_status("CANCELLED"), "ended");
}

#[test]
fn map_status_is_case_insensitive() {
    // Statuses are matched case-insensitively.
    assert_eq!(map_status("releasing"), "continuing");
    assert_eq!(map_status("Finished"), "ended");
}

#[test]
fn map_status_unknown_defaults_to_continuing() {
    // Unknown statuses read as "continuing": "ended" would stop Sonarr
    // clients from expecting episodes.
    assert_eq!(map_status("HIATUS"), "continuing");
    assert_eq!(map_status(""), "continuing");
}

// ── build_stub_series ─────────────────────────────────────────────────

mod stub_series {
    use crate::handlers::sonarr_compat::helpers::build_stub_series;
    use crate::models::config::Config;

    fn cfg(media_root: &str) -> Config {
        Config {
            media_root: media_root.to_string(),
            ..Config::default()
        }
    }

    #[test]
    fn stub_path_falls_back_to_media_unknown_when_root_empty() {
        // The stub must look plausible so Seerr's add step goes on; an
        // empty media root gives "/media/Unknown", not an empty path.
        let s = build_stub_series(12345, &cfg(""));
        assert_eq!(s.path, "/media/Unknown");
        assert_eq!(s.tvdb_id, 12345);
        assert_eq!(s.title, "TVDB:12345");
        assert_eq!(s.title_slug, "tvdb-12345");
        assert_eq!(s.id, 0); // not in our library yet
        assert_eq!(s.series_type, "anime");
        assert_eq!(s.runtime, 24);
    }

    #[test]
    fn stub_path_uses_configured_media_root_when_set() {
        let s = build_stub_series(7777, &cfg("/data/anime"));
        assert_eq!(s.path, "/data/anime/Unknown");
        assert_eq!(s.root_folder_path, "/data/anime");
    }

    #[test]
    fn stub_carries_zeroed_statistics_and_one_monitored_season() {
        let s = build_stub_series(99, &cfg(""));
        assert_eq!(s.seasons.len(), 1);
        assert_eq!(s.seasons[0].season_number, 1);
        assert!(s.seasons[0].monitored);
        assert_eq!(s.seasons[0].statistics.episode_count, 0);
        assert_eq!(s.statistics.season_count, 1);
        assert_eq!(s.ratings.value, 0.0);
    }
}

// ── cached_detail_for + build_sonarr_series_from_tracked ──────────────

mod from_tracked {
    use crate::handlers::sonarr_compat::helpers::{
        build_sonarr_series_from_tracked, cached_detail_for,
    };
    use crate::models::config::Config;
    use crate::models::{metadata_cache, series};
    use crate::services::anilist;
    use crate::test_support::{in_memory_pool, seed_series};

    fn detail_with_score(id: i64, score: Option<i32>) -> anilist::AnimeDetail {
        anilist::AnimeDetail {
            is_adult: false,
            id,
            id_mal: None,
            title_romaji: "Romaji".into(),
            title_english: "English".into(),
            title_native: String::new(),
            cover_url: "cover".into(),
            banner_url: String::new(),
            format: "TV".into(),
            status: "RELEASING".into(),
            status_display: String::new(),
            episodes: Some(12),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2024),
            end_year: None,
            description: String::new(),
            genres: vec!["Action".into()],
            average_score: score,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: vec![],
            streaming_episodes: vec![],
            relations: vec![],
        }
    }

    #[tokio::test]
    async fn cached_detail_for_returns_none_on_miss() {
        let db = in_memory_pool().await;
        assert!(cached_detail_for(&db, 999).await.is_none());
    }

    #[tokio::test]
    async fn cached_detail_for_round_trips_through_metadata_cache() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1234, "Show").await;
        metadata_cache::upsert(
            &db,
            series_id,
            1234,
            None,
            &detail_with_score(1234, Some(85)),
        )
        .await
        .unwrap();
        let detail = cached_detail_for(&db, series_id).await.expect("hit");
        assert_eq!(detail.id, 1234);
        assert_eq!(detail.average_score, Some(85));
    }

    #[tokio::test]
    async fn build_from_tracked_uses_romaji_when_title_blank() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 1, "Show Title").await;
        // A blank title, so the fallback branch runs.
        sqlx::query("UPDATE series SET title = '' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();

        let cfg = Config::default();
        let ids = crate::handlers::sonarr_compat::helpers::ShimIds {
            tvdb_id: 5555,
            tvdb_season: 1,
            tmdb_id: 7777,
        };
        let out = build_sonarr_series_from_tracked(&db, &row, None, ids, &cfg).await;
        assert_eq!(out.title, "Show Title", "expected romaji fallback");
        assert_eq!(out.tvdb_id, 5555);
        assert_eq!(out.tmdb_id, 7777, "the TMDB id has its own field");
        assert!(out.monitored);
        assert_eq!(out.seasons.len(), 1);
        assert_eq!(out.ratings.value, 0.0);
        // Empty media_root falls back to "/media/<folder>".
        assert!(out.path.starts_with("/media/"));
    }

    #[tokio::test]
    async fn build_from_tracked_propagates_average_score_via_detail() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 2, "Show").await;
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let detail = detail_with_score(2, Some(90));
        let cfg = Config::default();
        let ids = crate::handlers::sonarr_compat::helpers::ShimIds {
            tvdb_id: 0,
            tvdb_season: 1,
            tmdb_id: 0,
        };
        let out = build_sonarr_series_from_tracked(&db, &row, Some(&detail), ids, &cfg).await;
        assert_eq!(out.ratings.value, 9.0);
    }

    #[tokio::test]
    async fn the_file_count_is_the_series_own_episodes() {
        // 14 files of 12 episodes (a merged `Season 02`, a second file for
        // an episode, an `S01E13` OVA) must count 12, not 14: Seerr compares
        // the two numbers to call a season available.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 4, "Show").await;
        // Refreshed, with nothing before it: a first season.
        sqlx::query("UPDATE series SET episodes = 12, cumulative_offset_known = 1 WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(&row.folder_name);
        std::fs::create_dir_all(folder.join("Season 01")).unwrap();
        std::fs::create_dir_all(folder.join("Season 02")).unwrap();
        for name in [
            "Season 01/Show - S01E01.mkv",
            "Season 01/Show - S01E01 (720p).mkv",
            "Season 01/Show - S01E02-E03.mkv",
            "Season 01/Show - S01E13 - OVA.mkv",
            "Season 02/Show - S02E05.mkv",
            "Season 02/Show - S02E06.mkv",
        ] {
            std::fs::write(folder.join(name), b"x").unwrap();
        }
        let cfg = Config {
            media_root: root.path().to_string_lossy().into_owned(),
            ..Config::default()
        };
        let ids = crate::handlers::sonarr_compat::helpers::ShimIds {
            tvdb_id: 1,
            tvdb_season: 1,
            tmdb_id: 0,
        };
        let out = build_sonarr_series_from_tracked(&db, &row, None, ids, &cfg).await;
        assert_eq!(out.statistics.episode_file_count, 3);
        assert_eq!(out.seasons[0].statistics.episode_file_count, 3);
        assert_eq!(out.statistics.percent_of_episodes, 25.0);
    }

    #[tokio::test]
    async fn a_sequel_s_own_season_files_are_counted() {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 5, "Show Season 2").await;
        sqlx::query("UPDATE series SET episodes = 2 WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(&row.folder_name);
        std::fs::create_dir_all(&folder).unwrap();
        for ep in [1, 2] {
            std::fs::write(folder.join(format!("Show - S02E{ep:02}.mkv")), b"x").unwrap();
        }
        let cfg = Config {
            media_root: root.path().to_string_lossy().into_owned(),
            ..Config::default()
        };
        let ids = crate::handlers::sonarr_compat::helpers::ShimIds {
            tvdb_id: 1,
            tvdb_season: 2,
            tmdb_id: 0,
        };
        let out = build_sonarr_series_from_tracked(&db, &row, None, ids, &cfg).await;
        assert_eq!(out.statistics.episode_file_count, 2);
        assert_eq!(out.statistics.percent_of_episodes, 100.0);
    }

    #[tokio::test]
    async fn build_from_tracked_unmonitored_when_monitor_mode_is_none() {
        // monitor_mode "none" reaches the series and season `monitored`
        // flags.
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 3, "Show").await;
        sqlx::query("UPDATE series SET monitor_mode = 'none' WHERE id = ?")
            .bind(series_id)
            .execute(&db)
            .await
            .unwrap();
        let row = series::get_by_id(&db, series_id).await.unwrap().unwrap();
        let cfg = Config::default();
        let ids = crate::handlers::sonarr_compat::helpers::ShimIds {
            tvdb_id: 0,
            tvdb_season: 1,
            tmdb_id: 0,
        };
        let out = build_sonarr_series_from_tracked(&db, &row, None, ids, &cfg).await;
        assert!(!out.monitored);
        assert!(!out.seasons[0].monitored);
    }
}

// ── build_sonarr_series_from_search ─────────────────────────────────

mod from_search {
    use crate::handlers::sonarr_compat::helpers::build_sonarr_series_from_search;
    use crate::models::config::Config;
    use crate::services::anilist::AnimeEntry;

    fn entry() -> AnimeEntry {
        AnimeEntry {
            id: 4242,
            id_mal: None,
            title_romaji: "Romaji".into(),
            title_english: "English".into(),
            title_native: String::new(),
            cover_url: "cover".into(),
            format: "TV".into(),
            status: "RELEASING".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: Some(2023),
            source: String::new(),
            average_score: Some(75),
        }
    }

    #[tokio::test]
    async fn build_from_search_with_no_db_series_uses_zero_id_and_monitored_default() {
        // Before an add: id 0, monitored, no file count. The title slug
        // carries the AniList id so it survives renames.
        let db = crate::test_support::in_memory_pool().await;
        let cfg = Config::default();
        let ids = crate::handlers::sonarr_compat::helpers::ShimIds {
            tvdb_id: 9001,
            tvdb_season: 2,
            tmdb_id: 1,
        };
        let out =
            build_sonarr_series_from_search(&db, &entry(), "English Title", ids, None, &cfg).await;
        assert_eq!(out.seasons[0].season_number, 2, "the TVDB season");
        assert_eq!(out.id, 0);
        assert!(out.monitored);
        assert_eq!(out.title, "English Title");
        assert_eq!(out.title_slug, "ryokan-4242");
        assert_eq!(out.tvdb_id, 9001);
        assert_eq!(out.year, 2023);
        assert_eq!(out.ratings.value, 7.5);
        assert!(out.path.starts_with("/media/"));
    }

    #[tokio::test]
    async fn build_from_search_clean_title_strips_non_alphanumeric() {
        // `clean_title` is a search key: punctuation and spaces dropped,
        // lowercased.
        let db = crate::test_support::in_memory_pool().await;
        let cfg = Config::default();
        let ids = crate::handlers::sonarr_compat::helpers::ShimIds {
            tvdb_id: 0,
            tvdb_season: 1,
            tmdb_id: 0,
        };
        let out =
            build_sonarr_series_from_search(&db, &entry(), "Foo: Bar - Part 2!", ids, None, &cfg)
                .await;
        assert_eq!(out.clean_title, "foobarpart2");
    }
}

// ── lookup_by_external_id ─────────────────────────────────────────────

mod lookup {
    use crate::handlers::sonarr_compat::helpers::lookup_by_external_id;
    use crate::models::config::Config;
    use crate::services::anibridge;
    use crate::test_support::{build_test_app_state, in_memory_pool};

    #[tokio::test]
    async fn lookup_returns_stub_when_anibridge_has_no_mapping_for_tvdb_id() {
        // The stub comes back, and Seerr's add step can go on to the title
        // search.
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_external_mappings_for_tests(&[], &[]).await;
        let state = build_test_app_state(in_memory_pool().await, None);
        let cfg = Config::default();
        // 0 is never a TVDB id.
        let result = lookup_by_external_id(&state, &cfg, 0).await.expect("Ok");
        let body = result.0;
        assert_eq!(body.len(), 1);
        assert_eq!(body[0].title, "TVDB:0");
        assert_eq!(body[0].title_slug, "tvdb-0");
    }
}
