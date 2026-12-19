use sqlx::SqlitePool;

use super::super::reconcile::maybe_hydrate_cumulative_offset;

use crate::models::{episode_tags, grabbed_torrents, series};
use crate::services::anilist;
use crate::services::auto_expand::{AutoExpandGrabContext, expand_from_files};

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

/// End-to-end exercise of the Phase 2 auto-expand route writer.
/// Mirrors the real JoJo S1-S3 megapack case: the parent entry
/// ("JoJo's Bizarre Adventure") owns the Phantom Blood / Battle
/// Tendency files and a sibling relation ("Stardust Crusaders")
/// owns the S3 files. After the pure inner fn runs, we expect two
/// route rows to land in `grabbed_torrent_series` — one per series
/// — with the unclaimed (parent) files routing to the franchise
/// root.
///
/// The fn is split into outer (qBit metadata wait) + inner
/// (`_with_files`) precisely so this test can feed synthetic
/// filenames without spinning up qBittorrent.
#[tokio::test]
async fn auto_expand_routes_sibling_and_parent_files() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    // Seed the parent series row. The real grab path calls
    // series::upsert first, so this matches production flow.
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

    // Record a grab row so there's a grab_id for the routes to
    // attach to. `record_grab` returns Ok(Some(id)) on fresh insert.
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

    // Construct a parent AnimeDetail with one sibling relation.
    // The sibling title must carry an extractable trailing
    // subtitle ("Stardust Crusaders") for detect_sibling_entries
    // to find a needle to match.
    let mut parent_detail = empty_anime_detail(801, "JoJo's Bizarre Adventure");
    parent_detail.relations.push(related_entry(
        802,
        "JoJo's Bizarre Adventure: Stardust Crusaders",
        Some(24),
    ));

    // Two sibling files (match the Stardust Crusaders needle) and
    // two parent files (bare franchise title, no sibling subtitle).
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

    // The sibling route: claims file indices 0 and 1, its series_id
    // differs from the parent, and the matched subtitle is the one
    // trailing_subtitle_of extracted from the relation title.
    let sibling_route = routes
        .iter()
        .find(|r| r.series_id != parent_id)
        .expect("sibling route present");
    assert_eq!(sibling_route.file_indices, vec![0, 1]);
    assert_eq!(sibling_route.matched_subtitle, "Stardust Crusaders");
    // Arc-local numbering (files E01, E02) → min_ep=1 ≤
    // parent_cap=26 → offset=0, and stored episode_numbers
    // equal the raw parsed values.
    assert_eq!(sibling_route.episode_offset, 0);
    assert_eq!(sibling_route.episode_numbers, vec![1, 2]);

    // The parent route: claims the unclaimed media files (2 and 3)
    // and reuses the caller-supplied episode numbers verbatim.
    let parent_route = routes
        .iter()
        .find(|r| r.series_id == parent_id)
        .expect("parent route present");
    assert_eq!(parent_route.file_indices, vec![2, 3]);
    assert_eq!(parent_route.episode_numbers, vec![1, 2]);
    // Parent routes always carry offset 0.
    assert_eq!(parent_route.episode_offset, 0);
}

