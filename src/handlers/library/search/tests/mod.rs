use sqlx::SqlitePool;

use super::super::reconcile::maybe_hydrate_cumulative_offset;

use crate::models::{episode_tags, grabbed_torrents, series};
use crate::services::anilist;
use crate::services::auto_expand::{self, AutoExpandGrabContext, expand_from_files};
use crate::services::source_ffprobe;

fn empty_anime_detail(id: i64, title_english: &str) -> anilist::AnimeDetail {
    anilist::AnimeDetail {
        is_adult: false,
        id,
        id_mal: None,
        title_romaji: title_english.to_string(),
        title_english: title_english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(26),
        duration: Some(24),
        season: String::new(),
        season_year: Some(2012),
        end_year: Some(2013),
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations: Vec::new(),
    }
}

fn test_grab_ctx() -> AutoExpandGrabContext {
    AutoExpandGrabContext {
        classification: crate::services::source::ClassificationResult::unknown(),
        release_group: String::new(),
        size_bytes: 0,
    }
}

/// SABnzbd lists a queued job's posted files, par2 first, so a route made
/// from that list would name other files than the unpacked folder holds. A
/// usenet pack is not routed before its import, and nothing waits on it.
#[tokio::test]
async fn a_usenet_pack_is_not_expanded_from_the_queue() {
    use crate::services::download_client::{DownloadClient, sabnzbd::SabClient};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::query_param};

    let db = crate::test_support::in_memory_pool().await;
    let series_id = crate::test_support::seed_series(&db, 101338, "Show Title II").await;
    let server = MockServer::start().await;
    let posted = |name: &str| serde_json::json!({"filename": name, "mb": "0.05", "mbleft": "0.05"});
    Mock::given(query_param("mode", "get_files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "files": [posted("pack.par2"), posted("[Group] Show Title - 13.mkv")]
        })))
        .expect(0)
        .mount(&server)
        .await;
    let client: std::sync::Arc<dyn DownloadClient> =
        std::sync::Arc::new(SabClient::new(&server.uri(), "", "key", "anime"));

    let added = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        super::auto_search::auto_expand_library_from_pack(
            &db,
            client,
            "81444f9d-0358-40cd-b4a7-3ba5fd41d23e",
            &empty_anime_detail(101338, "Show Title II"),
            series_id,
            &[1, 2],
            1,
            "[Group] Show Title II + III [1080p]",
            &test_grab_ctx(),
        ),
    )
    .await
    .expect("nothing to wait for");

    assert_eq!(added, 0);
    server.verify().await;
}

fn related_entry(id: i64, title_english: &str, episodes: Option<i32>) -> anilist::RelatedEntry {
    anilist::RelatedEntry {
        id,
        id_mal: None,
        title_romaji: title_english.to_string(),
        title_english: title_english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes,
        relation_type: "SIDE_STORY".to_string(),
        season_year: Some(2014),
        media_type: "ANIME".to_string(),
    }
}

/// The JoJo S1-S3 megapack: the sibling relation ("Stardust Crusaders")
/// claims the S3 files, and the unclaimed files route to the parent. One
/// route row per series.
#[tokio::test]
async fn auto_expand_routes_sibling_and_parent_files() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (parent_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 801,
            mal_id: None,
            title: "JoJo's Bizarre Adventure",
            title_romaji: "JoJo no Kimyou na Bouken",
            title_english: "JoJo's Bizarre Adventure",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(26),
            season_year: Some(2012),
            end_year: Some(2013),
        },
    )
    .await
    .expect("parent upsert");

    let grab_id = grabbed_torrents::record_grab(
        &db,
        "dummyhash0000000000000000000000000000000",
        "[Group] JoJo Megapack (BD 1080p)",
        parent_id,
        &[],
        true,
    )
    .await
    .expect("record_grab")
    .expect("grab row inserted");

    // The sibling title needs an extractable trailing subtitle.
    let mut parent_detail = empty_anime_detail(801, "JoJo's Bizarre Adventure");
    parent_detail.relations.push(related_entry(
        802,
        "JoJo's Bizarre Adventure: Stardust Crusaders",
        Some(24),
    ));

    let filenames = vec![
        "[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - 01 [BD 1080p].mkv".to_string(),
        "[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - 02 [BD 1080p].mkv".to_string(),
        "[Group] JoJo no Kimyou na Bouken - 01 [BD 1080p].mkv".to_string(),
        "[Group] JoJo no Kimyou na Bouken - 02 [BD 1080p].mkv".to_string(),
    ];

    let grab_ctx = test_grab_ctx();
    let added = expand_from_files(
        &db,
        &filenames,
        &parent_detail,
        parent_id,
        &[1, 2],
        grab_id,
        "[Group] JoJo Megapack (BD 1080p)",
        &grab_ctx,
    )
    .await;

    assert_eq!(added, 1, "one new sibling (Stardust Crusaders) expected");

    let routes = grabbed_torrents::get_series_routes(&db, grab_id)
        .await
        .expect("get_series_routes");
    assert_eq!(routes.len(), 2, "sibling route + parent route expected");

    let sibling_route = routes
        .iter()
        .find(|r| r.series_id != parent_id)
        .expect("sibling route present");
    assert_eq!(sibling_route.file_indices, vec![0, 1]);
    assert_eq!(sibling_route.matched_subtitle, "Stardust Crusaders");
    // Arc-local numbering (E01, E02): offset 0.
    assert_eq!(sibling_route.episode_offset, 0);
    assert_eq!(sibling_route.episode_numbers, vec![1, 2]);

    // The parent route takes the unclaimed files and the caller's
    // episode numbers.
    let parent_route = routes
        .iter()
        .find(|r| r.series_id == parent_id)
        .expect("parent route present");
    assert_eq!(parent_route.file_indices, vec![2, 3]);
    assert_eq!(parent_route.episode_numbers, vec![1, 2]);
    assert_eq!(parent_route.episode_offset, 0);
}

/// Absolute numbering across parent and sibling (E14 is the sibling's
/// first): the title-prefix fallback finds Owarimonogatari Second Season,
/// and its route stores the arc-local 1..=7 with offset 13.
#[tokio::test]
async fn auto_expand_persists_episode_offset_for_absolute_numbered_batch() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (parent_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 21320,
            mal_id: None,
            title: "Owarimonogatari",
            title_romaji: "Owarimonogatari",
            title_english: "Owarimonogatari",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(13),
            season_year: Some(2015),
            end_year: Some(2015),
        },
    )
    .await
    .expect("parent upsert");

    let grab_id = grabbed_torrents::record_grab(
        &db,
        "owarismolhash00000000000000000000000000",
        "[Group] Monogatari - S07 [BD 1080p HEVC Opus]",
        parent_id,
        &[],
        true,
    )
    .await
    .expect("record_grab")
    .expect("grab inserted");

    // No delimiter or two-token subtitle in the title, so only the
    // title-prefix fallback can match.
    let mut parent_detail = empty_anime_detail(21320, "Owarimonogatari");
    parent_detail.episodes = Some(13);
    parent_detail.relations.push(related_entry(
        21860,
        "Owarimonogatari Second Season",
        Some(7),
    ));

    // 13 parent files (S07E01..E13) + 7 sibling files (S07E14..E20).
    let mut filenames: Vec<String> = Vec::new();
    for n in 1..=13 {
        filenames.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p).mkv",
            n
        ));
    }
    for n in 14..=20 {
        filenames.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p).mkv",
            n
        ));
    }
    let parent_episode_numbers: Vec<i32> = (1..=13).collect();

    let grab_ctx = test_grab_ctx();
    let added = expand_from_files(
        &db,
        &filenames,
        &parent_detail,
        parent_id,
        &parent_episode_numbers,
        grab_id,
        "[Group] Monogatari - S07 [BD 1080p HEVC Opus]",
        &grab_ctx,
    )
    .await;

    assert_eq!(added, 1, "one new sibling (Owari S2) expected");

    let routes = grabbed_torrents::get_series_routes(&db, grab_id)
        .await
        .expect("get_series_routes");
    assert_eq!(routes.len(), 2, "sibling route + parent route expected");

    let sibling_route = routes
        .iter()
        .find(|r| r.series_id != parent_id)
        .expect("sibling route present");
    assert_eq!(sibling_route.file_indices, vec![13, 14, 15, 16, 17, 18, 19]);
    assert!(
        sibling_route
            .matched_subtitle
            .starts_with("episode-range fallback")
    );
    assert_eq!(sibling_route.episode_offset, 13);
    // Stored post-offset, so `find_imported_for_episode(sibling, 1)`
    // finds this route.
    assert_eq!(sibling_route.episode_numbers, vec![1, 2, 3, 4, 5, 6, 7]);

    let parent_route = routes
        .iter()
        .find(|r| r.series_id == parent_id)
        .expect("parent route present");
    assert_eq!(
        parent_route.file_indices,
        vec![0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]
    );
    assert_eq!(parent_route.episode_offset, 0);

    // The new sibling gets its tag and history rows (post-offset
    // numbers); with post-processing off nothing else writes them.
    let sibling_id = sibling_route.series_id;
    let sibling_tags = episode_tags::get_for_series(&db, sibling_id)
        .await
        .expect("sibling quality tags");
    assert_eq!(
        sibling_tags.len(),
        7,
        "sibling should have 7 quality-tag rows (one per local ep 1..=7)"
    );
    for local_ep in 1..=7 {
        let tag = sibling_tags
            .get(&local_ep)
            .unwrap_or_else(|| panic!("sibling tag for local ep {} missing", local_ep));
        assert_eq!(tag.state, "grabbed");
        let history = episode_tags::get_grab_history(&db, sibling_id, local_ep)
            .await
            .expect("sibling grab history");
        assert_eq!(
            history.len(),
            1,
            "sibling local ep {} should have 1 grab-history row",
            local_ep
        );
    }
}

/// No sibling in the file list: no series added, no route written.
#[tokio::test]
async fn auto_expand_noop_when_no_siblings_detected() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (parent_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 901,
            mal_id: None,
            title: "Sono Bisque Doll wa Koi wo Suru",
            title_romaji: "Sono Bisque Doll wa Koi wo Suru",
            title_english: "My Dress-Up Darling",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2022),
            end_year: Some(2022),
        },
    )
    .await
    .expect("parent upsert");

    let grab_id = grabbed_torrents::record_grab(
        &db,
        "dummyhash1111111111111111111111111111111",
        "[Group] My Dress-Up Darling S01 (BD 1080p)",
        parent_id,
        &[],
        true,
    )
    .await
    .expect("record_grab")
    .expect("grab row inserted");

    // No relations, so no sibling candidates.
    let parent_detail = empty_anime_detail(901, "My Dress-Up Darling");
    let filenames = vec![
        "[Group] My Dress-Up Darling - 01 [BD 1080p].mkv".to_string(),
        "[Group] My Dress-Up Darling - 02 [BD 1080p].mkv".to_string(),
    ];

    let grab_ctx = test_grab_ctx();
    let added = expand_from_files(
        &db,
        &filenames,
        &parent_detail,
        parent_id,
        &[1, 2],
        grab_id,
        "[Group] My Dress-Up Darling S01 (BD 1080p)",
        &grab_ctx,
    )
    .await;

    assert_eq!(added, 0);
    let routes = grabbed_torrents::get_series_routes(&db, grab_id)
        .await
        .expect("get_series_routes");
    assert!(
        routes.is_empty(),
        "no sibling → no routes, post-processing falls back to grab.series_id"
    );
}

/// A series whose only prequel is a movie (JJK S1 and JJK 0) keeps offset
/// 0 with no AniList refresh: absolute TV numbering doesn't count movies.
/// A wrong gate would reach the network and fail.
#[tokio::test]
async fn cumulative_hydration_skips_movie_only_prequel() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 113415,
            mal_id: None,
            title: "Jujutsu Kaisen",
            title_romaji: "Jujutsu Kaisen",
            title_english: "Jujutsu Kaisen",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(24),
            season_year: Some(2020),
            end_year: Some(2021),
        },
    )
    .await
    .expect("upsert");

    let tracked = series::get_by_id(&db, series_id)
        .await
        .expect("get_by_id")
        .expect("series exists");
    assert_eq!(tracked.cumulative_prior_episodes, 0);

    let mut detail = empty_anime_detail(113415, "Jujutsu Kaisen");
    let mut jjk0 = related_entry(145064, "Jujutsu Kaisen 0", None);
    jjk0.relation_type = "PREQUEL".to_string();
    jjk0.format = "MOVIE".to_string();
    detail.relations.push(jjk0);

    let result = maybe_hydrate_cumulative_offset(&db, Some(tracked), &detail).await;
    let after = result.expect("series still returned");
    assert_eq!(
        after.cumulative_prior_episodes, 0,
        "movie-only prequel must not trigger hydration"
    );
}

/// A series with an offset already is not hydrated again.
#[tokio::test]
async fn cumulative_hydration_skips_already_populated_series() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 145064,
            mal_id: None,
            title: "Jujutsu Kaisen S2",
            title_romaji: "Jujutsu Kaisen S2",
            title_english: "Jujutsu Kaisen S2",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(23),
            season_year: Some(2023),
            end_year: Some(2023),
        },
    )
    .await
    .expect("upsert");
    series::update_cumulative_prior_episodes(
        &db,
        series_id,
        24,
        crate::services::numbering::OffsetSource::Walk,
        None,
        true,
    )
    .await
    .expect("set cumulative");

    let tracked = series::get_by_id(&db, series_id)
        .await
        .expect("get_by_id")
        .expect("series exists");
    assert_eq!(tracked.cumulative_prior_episodes, 24);

    let mut detail = empty_anime_detail(145064, "Jujutsu Kaisen S2");
    let mut prev = related_entry(113415, "Jujutsu Kaisen", Some(24));
    prev.relation_type = "PREQUEL".to_string();
    prev.format = "TV".to_string();
    detail.relations.push(prev);

    let result = maybe_hydrate_cumulative_offset(&db, Some(tracked), &detail).await;
    let after = result.expect("series still returned");
    assert_eq!(
        after.cumulative_prior_episodes, 24,
        "populated cumulative short-circuits the gate"
    );
}

/// A curated anime-relations rule sets the offset with no AniList walk,
/// even when the detail lists no TV prequel (Kai 2014's only prequel is a
/// SPECIAL).
#[tokio::test]
async fn cumulative_hydration_takes_the_anime_relations_rule_first() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    // Attack on Titan Season 2: `16498:26-37 -> 20958:1-12`.
    let (series_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 20958,
            mal_id: Some(25777),
            title: "Attack on Titan Season 2",
            title_romaji: "Shingeki no Kyojin Season 2",
            title_english: "Attack on Titan Season 2",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2017),
            end_year: Some(2017),
        },
    )
    .await
    .expect("upsert");
    crate::models::metadata_cache::upsert_provider(
        &db,
        16498,
        Some(16498),
        &empty_anime_detail(16498, "Attack on Titan"),
    )
    .await
    .expect("cache the rule source");

    let tracked = series::get_by_id(&db, series_id)
        .await
        .expect("get_by_id")
        .expect("series exists");
    assert_eq!(tracked.cumulative_prior_episodes, 0);

    // No relations at all: the TV-prequel gate alone would skip this.
    let detail = empty_anime_detail(20958, "Attack on Titan Season 2");
    let result = maybe_hydrate_cumulative_offset(&db, Some(tracked), &detail).await;
    let after = result.expect("series still returned");
    assert_eq!(
        after.cumulative_prior_episodes, 25,
        "rule offset persisted without a TV prequel"
    );
}

/// JoJo Part 3's 48-episode BD pack, numbered straight through, with
/// Egypt-hen as Stardust Crusaders' sibling. Its one-token subtitle can't
/// match, so the numbers tell it, and at the import how long the files are:
/// E25-E48 route to it at offset 24 with their tag and history rows, E01-E24
/// to the parent.
#[tokio::test]
async fn auto_expand_jojo_part3_48ep_pack_maps_all_episodes() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    // Parent: JoJo Stardust Crusaders (24 eps).
    let (parent_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 20899,
            mal_id: None,
            title: "JoJo's Bizarre Adventure: Stardust Crusaders",
            title_romaji: "JoJo no Kimyou na Bouken: Stardust Crusaders",
            title_english: "JoJo's Bizarre Adventure: Stardust Crusaders",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(24),
            season_year: Some(2014),
            end_year: Some(2014),
        },
    )
    .await
    .expect("parent upsert");

    let grab_id = grabbed_torrents::record_grab(
        &db,
        "jojop3hash00000000000000000000000000000000",
        "[Group] JoJo's Bizarre Adventure Part 3 - Stardust Crusaders (BD 1080p 48 ep)",
        parent_id,
        &[],
        true,
    )
    .await
    .expect("record_grab")
    .expect("grab inserted");

    // AniList's real title form; its one-token subtitle can't be
    // extracted.
    let mut parent_detail =
        empty_anime_detail(20899, "JoJo's Bizarre Adventure: Stardust Crusaders");
    parent_detail.episodes = Some(24);
    let mut sequel = related_entry(
        22663,
        "JoJo's Bizarre Adventure: Stardust Crusaders - Egypt-hen",
        Some(24),
    );
    sequel.relation_type = "SEQUEL".to_string();
    parent_detail.relations.push(sequel);

    // 48 absolute-numbered files (E01..E48).
    let filenames: Vec<String> = (1..=48)
        .map(|n| {
            format!(
                "[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - {:02} [BD 1080p].mkv",
                n
            )
        })
        .collect();

    let grab_ctx = test_grab_ctx();
    let title = "[Group] JoJo P3 BD 48ep";
    let covered: Vec<i32> = (1..=48).collect();
    let mut egypt = empty_anime_detail(22663, "Egypt-hen");
    egypt.duration = Some(24);
    crate::models::metadata_cache::upsert_provider(&db, 22663, None, &egypt)
        .await
        .unwrap();
    let added = expand_from_files(
        &db,
        &filenames,
        &parent_detail,
        parent_id,
        &covered,
        grab_id,
        title,
        &grab_ctx,
    )
    .await;
    assert_eq!(added, 0, "how long the files are is not known yet");

    let folder = tempfile::TempDir::new().unwrap();
    for name in &filenames {
        std::fs::write(folder.path().join(name), name).unwrap();
    }
    let tools = tempfile::TempDir::new().unwrap();
    let ffprobe = source_ffprobe::program_saying(tools.path(), 1420);
    let none_routed = Default::default();
    let import = auto_expand::expand_from_files_at_import(
        &db,
        &filenames,
        &filenames,
        &parent_detail,
        parent_id,
        &covered,
        grab_id,
        title,
        title,
        &grab_ctx,
        crate::services::numbering::Numbering::relative(),
        folder.path().to_str().unwrap(),
        &none_routed,
    );
    let added = source_ffprobe::with_test_program(&ffprobe, import).await;

    assert_eq!(added, 1, "one new sibling (Egypt-hen) expected");

    let routes = grabbed_torrents::get_series_routes(&db, grab_id)
        .await
        .expect("get_series_routes");
    assert_eq!(routes.len(), 2, "sibling + parent route expected");

    let sibling_route = routes
        .iter()
        .find(|r| r.series_id != parent_id)
        .expect("sibling route present");
    let expected_sibling_files: Vec<usize> = (24..=47).collect();
    assert_eq!(
        sibling_route.file_indices, expected_sibling_files,
        "sibling owns files 24..=47 (E25..E48)"
    );
    assert_eq!(
        sibling_route.episode_offset, 24,
        "absolute numbering → offset = parent_cap = 24"
    );
    assert_eq!(
        sibling_route.episode_numbers,
        (1..=24).collect::<Vec<_>>(),
        "sibling's stored ep_nums are effective (post-offset) 1..=24"
    );

    let parent_route = routes
        .iter()
        .find(|r| r.series_id == parent_id)
        .expect("parent route present");
    let expected_parent_files: Vec<usize> = (0..=23).collect();
    assert_eq!(parent_route.file_indices, expected_parent_files);
    assert_eq!(parent_route.episode_offset, 0);

    // Sibling quality-tag + history rows exist for local 1..=24.
    let sibling_id = sibling_route.series_id;
    let sibling_tags = episode_tags::get_for_series(&db, sibling_id)
        .await
        .expect("sibling quality tags");
    assert_eq!(
        sibling_tags.len(),
        24,
        "sibling should have 24 quality-tag rows"
    );
    for local_ep in 1..=24 {
        let tag = sibling_tags
            .get(&local_ep)
            .unwrap_or_else(|| panic!("sibling tag for local ep {} missing", local_ep));
        assert_eq!(tag.state, "grabbed");
    }
}

/// Owarimonogatari BD: AniList counts 12 episodes (the aired first was a
/// merged double), the BD splits it, so the pack has 13 S1 files and 7 S2
/// files. The sibling still gets its 7 at offset 13, and the parent all 13.
#[tokio::test]
async fn auto_expand_owari_bd_split_with_anilist_count_mismatch() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    // AniList's count (12), not the BD's (13).
    let (parent_id, _) = series::upsert(
        &db,
        series::SeriesCore {
            anilist_id: 21860,
            mal_id: None,
            title: "Owarimonogatari",
            title_romaji: "Owarimonogatari",
            title_english: "Owarimonogatari",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2015),
            end_year: Some(2015),
        },
    )
    .await
    .expect("parent upsert");

    let grab_id = grabbed_torrents::record_grab(
        &db,
        "owarialmismatch000000000000000000000000000",
        "[Group] Monogatari - S07 [BD 1080p HEVC Opus]",
        parent_id,
        &[],
        true,
    )
    .await
    .expect("record_grab")
    .expect("grab inserted");

    let mut parent_detail = empty_anime_detail(21860, "Owarimonogatari");
    parent_detail.episodes = Some(12); // AL's count, NOT the BD's.
    parent_detail.relations.push(related_entry(
        99423,
        "Owarimonogatari Second Season",
        Some(7),
    ));

    // 13 parent files (S07E01..E13) + 7 sibling files (S07E14..E20).
    let mut filenames: Vec<String> = Vec::new();
    for n in 1..=13 {
        filenames.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p).mkv",
            n
        ));
    }
    for n in 14..=20 {
        filenames.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p).mkv",
            n
        ));
    }

    let grab_ctx = test_grab_ctx();
    let added = expand_from_files(
        &db,
        &filenames,
        &parent_detail,
        parent_id,
        &(1..=12).collect::<Vec<_>>(),
        grab_id,
        "[Group] Monogatari - S07 [BD 1080p HEVC Opus]",
        &grab_ctx,
    )
    .await;

    assert_eq!(added, 1, "one new sibling (Owari S2) expected");

    let routes = grabbed_torrents::get_series_routes(&db, grab_id)
        .await
        .expect("get_series_routes");
    assert_eq!(routes.len(), 2, "sibling + parent route expected");

    // Offset is the first sibling episode minus one (13), not the
    // parent's count (12).
    let sibling_route = routes
        .iter()
        .find(|r| r.series_id != parent_id)
        .expect("sibling route present");
    assert_eq!(
        sibling_route.file_indices,
        vec![13, 14, 15, 16, 17, 18, 19],
        "sibling owns E14..=E20 (0-based 13..=19)"
    );
    assert_eq!(
        sibling_route.episode_offset, 13,
        "min_ep(14) - 1 = 13, correctly larger than parent_cap(12)"
    );
    assert_eq!(sibling_route.episode_numbers, vec![1, 2, 3, 4, 5, 6, 7]);

    // The parent keeps the E13 AniList doesn't know about.
    let parent_route = routes
        .iter()
        .find(|r| r.series_id == parent_id)
        .expect("parent route present");
    assert_eq!(
        parent_route.file_indices,
        (0..=12).collect::<Vec<_>>(),
        "parent owns all 13 files (E01..=E13), including the AL-overflow E13"
    );
    assert_eq!(parent_route.episode_offset, 0);
}

// ── Pure helpers ─────────────────────────────────────────────────────

mod pure_helpers {
    use super::super::auto_search::display_title_for_progress;
    use super::empty_anime_detail;

    // ── display_title_for_progress ───────────────────────────────────

    #[test]
    fn display_title_for_progress_prefers_english() {
        let mut detail = empty_anime_detail(1, "Show");
        detail.title_english = "English Title".to_string();
        detail.title_romaji = "Romaji Title".to_string();
        assert_eq!(display_title_for_progress(&detail), "English Title");
    }

    #[test]
    fn display_title_for_progress_falls_back_to_romaji_when_english_empty() {
        let mut detail = empty_anime_detail(1, "Show");
        detail.title_english = String::new();
        detail.title_romaji = "Romaji Only".to_string();
        assert_eq!(display_title_for_progress(&detail), "Romaji Only");
    }

    #[test]
    fn display_title_for_progress_returns_empty_when_both_empty() {
        let mut detail = empty_anime_detail(1, "Show");
        detail.title_english = String::new();
        detail.title_romaji = String::new();
        assert_eq!(display_title_for_progress(&detail), "");
    }

    /// A hash on the release (a page opened before an update still posts
    /// one) does not make a usenet client's grab a narrowing one.
    #[test]
    fn only_a_torrent_client_narrows_a_release() {
        use crate::services::download_client::{qbittorrent::QbitClient, sabnzbd::SabClient};
        use crate::services::grab_narrowing::narrows_to_series;

        let hash = "bff4afebcd50c21949ed6a06323d2120c649bd82";
        let qbit = QbitClient::new("http://q", "", "", "ryokan");
        let sab = SabClient::new("http://s", "", "key", "ryokan");
        let subtitled = empty_anime_detail(1, "Mirror Show: Second Journey");

        assert!(narrows_to_series(&qbit, hash, &subtitled));
        assert!(!narrows_to_series(&qbit, "", &subtitled));
        assert!(!narrows_to_series(&sab, hash, &subtitled));
    }
}

// ── series_still_in_library ──────────────────────────────────────────

#[cfg(test)]
mod cascade_stop_tests {
    use sqlx::SqlitePool;

    use super::super::auto_search::series_still_in_library;
    use crate::models::series;

    async fn seed_series(db: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
        let (id, _) = series::upsert(
            db,
            series::SeriesCore {
                anilist_id,
                mal_id: None,
                title,
                title_romaji: title,
                title_english: title,
                title_native: "",
                cover_url: "",
                format: "TV",
                status: "FINISHED",
                episodes: Some(12),
                season_year: Some(2020),
                end_year: Some(2020),
            },
        )
        .await
        .expect("upsert");
        id
    }

    #[tokio::test]
    async fn none_series_id_short_circuits_to_true() {
        // A search with no series bound always goes on.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        assert!(series_still_in_library(&db, None).await);
    }