/// Smol Monogatari-style batch: absolute episode numbering runs
/// across parent + sibling (E13 = last parent ep, E14 = first
/// sibling ep). The fallback path detects Owarimonogatari Second
/// Season via title-prefix matching AND the per-sibling offset
/// pass sets offset=13 so the route row's episode_numbers store
/// the effective (arc-local) 1..=7 instead of the raw 14..=20.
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
        "[smol] Monogatari - S07 [BD 1080p HEVC Opus]",
        parent_id,
        &[],
        true,
    )
    .await
    .expect("record_grab")
    .expect("grab inserted");

    // Parent AnimeDetail with a continuation relation. Use the
    // real title "Owarimonogatari Second Season" — no delimiter,
    // no 2-token trailing subtitle — so the subtitle path cannot
    // match and the fallback path's title-prefix rule must fire.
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
            "[smol] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p).mkv",
            n
        ));
    }
    for n in 14..=20 {
        filenames.push(format!(
            "[smol] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p).mkv",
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
        "[smol] Monogatari - S07 [BD 1080p HEVC Opus]",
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
    // Files 13..=19 (0-based indices) correspond to S07E14..E20.
    assert_eq!(sibling_route.file_indices, vec![13, 14, 15, 16, 17, 18, 19]);
    // The matched subtitle records the detection method for
    // operator inspection.
    assert!(
        sibling_route
            .matched_subtitle
            .starts_with("episode-range fallback")
    );
    // Absolute numbering → offset = parent_cap = 13.
    assert_eq!(sibling_route.episode_offset, 13);
    // Stored episode_numbers are effective (post-offset) values,
    // so a later `find_imported_for_episode(sibling, 1)` upgrade
    // query hits this route row correctly.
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

    // Regression guard: auto-expand must also write per-episode
    // `episode_quality_tags` + `episode_grab_history` rows for the
    // newly-upserted sibling. Without these the sibling's series
    // page renders UNKNOWN with no progress bar until post-
    // processing backfills them (which, if the user has PP
    // disabled, never happens). Uses the effective (post-offset)
    // local episode numbers the route already stores.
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

/// When the file list has no sibling matches, the inner fn is a
/// no-op: no sibling series get upserted and no route rows get
/// written. This exercises the early-return after
/// `detect_sibling_entries_in_pack` returns an empty vec — the
/// production path relies on that branch to avoid polluting the
/// library with ghost rows for regular single-series grabs.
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

    // No relations on the parent detail → no sibling candidates
    // even though the file list is full of media files.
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

/// #26 — Grab-time hydration gate must NOT fire when a series'
/// only PREQUEL is a movie (format = "MOVIE"). JJK S1's only
/// AL prequel is the JJK 0 movie; since absolute-numbered TV
/// releases don't count movies, the existing cumulative = 0 is
/// correct and we must not trigger an AL refresh on every
/// auto-search.
///
/// Verifies the gate returns the series unchanged (cumulative
/// still 0) WITHOUT attempting network I/O — if the gate were
/// wrong, refresh_series_metadata would be called and the test
/// would hit AL (and fail with a flaky network error).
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

/// #26 — Gate must short-circuit when cumulative is already
/// non-zero: a series that's been hydrated before (e.g. by the
/// periodic metadata_refresh sweep) should not re-hydrate on
/// every auto-search.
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

/// #206 — A curated anime-relations rule sets the offset without any
/// AniList walk, and it fires even when the detail lists no TV prequel
/// (Kai 2014's only prequel is a SPECIAL; that gap is what the rules
/// are for). The rule's source entry is already cached here, so the
/// hydration touches no network.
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

/// Issue #45: full-scale JoJo Part 3 case. 48-episode BD megapack
/// with absolute continuous numbering (no per-cour arc markers in
/// the filenames) and Egypt-hen as a sibling of Stardust Crusaders
/// on AniList. Egypt-hen's trailing "subtitle" is a single token
/// ("Egypt-hen") so the subtitle path can't match — the
/// episode-range fallback picks it up via title-prefix matching.
///
/// Verifies that:
///   1. detection fires once (Egypt-hen sibling).
///   2. the sibling route carries files 24..=47 (0-based) = E25..E48.
///   3. episode_offset = 24 (parent_cap) so those map to local 1..=24.
///   4. the sibling gets 24 quality-tag + grab-history rows (not 0).
///   5. the parent route carries files 0..=23 = E01..=E24, offset 0.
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

    // Parent AnimeDetail with Egypt-hen as a sibling relation. Use
    // the real AL title form "... Stardust Crusaders - Egypt-hen";
    // the trailing single-token subtitle can't be extracted, so
    // detection falls through to the episode-range + title-prefix
    // path.
    let mut parent_detail =
        empty_anime_detail(20899, "JoJo's Bizarre Adventure: Stardust Crusaders");
    parent_detail.episodes = Some(24);
    parent_detail.relations.push(related_entry(
        22663,
        "JoJo's Bizarre Adventure: Stardust Crusaders - Egypt-hen",
        Some(24),
    ));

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
    let added = expand_from_files(
        &db,
        &filenames,
        &parent_detail,
        parent_id,
        &(1..=48).collect::<Vec<_>>(),
        grab_id,
        "[Group] JoJo P3 BD 48ep",
        &grab_ctx,
    )
    .await;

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

/// Issue #45: Owarimonogatari BD with an AL/BD episode-count
/// disagreement. AL reports S1 = 12 eps (the aired ep 1 was a
/// 48-min merged episode) but the [smol] BD splits that back into
/// two ~24-min files, so the pack has 13 Owari S1 files + 7 Owari
/// S2 files.
///
/// This is the case the user flagged as "frustrating" in issue #45.
/// Verifies that:
///   1. the sibling side is unaffected by the mismatch — Owari S2
///      gets 7 files mapped to local 1..=7 via offset 13.
///   2. the parent side gets all 13 files (including the "extra"
///      ep 13 that AL doesn't know about), routed with offset 0.
///
/// The complementary UI fix lives in `pages::build_episodes` — see
/// `build_episodes_surfaces_on_disk_files_beyond_anilist_episode_count`.
#[tokio::test]
async fn auto_expand_owari_bd_split_with_anilist_count_mismatch() {
    let db = SqlitePool::connect("sqlite::memory:")
        .await
        .expect("in-memory sqlite");
    crate::models::migrate(&db).await.expect("migrate");

    // Parent: Owarimonogatari. Use AL's reported count (12), NOT
    // the BD's file count (13). This is the whole point of the test.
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
        "[smol] Monogatari - S07 [BD 1080p HEVC Opus]",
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
    // The parent's file 12 (E13) exists despite AL saying S1 has
    // only 12 episodes — this is the mismatch we're testing.
    let mut filenames: Vec<String> = Vec::new();
    for n in 1..=13 {
        filenames.push(format!(
            "[smol] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p).mkv",
            n
        ));
    }
    for n in 14..=20 {
        filenames.push(format!(
            "[smol] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p).mkv",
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
        "[smol] Monogatari - S07 [BD 1080p HEVC Opus]",
        &grab_ctx,
    )
    .await;

    assert_eq!(added, 1, "one new sibling (Owari S2) expected");

    let routes = grabbed_torrents::get_series_routes(&db, grab_id)
        .await
        .expect("get_series_routes");
    assert_eq!(routes.len(), 2, "sibling + parent route expected");

    // Sibling route: 7 files (S07E14..E20) mapped to local 1..=7.
    // `min_ep = 14`, parent_cap = 12 → offset = min_ep - 1 = 13.
    // Local = raw - offset: 14→1, 15→2, ..., 20→7.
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

    // Parent route: all 13 files including the "extra" E13 that
    // AL doesn't know about. Offset stays 0 — parent files use
    // their own local numbering.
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

// ── Pure-helper coverage ─────────────────────────────────────────────
//
// Tests below cover the small pure helpers in `auto_search.rs` that
// don't need a DB or a download client. The async/DB-backed
// auto-expand tests above remain the load-bearing checks; these pin
// the small functions that feed them.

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
        // Defensive — neither title is populated. The progress toast
        // gets an empty body but the call doesn't panic.
        let mut detail = empty_anime_detail(1, "Show");
        detail.title_english = String::new();
        detail.title_romaji = String::new();
        assert_eq!(display_title_for_progress(&detail), "");
    }
}

// ── series_still_in_library (issue #102) ──────────────────────────────
//
// The cascade-stop guard at the top of run_auto_search_targets_with_
// upgrades' per-target loop. Tests pin the three states the guard
// distinguishes: no-series-bound, present, and removed. Without the
// guard, removing a series mid-loop kept queueing per-episode grabs.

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
        // The search-before-add flow doesn't bind a series_id; the
        // guard must let it through unchanged. Otherwise every
        // anonymous "preview search" call would terminate after the
        // first target.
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
        // The load-bearing case: user removes the series mid-loop.
        // The next iteration's guard call must return false so the
        // outer loop stops queueing per-episode grabs.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        let id = seed_series(&db, 12345, "Removed Show").await;
        series::remove(&db, id).await.expect("remove");
        assert!(!series_still_in_library(&db, Some(id)).await);
    }

    #[tokio::test]
    async fn nonexistent_series_id_returns_false() {
        // Defensive: if the caller passes a bogus id (race between
        // `series_id_for_grab` resolution and the loop entry), the
        // guard should treat it as "not in library" rather than
        // erroring out.
        let db = SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::models::migrate(&db).await.unwrap();
        assert!(!series_still_in_library(&db, Some(999_999)).await);
    }
}

// ─── Handler-level coverage for the four endpoints in mod.rs +
//     interactive.rs that don't need a full Nyaa wiremock harness:
//     the `api_series_detail` cache hit, the `anilist_search`
//     400-on-invalid-source branch, and the cache-hit short circuit
//     in both `interactive_search_*` endpoints. The Nyaa-backed
//     non-cached paths in interactive_* are covered indirectly by
//     `tests/auto_search_e2e.rs` (which tests `find_all_for_target`
//     directly with the same RYOKAN_NYAA_API_BASE seam); the handler
//     surface above that is just resolver + cache wiring.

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
        // Cache hit short-circuits resolve_series_context inline at
        // line 263 of reconcile.rs without hitting AniList. Pin the
        // happy path: `(_, _, detail)` unpacks to the cached
        // AnimeDetail and the JSON body round-trips.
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
        // Dogfood a2 #1. The Add Series modal swaps the response into
        // its results area; a plain-text 500 is never swapped, so a
        // failed search left the area blank, like one still running.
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
        // `?source=` accepts only "al", "mal", or omitted. A typo
        // (`?source=anilist`) should be a hard 400 — silently
        // falling through to the config default would mask the bug
        // and the toggle in the Add Series modal would look broken.
        // The 400 fires BEFORE any AniList HTTP call so this test
        // doesn't need network or wiremock.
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
                    "[Leopard-Raws] Fruits Basket (2019) - 05",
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

    /// #330 — A release the series' group filter refuses keeps its row
    /// and says so: "blocked group" for the Blocked list, "outside group
    /// filter" for a group the allowed list leaves out, with the reason
    /// in the tooltip.
    #[test]
    fn interactive_partial_marks_releases_the_group_filter_refuses() {
        use askama::Template;

        let row = |title: &str, group: &str| SearchResult {
            group: group.into(),
            ..empty_search_result(title, "")
        };
        let cfg = crate::models::config::Config {
            blocked_groups: "EMBER".into(),
            ..Default::default()
        };
        let filter = crate::services::group_filter::GroupFilter::new(&cfg, "Judas");
        let html = super::super::interactive::test_helpers::build_filtered_partial_for_test(
            vec![
                row("[Judas] Show - 01", "Judas"),
                row("[SubsPlease] Show - 01", "SubsPlease"),
                row("[EMBER] Show - 01", "EMBER"),
            ],
            &filter,
        )
        .render()
        .expect("partial renders");
        assert_eq!(html.matches("tag-group-filter").count(), 2, "{html}");
        assert_eq!(html.matches(">outside group filter<").count(), 1, "{html}");
        assert_eq!(html.matches(">blocked group<").count(), 1, "{html}");
        assert!(
            html.contains("title=\"Group not in the group filter: SubsPlease."),
            "{html}"
        );
        assert!(html.contains("title=\"Blocked group: EMBER."), "{html}");
    }

    // ─── Interactive-search partial render (issue #166) ─────────

    /// HTMX path on `interactive_search_episode` returns a rendered
    /// partial; this test exercises the build+render directly so it
    /// doesn't need Nyaa or AL upstreams. Mirrors the AL-search test
    /// shape: assert each load-bearing field reaches the rendered
    /// HTML, then round-trip the `data-result` JSON to confirm the
    /// per-row Grab button can read its full SearchResult payload.
    #[test]
    fn interactive_search_partial_renders_table_and_data_result() {
        use crate::services::nyaa::SearchResult;
        use crate::services::scoring::ScoreComponent;
        use askama::Template;

        let mut hit = SearchResult {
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
        // Force a low-score row to confirm the score-class threshold.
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

        // High-score row class + the score badge value visible.
        assert!(
            html.contains("score-high"),
            "score>=80 must render the high band\n{html}"
        );
        // Low-score row class.
        assert!(
            html.contains("score-low"),
            "score<40 must render the low band\n{html}"
        );
        // Per-row Grab button uses the per-episode handler with the
        // episode number from grab_episode_number.
        assert!(
            html.contains("grabInteractiveResult(3, this)"),
            "per-episode flow must wire the Grab button to the episode handler\n{html}"
        );
        // Trusted tag rendered for the trusted hit.
        assert!(
            html.contains("trusted"),
            "is_trusted=true must surface the trusted tag\n{html}"
        );
        // Empty `indexer_name` falls back to "Nyaa" so the column never
        // renders blank.
        assert!(
            html.contains(">Nyaa<"),
            "empty indexer_name must fall back to Nyaa\n{html}"
        );

        // The Grab button's `data-result` carries the full SearchResult
        // JSON. Round-trip parse it to confirm `grabInteractiveResult`
        // can reconstruct the metadata it needs (url, title, group,
        // info_hash, indexer_id) without the prior `_isearchResults`
        // module-scope array.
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

    /// Batch flow: same partial, `grab_episode_number = None` →
    /// Grab button calls the batch handler instead. Empty result
    /// list renders the batch-specific copy.
    #[tokio::test]
    async fn an_empty_search_during_a_nyaa_failure_says_so() {
        // Nothing found while Nyaa was failing: the modal is told
        // so in the table's place (a 200, so htmx swaps it), an API
        // caller gets the upstream error.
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

    // ─── HTMX partial render (issue #166) ────────────────────────

    /// The HxRequest branch in `anilist_search` calls
    /// `build_search_results_partial` with the AL hits and renders the
    /// `partials/library/anilist_search_results.html` template. This
    /// test exercises the build+render directly so it doesn't need an
    /// AL upstream — the upstream call is what `anilist_search` does
    /// before this code path runs, and its behavior is independent.
    ///
    /// Asserts every load-bearing field reaches the rendered HTML:
    ///   - title chosen by language (english here),
    ///   - external href shape (AL vs MAL → different host + id),
    ///   - format / episode / status badges,
    ///   - the `data-entry` JSON parses back to the same `id`, which
    ///     is what `addSeries(id, this)` in `static/js/index.js` reads.
    /// A result that is already in the library links to its page; it
    /// has no Add button. Adding it again went through the monitor
    /// picker, whose preselected "All episodes" pinned the series'
    /// monitoring over whatever it had been set to.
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
        // The poster is the one control: it adds a result that is not
        // in the library, and is a link for one that is. No card has a
        // button under it.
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

    /// #292: AniList splits some MAL entries in two, so a MAL id names
    /// two series. One part in the library must not mark the other as
    /// "In library" (it linked to the first part's page and could not
    /// be added). A MAL-sourced result has only its MAL id, and still
    /// finds the row that holds it.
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

        // AL card: external link to anilist.co with the AL id, and the
        // series page's tag boxes for format (underscore as a space),
        // episode count and year, in that order. The airing status is
        // in the strip under the poster.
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

        // MAL card: external link uses myanimelist.net + id_mal. What
        // the provider does not know (no year, no format, no episode
        // count) gets no box, not one reading "?" or "TBA", and the
        // status falls back to the raw enum.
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

        // The AL card's `data-entry` attribute must round-trip the JSON
        // `addSeries` reads. Askama auto-escapes `"` to `&quot;`, so
        // strip-then-parse to confirm the embedded payload is intact.
        let needle = r#"data-entry=""#;
        let start = html.find(needle).expect("data-entry attr present") + needle.len();
        let end = start
            + html[start..]
                .find('"')
                .expect("data-entry attr is double-quoted");
        let escaped = &html[start..end];
        // Askama 0.16 escapes `"` as `&#34;` (numeric character
        // reference, not the named `&quot;` entity). Both forms are
        // valid HTML; pinning to `&#34;` here keeps the test honest if
        // a future Askama major flips back.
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
        // Pre-populate the cache; the handler must short-circuit at
        // line 339 of interactive.rs and return without touching
        // the resolver, the config, or Nyaa. Pin the contract — a
        // refactor that flipped the cache-key shape (e.g. to
        // `(series_id, ep)` instead of `(request_id, Some(ep))`)
        // would break the lookup and silently re-fetch every poll.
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

    // ─── grab_interactive_result + grab_batch_result happy path ──
    //
    // The two grab handlers gate on `resolve_series_context` (cache-
    // seeded so no AL traffic), then dispatch through
    // `client_for_nyaa_with_id` -> torrent default -> the recording
    // mock client below. Both write a `grabbed_torrents` row and
    // per-episode `episode_quality_tags` rows. These tests pin the
    // full handler chain end-to-end.

    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    /// Minimal recording client for the grab tests. Captures every
    /// `add_torrent_returning_id` call and reports back via
    /// `add_calls()`. Other trait methods are no-ops since the grab
    /// handlers only touch the add path.
    struct GrabRecordingClient {
        add_calls: Mutex<Vec<(String, String)>>, // (url, info_hash)
    }

    impl GrabRecordingClient {
        fn new() -> Self {
            Self {
                add_calls: Mutex::new(Vec::new()),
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
        // Cache-seeded series + recording torrent default -> the
        // handler resolves series context without network, picks the
        // torrent default for Nyaa-flavored grabs, calls
        // add_torrent_returning_id, persists a grabbed_torrents row,
        // writes the per-episode quality tag, and returns Json{ok}.
        // Pins the full happy-path chain. Pre-this-test grab.rs was
        // 0% covered.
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

        // Empty info_hash so wants_selective short-circuits to false
        // and we go straight through add_torrent_returning_id —
        // exercises the dominant path, not the rare selective one.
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

        // The recording client saw exactly one add_torrent call.
        let calls = client.add_calls();
        assert_eq!(calls.len(), 1, "exactly one add_torrent call expected");
        assert!(
            calls[0].0.starts_with("magnet:?xt=urn:btih:"),
            "url passed through verbatim"
        );

        // grabbed_torrents row exists, scoped to the series, with the
        // expected episode list and download_client_id stamp.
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

        // episode_quality_tags row was written for the grabbed episode.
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

    /// A page open on a series that was then removed sends its library
    /// id. No library series answered it, and the number was still read
    /// as an AniList id: the page of removed series 21 searched for One
    /// Piece, and a pick went to the download client.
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
        // The handler's url-empty guard is BEFORE the cache /
        // resolve / client resolution chain, but cache-seeded so we
        // can isolate the 400 surface. Pinning this branch protects
        // against a refactor that swallowed the empty-URL case as a
        // silent success.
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
        // Cache hit + empty pool -> client_for_nyaa_with_id returns
        // None -> handler 400s with "Download client not configured".
        // Pins the resolved-client.ok_or branch which previously had
        // no direct test.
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
        // Realistic complete-batch shape — title carries `(BD 1080p)`
        // but no episode range, so batch_episode_numbers falls back
        // to AnimeDetail.episodes (the AniList-reported count).
        // empty_anime_detail seeds episodes: Some(26), so the
        // handler fans out 26 per-episode quality tags. Pins the
        // fallback path that real-world batches actually exercise —
        // most release groups don't tag the range in the title.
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

        // 26 per-episode quality tags written — empty_anime_detail
        // seeds episodes: Some(26), and the no-range title falls
        // through to that AL count.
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
        // The same title posted from a row the batch list marked
        // unnumbered (no info-hash, so the picker could not open): its
        // episodes are unknown until its files are read, so none are
        // recorded. A lone movie file must not be filed as the series.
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
        // downloads for episode 1. The answer was OK and episode 2 was
        // marked grabbed, but the grab's row went on claiming episode 1
        // alone: the import skipped episode 2's file, and nothing ever
        // cleared its tag.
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

    #[tokio::test]
    async fn a_release_downloading_for_another_series_is_not_answered_with_ok() {
        // The same release grabbed on a second series while it
        // downloads for the first. The one row is the first series';
        // the answer was OK all the same, and the second series'
        // episode read as downloading with no grab behind it.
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
    /// ones and the selective ones, which narrow a torrent to a pick.
    #[derive(Default)]
    struct AddRecorder {
        plain: Mutex<Vec<String>>,
        selective: Mutex<Vec<String>>,
    }

    impl AddRecorder {
        fn asked(&self) -> (usize, usize) {
            (
                self.plain.lock().unwrap().len(),
                self.selective.lock().unwrap().len(),
            )
        }
    }

    #[async_trait]
    impl crate::services::download_client::DownloadClient for AddRecorder {
        async fn test(&self) -> Result<String, String> {
            Ok("mock".into())
        }
        async fn add_torrent(
            &self,
            _url: &str,
            hash: &str,
        ) -> Result<crate::services::download_client::AddOutcome, String> {
            self.plain.lock().unwrap().push(hash.to_string());
            Ok(crate::services::download_client::AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<crate::services::download_client::SelectiveOutcome, String> {
            self.selective.lock().unwrap().push(hash.to_string());
            Ok(crate::services::download_client::SelectiveOutcome::Filtered(vec![0]))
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

    /// A release that is another series' download is refused before
    /// the client is asked. The refusal used to come after the add, and
    /// for a series with a part of its own that add is selective: it
    /// set every file of the first series' pack that the second does
    /// not want to skip, and then answered that nothing was grabbed.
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

    /// The same release picked again for the series it is already
    /// downloading for joins that grab, and narrows nothing: the files
    /// the first grab chose, and those a pack routes to a sibling
    /// series, are not the second pick's to skip.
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

    #[tokio::test]
    async fn interactive_batch_rows_mark_unnumbered_packs_and_force_the_picker() {
        // The batch collector offers a title that names no episodes
        // (`[UTW] Show [BD]`) as a batch; its row says so and its Grab
        // carries `data-unnumbered`, which opens the file picker even
        // when grab previews are off. A titled batch carries neither.
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let request_id: i64 = 702;
        let mut titled = empty_search_result(
            "[Group] Show - 01-12 Batch (1080p)",
            "abcdef0123456789abcdef0123456789abcdef01",
        );
        titled.is_batch = true;
        let mut unnumbered = empty_search_result(
            "[UTW] Show [BD][h264-720p AC3]",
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
                .find(|r| r.contains("[UTW] Show"))
                .expect("the pack's row");
            assert!(row.contains("data-unnumbered=\"1\""), "{row}");
        }
    }

    /// The same pack in one episode's list, where its Grab used to send
    /// it as that episode's release.
    #[tokio::test]
    async fn an_episodes_rows_mark_unnumbered_packs_too() {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db, None);
        let mut pack = empty_search_result(
            "[UTW] Show [BD][h264-720p AC3]",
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
        // Same shape as the per-episode test above, but the batch
        // variant uses `(request_id, None)` as the cache key. Pin
        // the None slot so a refactor that defaulted to `Some(0)`
        // wouldn't silently confuse batch and episode-1 caches.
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
    // The built-in Nyaa search is off in these, so nothing leaves the
    // machine: the only sources are wiremock'd torznab indexers. The
    // Nyaa half is in `tests/auto_search_e2e.rs`, which owns the
    // `RYOKAN_NYAA_API_BASE` seam.

    use super::super::interactive::{EpisodeSetQuery, interactive_search_episodes};
    use crate::services::indexers::Indexer;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const EMPTY_FEED: &str = r#"<?xml version="1.0"?><rss><channel/></rss>"#;

    /// A torznab indexer pointed at `server`. Every test picks its own
    /// ids: the failure record in `services::indexers` is keyed by the
    /// id, and under plain `cargo test` all tests share one process.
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

    /// A library series with cached metadata (so no AniList traffic),
    /// the built-in Nyaa search switched off, and `indexers` as the
    /// only search sources. Returns the state and the series' id.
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
        // 2026-12-11, a scratch instance with Nyaa off and one torznab
        // indexer whose server was down: every interactive search said
        // "No results found.", and the empty list sat in the 5-minute
        // cache, so the same search still found nothing once the
        // indexer was back.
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

        // The indexer is back. The same search asks it again and lists
        // its release, and that list is cached.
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
        // The empty list is the healthy indexer's answer only. The
        // modal names the one that failed and says the rest found
        // nothing; caching it would hide the failed indexer's releases
        // for five minutes after it recovers.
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

        // An indexer's error carries a body excerpt and, for a 429, a
        // debug-formatted wait. Neither is shown.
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

        // One error shared by every source (the indexers behind one
        // Prowlarr that is down) is given once. Past three names the
        // heading counts the rest, and an error's trailing colon (an
        // empty error body) is not shown.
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