    #[tokio::test]
    async fn present_series_returns_true() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let id = seed_series(&db, 12345, "Test Show").await;
        assert!(series_still_in_library(&db, Some(id)).await);
    }

    #[tokio::test]
    async fn removed_series_returns_false_so_loop_breaks() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let id = seed_series(&db, 12345, "Removed Show").await;
        series::remove(&db, id).await.expect("remove");
        assert!(!series_still_in_library(&db, Some(id)).await);
    }

    #[tokio::test]
    async fn nonexistent_series_id_returns_false() {
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        assert!(!series_still_in_library(&db, Some(999_999)).await);
    }
}

// ─── Handlers that need no Nyaa harness. The Nyaa-backed paths are in
//     `tests/auto_search_e2e.rs`.

#[cfg(test)]
mod handler_endpoints {
    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use axum::response::Json as AxumJson;

    use super::super::interactive::{
        InteractiveOrigin, interactive_search_batches, interactive_search_episode,
    };
    use super::super::{anilist_search, api_series_detail};
    use super::empty_anime_detail;
    use crate::handlers::library::AnilistSearchQuery;
    use crate::services::interactive_search_cache;
    use crate::services::nyaa::SearchResult;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

    fn empty_search_result(title: &str, info_hash: &str) -> SearchResult {
        SearchResult {
            usenet: None,
            match_provenance: None,
            title: title.into(),
            link: String::new(),
            magnet: String::new(),
            torrent: String::new(),
            size: String::new(),
            size_bytes: 0,
            seeders: 0,
            leechers: 0,
            downloads: 0,
            group: String::new(),
            resolution: String::new(),
            quality_label: String::new(),
            source: String::new(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: false,
            is_trusted: false,
            score: 0,
            info_hash: info_hash.into(),
            score_breakdown: Vec::new(),
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        }
    }

    // ─── api_series_detail ───────────────────────────────────────

    #[tokio::test]
    async fn api_series_detail_returns_cached_metadata_without_network() {
        // A cache hit answers without AniList.
        let db = in_memory_pool().await;
        let anilist_id: i64 = 600;
        let series_id = seed_series(&db, anilist_id, "Cached Detail Show").await;
        let detail = empty_anime_detail(anilist_id, "Cached Detail Show");
        crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
            .await
            .unwrap();

        let state = build_test_app_state(db, None);
        let AxumJson(returned) = api_series_detail(
            State(state),
            Path(anilist_id),
            axum::extract::Query(crate::handlers::library::SeriesIdKind::default()),
        )
        .await
        .expect("cache-hit path must succeed without network");
        assert_eq!(returned.id, anilist_id);
        assert_eq!(returned.title_english, "Cached Detail Show");
        assert_eq!(returned.episodes, Some(26));
    }

    // ─── anilist_search failure fragment ────────────────────────

    #[test]
    fn a_failed_title_search_is_said_in_the_results_area() {
        // htmx never swaps a 500, so a failed search must answer a 200
        // fragment that says so.
        use askama::Template;
        let html = super::super::AnilistSearchResultsPartial {
            entries: Vec::new(),
            error: "AniList search failed: <b>Server exploded</b>".to_string(),
        }
        .render()
        .expect("renders");
        assert!(
            html.contains("Search failed: AniList search failed:"),
            "{html}"
        );
        assert!(
            html.contains("&lt;b&gt;") || html.contains("&#60;b&#62;"),
            "escaped: {html}"
        );
        assert!(!html.contains("<b>"), "{html}");
        assert!(!html.contains("No results found."), "{html}");
        assert!(html.contains("role=\"alert\""), "{html}");
    }

    // ─── anilist_search invalid-source guard ────────────────────

    #[tokio::test]
    async fn anilist_search_returns_400_for_unrecognized_source_override() {
        // A typo in `?source=` is a 400, before any AniList call.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let result = anilist_search(
            State(state),
            axum_htmx::HxRequest(false),
            Query(AnilistSearchQuery {
                q: "anything".into(),
                source: Some("anilist".into()),
                lang: None,
            }),
        )
        .await;
        match result {
            Err((status, body)) => {
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert!(
                    body.contains("invalid source override"),
                    "the 400 must explain the bad value; got {body}"
                );
            }
            Ok(_) => panic!("invalid source must surface as 400, not Ok"),
        }
    }

    #[test]
    fn interactive_search_partial_labels_a_release_another_entry_fits_better() {
        use crate::services::auto_search::{
            IdentityNote, IdentityVerdict, MatchKind, MatchPhase, MatchProvenance,
        };
        use crate::services::nyaa::SearchResult;
        use askama::Template;

        let row = |title: &str, identity: Option<IdentityNote>| SearchResult {
            usenet: None,
            match_provenance: Some(MatchProvenance {
                phase: MatchPhase::Primary,
                kind: MatchKind::Verbatim,
                alias: "Fruits Basket".into(),
                ratio: 1.0,
                identity,
            }),
            title: title.into(),
            link: "https://nyaa.example/view/42".into(),
            magnet: "magnet:?xt=urn:btih:abc123".into(),
            torrent: String::new(),
            size: "1.4 GiB".into(),
            size_bytes: 1_500_000_000,
            seeders: 42,
            leechers: 3,
            downloads: 200,
            group: "Group".into(),
            resolution: "1080".into(),
            quality_label: "WEB-1080p".into(),
            source: "Web".into(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: false,
            is_trusted: false,
            score: 50,
            info_hash: "abc123abc123abc123abc123abc123abc123abc1".into(),
            score_breakdown: vec![],
            upload_date: String::new(),
            indexer_id: None,
            indexer_name: String::new(),
        };
        let note = |verdict| IdentityNote {
            verdict,
            entry: Some(105334),
            entry_title: "Fruits Basket: 1st Season".into(),
            tier: None,
        };
        let html = super::super::interactive::test_helpers::build_partial_for_test(
            vec![
                row(
                    "[G] Fruits Basket (2019) - 05",
                    Some(note(IdentityVerdict::Rival)),
                ),
                row(
                    "[G] Fruits Basket - 05",
                    Some(note(IdentityVerdict::Ambiguous)),
                ),
                row("[G] Fruits Basket - 05 v2", None),
            ],
            Some(5),
            false,
        )
        .render()
        .expect("partial renders");
        // Only the rival is labeled; a tie costs a little score and no tag.
        assert_eq!(html.matches("tag-looks-like").count(), 1, "{html}");
        assert!(
            html.contains("looks like Fruits Basket: 1st Season"),
            "{html}"
        );
    }

    /// A release the group filter refuses keeps its row and says so:
    /// "blocked group" or "outside group filter", the reason in the tooltip.
    #[test]
    fn interactive_partial_marks_releases_the_group_filter_refuses() {
        use askama::Template;

        let row = |title: &str, group: &str| SearchResult {
            usenet: None,
            group: group.into(),
            ..empty_search_result(title, "")
        };
        let cfg = crate::models::config::Config {
            blocked_groups: "GroupC".into(),
            ..Default::default()
        };
        let filter = crate::services::group_filter::GroupFilter::new(&cfg, "GroupA");
        let html = super::super::interactive::test_helpers::build_filtered_partial_for_test(
            vec![
                row("[GroupA] Show - 01", "GroupA"),
                row("[GroupB] Show - 01", "GroupB"),
                row("[GroupC] Show - 01", "GroupC"),
            ],
            &filter,
        )
        .render()
        .expect("partial renders");
        assert_eq!(html.matches("tag-group-filter").count(), 2, "{html}");
        assert_eq!(html.matches(">outside group filter<").count(), 1, "{html}");
        assert_eq!(html.matches(">blocked group<").count(), 1, "{html}");
        assert!(
            html.contains("title=\"Group not in the group filter: GroupB."),
            "{html}"
        );
        assert!(html.contains("title=\"Blocked group: GroupC."), "{html}");
    }

    /// A torrent whose indexer states no seeder count, or a Usenet
    /// release, shows a dash and hands the picker no count. A count of 0
    /// is shown as one.
    #[test]
    fn interactive_partial_shows_an_unknown_seeder_count_as_a_dash() {
        use crate::services::scoring::score_indexer_result;
        use askama::Template;

        let render = |has_peers| {
            let mut row = empty_search_result("[Group] Death Note - 05 (BD 1080p).mkv", "");
            row.score_breakdown = score_indexer_result(&row, &Default::default(), has_peers).1;
            super::super::interactive::test_helpers::build_partial_for_test(
                vec![row],
                Some(5),
                false,
            )
            .render()
            .expect("partial renders")
        };
        let unknown = render(false);
        assert!(
            unknown.contains("title=\"No seeder count from this indexer\">-</span>"),
            "{unknown}"
        );
        assert!(!unknown.contains("seed-count"), "{unknown}");
        assert!(unknown.contains("seeders&#34;:null"), "{unknown}");
        let none = render(true);
        assert!(
            none.contains("<span class=\"seed-count\">0</span>"),
            "{none}"
        );
        assert!(none.contains("seeders&#34;:0"), "{none}");
    }

    /// So does a dub while subs are preferred, and only then.
    #[test]
    fn interactive_partial_marks_a_dub_when_subs_are_preferred() {
        use askama::Template;

        for prefer_subs in [true, false] {
            let cfg = crate::models::config::Config {
                prefer_subs,
                ..Default::default()
            };
            let filter = crate::services::group_filter::GroupFilter::new(&cfg, "");
            let html = super::super::interactive::test_helpers::build_filtered_partial_for_test(
                vec![
                    empty_search_result("[GroupA] Show - 01 [Dual Audio]", ""),
                    empty_search_result("[GroupA] Show - 01 [English Dub]", ""),
                ],
                &filter,
            )
            .render()
            .expect("partial renders");
            let marked = usize::from(prefer_subs);
            assert_eq!(html.matches(">dub only<").count(), marked, "{html}");
            assert_eq!(
                html.matches("title=\"Dub without the original audio")
                    .count(),
                marked,
                "{html}"
            );
        }
    }

    // ─── Interactive-search partial render ──────────────────────

    /// Each field reaches the rendered row, and `data-result` parses back
    /// to the full result.
    #[test]
    fn interactive_search_partial_renders_table_and_data_result() {
        use crate::services::nyaa::SearchResult;
        use crate::services::scoring::ScoreComponent;
        use askama::Template;

        let mut hit = SearchResult {
            usenet: None,
            match_provenance: None,
            title: "[Group] Show - 03 [BD 1080p].mkv".into(),
            link: "https://nyaa.example/view/42".into(),
            magnet: "magnet:?xt=urn:btih:abc123".into(),
            torrent: "https://nyaa.example/download/42.torrent".into(),
            size: "1.4 GiB".into(),
            size_bytes: 1_500_000_000,
            seeders: 42,
            leechers: 3,
            downloads: 200,
            group: "Group".into(),
            resolution: "1080".into(),
            quality_label: "BD-1080p".into(),
            source: "BluRay".into(),
            web_kind: String::new(),
            is_remux: false,
            is_bdmv: false,
            is_batch: false,
            is_trusted: true,
            score: 92,
            info_hash: "abc123abc123abc123abc123abc123abc123abc1".into(),
            score_breakdown: vec![ScoreComponent {
                label: "Seeders".into(),
                delta: 10,
                detail: Some("42 seeders".into()),
            }],
            upload_date: String::new(),
            indexer_id: Some(7),
            indexer_name: "Example-Indexer".into(),
        };
        let mut low = hit.clone();
        low.score = 12;
        low.title = "[NoGroup] Show - 03.mkv".into();
        low.indexer_name = String::new(); // -> renders "Nyaa"
        low.is_trusted = false;
        low.indexer_id = None;
        hit.score = 92;

        let partial = super::super::interactive::test_helpers::build_partial_for_test(
            vec![hit.clone(), low.clone()],
            Some(3),
            false,
        );
        let html = partial.render().expect("partial renders");

        // The Wanted page asks with ?from=wanted: the same table, but
        // the Grab buttons carry data attributes for wanted.js's
        // delegated handlers instead of the series page's inline calls.
        {
            let wanted = super::super::interactive::test_helpers::build_partial_for_test(
                vec![hit.clone()],
                Some(3),
                true,
            )
            .render()
            .expect("wanted partial renders");
            assert!(wanted.contains("data-wanted-grab=\"3\""), "{wanted}");
            assert!(!wanted.contains("grabInteractiveResult"), "{wanted}");
            let wanted_batch = super::super::interactive::test_helpers::build_partial_for_test(
                vec![hit.clone()],
                None,
                true,
            )
            .render()
            .expect("wanted batch partial renders");
            assert!(
                wanted_batch.contains("data-wanted-grab-batch"),
                "{wanted_batch}"
            );
            assert!(
                !wanted_batch.contains("grabInteractiveBatchResult"),
                "{wanted_batch}"
            );
        }

        // The episode-set flow: an Episode column, and each row's Grab
        // posts for the row's own first wanted episode.
        {
            use crate::services::auto_search::EpisodeSetHit;
            let set = super::super::interactive::test_helpers::build_episode_set_partial_for_test(
                vec![
                    EpisodeSetHit {
                        result: hit.clone(),
                        episodes: vec![3],
                    },
                    EpisodeSetHit {
                        result: low.clone(),
                        episodes: vec![4, 5],
                    },
                ],
                true,
            )
            .render()
            .expect("episode-set partial renders");
            assert!(
                set.contains("<th class=\"col-episode\">Episode</th>"),
                "{set}"
            );
            assert!(set.contains(">E03<") && set.contains(">E04-E05<"), "{set}");
            assert!(
                set.contains("data-wanted-grab=\"3\"") && set.contains("data-wanted-grab=\"4\""),
                "{set}"
            );
            assert!(!set.contains("data-wanted-grab-batch"), "{set}");
            let empty =
                super::super::interactive::test_helpers::build_episode_set_partial_for_test(
                    vec![],
                    true,
                )
                .render()
                .expect("empty renders");
            assert!(
                empty.contains("No single-episode releases found."),
                "{empty}"
            );
            let labels = super::super::interactive::test_helpers::episode_range_label;
            assert_eq!(labels(&[3]), "E03");
            assert_eq!(labels(&[3, 4, 5]), "E03-E05");
            assert_eq!(labels(&[3, 7]), "E03, E07");
        }

        assert!(
            html.contains("score-high"),
            "score>=80 must render the high band\n{html}"
        );
        assert!(
            html.contains("score-low"),
            "score<40 must render the low band\n{html}"
        );
        assert!(
            html.contains("grabInteractiveResult(3, this)"),
            "per-episode flow must wire the Grab button to the episode handler\n{html}"
        );
        assert!(
            html.contains("trusted"),
            "is_trusted=true must surface the trusted tag\n{html}"
        );
        // Empty `indexer_name` reads "Nyaa".
        assert!(
            html.contains(">Nyaa<"),
            "empty indexer_name must fall back to Nyaa\n{html}"
        );

        // `data-result` carries what `grabInteractiveResult` posts.
        let needle = r#"data-result=""#;
        let start = html.find(needle).expect("data-result attr present") + needle.len();
        let end = start
            + html[start..]
                .find('"')
                .expect("data-result attr is double-quoted");
        let escaped = &html[start..end];
        let unescaped = escaped.replace("&#34;", "\"").replace("&amp;", "&");
        let parsed: serde_json::Value =
            serde_json::from_str(&unescaped).expect("data-result JSON parses");
        assert_eq!(
            parsed.get("info_hash").and_then(|v| v.as_str()),
            Some("abc123abc123abc123abc123abc123abc123abc1"),
            "data-result must round-trip info_hash; got {parsed}"
        );
        assert_eq!(
            parsed.get("indexer_id").and_then(|v| v.as_i64()),
            Some(7),
            "data-result must round-trip indexer_id; got {parsed}"
        );
    }

    #[tokio::test]
    async fn an_empty_search_during_a_nyaa_failure_says_so() {
        // The modal is told in the table's place (a 200, so htmx swaps
        // it); an API caller gets the upstream error.
        let failed = super::super::interactive::test_helpers::search_failed_response;
        let modal = failed("Nyaa request failed: HTTP 503 Service Unavailable", true)
            .expect("the modal gets a page fragment");
        assert_eq!(modal.status(), axum::http::StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(modal.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains("Nyaa could not be searched."), "{html}");
        assert!(html.contains("HTTP 503 Service Unavailable"), "{html}");
        assert!(!html.contains("No results found"), "{html}");
        let (status, body) = failed("Nyaa request failed: HTTP 503", false).unwrap_err();
        assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
        assert_eq!(body, "Nyaa request failed: HTTP 503");
    }

    #[test]
    fn interactive_search_partial_batch_flow_uses_batch_handler() {
        use askama::Template;

        let empty =
            super::super::interactive::test_helpers::build_partial_for_test(vec![], None, false);
        let html = empty.render().expect("renders empty");
        assert!(
            html.contains("No batch releases found."),
            "batch flow must use batch-specific empty copy\n{html}"
        );
    }

    // ─── Add New results partial ─────────────────────────────────

    /// A result already in the library links to its page instead of
    /// opening the monitor dialog, whose choice would replace the
    /// series' monitoring.
    #[tokio::test]
    async fn a_result_already_in_the_library_links_to_it() {
        use crate::services::anilist::AnimeEntry;
        use askama::Template;

        let entry = |id: i64, id_mal: Option<i64>, title: &str, source: &str| AnimeEntry {
            id,
            id_mal,
            title_romaji: title.into(),
            title_english: title.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: None,
            source: source.into(),
            average_score: None,
        };
        let db = crate::test_support::in_memory_pool().await;
        // One series known by its AniList id, one added through the MAL
        // fallback (negative id, found by its MAL id).
        let by_anilist = crate::test_support::seed_series(&db, 21, "Tracked").await;
        let by_mal = crate::test_support::seed_series(&db, -9876, "Tracked By MAL").await;
        sqlx::query("UPDATE series SET mal_id = 9876 WHERE id = ?")
            .bind(by_mal)
            .execute(&db)
            .await
            .unwrap();

        let library = super::super::LibraryIds::load(&db).await;
        let html = super::super::build_search_results_partial(
            vec![
                entry(21, None, "Tracked", "al"),
                entry(-9876, Some(9876), "Tracked By MAL", "mal"),
                entry(555, None, "Not Tracked", "al"),
            ],
            "english",
            &library,
        )
        .render()
        .expect("partial renders");

        assert!(
            html.contains(&format!(r#"href="/series/{by_anilist}""#)),
            "{html}"
        );
        assert!(
            html.contains(&format!(r#"href="/series/{by_mal}""#)),
            "{html}"
        );
        assert_eq!(html.matches("In library").count(), 2, "{html}");
        // The poster is the one control: add, or a link when in the
        // library.
        assert_eq!(
            html.matches("addSeries(").count(),
            1,
            "only the series that is not in the library can be added: {html}"
        );
        assert!(html.contains("addSeries(555, this)"), "{html}");
        assert!(
            html.contains(r#"aria-label="Add Not Tracked""#),
            "a poster has no text, so it is labelled: {html}"
        );
        assert!(
            html.contains(r#"aria-label="Open Tracked in your library""#),
            "{html}"
        );
        assert!(!html.contains("add-result-action"), "{html}");
        assert_eq!(
            html.matches(r#"class="add-result-status add-result-in-library""#)
                .count(),
            2,
            "the strip is what marks a result as in the library: {html}"
        );
    }

    /// A MAL-only series of an entry AniList splits is neither part, so
    /// each part can be added.
    #[tokio::test]
    async fn a_part_of_a_split_mal_entry_can_be_added_beside_the_mal_series() {
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, -61469, "Steel Ball Run").await;
        sqlx::query("UPDATE series SET mal_id = 61469 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let part = |anilist_id: i64| crate::services::anilist::AnimeEntry {
            id: anilist_id,
            id_mal: Some(61469),
            title_romaji: "STEEL BALL RUN 1st STAGE".into(),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "ONA".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(1),
            season_year: None,
            source: "al".into(),
            average_score: None,
        };
        let found = |library: super::super::LibraryIds, anilist_id| library.find(&part(anilist_id));

        let before = super::super::LibraryIds::load(&db).await;
        assert_eq!(found(before, 190327), Some(id), "no split known yet");
        let row = crate::models::series::get_by_id(&db, id)
            .await
            .unwrap()
            .unwrap();
        crate::models::mal_entry_titles::mark_split(&db, &row)
            .await
            .unwrap();
        let after = super::super::LibraryIds::load(&db).await;
        assert_eq!(found(after, 190327), None);
        let after = super::super::LibraryIds::load(&db).await;
        assert_eq!(found(after, -61469), Some(id), "the MAL result is this row");
    }

    /// AniList splits some MAL entries in two: one part in the library
    /// must not mark the other "In library". A MAL-sourced result, with
    /// only its MAL id, still finds the row that holds it.
    #[tokio::test]
    async fn a_split_sibling_sharing_a_mal_id_is_not_in_the_library() {
        use crate::services::anilist::AnimeEntry;
        use askama::Template;

        let entry = |id: i64, id_mal: Option<i64>, title: &str, source: &str| AnimeEntry {
            id,
            id_mal,
            title_romaji: title.into(),
            title_english: title.into(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: None,
            source: source.into(),
            average_score: None,
        };
        let db = crate::test_support::in_memory_pool().await;
        let first = crate::test_support::seed_series(&db, 1001, "First Stage").await;
        sqlx::query("UPDATE series SET mal_id = 61469 WHERE id = ?")
            .bind(first)
            .execute(&db)
            .await
            .unwrap();
        let library = super::super::LibraryIds::load(&db).await;

        let html = super::super::build_search_results_partial(
            vec![
                entry(1001, Some(61469), "First Stage", "al"),
                entry(1002, Some(61469), "Second Stage", "al"),
            ],
            "english",
            &library,
        )
        .render()
        .expect("partial renders");
        assert_eq!(html.matches("In library").count(), 1, "{html}");
        assert!(html.contains("addSeries(1002, this)"), "{html}");
        assert!(
            html.contains(r#"aria-label="Open First Stage in your library""#),
            "{html}"
        );

        // The same series as MAL's own search returns it.
        let html = super::super::build_search_results_partial(
            vec![entry(-61469, Some(61469), "First Stage", "mal")],
            "english",
            &library,
        )
        .render()
        .expect("partial renders");
        assert!(
            html.contains(&format!(r#"href="/series/{first}""#)),
            "{html}"
        );
    }

    #[test]
    fn htmx_partial_renders_expected_markers_and_data_entry() {
        use crate::services::anilist::AnimeEntry;
        use askama::Template;

        let entries = vec![
            AnimeEntry {
                id: 21,
                id_mal: None,
                title_romaji: "Naruto".into(),
                title_english: "Naruto".into(),
                title_native: "ナルト".into(),
                cover_url: "https://cdn.example/cover-21.jpg".into(),
                format: "TV_SHORT".into(),
                status: "FINISHED".into(),
                status_display: "Finished".into(),
                episodes: Some(220),
                season_year: Some(2002),
                source: "al".into(),
                average_score: Some(78),
            },
            AnimeEntry {
                id: 100,
                id_mal: Some(9876),
                title_romaji: "Some MAL Show".into(),
                title_english: String::new(),
                title_native: String::new(),
                cover_url: String::new(),
                format: String::new(),
                status: "RELEASING".into(),
                status_display: String::new(),
                episodes: None,
                season_year: None,
                source: "mal".into(),
                average_score: None,
            },
        ];

        let partial = super::super::build_search_results_partial(
            entries,
            "english",
            &super::super::LibraryIds::default(),
        );
        let html = partial.render().expect("partial renders");

        // AL card: anilist.co link, then format (underscore as a space),
        // episode count and year. The status is in the poster's strip.
        assert!(
            html.contains(r#"href="https://anilist.co/anime/21""#),
            "AL card must link to anilist.co with the entry id\n{html}"
        );
        assert!(
            html.contains(concat!(
                r#"<span class="tag tag-res">TV SHORT</span>"#,
                r#"<span class="tag tag-res">220 eps</span>"#,
                r#"<span class="tag tag-res">2002</span>"#,
            )),
            "the boxes are format, episodes, year\n{html}"
        );
        assert!(
            html.contains(r#"<div class="add-result-status">Finished</div>"#),
            "the status strip names the airing status\n{html}"
        );
        // The results are the library's grid.
        assert!(
            html.contains(r#"class="library-grid add-results-grid""#),
            "{html}"
        );

        // MAL card: myanimelist.net link. What the provider does not
        // know gets no box, and the status falls back to the raw enum.
        assert!(
            html.contains(r#"href="https://myanimelist.net/anime/9876""#),
            "MAL card must link to MAL with id_mal\n{html}"
        );
        assert_eq!(
            html.matches(r#"class="add-result-tags""#).count(),
            1,
            "an entry with nothing known has no row of boxes\n{html}"
        );
        assert_eq!(html.matches("tag tag-res").count(), 3, "{html}");
        assert!(!html.contains("TBA") && !html.contains(">?<"), "{html}");
        assert!(
            html.contains(r#"<div class="add-result-status">RELEASING</div>"#),
            "{html}"
        );

        // `data-entry` must round-trip the JSON `addSeries` reads.
        let needle = r#"data-entry=""#;
        let start = html.find(needle).expect("data-entry attr present") + needle.len();
        let end = start
            + html[start..]
                .find('"')
                .expect("data-entry attr is double-quoted");
        let escaped = &html[start..end];
        // Askama 0.16 escapes `"` as `&#34;`, not `&quot;`.
        let unescaped = escaped.replace("&#34;", "\"").replace("&amp;", "&");
        let parsed: serde_json::Value =
            serde_json::from_str(&unescaped).expect("data-entry JSON parses");
        assert_eq!(
            parsed.get("id").and_then(|v| v.as_i64()),
            Some(21),
            "data-entry must round-trip the entry id; got {parsed}"
        );
    }

    // ─── interactive_search_* cache short-circuits ──────────────

    #[tokio::test]
    async fn interactive_search_episode_returns_cached_results_when_present() {
        // A cache hit answers without the resolver, the config or Nyaa.
        // Pins the key shape `(request_id, Some(ep))`.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);

        let request_id: i64 = 700;
        let episode: i32 = 5;
        let cache_key = interactive_search_cache::Key::Episode(request_id, episode);
        let seeded = vec![empty_search_result(
            "[Group] Cached Show - 05.mkv",
            "0123456789abcdef0123456789abcdef01234567",
        )];
        interactive_search_cache::insert(
            &state.interactive_search_cache,
            cache_key,
            seeded.clone(),
        );

        let resp = interactive_search_episode(
            State(state),
            axum_htmx::HxRequest(false),
            axum::extract::Query(Default::default()),
            Path((request_id, episode)),
        )
        .await
        .expect("cache-hit path must succeed without resolver/Nyaa");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let results: Vec<SearchResult> =
            serde_json::from_slice(&bytes).expect("body parses as Vec<SearchResult>");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "[Group] Cached Show - 05.mkv");
    }

    // ─── grab_interactive_result + grab_batch_result ─────────────
    //
    // Cache-seeded series (no AniList traffic), dispatched to the
    // recording client below as the torrent default.

    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    /// Records every `add_torrent_returning_id` call; everything else is
    /// a no-op.
    struct GrabRecordingClient {
        add_calls: Mutex<Vec<(String, String)>>, // (url, info_hash)
        /// How long an add takes to be answered.
        add_takes: std::time::Duration,
    }

    impl GrabRecordingClient {
        fn new() -> Self {
            Self {
                add_calls: Mutex::new(Vec::new()),
                add_takes: std::time::Duration::ZERO,
            }
        }
        fn add_calls(&self) -> Vec<(String, String)> {
            self.add_calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl crate::services::download_client::DownloadClient for GrabRecordingClient {
        async fn test(&self) -> Result<String, String> {
            Ok("mock".into())
        }
        async fn add_torrent(
            &self,
            url: &str,
            info_hash: &str,
        ) -> Result<crate::services::download_client::AddOutcome, String> {
            self.add_calls
                .lock()
                .unwrap()
                .push((url.to_string(), info_hash.to_string()));
            tokio::time::sleep(self.add_takes).await;
            Ok(crate::services::download_client::AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
            Ok(crate::services::download_client::SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(
            &self,
            _hash: &str,
        ) -> Result<Vec<crate::services::download_client::DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    async fn install_grab_pool(
        state: &crate::AppState,
        client: Arc<dyn crate::services::download_client::DownloadClient>,
    ) {
        let mut clients: std::collections::HashMap<
            i64,
            Arc<dyn crate::services::download_client::DownloadClient>,
        > = std::collections::HashMap::new();
        clients.insert(1, client);
        let pool = crate::DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: None,
        };
        *state.download_clients.write().await = Arc::new(pool);
    }

    #[tokio::test]
    async fn grab_interactive_result_records_grab_and_writes_episode_tag() {
        // A Nyaa grab goes to the torrent default, writes the grab row
        // and the episode's tag, and answers ok.
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

        let db = in_memory_pool().await;
        let anilist_id: i64 = 800;
        let series_id = seed_series(&db, anilist_id, "Grab Show").await;
        let detail = empty_anime_detail(anilist_id, "Grab Show");
        crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(GrabRecordingClient::new());
        install_grab_pool(
            &state,
            client.clone() as Arc<dyn crate::services::download_client::DownloadClient>,
        )
        .await;

        // Empty info_hash: the plain add, not the selective one.
        let body = serde_json::json!({
            "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "title": "[Group] Grab Show - 03 (1080p) [WEB].mkv",
            "group": "Group",
            "resolution": "1080p",
            "info_hash": "",
            "size_bytes": 1_400_000_000_i64,
        });
        let result = super::super::grab::grab_interactive_result(
            axum::extract::State(state),
            axum::extract::Path((anilist_id, 3_i32)),
            axum::extract::Json(body),
        )
        .await;
        let axum::response::Json(resp) = result.expect("grab must succeed");
        assert_eq!(resp["ok"], true);

        let calls = client.add_calls();
        assert_eq!(calls.len(), 1, "exactly one add_torrent call expected");
        assert!(
            calls[0].0.starts_with("magnet:?xt=urn:btih:"),
            "url passed through verbatim"
        );

        let row: (i64, String, i64) = sqlx::query_as(
            "SELECT series_id, episode_numbers, download_client_id FROM grabbed_torrents WHERE torrent_name = ?",
        )
        .bind("[Group] Grab Show - 03 (1080p) [WEB].mkv")
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(row.0, series_id);
        assert_eq!(row.1, "[3]");
        assert_eq!(row.2, 1, "stamped with the resolved client id");

        let tag_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ? AND episode_number = ?",
        )
        .bind(series_id)
        .bind(3_i32)
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(tag_count, 1);
    }

    /// The page is closed while the client is still taking the release.
    /// The grab is recorded all the same: its episodes, their tags and
    /// what follows the add.
    #[tokio::test]
    async fn a_grab_is_recorded_though_its_page_leaves_during_the_add() {
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        use axum::extract::{Json, Path, State};

        for batch in [false, true] {
            let db = in_memory_pool().await;
            let anilist_id: i64 = 801;
            let series_id = seed_series(&db, anilist_id, "Grab Show").await;
            let mut detail = empty_anime_detail(anilist_id, "Grab Show");
            detail.episodes = Some(3);
            crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
                .await
                .unwrap();
            let state = build_test_app_state(db.clone(), None);
            let client = Arc::new(GrabRecordingClient {
                add_takes: std::time::Duration::from_millis(300),
                ..GrabRecordingClient::new()
            });
            install_grab_pool(
                &state,
                client.clone() as Arc<dyn crate::services::download_client::DownloadClient>,
            )
            .await;
            let hash = "0123456789abcdef0123456789abcdef01234567";
            let body = serde_json::json!({
                "url": format!("magnet:?xt=urn:btih:{hash}"),
                "title": if batch {
                    "[Group] Grab Show - 01-03 (1080p) [WEB]"
                } else {
                    "[Group] Grab Show - 03 (1080p) [WEB].mkv"
                },
                "group": "Group",
                "resolution": "1080p",
                "info_hash": hash,
            });

            let page = async {
                if batch {
                    super::super::grab::grab_batch_result(
                        State(state.clone()),
                        Path(anilist_id),
                        Json(body),
                    )
                    .await
                } else {
                    super::super::grab::grab_interactive_result(
                        State(state.clone()),
                        Path((anilist_id, 3_i32)),
                        Json(body),
                    )
                    .await
                }
            };
            let cut = tokio::time::timeout(std::time::Duration::from_millis(150), page).await;
            assert!(cut.is_err(), "the add had not answered yet");
            assert_eq!(client.add_calls().len(), 1);

            let wanted: Vec<i32> = if batch { vec![1, 2, 3] } else { vec![3] };
            let mut tagged: Vec<i32> = Vec::new();
            for _ in 0..200 {
                tagged = sqlx::query_scalar(
                    "SELECT episode_number FROM episode_quality_tags \
                     WHERE series_id = ? AND state = 'grabbed' ORDER BY episode_number",
                )
                .bind(series_id)
                .fetch_all(&db)
                .await
                .unwrap();
                if tagged == wanted {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(tagged, wanted, "batch={batch}");
            let grab = crate::models::grabbed_torrents::get_all_pending(&db)
                .await
                .unwrap();
            assert_eq!(grab.len(), 1);
            assert_eq!(grab[0].episode_numbers, wanted, "batch={batch}");
        }
    }

    /// A release that is downloading is picked again, from a source that
    /// routes elsewhere. The grab joins the download in the client that has
    /// it. Sent to its source's own client, the release would download
    /// there a second time with no row, never imported or removed.
    #[tokio::test]
    async fn a_second_grab_of_a_downloading_release_is_sent_to_the_client_that_has_it() {
        use crate::test_support::{
            build_test_app_state, in_memory_pool, seed_grabbed_torrent, seed_series,
        };
        use axum::extract::{Json, Path, State};

        let db = in_memory_pool().await;
        let series_id = seed_series(&db, 808, "Grab Show").await;
        let detail = empty_anime_detail(808, "Grab Show");
        crate::models::metadata_cache::upsert(&db, series_id, 808, None, &detail)
            .await
            .unwrap();
        for (id, name) in [(1, "Main"), (2, "Seedbox")] {
            sqlx::query(
                "INSERT INTO download_clients (id, name, kind, url) \
                 VALUES (?, ?, 'qbittorrent', 'http://client')",
            )
            .bind(id)
            .bind(name)
            .execute(&db)
            .await
            .unwrap();
        }
        let state = build_test_app_state(db.clone(), None);
        let main = Arc::new(GrabRecordingClient::new());
        let seedbox = Arc::new(GrabRecordingClient::new());
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let install = async |with_seedbox: bool| {
            let mut pool = crate::DownloadClientPool {
                clients: [(1, main.clone() as _)].into(),
                default_torrent_id: Some(1),
                default_usenet_id: None,
            };
            if with_seedbox {
                pool.clients.insert(2, seedbox.clone() as _);
            }
            *state.download_clients.write().await = Arc::new(pool);
        };
        let title = "[Group] Grab Show - 03-04 (1080p) [WEB].mkv";
        let grab = seed_grabbed_torrent(&db, series_id, hash, title, &[3]).await;
        crate::models::grabbed_torrents::set_download_client(&db, grab, Some(2))
            .await
            .unwrap();
        let body = serde_json::json!({
            "url": format!("magnet:?xt=urn:btih:{hash}"),
            "title": title,
            "info_hash": hash,
        });

        // From Nyaa this time, whose client is the default.
        install(true).await;
        let single = super::super::grab::grab_interactive_result(
            State(state.clone()),
            Path((808, 4)),
            Json(body.clone()),
        )
        .await
        .expect("joins the download");
        let batch = super::super::grab::grab_batch_result(
            State(state.clone()),
            Path(808),
            Json(body.clone()),
        )
        .await
        .expect("joins the download");
        assert_eq!(single.0["already_in"], "Seedbox");
        assert_eq!(batch.0["already_in"], "Seedbox");
        assert!(main.add_calls().is_empty(), "{:?}", main.add_calls());
        let rows: Vec<(i64, i64)> =
            sqlx::query_as("SELECT id, download_client_id FROM grabbed_torrents")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(rows, [(grab, 2)]);

        // Turned off, that client still has the download.
        sqlx::query("UPDATE download_clients SET enabled = 0 WHERE id = 2")
            .execute(&db)
            .await
            .unwrap();
        install(false).await;
        let (status, why) = super::super::grab::grab_interactive_result(
            State(state.clone()),
            Path((808, 4)),
            Json(body),
        )
        .await
        .map(|_| ())
        .unwrap_err();
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert!(why.contains("already downloading in Seedbox"), "{why}");
        assert!(main.add_calls().is_empty(), "{:?}", main.add_calls());
    }

    /// A page open on a removed series sends its library id, which must
    /// not be read as an AniList id (removed series 21 would search One
    /// Piece).
    #[tokio::test]
    async fn a_removed_series_page_reaches_no_other_anime() {
        use super::super::super::reconcile;
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
        use axum::extract::{Json, Path, Query, State};

        let db = in_memory_pool().await;
        let removed = seed_series(&db, 500, "Removed Show").await;
        sqlx::query("DELETE FROM series WHERE id = ?")
            .bind(removed)
            .execute(&db)
            .await
            .unwrap();
        // The AniList entry with that number, not in the library.
        let classic = empty_anime_detail(removed, "Classic");
        crate::models::metadata_cache::upsert_provider(&db, removed, None, &classic)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(GrabRecordingClient::new());
        install_grab_pool(
            &state,
            client.clone() as Arc<dyn crate::services::download_client::DownloadClient>,
        )
        .await;
        let body = serde_json::json!({
            "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "title": "[Group] Removed Show - 03 (1080p) [WEB].mkv",
            "info_hash": "",
        });

        let single = super::super::grab::grab_interactive_result(
            State(state.clone()),
            Path((removed, 3_i32)),
            Json(body.clone()),
        )
        .await;
        let batch =
            super::super::grab::grab_batch_result(State(state.clone()), Path(removed), Json(body))
                .await;
        let searched = super::super::interactive::search_batch_releases(
            State(state.clone()),
            Path(removed),
            Query(Default::default()),
        )
        .await
        .map(|_| ());
        for (what, answer) in [
            ("grab", single.map(|_| ())),
            ("batch grab", batch.map(|_| ())),
            ("batch search", searched),
        ] {
            let (status, said) = answer.expect_err(what);
            assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{what}: {said}");
            assert_eq!(said, reconcile::SERIES_GONE);
        }
        assert!(client.add_calls().is_empty(), "nothing was sent");

        // A link that says it carries an AniList id opens that entry.
        let Json(detail) = super::super::api_series_detail(
            State(state),
            Path(removed),
            Query(crate::handlers::library::SeriesIdKind {
                by: Some("anilist".to_string()),
            }),
        )
        .await
        .expect("by=anilist still resolves");
        assert_eq!(detail.title_english, "Classic");
    }

    #[tokio::test]
    async fn grab_interactive_result_returns_400_when_url_is_empty() {
        // An empty URL is a 400, not a silent success.
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

        let db = in_memory_pool().await;
        let anilist_id: i64 = 801;
        let series_id = seed_series(&db, anilist_id, "Empty URL").await;
        let detail = empty_anime_detail(anilist_id, "Empty URL");
        crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
            .await
            .unwrap();

        let state = build_test_app_state(db, None);
        let body = serde_json::json!({
            "url": "",
            "title": "[Group] Empty URL - 01.mkv",
        });
        let result = super::super::grab::grab_interactive_result(
            axum::extract::State(state),
            axum::extract::Path((anilist_id, 1_i32)),
            axum::extract::Json(body),
        )
        .await;
        match result {
            Err((status, body)) => {
                assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
                assert!(body.contains("No URL provided"));
            }
            Ok(_) => panic!("empty url must surface as 400, not Ok"),
        }
    }

    #[tokio::test]
    async fn grab_interactive_result_returns_400_when_no_download_client_configured() {
        // No client: 400 "Download client not configured".
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

        let db = in_memory_pool().await;
        let anilist_id: i64 = 802;
        let series_id = seed_series(&db, anilist_id, "No Client").await;
        let detail = empty_anime_detail(anilist_id, "No Client");
        crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
            .await
            .unwrap();

        // Default state has no download_clients pool entries.
        let state = build_test_app_state(db, None);
        let body = serde_json::json!({
            "url": "magnet:?xt=urn:btih:1111111111111111111111111111111111111111",
            "title": "[Group] No Client - 02.mkv",
        });
        let result = super::super::grab::grab_interactive_result(
            axum::extract::State(state),
            axum::extract::Path((anilist_id, 2_i32)),
            axum::extract::Json(body),
        )
        .await;
        match result {
            Err((status, body)) => {
                assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
                assert!(body.contains("Download client not configured"));
            }
            Ok(_) => panic!("no-client must surface as 400"),
        }
    }

    #[tokio::test]
    async fn grab_batch_result_records_per_episode_tags_with_anilist_count_fallback() {
        // Most batch titles name no range (`(BD 1080p)`): the episode
        // list falls back to the detail's count, 26 here.
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

        let db = in_memory_pool().await;
        let anilist_id: i64 = 803;
        let series_id = seed_series(&db, anilist_id, "Batch Show").await;
        let detail = empty_anime_detail(anilist_id, "Batch Show");
        crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(GrabRecordingClient::new());
        install_grab_pool(
            &state,
            client.clone() as Arc<dyn crate::services::download_client::DownloadClient>,
        )
        .await;

        let body = serde_json::json!({
            "url": "magnet:?xt=urn:btih:2222222222222222222222222222222222222222",
            "title": "[Group] Batch Show (BD 1080p)",
            "group": "Group",
            "resolution": "1080p",
            "info_hash": "",
            "size_bytes": 12_000_000_000_i64,
        });
        let result = super::super::grab::grab_batch_result(
            axum::extract::State(state),
            axum::extract::Path(anilist_id),
            axum::extract::Json(body),
        )
        .await;
        let axum::response::Json(resp) = result.expect("batch grab must succeed");
        assert_eq!(resp["ok"], true);

        // is_batch=true on the grabbed_torrents row.
        let is_batch: i64 =
            sqlx::query_scalar("SELECT is_batch FROM grabbed_torrents WHERE torrent_name = ?")
                .bind("[Group] Batch Show (BD 1080p)")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(is_batch, 1, "batch grab must mark is_batch=true");

        let tag_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
                .bind(series_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            tag_count, 26,
            "no-range batch title must fall back to AnimeDetail.episodes (26) \
             and record_grab fans out one tag per episode"
        );
    }

    #[tokio::test]
    async fn grab_batch_result_records_no_episodes_for_an_unnumbered_pack() {
        // The same title from a row marked unnumbered records no
        // episodes: a lone movie file must not be filed as the series.
        use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};

        let db = in_memory_pool().await;
        let anilist_id: i64 = 804;
        let series_id = seed_series(&db, anilist_id, "Batch Show").await;
        let detail = empty_anime_detail(anilist_id, "Batch Show");
        crate::models::metadata_cache::upsert(&db, series_id, anilist_id, None, &detail)
            .await
            .unwrap();

        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(GrabRecordingClient::new());
        install_grab_pool(
            &state,
            client.clone() as Arc<dyn crate::services::download_client::DownloadClient>,
        )
        .await;

        let body = serde_json::json!({
            "url": "https://indexer.example/get/123.nzb",
            "title": "[Group] Batch Show (BD 1080p)",
            "group": "Group",
            "resolution": "1080p",
            "info_hash": "",
            "size_bytes": 12_000_000_000_i64,
            "unnumbered": true,
        });
        let result = super::super::grab::grab_batch_result(
            axum::extract::State(state),
            axum::extract::Path(anilist_id),
            axum::extract::Json(body),
        )
        .await;
        let axum::response::Json(resp) = result.expect("batch grab must succeed");
        assert_eq!(resp["ok"], true);

        let (is_batch, episodes): (i64, String) = sqlx::query_as(
            "SELECT is_batch, episode_numbers FROM grabbed_torrents WHERE torrent_name = ?",
        )
        .bind("[Group] Batch Show (BD 1080p)")
        .fetch_one(&db)
        .await
        .unwrap();
        assert_eq!(
            is_batch, 1,
            "still a batch grab: its files import by their names"
        );
        assert_eq!(episodes, "[]");
        let tag_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM episode_quality_tags WHERE series_id = ?")
                .bind(series_id)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(tag_count, 0);
    }

    /// A series with a cached detail and a client that takes anything.
    async fn grab_fixture(db: &sqlx::SqlitePool, anilist_id: i64, title: &str) -> i64 {
        let series_id = crate::test_support::seed_series(db, anilist_id, title).await;
        let detail = empty_anime_detail(anilist_id, title);
        crate::models::metadata_cache::upsert(db, series_id, anilist_id, None, &detail)
            .await
            .unwrap();
        series_id
    }

    const SHARED_HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    async fn grab_shared_release(
        state: &crate::AppState,
        anilist_id: i64,
        episode: i32,
    ) -> Result<axum::response::Json<serde_json::Value>, (axum::http::StatusCode, String)> {
        let body = serde_json::json!({
            "url": format!("magnet:?xt=urn:btih:{SHARED_HASH}"),
            "title": "[Group] Collection Pack (1080p)",
            "group": "Group",
            "resolution": "1080p",
            "info_hash": SHARED_HASH,
            "size_bytes": 1_400_000_000_i64,
        });
        super::super::grab::grab_interactive_result(
            axum::extract::State(state.clone()),
            axum::extract::Path((anilist_id, episode)),
            axum::extract::Json(body),
        )
        .await
    }

    async fn grabbed_tag_episodes(db: &sqlx::SqlitePool, series_id: i64) -> Vec<i32> {
        sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags \
             WHERE series_id = ? AND state = 'grabbed' ORDER BY episode_number",
        )
        .bind(series_id)
        .fetch_all(db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_release_already_downloading_takes_on_another_episode_of_its_series() {
        // The same release picked from episode 2's list while it
        // downloads for episode 1: the grab's row takes episode 2 on, or
        // the import skips its file and its tag is never cleared.
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        let series_id = grab_fixture(&db, 810, "Joined Show").await;
        let state = build_test_app_state(db.clone(), None);
        install_grab_pool(&state, Arc::new(GrabRecordingClient::new())).await;

        let _ = grab_shared_release(&state, 810, 1)
            .await
            .expect("first grab");
        let _ = grab_shared_release(&state, 810, 2)
            .await
            .expect("second grab");

        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT series_id, episode_numbers FROM grabbed_torrents WHERE hash = ?",
        )
        .bind(SHARED_HASH)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(rows, vec![(series_id, "[1,2]".to_string())]);
        assert_eq!(grabbed_tag_episodes(&db, series_id).await, vec![1, 2]);
    }

    /// The database was busy when the second pick was to join. The answer
    /// blames no other series, and the pick sent again joins.
    #[tokio::test]
    async fn a_pick_the_database_kept_from_joining_can_be_sent_again() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        let series_id = grab_fixture(&db, 813, "Joined Show").await;
        let state = build_test_app_state(db.clone(), None);
        install_grab_pool(&state, Arc::new(GrabRecordingClient::new())).await;
        let _ = grab_shared_release(&state, 813, 1)
            .await
            .expect("first grab");
        sqlx::query(
            "CREATE TRIGGER busy BEFORE UPDATE OF episode_numbers ON grabbed_torrents \
             BEGIN SELECT RAISE(ABORT, 'database is locked'); END",
        )
        .execute(&db)
        .await
        .unwrap();

        let refused = grab_shared_release(&state, 813, 2).await;

        let Err((status, message)) = refused else {
            panic!("answered OK with the episode on no grab");
        };
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!message.contains("another series"), "{message}");
        assert_eq!(grabbed_tag_episodes(&db, series_id).await, vec![1]);

        sqlx::query("DROP TRIGGER busy").execute(&db).await.unwrap();
        let _ = grab_shared_release(&state, 813, 2)
            .await
            .expect("sent again");
        let claimed: Vec<String> =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(claimed, ["[1,2]"]);
        assert_eq!(grabbed_tag_episodes(&db, series_id).await, vec![1, 2]);
    }

    /// A pick sent while another connection holds the database, for the
    /// whole grab or only from when the client is asked. With its row written
    /// ahead, the grab is there and the answer is OK. With no row at all, the
    /// answer blames no other series, and the pick sent again is saved.
    #[tokio::test]
    async fn a_pick_sent_to_a_locked_database_is_saved_or_can_be_sent_again() {
        use crate::test_support::{build_test_app_state, lockable_pool};

        for (batch, whole_grab) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("batch {batch}, locked for the whole grab {whole_grab}");
            let dir = tempfile::TempDir::new().unwrap();
            let db = lockable_pool(dir.path()).await;
            grab_fixture(&db, 814, "Locked Show").await;
            let state = build_test_app_state(db.clone(), None);
            let client = Arc::new(GrabRecordingClient {
                add_takes: std::time::Duration::from_millis(300),
                ..GrabRecordingClient::new()
            });
            install_grab_pool(&state, client.clone()).await;
            let grab = || async {
                if !batch {
                    return grab_shared_release(&state, 814, 1).await;
                }
                super::super::grab::grab_batch_result(
                    axum::extract::State(state.clone()),
                    axum::extract::Path(814),
                    axum::extract::Json(serde_json::json!({
                        "url": format!("magnet:?xt=urn:btih:{SHARED_HASH}"),
                        "title": "[Group] Locked Show - 01-03 (1080p)",
                        "group": "Group",
                        "resolution": "1080p",
                        "info_hash": SHARED_HASH,
                    })),
                )
                .await
            };
            let rows = || async {
                sqlx::query_as::<_, (String, String)>(
                    "SELECT state, episode_numbers FROM grabbed_torrents",
                )
                .fetch_all(&db)
                .await
                .unwrap()
            };
            let pending = |episodes: &str| [("pending".to_string(), episodes.to_string())];

            if !whole_grab {
                let lock = async {
                    while client.add_calls().is_empty() {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                    db.begin_with("BEGIN IMMEDIATE").await.unwrap()
                };
                let (answer, writer) = tokio::join!(grab(), lock);
                writer.rollback().await.unwrap();
                assert!(answer.is_ok(), "{case}: {answer:?}");
                // An empty list imports every file by its name.
                assert_eq!(rows().await, pending("[]"), "{case}");
                continue;
            }
            let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
            let answer = grab().await;
            writer.rollback().await.unwrap();
            let Err((status, message)) = answer else {
                panic!("{case}: answered OK with no grab");
            };
            assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
            assert!(message.contains("Grab it again"), "{case}: {message}");
            assert_eq!(client.add_calls().len(), 1, "{case}");
            assert_eq!(rows().await, [], "{case}");

            assert!(grab().await.is_ok(), "{case}: sent again");
            let episodes = if batch { "[1,2,3]" } else { "[1]" };
            assert_eq!(rows().await, pending(episodes), "{case}");
        }
    }

    #[tokio::test]
    async fn a_release_downloading_for_another_series_is_not_answered_with_ok() {
        // The same release grabbed on a second series while it
        // downloads for the first: refused, or the second series'
        // episode reads as downloading with no grab behind it.
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        let first = grab_fixture(&db, 811, "First Show").await;
        let second = grab_fixture(&db, 812, "Second Show").await;
        let state = build_test_app_state(db.clone(), None);
        install_grab_pool(&state, Arc::new(GrabRecordingClient::new())).await;

        let _ = grab_shared_release(&state, 811, 9)
            .await
            .expect("first grab");
        let refused = grab_shared_release(&state, 812, 9).await;

        match refused {
            Err((status, message)) => {
                assert_eq!(status, axum::http::StatusCode::CONFLICT);
                assert!(message.contains("already downloading"), "{message}");
            }
            Ok(_) => panic!("answered OK with no grab recorded"),
        }
        assert_eq!(grabbed_tag_episodes(&db, second).await, Vec::<i32>::new());
        assert_eq!(grabbed_tag_episodes(&db, first).await, vec![9]);
        let owner: Vec<i64> =
            sqlx::query_scalar("SELECT series_id FROM grabbed_torrents WHERE hash = ?")
                .bind(SHARED_HASH)
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(owner, vec![first]);
    }

    /// A client that writes down each add it is asked for: the plain
    /// ones and the selective ones, which narrow a torrent to a pick, and
    /// the URL of each.
    #[derive(Default)]
    struct AddRecorder {
        plain: Mutex<Vec<String>>,
        selective: Mutex<Vec<String>>,
        urls: Mutex<Vec<String>>,
        /// The hashes it holds, with or without Ryokan's label. `None`
        /// while it can't list them.
        holds: Mutex<Option<Vec<String>>>,
        /// How long an add takes. The torrent is there once it answers.
        add_takes: std::time::Duration,
    }

    impl AddRecorder {
        fn asked(&self) -> (usize, usize) {
            (
                self.plain.lock().unwrap().len(),
                self.selective.lock().unwrap().len(),
            )
        }

        fn holding(hashes: &[&str]) -> Self {
            Self {
                holds: Mutex::new(Some(hashes.iter().map(|h| h.to_string()).collect())),
                ..Default::default()
            }
        }

        async fn take(&self, url: &str, hash: &str) {
            self.urls.lock().unwrap().push(url.to_string());
            tokio::time::sleep(self.add_takes).await;
            if let Some(held) = self.holds.lock().unwrap().as_mut() {
                held.push(hash.to_string());
            }
        }

        /// Removed in the client's own UI.
        fn lose_everything(&self) {
            *self.holds.lock().unwrap() = Some(Vec::new());
        }
    }

    #[async_trait]
    impl crate::services::download_client::DownloadClient for AddRecorder {
        async fn test(&self) -> Result<String, String> {
            Ok("mock".into())
        }
        async fn add_torrent(
            &self,
            url: &str,
            hash: &str,
        ) -> Result<crate::services::download_client::AddOutcome, String> {
            self.plain.lock().unwrap().push(hash.to_string());
            self.take(url, hash).await;
            Ok(crate::services::download_client::AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            url: &str,
            hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
            self.selective.lock().unwrap().push(hash.to_string());
            self.take(url, hash).await;
            Ok(crate::services::download_client::SelectiveOutcome::Filtered(vec![0]))
        }
        async fn list_scoped(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            Ok(vec![])
        }
        async fn list_all(
            &self,
        ) -> Result<Vec<crate::services::download_client::DownloadItem>, String> {
            let held = self.holds.lock().unwrap().clone();
            Ok(held
                .ok_or("not answering")?
                .iter()
                .map(|hash| crate::test_support::seeding_item(hash))
                .collect())
        }
        async fn get_files(
            &self,
            _hash: &str,
        ) -> Result<Vec<crate::services::download_client::DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
    }

    /// Another series' download is refused before the client is asked:
    /// a selective add would set the first series' files to skip.
    #[tokio::test]
    async fn a_grab_refused_for_another_series_asks_the_client_for_nothing() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        grab_fixture(&db, 821, "First Show").await;
        grab_fixture(&db, 822, "First Show Part 2").await;
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(AddRecorder::default());
        install_grab_pool(&state, client.clone()).await;

        // The whole pack, for the first series (no part of its own).
        let _ = grab_shared_release(&state, 821, 9)
            .await
            .expect("first grab");
        assert_eq!(client.asked(), (1, 0));

        let refused = grab_shared_release(&state, 822, 9).await;

        assert_eq!(
            refused.err().map(|(status, _)| status),
            Some(axum::http::StatusCode::CONFLICT)
        );
        assert_eq!(client.asked(), (1, 0), "(plain adds, selective adds)");
    }

    /// The same release picked again for its own series joins that grab
    /// and narrows nothing.
    #[tokio::test]
    async fn a_second_grab_of_a_series_own_download_narrows_nothing() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        let series_id = grab_fixture(&db, 823, "First Show Part 2").await;
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(AddRecorder::default());
        install_grab_pool(&state, client.clone()).await;

        let _ = grab_shared_release(&state, 823, 1)
            .await
            .expect("first grab");
        assert_eq!(client.asked(), (0, 1), "a grab of its own is selective");

        let _ = grab_shared_release(&state, 823, 2)
            .await
            .expect("second grab");

        assert_eq!(client.asked(), (1, 1), "(plain adds, selective adds)");
        assert_eq!(grabbed_tag_episodes(&db, series_id).await, vec![1, 2]);
    }

    /// [`grab_shared_release`] from the batch list.
    async fn grab_shared_pack(
        state: &crate::AppState,
        anilist_id: i64,
    ) -> Result<axum::response::Json<serde_json::Value>, (axum::http::StatusCode, String)> {
        super::super::grab::grab_batch_result(
            axum::extract::State(state.clone()),
            axum::extract::Path(anilist_id),
            axum::extract::Json(serde_json::json!({
                "url": format!("magnet:?xt=urn:btih:{SHARED_HASH}"),
                "title": "[Group] Collection Pack (1080p)",
                "group": "Group",
                "resolution": "1080p",
                "info_hash": SHARED_HASH,
                "size_bytes": 1_400_000_000_i64,
            })),
        )
        .await
    }

    /// Past the seconds a torrent may take to show up in its client, and
    /// well short of the minute after which the import pass ends the grab.
    async fn age_grabs(db: &sqlx::SqlitePool) {
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-8 seconds')")
            .execute(db)
            .await
            .unwrap();
    }

    /// The state of every grab, oldest first.
    async fn grab_states(db: &sqlx::SqlitePool) -> Vec<String> {
        sqlx::query_scalar("SELECT state FROM grabbed_torrents ORDER BY id")
            .fetch_all(db)
            .await
            .unwrap()
    }

    /// The series' own pack, deleted in the client and picked again before
    /// any import pass has noticed: a new grab, narrowed like the first.
    #[tokio::test]
    async fn a_pack_deleted_in_the_client_is_narrowed_when_grabbed_again() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        for as_batch in [true, false] {
            let db = in_memory_pool().await;
            let series_id = grab_fixture(&db, 826, "First Show Part 2").await;
            let state = build_test_app_state(db.clone(), None);
            let client = Arc::new(AddRecorder::holding(&[]));
            install_grab_pool(&state, client.clone()).await;
            let grab = async || {
                if as_batch {
                    grab_shared_pack(&state, 826).await
                } else {
                    grab_shared_release(&state, 826, 1).await
                }
                .expect("grab")
                .0
            };

            grab().await;
            assert_eq!(client.asked(), (0, 1), "batch list: {as_batch}");
            age_grabs(&db).await;
            client.lose_everything();
            let again = grab().await;

            assert_eq!(
                client.asked(),
                (0, 2),
                "batch list: {as_batch} (plain adds, selective adds)"
            );
            assert_eq!(again["selective_files"], serde_json::json!([0]));
            assert_eq!(again["already_in"], serde_json::Value::Null);
            assert_eq!(grab_states(&db).await, ["removed", "pending"]);
            if !as_batch {
                assert_eq!(grabbed_tag_episodes(&db, series_id).await, [1]);
            }
        }
    }

    /// A grab is ended only on its own client's word that the torrent is
    /// gone: not when the list fails, not for a torrent still there with no
    /// label or another one, not for a grab sent to another client.
    #[tokio::test]
    async fn a_grab_that_may_still_be_downloading_is_joined_when_grabbed_again() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        for (case, holds, stamped) in [
            ("list fails", None, 1),
            (
                "not labeled Ryokan's",
                Some(vec![SHARED_HASH.to_string()]),
                1,
            ),
            ("another client", Some(Vec::new()), 2),
        ] {
            let db = in_memory_pool().await;
            grab_fixture(&db, 827, "First Show Part 2").await;
            let state = build_test_app_state(db.clone(), None);
            let client = Arc::new(AddRecorder::holding(&[]));
            install_grab_pool(&state, client.clone()).await;
            let _ = grab_shared_pack(&state, 827).await.expect("first grab");
            age_grabs(&db).await;
            sqlx::query("UPDATE grabbed_torrents SET download_client_id = ?")
                .bind(stamped)
                .execute(&db)
                .await
                .unwrap();
            *client.holds.lock().unwrap() = holds;

            let _ = grab_shared_pack(&state, 827).await.expect("second grab");

            assert_eq!(client.asked(), (1, 1), "{case}");
            assert_eq!(grab_states(&db).await, ["pending"], "{case}");
        }
    }

    /// The page reloaded and the pack picked again while its client is still
    /// being asked for it: the torrent is not there yet, and not lost.
    #[tokio::test]
    async fn a_grab_its_client_has_not_answered_yet_is_not_lost() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        grab_fixture(&db, 828, "First Show Part 2").await;
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(AddRecorder {
            add_takes: std::time::Duration::from_millis(500),
            ..AddRecorder::holding(&[])
        });
        install_grab_pool(&state, client.clone()).await;

        let first = tokio::spawn({
            let state = state.clone();
            async move { grab_shared_pack(&state, 828).await.map(|answer| answer.0) }
        });
        while client.asked() == (0, 0) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        age_grabs(&db).await;
        let again = grab_shared_pack(&state, 828).await.expect("second grab");

        assert_eq!(first.await.unwrap().expect("first grab")["ok"], true);
        assert_eq!(again.0["ok"], true);
        assert_eq!(client.asked(), (1, 1), "(plain adds, selective adds)");
        assert_eq!(grab_states(&db).await, ["pending"]);
    }

    /// The pack of another series, deleted in the client a moment ago and
    /// picked for a series that takes it whole: refused before the client is
    /// asked, or all of it would download under the other series' grab.
    #[tokio::test]
    async fn a_refused_grab_brings_no_deleted_pack_back() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        grab_fixture(&db, 829, "First Show").await;
        grab_fixture(&db, 830, "First Show Part 2").await;
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(AddRecorder::holding(&[]));
        install_grab_pool(&state, client.clone()).await;
        let _ = grab_shared_pack(&state, 830).await.expect("first grab");
        age_grabs(&db).await;
        client.lose_everything();

        for refused in [
            grab_shared_pack(&state, 829).await,
            grab_shared_release(&state, 829, 1).await,
        ] {
            assert_eq!(
                refused.err().map(|(status, _)| status),
                Some(axum::http::StatusCode::CONFLICT)
            );
        }
        assert_eq!(client.asked(), (0, 1), "(plain adds, selective adds)");
        assert_eq!(grab_states(&db).await, ["pending"]);
    }

    /// A grab that narrows a pack sends the `.torrent` link the page
    /// passes beside the magnet: the file carries the file list, which a
    /// magnet waits on peers for (Transmission never fetches it for a
    /// paused one). A grab that adds the whole release keeps the magnet.
    #[tokio::test]
    async fn a_narrowing_grab_sends_the_torrent_link_and_a_plain_one_the_magnet() {
        use crate::test_support::{build_test_app_state, in_memory_pool};

        let db = in_memory_pool().await;
        grab_fixture(&db, 824, "Second Show Part 2").await;
        grab_fixture(&db, 825, "Plain Show").await;
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(AddRecorder::default());
        install_grab_pool(&state, client.clone()).await;

        let grab = |anilist_id: i64, hash: &'static str| {
            let state = state.clone();
            async move {
                super::super::grab::grab_interactive_result(
                    axum::extract::State(state),
                    axum::extract::Path((anilist_id, 1)),
                    axum::extract::Json(serde_json::json!({
                        "url": format!("magnet:?xt=urn:btih:{hash}"),
                        "torrent": "https://nyaa.example/download/1.torrent",
                        "title": "[Group] Collection Pack (1080p)",
                        "group": "Group",
                        "resolution": "1080p",
                        "info_hash": hash,
                        "size_bytes": 1_400_000_000_i64,
                    })),
                )
                .await
                .expect("grab")
            }
        };
        let _ = grab(824, "1123456789abcdef0123456789abcdef01234567").await;
        let _ = grab(825, "2123456789abcdef0123456789abcdef01234567").await;

        assert_eq!(client.asked(), (1, 1), "(plain adds, selective adds)");
        assert_eq!(
            *client.urls.lock().unwrap(),
            vec![
                "https://nyaa.example/download/1.torrent".to_string(),
                "magnet:?xt=urn:btih:2123456789abcdef0123456789abcdef01234567".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn interactive_batch_rows_mark_unnumbered_packs_and_force_the_picker() {
        // A batch whose title names no episodes (`[Grp] Show [BD]`)
        // carries `data-unnumbered`, which opens the file picker. A
        // titled batch doesn't.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let request_id: i64 = 702;
        let mut titled = empty_search_result(
            "[Group] Show - 01-12 Batch (1080p)",
            "abcdef0123456789abcdef0123456789abcdef01",
        );
        titled.is_batch = true;
        let mut unnumbered = empty_search_result(
            "[Grp] Show [BD][h264-720p AC3]",
            "fedcba9876543210fedcba9876543210fedcba98",
        );
        unnumbered.is_batch = true;
        interactive_search_cache::insert(
            &state.interactive_search_cache,
            interactive_search_cache::Key::Batch(request_id),
            vec![titled, unnumbered],
        );
        for query in [
            InteractiveOrigin::default(),
            InteractiveOrigin {
                from: Some("wanted".into()),
            },
        ] {
            let resp = interactive_search_batches(
                State(state.clone()),
                axum_htmx::HxRequest(true),
                axum::extract::Query(query),
                Path(request_id),
            )
            .await
            .expect("cache-hit path must succeed");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("read body");
            let html = String::from_utf8(bytes.to_vec()).expect("utf-8");
            assert_eq!(
                html.matches("no episode numbers</span>").count(),
                1,
                "{html}"
            );
            assert_eq!(html.matches("data-unnumbered=\"1\"").count(), 1, "{html}");
            let row = html
                .split("<tr>")
                .find(|r| r.contains("[Grp] Show"))
                .expect("the pack's row");
            assert!(row.contains("data-unnumbered=\"1\""), "{row}");
        }
    }

    /// The same pack in one episode's list, so its Grab doesn't send it
    /// as that episode's release.
    #[tokio::test]
    async fn an_episodes_rows_mark_unnumbered_packs_too() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let mut pack = empty_search_result(
            "[Grp] Show [BD][h264-720p AC3]",
            "fedcba9876543210fedcba9876543210fedcba98",
        );
        pack.is_batch = true;
        let single = empty_search_result(
            "[Group] Show - 01 (1080p)",
            "abcdef0123456789abcdef0123456789abcdef01",
        );
        interactive_search_cache::insert(
            &state.interactive_search_cache,
            interactive_search_cache::Key::Episode(703, 1),
            vec![pack, single],
        );
        for from in [None, Some("wanted".to_string())] {
            let resp = interactive_search_episode(
                State(state.clone()),
                axum_htmx::HxRequest(true),
                axum::extract::Query(InteractiveOrigin { from }),
                Path((703, 1)),
            )
            .await
            .expect("cache-hit path must succeed");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("read body");
            let html = String::from_utf8(bytes.to_vec()).expect("utf-8");
            let marked: Vec<bool> = html
                .split("<tr>")
                .filter(|row| row.contains("btn-grab"))
                .map(|row| row.contains("data-unnumbered=\"1\""))
                .collect();
            assert_eq!(marked, [true, false], "{html}");
        }
    }

    #[tokio::test]
    async fn interactive_search_batches_returns_cached_results_when_present() {
        // The batch key is `(request_id, None)`, apart from any episode.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);

        let request_id: i64 = 701;
        let cache_key = interactive_search_cache::Key::Batch(request_id);
        let seeded = vec![
            empty_search_result(
                "[Group] Show - 01-12 Batch (1080p)",
                "abcdef0123456789abcdef0123456789abcdef01",
            ),
            empty_search_result(
                "[Group] Show - 01-24 Complete BD",
                "fedcba9876543210fedcba9876543210fedcba98",
            ),
        ];
        interactive_search_cache::insert(
            &state.interactive_search_cache,
            cache_key,
            seeded.clone(),
        );

        let resp = interactive_search_batches(
            State(state),
            axum_htmx::HxRequest(false),
            axum::extract::Query(Default::default()),
            Path(request_id),
        )
        .await
        .expect("cache-hit path must succeed");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("read body");
        let results: Vec<SearchResult> =
            serde_json::from_slice(&bytes).expect("body parses as Vec<SearchResult>");
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|r| r.title.contains("01-12")));
        assert!(results.iter().any(|r| r.title.contains("01-24")));
    }

    // ─── a search source that fails while an interactive search runs ─
    //
    // Nyaa is off here; the sources are wiremock torznab indexers. The
    // Nyaa half is in `tests/auto_search_e2e.rs`.

    use super::super::interactive::{EpisodeSetQuery, interactive_search_episodes};
    use crate::services::indexers::Indexer;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const EMPTY_FEED: &str = r#"<?xml version="1.0"?><rss><channel/></rss>"#;

    /// A torznab indexer pointed at `server`. Each test uses its own ids:
    /// the failure record is keyed by id and shared across the process.
    fn torznab_indexer(id: i64, name: &str, server: &MockServer) -> Arc<dyn Indexer> {
        let row = crate::models::indexers::Indexer {
            id,
            name: name.to_string(),
            kind: crate::models::indexers::KIND_TORZNAB.to_string(),
            url: format!("{}/api", server.uri()),
            api_key: "k".to_string(),
            priority: 25,
            enabled: true,
            is_private_tracker: false,
            seed_ratio: None,
            seed_time_minutes: None,
            min_seeders: 0,
            request_timeout_secs: Some(5),
            download_client_id: None,
            rss_enabled: false,
            rss_last_polled_at: None,
            rss_last_poll_error: String::new(),
            rss_last_item_count: 0,
            categories: String::new(),
            caps_json: String::new(),
            caps_refreshed_at: None,
            created_at: 0,
            updated_at: 0,
        };
        crate::services::indexers::torznab::TorznabIndexer::from_row_arc(&row)
            .expect("indexer builds")
    }

    async fn answer(server: &MockServer, response: ResponseTemplate) {
        server.reset().await;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// A library series with cached metadata, Nyaa off, and `indexers` as
    /// the only sources. Returns the state and the series' id.
    async fn state_with_indexers_only(
        anilist_id: i64,
        title: &str,
        indexers: Vec<Arc<dyn Indexer>>,
    ) -> (crate::AppState, i64) {
        let db = in_memory_pool().await;
        let series_id = seed_series(&db, anilist_id, title).await;
        crate::models::metadata_cache::upsert(
            &db,
            series_id,
            anilist_id,
            None,
            &empty_anime_detail(anilist_id, title),
        )
        .await
        .unwrap();
        crate::models::config::save_config(
            &db,
            &crate::models::config::Config {
                nyaa_enabled: false,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db, None);
        *state.indexers.write().await = Arc::new(indexers);
        (state, series_id)
    }

    async fn body_text(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        String::from_utf8(bytes.to_vec()).expect("utf-8 body")
    }

    /// The per-episode search as the modal sends it.
    async fn episode_search_html(state: &crate::AppState, series_id: i64, episode: i32) -> String {
        let response = interactive_search_episode(
            State(state.clone()),
            axum_htmx::HxRequest(true),
            Query(InteractiveOrigin::default()),
            Path((series_id, episode)),
        )
        .await
        .expect("the modal gets a page fragment");
        assert_eq!(response.status(), StatusCode::OK);
        body_text(response).await
    }

    fn cached(state: &crate::AppState, key: interactive_search_cache::Key) -> bool {
        interactive_search_cache::get(&state.interactive_search_cache, key).is_some()
    }

    #[tokio::test]
    async fn an_indexer_outage_with_nyaa_off_is_reported_and_not_cached() {
        // Nyaa off and the one indexer down: the search names the
        // failure and doesn't cache the empty list.
        let server = MockServer::start().await;
        answer(&server, ResponseTemplate::new(503)).await;
        let (state, series_id) = state_with_indexers_only(
            91_101,
            "Outage Show",
            vec![torznab_indexer(91_001, "Tosho", &server)],
        )
        .await;

        // One episode.
        let html = episode_search_html(&state, series_id, 1).await;
        assert!(html.contains("Tosho could not be searched."), "{html}");
        assert!(html.contains("Indexer returned HTTP 503"), "{html}");
        assert!(html.contains("This is not an empty result"), "{html}");
        assert!(!html.contains("No results found"), "{html}");
        assert!(!cached(
            &state,
            interactive_search_cache::Key::Episode(series_id, 1)
        ));

        // An API caller gets the upstream error, led by the indexer.
        let (status, body) = interactive_search_episode(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Query(InteractiveOrigin::default()),
            Path((series_id, 1)),
        )
        .await
        .expect_err("an API caller gets an error status");
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(
            body.starts_with("Tosho: Indexer returned HTTP 503"),
            "{body}"
        );

        // The batch list.
        let response = interactive_search_batches(
            State(state.clone()),
            axum_htmx::HxRequest(true),
            Query(InteractiveOrigin::default()),
            Path(series_id),
        )
        .await
        .expect("the modal gets a page fragment");
        let html = body_text(response).await;
        assert!(html.contains("Tosho could not be searched."), "{html}");
        assert!(!html.contains("No batch releases found"), "{html}");
        assert!(!cached(
            &state,
            interactive_search_cache::Key::Batch(series_id)
        ));

        // The Wanted page's episode set.
        let response = interactive_search_episodes(
            State(state.clone()),
            axum_htmx::HxRequest(true),
            Query(EpisodeSetQuery {
                episodes: "1,2".to_string(),
                from: Some("wanted".to_string()),
            }),
            Path(series_id),
        )
        .await
        .expect("the modal gets a page fragment");
        let html = body_text(response).await;
        assert!(html.contains("Tosho could not be searched."), "{html}");
        assert!(!html.contains("No single-episode releases found"), "{html}");
        assert!(!cached(
            &state,
            interactive_search_cache::Key::EpisodeSet(series_id, vec![1, 2])
        ));

        // The indexer is back: asked again, listed, and cached.
        answer(
            &server,
            ResponseTemplate::new(200).set_body_string(
                r#"<?xml version="1.0"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed">
<channel>
<item>
  <title>[Group] Outage Show - 01 (1080p) [WEB]</title>
  <guid>g-outage-01</guid>
  <enclosure url="http://server/dl/outage-01" length="1000000000" type="application/x-bittorrent"/>
  <torznab:attr name="seeders" value="12"/>
  <torznab:attr name="leechers" value="0"/>
  <torznab:attr name="infohash" value="0123456789ABCDEF0123456789ABCDEF01234567"/>
</item>
</channel>
</rss>"#,
            ),
        )
        .await;
        let html = episode_search_html(&state, series_id, 1).await;
        assert!(
            html.contains("[Group] Outage Show - 01 (1080p) [WEB]"),
            "{html}"
        );
        assert!(!html.contains("could not be searched"), "{html}");
        assert!(cached(
            &state,
            interactive_search_cache::Key::Episode(series_id, 1)
        ));
    }

    #[tokio::test]
    async fn one_indexer_down_beside_one_that_found_nothing_is_reported_and_not_cached() {
        // The empty list is the healthy indexer's answer only: the modal
        // names the failed one, and the list is not cached.
        let down = MockServer::start().await;
        answer(&down, ResponseTemplate::new(503)).await;
        let quiet = MockServer::start().await;
        answer(
            &quiet,
            ResponseTemplate::new(200).set_body_string(EMPTY_FEED),
        )
        .await;
        let (state, series_id) = state_with_indexers_only(
            91_102,
            "Half Outage Show",
            vec![
                torznab_indexer(91_002, "Down Tracker", &down),
                torznab_indexer(91_003, "Quiet Tracker", &quiet),
            ],
        )
        .await;

        let html = episode_search_html(&state, series_id, 1).await;
        assert!(
            html.contains("Down Tracker could not be searched."),
            "{html}"
        );
        assert!(html.contains("Indexer returned HTTP 503"), "{html}");
        assert!(html.contains("Nothing was found elsewhere."), "{html}");
        assert!(!html.contains("Quiet Tracker"), "{html}");
        assert!(!html.contains("This is not an empty result"), "{html}");
        assert!(!html.contains("No results found"), "{html}");
        assert!(!cached(
            &state,
            interactive_search_cache::Key::Episode(series_id, 1)
        ));

        let (status, body) = interactive_search_episode(
            State(state.clone()),
            axum_htmx::HxRequest(false),
            Query(InteractiveOrigin::default()),
            Path((series_id, 1)),
        )
        .await
        .expect_err("an API caller gets an error status");
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(
            body.starts_with("Down Tracker: Indexer returned HTTP 503"),
            "{body}"
        );
        assert!(!body.contains("Quiet Tracker"), "{body}");
    }

    #[tokio::test]
    async fn an_empty_answer_from_every_indexer_is_still_no_results_and_is_cached() {
        // The other side of the two tests above: every source answered
        // and none had a release, which is the plain empty state.
        let quiet = MockServer::start().await;
        answer(
            &quiet,
            ResponseTemplate::new(200).set_body_string(EMPTY_FEED),
        )
        .await;
        let (state, series_id) = state_with_indexers_only(
            91_103,
            "Unreleased Show",
            vec![torznab_indexer(91_004, "Quiet Tracker", &quiet)],
        )
        .await;

        let html = episode_search_html(&state, series_id, 1).await;
        assert!(html.contains("No results found."), "{html}");
        assert!(!html.contains("could not be searched"), "{html}");
        assert!(cached(
            &state,
            interactive_search_cache::Key::Episode(series_id, 1)
        ));

        let response = interactive_search_batches(
            State(state.clone()),
            axum_htmx::HxRequest(true),
            Query(InteractiveOrigin::default()),
            Path(series_id),
        )
        .await
        .expect("the modal gets a page fragment");
        let html = body_text(response).await;
        assert!(html.contains("No batch releases found."), "{html}");
        assert!(cached(
            &state,
            interactive_search_cache::Key::Batch(series_id)
        ));
    }

    #[tokio::test]
    async fn several_failed_sources_are_each_named() {
        let failed = super::super::interactive::test_helpers::sources_failed_response;

        // Different errors: each is led by its source.
        let both = [
            ("Nyaa", "Nyaa request failed: HTTP 503 Service Unavailable"),
            ("Tosho", "indexer request failed: error sending request"),
        ];
        let html = body_text(failed(&both, false, true).expect("a page fragment")).await;
        assert!(
            html.contains("Nyaa and Tosho could not be searched."),
            "{html}"
        );
        assert!(
            html.contains(
                "Nyaa request failed: HTTP 503 Service Unavailable. \
                 Tosho: indexer request failed: error sending request. \
                 This is not an empty result"
            ),
            "{html}"
        );
        // Nyaa's error names Nyaa itself, so it is not led by the name
        // a second time.
        assert!(!html.contains("Nyaa: Nyaa"), "{html}");

        // An indexer's body excerpt and 429 wait are not shown.
        let noisy = [
            (
                "Tosho",
                "Indexer rate-limited (429); retry_after=Some(30)s; body: <html>slow down</html>",
            ),
            (
                "AniDex",
                "Indexer returned HTTP 503 Service Unavailable: <html><body>nginx</body></html>",
            ),
        ];
        let html = body_text(failed(&noisy, false, true).expect("a page fragment")).await;
        assert!(
            html.contains(
                "Tosho: Indexer rate-limited (429). \
                 AniDex: Indexer returned HTTP 503 Service Unavailable. \
                 This is not an empty result"
            ),
            "{html}"
        );
        for leaked in ["retry_after", "slow down", "nginx", "body:"] {
            assert!(!html.contains(leaked), "{leaked} in {html}");
        }
        let (status, body) = failed(&both, false, false).unwrap_err();
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            body,
            "Nyaa request failed: HTTP 503 Service Unavailable; \
             Tosho: indexer request failed: error sending request"
        );

        // One error shared by every source is given once. Past three
        // names the rest are counted, and a trailing colon is dropped.
        let alike = [
            ("A", "Indexer returned HTTP 502 Bad Gateway: "),
            ("B", "Indexer returned HTTP 502 Bad Gateway: "),
            ("C", "Indexer returned HTTP 502 Bad Gateway: "),
            ("D", "Indexer returned HTTP 502 Bad Gateway: "),
        ];
        let html = body_text(failed(&alike, true, true).expect("a page fragment")).await;
        assert!(
            html.contains("A, B, and 2 other sources could not be searched."),
            "{html}"
        );
        assert!(
            html.contains(
                "Indexer returned HTTP 502 Bad Gateway. Nothing was found elsewhere. \
                 Close this and search again in a moment."
            ),
            "{html}"
        );
        assert_eq!(html.matches("502 Bad Gateway").count(), 1, "{html}");

        let three = [("A", "x"), ("B", "x"), ("C", "x")];
        let html = body_text(failed(&three, false, true).expect("a page fragment")).await;
        assert!(
            html.contains("A, B, and C could not be searched."),
            "{html}"
        );
    }
}
