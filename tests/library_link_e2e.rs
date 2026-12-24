//! End-to-end tests for `services::library_link::resolve_or_add_series_for_grab`.
//!
//! Each test points `RYOKAN_ANILIST_API_BASE` at a wiremock, drives the
//! resolver with a release title, and checks the outcome and whether a
//! series row was written.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use ryokan::handlers::grab::{GrabConfirmForm, grab_confirm};
use ryokan::handlers::search::{GrabForm, grab_release};
use ryokan::models::{config, metadata_cache, pending_grabs, series};
use ryokan::services::anilist::{AnimeDetail, RelatedEntry};
use ryokan::services::download_client::{DownloadFile, DownloadItem, DownloadItemState};
use ryokan::services::grab_commit::commit_grab_and_expand;
use ryokan::services::library_link::{
    LibraryLinkOutcome, ReleaseFiles, resolve_or_add_series_for_grab,
};
use ryokan::services::{anibridge, anilist, grab_sweep, library_add, logger};
use ryokan::test_support::{build_test_app_state, count_series, in_memory_pool, seed_series};
use serde_json::json;
use tokio::sync::Mutex;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Serializes tests that set the process-wide `RYOKAN_ANILIST_API_BASE`,
/// so no test sends AniList requests to another test's mock.
static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// AniList `Page.media` search response, in the shape
/// `services::anilist::search_anime_with_options` reads.
fn search_response_for(id: i64, romaji: &str, english: &str, native: &str) -> serde_json::Value {
    json!({
        "data": {
            "Page": {
                "media": [
                    {
                        "id": id,
                        "idMal": null,
                        "title": {
                            "romaji": romaji,
                            "english": english,
                            "native": native,
                        },
                        "coverImage": { "large": "https://example/cover.jpg" },
                        "format": "TV",
                        "status": "RELEASING",
                        "episodes": 12,
                        "seasonYear": 2024,
                        "averageScore": 80,
                    }
                ]
            }
        }
    })
}

/// Empty AniList search response.
fn empty_search_response() -> serde_json::Value {
    json!({ "data": { "Page": { "media": [] } } })
}

/// AniList `Media(id:...)` detail response, which the auto-add path
/// fetches to build the series row.
fn detail_response(id: i64, title: &str) -> serde_json::Value {
    json!({
        "data": {
            "Media": {
                "id": id,
                "idMal": null,
                "title": {
                    "romaji": title,
                    "english": title,
                    "native": title,
                },
                "synonyms": [],
                "coverImage": {
                    "large": "https://example/cover.jpg",
                    "extraLarge": "https://example/cover-xl.jpg"
                },
                "bannerImage": "https://example/banner.jpg",
                "format": "TV",
                "status": "RELEASING",
                "episodes": 12,
                "duration": 24,
                "season": "SPRING",
                "seasonYear": 2024,
                "endDate": { "year": null },
                "description": "Test detail.",
                "genres": ["Action"],
                "averageScore": 80,
                "nextAiringEpisode": null,
                "streamingEpisodes": [],
                "relations": { "edges": [] }
            }
        }
    })
}

/// Starts the AniList mock, points the env var at it and resets the
/// rate-limit state. The caller ends on [`teardown`]. The providers behind
/// AniList get a dead address: an added series' metadata is fetched in the
/// background, past the end of the test.
async fn al_mock_server() -> MockServer {
    anilist::reset_state_for_tests();
    // A MAL search answered with a 503 stops the ones after it for a minute.
    ryokan::services::jikan::reset_state_for_tests().await;
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", "http://127.0.0.1:9");
        std::env::set_var("RYOKAN_KITSU_API_BASE", "http://127.0.0.1:9");
    }
    mock
}

/// Points AniList at a dead address rather than back at the real one: the
/// refresh of an added series is a task of its own and can outlast the test.
fn teardown() {
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn linked_existing_short_circuits_without_al_call() {
    let _gate = ENV_LOCK.lock().await;
    // No mocks: the seeded series coming back shows the local title
    // match answered before AniList.
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    seed_series(&db, 21202, "Mob Psycho 100 III").await;

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] Mob Psycho 100 III - 12 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    match outcome {
        LibraryLinkOutcome::LinkedExisting { series, .. } => {
            assert_eq!(series.anilist_id, 21202);
        }
        other => panic!(
            "expected LinkedExisting (fuzzy match), got {:?} — this means the cheap match didn't fire",
            other
        ),
    }
    teardown();
}

#[tokio::test]
async fn linked_by_anilist_finds_existing_series_via_al_id() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    // Search returns id=999, seeded below under a title
    // `match_library_title` misses, so the AniList-id lookup answers.
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(search_response_for(
                999,
                "Bocchi the Rock!",
                "Bocchi the Rock!",
                "ぼっち・ざ・ろっく！",
            )),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    seed_series(&db, 999, "ZZZZZZZZZZZZZZZZ").await;

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] Bocchi the Rock! - 01 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    match outcome {
        LibraryLinkOutcome::LinkedByAnilist { series, .. } => {
            assert_eq!(
                series.anilist_id, 999,
                "AL-ID lookup must find the seeded row"
            );
        }
        other => panic!("expected LinkedByAnilist, got {:?}", other),
    }
    teardown();
}

#[tokio::test]
async fn auto_added_inserts_series_and_links_when_toggle_on() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(search_response_for(
                777,
                "Frieren: Beyond Journey's End",
                "Frieren: Beyond Journey's End",
                "葬送のフリーレン",
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id:"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(detail_response(777, "Frieren: Beyond Journey's End")),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    // Auto-add defaults to on.
    assert!(
        series::get_by_anilist_id(&db, 777).await.unwrap().is_none(),
        "pre-condition: no series row for id=777"
    );

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] Frieren - 01 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    match outcome {
        LibraryLinkOutcome::AutoAdded { series, .. } => {
            assert_eq!(series.anilist_id, 777);
        }
        other => panic!("expected AutoAdded, got {:?}", other),
    }
    assert!(
        series::get_by_anilist_id(&db, 777).await.unwrap().is_some(),
        "AutoAdded outcome must have written a series row"
    );
    teardown();
}

/// A second season's numbering starts where the first one ends. Ryokan stops
/// while AniList is still to say where that is, and asks again after.
#[tokio::test]
async fn what_a_series_added_by_a_grab_still_lacks_is_fetched_at_the_next_start() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    let first_season = "\"id\":21507";
    Mock::given(method("POST"))
        .and(body_string_contains(first_season))
        .respond_with(ResponseTemplate::new(500).set_delay(Duration::from_secs(60)))
        .mount(&mock)
        .await;
    mount_season(&mock, &MOB[..2], 1).await;
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Erai-raws] Mob Psycho 100 II - 05 [1080p][Multiple Subtitle].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;
    let LibraryLinkOutcome::AutoAdded { series: row, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(row.anilist_id, MOB[1].0);

    let asked_for_the_first = async {
        let asked = |request: &wiremock::Request| {
            String::from_utf8_lossy(&request.body).contains(first_season)
        };
        while !mock.received_requests().await.unwrap().iter().any(asked) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), asked_for_the_first)
        .await
        .expect("its numbering is looked for");
    let start = async || series::absolute_offset_if_known(&db, row.id).await.unwrap();
    assert_eq!(start().await, None);

    mock.reset().await;
    anilist::reset_state_for_tests();
    let mut first = detail_response(MOB[0].0, MOB[0].1);
    first["data"]["Media"]["status"] = json!("FINISHED");
    Mock::given(method("POST"))
        .and(body_string_contains(first_season))
        .respond_with(ResponseTemplate::new(200).set_body_json(first))
        .mount(&mock)
        .await;
    mount_season(&mock, &MOB[..2], 1).await;
    for (_, task) in library_add::resume_hydration(&state).await {
        task.await.expect("the metadata task");
    }
    assert_eq!(start().await, Some(12));
    teardown();
}

#[tokio::test]
async fn auto_add_disabled_returns_disabled_outcome_without_upsert() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(search_response_for(
                555,
                "Some Series",
                "Some Series",
                "ある作品",
            )),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let mut cfg = config::get_config(&db).await.unwrap().unwrap_or_default();
    cfg.manual_search_auto_add = false;
    config::save_config(&db, &cfg).await.expect("save config");

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] Some Series - 01 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    match outcome {
        LibraryLinkOutcome::AutoAddDisabled { al_id, .. } => {
            assert_eq!(al_id, 555);
        }
        other => panic!("expected AutoAddDisabled, got {:?}", other),
    }
    // No upsert side effect.
    assert!(
        series::get_by_anilist_id(&db, 555).await.unwrap().is_none(),
        "AutoAddDisabled outcome must NOT have written a series row"
    );
    teardown();
}

#[tokio::test]
async fn ambiguous_match_refuses_unrelated_al_top_hit() {
    let _gate = ENV_LOCK.lock().await;
    // A search hit sharing no real token with the parsed title is
    // refused as AmbiguousMatch, not added.
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(search_response_for(
                333,
                "Spy x Family",
                "Spy x Family",
                "スパイファミリー",
            )),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] Mob Psycho 100 III - 01 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    match outcome {
        LibraryLinkOutcome::AmbiguousMatch {
            parsed_title,
            al_title,
        } => {
            assert!(parsed_title.to_lowercase().contains("mob"));
            assert_eq!(al_title, "Spy x Family");
        }
        other => panic!("expected AmbiguousMatch, got {:?}", other),
    }
    // No upsert side effect.
    assert!(
        series::get_by_anilist_id(&db, 333).await.unwrap().is_none(),
        "AmbiguousMatch outcome must NOT have written a series row"
    );
    teardown();
}

/// The search drops the note beside the name, so its first hit is the
/// entry the note rules out. Real titles, and AniList's real first hits.
#[tokio::test]
async fn a_release_noted_as_another_entry_adds_no_series() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    let hanako = ["Houkago Shounen Hanako-kun", "After-school Hanako-kun"];
    let jojo = [
        "JoJo no Kimyou na Bouken: Stardust Crusaders",
        "JoJo's Bizarre Adventure: Stardust Crusaders",
    ];
    let sequel = json!([{
        "relationType": "SEQUEL",
        "node": {
            "id": 20799,
            "idMal": null,
            "type": "ANIME",
            "title": {
                "romaji": "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen",
                "english": "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
                "native": ""
            },
            "coverImage": { "large": "" },
            "format": "TV",
            "status": "FINISHED",
            "episodes": 24,
            "seasonYear": 2015
        }
    }]);
    for (id, names, word, relations) in [
        (159074, hanako, "Hanako", json!([])),
        (20474, jojo, "Stardust", sequel),
    ] {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_string_contains("SEARCH_MATCH"))
            .and(body_string_contains(word))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(search_response_for(id, names[0], names[1], "")),
            )
            .mount(&mock)
            .await;
        let mut detail = detail_response(id, names[0]);
        detail["data"]["Media"]["title"]["english"] = json!(names[1]);
        detail["data"]["Media"]["relations"]["edges"] = relations;
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_string_contains("Media(id:"))
            .and(body_string_contains(id.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_json(detail))
            .mount(&mock)
            .await;
    }

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    for release in [
        "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
        "[AnimeSkulls] Jojo's Bizarre Adventure Stardust Crusaders (Battle In Egypt) Episode 01 [1080p] [Dual.Audio] [x265] [RD]",
    ] {
        let outcome =
            resolve_or_add_series_for_grab(&state, release, false, ReleaseFiles::Listed(vec![]))
                .await;
        assert!(
            matches!(outcome, LibraryLinkOutcome::AmbiguousMatch { .. }),
            "{release}: {outcome:?}"
        );
    }
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(rows, 0, "nothing is added for them");

    // The entries' own releases still add them.
    for (release, id) in [
        (
            "[SubsPlease] Houkago Shounen Hanako-kun - 02 (1080p) [2CA9D193].mkv",
            159074,
        ),
        (
            "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders - 01 [1080p].mkv",
            20474,
        ),
    ] {
        match resolve_or_add_series_for_grab(&state, release, false, ReleaseFiles::Listed(vec![]))
            .await
        {
            LibraryLinkOutcome::AutoAdded { series, .. } => assert_eq!(series.anilist_id, id),
            other => panic!("{release}: {other:?}"),
        }
    }
    teardown();
}

/// A pack of the seasons and a later film, named with the film's year, is
/// linked to the first season in the library. The film is five steps down
/// AniList's chain, which the metadata sweep has cached.
#[tokio::test]
async fn a_pack_with_a_films_year_links_to_its_first_season() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    let names = ["Kimetsu no Yaiba", "Demon Slayer: Kimetsu no Yaiba"];
    let mut detail = detail_response(101922, names[0]);
    let media = &mut detail["data"]["Media"];
    media["title"]["english"] = json!(names[1]);
    media["status"] = json!("FINISHED");
    media["episodes"] = json!(26);
    media["seasonYear"] = json!(2019);
    media["endDate"]["year"] = json!(2019);
    for (marker, body) in [
        (
            "SEARCH_MATCH",
            search_response_for(101922, names[0], names[1], ""),
        ),
        ("Media(id:", detail),
    ] {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_string_contains(marker))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&mock)
            .await;
    }

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let first_season = seed_series(&db, 101922, names[0]).await;
    let cached = anilist::get_anime_detail(101922).await.unwrap();
    metadata_cache::upsert(&db, first_season, 101922, None, &cached)
        .await
        .unwrap();
    let chain = [
        (101922, "", "TV", 2019),
        (112151, "Mugen Ressha-hen", "MOVIE", 2020),
        (142329, "Yuukaku-hen", "TV", 2022),
        (145139, "Katanakaji no Sato-hen", "TV", 2023),
        (166240, "Hashira Geiko-hen", "TV", 2024),
        (178788, "Mugenjou-hen Movie 1 - Akaza Sairai", "MOVIE", 2025),
    ];
    for pair in chain.windows(2) {
        let (id, subtitle, format, year) = pair[1];
        sqlx::query(
            "INSERT INTO provider_relations_cache (provider_id, related_provider_id, \
             relation_type, title_romaji, format, status, season_year, media_type) \
             VALUES (?, ?, 'SEQUEL', ?, ?, 'FINISHED', ?, 'ANIME')",
        )
        .bind(pair[0].0)
        .bind(id)
        .bind(format!("Kimetsu no Yaiba: {subtitle}"))
        .bind(format)
        .bind(year)
        .execute(&db)
        .await
        .unwrap();
    }

    let pack = "[Xspitfire911] Kimetsu No Yaiba S01 > S04 + FILM Mugenjou Hen 2025 BDRIP 1080p X265 10bit VOSTFR";
    let outcome =
        resolve_or_add_series_for_grab(&state, pack, false, ReleaseFiles::Listed(vec![])).await;
    let linked = match &outcome {
        LibraryLinkOutcome::LinkedExisting { series, .. }
        | LibraryLinkOutcome::LinkedByAnilist { series, .. } => series.id,
        other => panic!("{other:?}"),
    };
    assert_eq!(linked, first_season);
    teardown();
}

/// A TV season's AniList id and title, in a list of the show's.
type Season = (i64, &'static str);

const MOB: [Season; 3] = [
    (21507, "Mob Psycho 100"),
    (101338, "Mob Psycho 100 II"),
    (140439, "Mob Psycho 100 III"),
];

const OVERLORD: [Season; 4] = [
    (20832, "Overlord"),
    (98437, "Overlord II"),
    (101474, "Overlord III"),
    (133844, "Overlord IV"),
];

const SLAYER: [Season; 5] = [
    (101922, "Kimetsu no Yaiba"),
    (129874, "Kimetsu no Yaiba: Mugen Ressha-hen (TV)"),
    (142329, "Kimetsu no Yaiba: Yuukaku-hen"),
    (145139, "Kimetsu no Yaiba: Katanakaji no Sato-hen"),
    (166240, "Kimetsu no Yaiba: Hashira Geiko-hen"),
];

/// A season's metadata as the hydration caches it.
fn season_detail(seasons: &[Season], at: usize) -> AnimeDetail {
    let relation = |other: usize, kind: &str| RelatedEntry {
        id: seasons[other].0,
        id_mal: None,
        title_romaji: seasons[other].1.to_string(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(12),
        relation_type: kind.to_string(),
        season_year: Some(2015 + other as i32),
        media_type: "ANIME".to_string(),
    };
    let mut relations = Vec::new();
    if at > 0 {
        relations.push(relation(at - 1, "PREQUEL"));
    }
    if at + 1 < seasons.len() {
        relations.push(relation(at + 1, "SEQUEL"));
    }
    AnimeDetail {
        is_adult: false,
        id: seasons[at].0,
        id_mal: None,
        title_romaji: seasons[at].1.to_string(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(12),
        duration: Some(24),
        season: String::new(),
        season_year: Some(2015 + at as i32),
        end_year: Some(2015 + at as i32),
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
        relations,
    }
}

/// AniList answering every search with `seasons[hit]`, and with its detail.
/// A search's answer is cached for a minute, so a test has one hit for a
/// show.
async fn mount_season(mock: &MockServer, seasons: &[Season], hit: usize) {
    let detail = season_detail(seasons, hit);
    let edges: Vec<serde_json::Value> = detail
        .relations
        .iter()
        .map(|related| {
            json!({
                "relationType": related.relation_type,
                "node": {
                    "id": related.id,
                    "idMal": null,
                    "type": related.media_type,
                    "title": { "romaji": related.title_romaji, "english": "", "native": "" },
                    "coverImage": { "large": "" },
                    "format": related.format,
                    "status": related.status,
                    "episodes": related.episodes,
                    "seasonYear": related.season_year
                }
            })
        })
        .collect();
    let mut body = detail_response(detail.id, &detail.title_romaji);
    body["data"]["Media"]["seasonYear"] = json!(detail.season_year);
    body["data"]["Media"]["relations"]["edges"] = json!(edges);
    for (query, answer) in [
        (
            "SEARCH_MATCH",
            search_response_for(detail.id, &detail.title_romaji, "", ""),
        ),
        ("Media(id:", body),
    ] {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_string_contains(query))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .mount(mock)
            .await;
    }
}

/// A library holding the seasons at `held`, added in that order, with or
/// without the metadata the hydration after an add writes.
async fn library_of(seasons: &[Season], held: &[usize], hydrated: bool) -> sqlx::SqlitePool {
    let db = in_memory_pool().await;
    for &at in held {
        let (id, title) = seasons[at];
        let row = seed_series(&db, id, title).await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = 12 WHERE id = ?")
            .bind(row)
            .execute(&db)
            .await
            .unwrap();
        if hydrated {
            metadata_cache::upsert(&db, row, id, None, &season_detail(seasons, at))
                .await
                .unwrap();
        }
    }
    db
}

/// The AniList id the grab was linked to, or `None`.
fn linked_to(outcome: &LibraryLinkOutcome) -> Option<i64> {
    match outcome {
        LibraryLinkOutcome::LinkedExisting { series, .. }
        | LibraryLinkOutcome::LinkedByAnilist { series, .. }
        | LibraryLinkOutcome::AutoAdded { series, .. } => Some(series.anilist_id),
        _ => None,
    }
}

/// The third season is nothing to a pack of the first two, whichever rows
/// the library has and whether or not their metadata is in yet. A real
/// title.
#[tokio::test]
async fn a_pack_of_seasons_is_linked_to_one_it_holds() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    let release = "[Judas] Mob Psycho 100 (Seasons 1-2 + OVA + Specials) [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs] (Batch)";
    mount_season(&mock, &MOB, 0).await;
    let mut wrong = Vec::new();
    for hydrated in [true, false] {
        for (library, wanted) in [
            (&[2, 1, 0][..], MOB[0]),
            (&[2, 1], MOB[1]),
            (&[1, 2], MOB[1]),
            // None of the pack's seasons is there: the first is added.
            (&[2], MOB[0]),
        ] {
            let db = library_of(&MOB, library, hydrated).await;
            let state = build_test_app_state(db, None);
            let outcome =
                resolve_or_add_series_for_grab(&state, release, true, ReleaseFiles::Listed(vec![]))
                    .await;
            if linked_to(&outcome) != Some(wanted.0) {
                wrong.push(format!(
                    "library {library:?}, hydrated {hydrated}: {:?}, not {wanted:?}",
                    linked_to(&outcome)
                ));
            }
        }
    }
    teardown();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The only row is a season past the pack's, and AniList's first answer is
/// that season too. A real title.
#[tokio::test]
async fn a_pack_of_seasons_is_not_linked_to_a_later_one_anilist_answers_with() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    mount_season(&mock, &OVERLORD, 3).await;
    let release = "Overlord S1-S3 (UnOfficial Batch) - [HorribleSubs]";
    let mut wrong = Vec::new();
    for hydrated in [true, false] {
        let db = library_of(&OVERLORD, &[3], hydrated).await;
        let state = build_test_app_state(db, None);
        let outcome =
            resolve_or_add_series_for_grab(&state, release, true, ReleaseFiles::Listed(vec![]))
                .await;
        if !matches!(outcome, LibraryLinkOutcome::AmbiguousMatch { .. }) {
            wrong.push(format!("hydrated {hydrated}: {:?}", linked_to(&outcome)));
        }
    }
    teardown();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// AniList answers the show's name with its first season, whose detail
/// names no season past the second: nothing there says whose the pack is,
/// only that it is not the first's. A real title.
#[tokio::test]
async fn a_pack_of_later_seasons_adds_and_links_no_first_season() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    mount_season(&mock, &SLAYER, 0).await;
    let later = "[Tenrai-Sensei] Demon Slayer - Kimetsu no Yaiba S4+S5 [BD][1080p][HEVC 10bit x265][Dual Audio]  Katanakaji no Sato-hen (Swordsmith Village Arc) | Hashira Geiko-hen (Hashira Training Arc)";
    let mut wrong = Vec::new();
    for (library, hydrated) in [(&[][..], false), (&[0], false), (&[0], true)] {
        let db = library_of(&SLAYER, library, hydrated).await;
        let state = build_test_app_state(db.clone(), None);
        let outcome =
            resolve_or_add_series_for_grab(&state, later, true, ReleaseFiles::Listed(vec![])).await;
        let rows: usize = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM series")
            .fetch_one(&db)
            .await
            .unwrap() as usize;
        if !matches!(outcome, LibraryLinkOutcome::AmbiguousMatch { .. }) || rows != library.len() {
            wrong.push(format!(
                "library {library:?}, hydrated {hydrated}: {:?}, {rows} rows",
                linked_to(&outcome)
            ));
        }
    }
    // A pack with the first season in it still adds it.
    let db = library_of(&SLAYER, &[], false).await;
    let state = build_test_app_state(db, None);
    let whole = "[Group] Kimetsu no Yaiba (Seasons 1-5) [BD 1080p] (Batch)";
    let added =
        resolve_or_add_series_for_grab(&state, whole, true, ReleaseFiles::Listed(vec![])).await;
    teardown();
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(
        matches!(&added, LibraryLinkOutcome::AutoAdded { series, .. } if series.anilist_id == SLAYER[0].0),
        "{added:?}"
    );
}

#[tokio::test]
async fn detail_fetch_failed_when_al_search_hits_but_detail_5xxs() {
    let _gate = ENV_LOCK.lock().await;
    // The search hits but the detail fetch fails (503): that is
    // DetailFetchFailed, not NoMatch, since the show is on AniList.
    //
    // Its own show and id: AniList's search and detail memo caches are
    // process-wide, shared with other tests under plain `cargo test`.
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(search_response_for(
                444,
                "Dungeon Meshi",
                "Delicious in Dungeon",
                "ダンジョン飯",
            )),
        )
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id:"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    assert!(
        series::get_by_anilist_id(&db, 444).await.unwrap().is_none(),
        "pre-condition: no series row for id=444"
    );

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] Dungeon Meshi - 01 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    match outcome {
        LibraryLinkOutcome::DetailFetchFailed { al_id, al_title } => {
            assert_eq!(al_id, 444);
            assert!(
                al_title.to_lowercase().contains("dungeon"),
                "al_title should carry the matched series's display name; got {al_title:?}"
            );
        }
        other => panic!(
            "expected DetailFetchFailed (search hit + detail 5xx), got {:?}",
            other
        ),
    }
    // No row: the detail fetch failed before the upsert.
    assert!(
        series::get_by_anilist_id(&db, 444).await.unwrap().is_none(),
        "DetailFetchFailed outcome must NOT have written a series row"
    );
    teardown();
}

#[tokio::test]
async fn no_match_when_al_search_empty() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(empty_search_response()))
        .mount(&mock)
        .await;
    // Mock the Jikan fallback too, so it never reaches the live API.
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": [], "pagination": {} })),
        )
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] Some Random Title That Does Not Exist - 01 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    match outcome {
        LibraryLinkOutcome::NoMatch { parsed_title } => {
            assert!(
                parsed_title.is_some(),
                "the title should still parse even when AL has no match"
            );
        }
        other => panic!("expected NoMatch, got {:?}", other),
    }
    teardown();
}

/// AniList and the MAL fallback both fail. That is not "no match": the
/// show may well be on either, and grabbing again later links it.
#[tokio::test]
async fn search_failed_when_neither_provider_answers() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }
    for verb in ["POST", "GET"] {
        Mock::given(method(verb))
            .respond_with(ResponseTemplate::new(503))
            .mount(&mock)
            .await;
    }

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);

    let outcome = resolve_or_add_series_for_grab(
        &state,
        "[Group] A Show Nobody Answers For - 01 [1080p].mkv",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await;

    assert_eq!(outcome.tag(), "search_failed", "{outcome:?}");
    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    teardown();
}

#[tokio::test]
async fn a_mal_hit_shared_by_two_library_series_links_neither() {
    // AniList down, the search falls back to MAL and finds MAL
    // 61469, which AniList splits into Steel Ball Run's 1st STAGE and
    // 2nd - 3rd STAGE. With both in the library the grab could be for
    // either; with one, that one is the series.
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(503).set_body_string("Service Unavailable"))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/anime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "mal_id": 61469,
                "title": "Steel Ball Run",
                "title_english": "STEEL BALL RUN",
                "title_japanese": "",
                "type": "ONA",
                "status": "Currently Airing",
                "episodes": 12
            }]
        })))
        .mount(&mock)
        .await;
    unsafe {
        std::env::set_var("JIKAN_API_BASE", mock.uri());
    }

    let release = "[Group] Steel Ball Run - 07 (1080p).mkv";
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let first = seed_series(&db, 190327, "ZZZZ first").await;
    let second = seed_series(&db, 210482, "ZZZZ second").await;
    for id in [first, second] {
        sqlx::query("UPDATE series SET mal_id = 61469 WHERE id = ?")
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
    }
    let outcome =
        resolve_or_add_series_for_grab(&state, release, false, ReleaseFiles::Listed(vec![])).await;
    assert!(
        matches!(outcome, LibraryLinkOutcome::AmbiguousMatch { .. }),
        "{outcome:?}"
    );
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM series")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(rows, 2, "nothing is added beside them");

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let only = seed_series(&db, 190327, "ZZZZ first").await;
    sqlx::query("UPDATE series SET mal_id = 61469 WHERE id = ?")
        .bind(only)
        .execute(&db)
        .await
        .unwrap();
    let outcome =
        resolve_or_add_series_for_grab(&state, release, false, ReleaseFiles::Listed(vec![])).await;

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    teardown();
    match outcome {
        LibraryLinkOutcome::LinkedByAnilist { series, .. } => assert_eq!(series.id, only),
        other => panic!("expected LinkedByAnilist, got {other:?}"),
    }
}

/// Mounts AniList's answers for a show: `hits`, its entries as
/// `(id, title, episodes)`, for a search naming `name` to the letter, and
/// each entry's detail. A provider the fallbacks would ask is unreachable.
async fn mount_show(mock: &MockServer, name: &str, hits: &[(i64, &str, i32)]) {
    unsafe {
        std::env::set_var("JIKAN_API_BASE", "http://127.0.0.1:9");
        std::env::set_var("RYOKAN_KITSU_API_BASE", "http://127.0.0.1:9");
    }
    let mut found = search_response_for(0, "", "", "");
    found["data"]["Page"]["media"] = hits
        .iter()
        .map(|&(id, title, episodes)| {
            let one = search_response_for(id, title, title, "");
            let mut entry = one["data"]["Page"]["media"][0].clone();
            entry["episodes"] = json!(episodes);
            entry
        })
        .collect();
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .and(body_string_contains(format!("\"{name}\"")))
        .respond_with(ResponseTemplate::new(200).set_body_json(found))
        .mount(mock)
        .await;
    for &(id, title, episodes) in hits {
        mount_detail(mock, id, title, episodes).await;
    }
}

async fn mount_detail(mock: &MockServer, id: i64, title: &str, episodes: i32) {
    let mut detail = detail_response(id, title);
    detail["data"]["Media"]["episodes"] = json!(episodes);
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id:"))
        .and(body_string_contains(id.to_string()))
        .respond_with(ResponseTemplate::new(200).set_body_json(detail))
        .mount(mock)
        .await;
}

async fn series_ids(db: &sqlx::SqlitePool) -> Vec<i64> {
    sqlx::query_scalar("SELECT anilist_id FROM series ORDER BY anilist_id")
        .fetch_all(db)
        .await
        .unwrap()
}

const SPY_S03E13: &str = "[ToonsHub] SPY x FAMILY S03E13 1080p CR WEB-DL DUAL AAC2.0 H.264 (SPY×FAMILY, Dual-Audio, Multi-Subs)";

/// AniList answers a show's name with its first season, and a tag says a
/// later one.
#[tokio::test]
async fn a_later_seasons_tag_adds_and_links_that_season() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (140960, 405920, 1, 1, 12),
        (142838, 405920, 1, 13, 25),
        (158927, 405920, 2, 1, 12),
        (177937, 405920, 3, 1, 13),
    ])
    .await;
    mount_show(
        &mock,
        "SPY x FAMILY",
        &[
            (140960, "SPY x FAMILY", 12),
            (142838, "SPY x FAMILY Cour 2", 13),
            (158927, "SPY x FAMILY Season 2", 12),
            (177937, "SPY x FAMILY Season 3", 13),
        ],
    )
    .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    match resolve_or_add_series_for_grab(&state, SPY_S03E13, false, ReleaseFiles::Listed(vec![]))
        .await
    {
        LibraryLinkOutcome::AutoAdded {
            series,
            episode_numbers,
            ..
        } => {
            assert_eq!(series.anilist_id, 177937);
            assert_eq!(episode_numbers, vec![13]);
        }
        other => panic!("expected the third season to be added, got {other:?}"),
    }
    assert_eq!(series_ids(&db).await, vec![177937]);

    // The first season in the library, under its own name or one the
    // release's is not matched to.
    for title in ["SPY x FAMILY", "ZZZZZZZZZZZZZZZZ"] {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        seed_series(&db, 140960, title).await;
        match resolve_or_add_series_for_grab(
            &state,
            SPY_S03E13,
            false,
            ReleaseFiles::Listed(vec![]),
        )
        .await
        {
            LibraryLinkOutcome::AutoAdded { series, .. } => assert_eq!(series.anilist_id, 177937),
            other => panic!("{title}: {other:?}"),
        }
    }

    // The third one is linked by its id.
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    seed_series(&db, 177937, "ZZZZZZZZZZZZZZZZ").await;
    match resolve_or_add_series_for_grab(&state, SPY_S03E13, false, ReleaseFiles::Listed(vec![]))
        .await
    {
        LibraryLinkOutcome::LinkedByAnilist { series, .. } => {
            assert_eq!(series.anilist_id, 177937);
        }
        other => panic!("expected LinkedByAnilist, got {other:?}"),
    }
    assert_eq!(series_ids(&db).await, vec![177937]);
    teardown();
}

/// AniList keeps One Piece as one entry over every TVDB season. The grab is
/// for the entry's own episode, not for the number inside the season, once
/// the day it was posted says that the season is TVDB's.
#[tokio::test]
async fn a_later_seasons_tag_of_one_entry_is_its_own_episode() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_mappings_for_tests(
        r#"{"anilist:21": {
            "tvdb_show:81797:s1": {"1-8": "1-8"},
            "tvdb_show:81797:s14": {"482-516": "1-35"},
            "tvdb_show:81797:s22": {"1086-1155": "1-70"},
            "tvdb_show:81797:s23": {"1156-": "1-"}
        }}"#,
    )
    .await;
    mount_show(&mock, "One Piece", &[(21, "ONE PIECE", 1180)]).await;
    let title = "[AnoZu] One Piece S23E01 1080p CR WEB-DL Dual-Audio DDP 2.0 H.264 | One Piece";

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    match resolve_or_add_series_for_grab(&state, title, false, ReleaseFiles::Listed(vec![])).await {
        LibraryLinkOutcome::AutoAdded {
            series,
            episode_numbers,
            ..
        } => {
            assert_eq!(series.anilist_id, 21);
            // Its air dates are not in yet: the import reads the file.
            assert_eq!(episode_numbers, Vec::<i32>::new());
        }
        other => panic!("expected One Piece to be added, got {other:?}"),
    }

    let recap = "One Piece S14E16 Unwavering Justice The Navys Proud Log 1080p CR WEB-DL.AAC2.0 H 264-VARYG (Multi-Subs)";
    let own_number = "One Piece S31E1156 The Long-sought Elbaph The Big Reunion Banquet 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Dual-Audio, Multi-Subs)";
    for (title, posted, episodes) in [
        (title, "2026-10-20 15:03", "[1156]"),
        // With no day given, as a script calls it.
        (title, "", "[]"),
        // Crunchyroll's season 14: a recap, and not episode 497.
        (recap, "2024-09-29 04:10", "[]"),
        (own_number, "2026-10-20 15:03", "[1156]"),
    ] {
        let db = in_memory_pool().await;
        let client = FilesClient::listing(&[]);
        let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
        let one_piece = seed_series(&db, 21, "ONE PIECE").await;
        for (number, aired) in [(497, "2011-05-08"), (1156, "2026-04-05")] {
            sqlx::query(
                "INSERT INTO series_episode_metadata (series_id, episode_number, aired) \
                 VALUES (?, ?, ?)",
            )
            .bind(one_piece)
            .bind(number)
            .bind(aired)
            .execute(&db)
            .await
            .unwrap();
        }
        let mut form = grab_form_json(title, false);
        form["posted"] = json!(posted);
        let form = serde_json::from_value(form).unwrap();
        let Json(answer) = grab_release(State(state), Json(form)).await.expect("grab");
        assert_eq!(answer["link_status"], "linked", "{title}");
        let recorded: String =
            sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents WHERE series_id = ?")
                .bind(one_piece)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(recorded, episodes, "{title} posted {posted:?}");
    }
    teardown();
}

/// Neither the mappings nor a title says which entry the third season is,
/// so the first is not taken for it.
#[tokio::test]
async fn a_later_season_nothing_places_adds_and_links_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::clear_cache_for_tests().await;
    mount_show(&mock, "SPY x FAMILY", &[(140960, "SPY x FAMILY", 12)]).await;

    for seeded in [None, Some("ZZZZZZZZZZZZZZZZ")] {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        if let Some(title) = seeded {
            seed_series(&db, 140960, title).await;
        }
        let outcome =
            resolve_or_add_series_for_grab(&state, SPY_S03E13, false, ReleaseFiles::Listed(vec![]))
                .await;
        assert!(
            matches!(outcome, LibraryLinkOutcome::AmbiguousMatch { .. }),
            "{outcome:?}"
        );
        assert_eq!(series_ids(&db).await.len(), usize::from(seeded.is_some()));
    }
    teardown();
}

/// A season's third part, which AniList's answer does not list. Its first
/// episode is TVDB's 25th, so the tag's 37 is its own 13, recorded before
/// the metadata refresh has stored where the part starts.
#[tokio::test]
async fn a_tag_past_a_seasons_first_parts_is_the_part_that_holds_it() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (105333, 355774, 1, 1, 24),
        (172019, 355774, 4, 1, 12),
        (189117, 355774, 4, 13, 24),
        (199221, 355774, 4, 25, 37),
    ])
    .await;
    mount_show(&mock, "Dr Stone", &[(105333, "Dr. STONE", 24)]).await;
    mount_detail(&mock, 199221, "Dr. STONE: SCIENCE FUTURE Part 3", 13).await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let title = "[ToonsHub] Dr Stone S04E37 1080p CR WEB-DL AAC2.0 H.264";
    match resolve_or_add_series_for_grab(&state, title, false, ReleaseFiles::Listed(vec![])).await {
        LibraryLinkOutcome::AutoAdded {
            series,
            episode_numbers,
            ..
        } => {
            assert_eq!(series.anilist_id, 199221);
            assert_eq!(episode_numbers, vec![13]);
        }
        other => panic!("expected the third part to be added, got {other:?}"),
    }
    teardown();
}

/// AniList finds nothing for a name with `S2` in it, and lists the season
/// for the name without.
#[tokio::test]
async fn a_name_with_its_season_is_searched_without_it() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::clear_cache_for_tests().await;
    mount_show(&mock, "Hotel Inhumans S2", &[]).await;
    mount_show(
        &mock,
        "Hotel Inhumans",
        &[
            (184034, "Hotel Inhumans", 13),
            (199426, "Hotel Inhumans 2nd Season", 13),
        ],
    )
    .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let title = "[SubsPlease] Hotel Inhumans S2 - 12 (480p) [D1AEBDF5].mkv";
    match resolve_or_add_series_for_grab(&state, title, false, ReleaseFiles::Listed(vec![])).await {
        LibraryLinkOutcome::AutoAdded {
            series,
            episode_numbers,
            ..
        } => {
            assert_eq!(series.anilist_id, 199426);
            assert_eq!(episode_numbers, vec![12]);
        }
        other => panic!("expected the second season to be added, got {other:?}"),
    }
    assert_eq!(series_ids(&db).await, vec![199426]);
    teardown();
}

/// AniList writes the show as one word and answers the two with its first
/// season alone, so only the mappings know the second.
#[tokio::test]
async fn a_later_season_of_a_name_written_apart_is_added_and_linked() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (134732, 407840, 1, 1, 24),
        (191788, 407840, 2, 1, 12),
    ])
    .await;
    mount_show(&mock, "Ao Ashi S2", &[]).await;
    mount_show(&mock, "Ao Ashi", &[(134732, "Aoashi", 24)]).await;
    mount_detail(&mock, 191788, "Aoashi 2nd Season", 12).await;

    let mut wrong = Vec::new();
    for (title, episode) in [
        ("[SubsPlease] Ao Ashi S2 - 12 (720p) [D3F00677].mkv", 12),
        ("[ASW] Ao Ashi S2 - 12 [1080p HEVC x265 10Bit][AAC]", 12),
        ("Ao.Ashi.S02E11.VOSTFR.1080p.WEBRiP.x265-KAF", 11),
    ] {
        for held in [
            None,
            Some((134732, "Aoashi")),
            Some((191788, "ZZZZZZZZZZZZZZZZ")),
        ] {
            let db = in_memory_pool().await;
            let state = build_test_app_state(db.clone(), None);
            if let Some((id, name)) = held {
                seed_series(&db, id, name).await;
            }
            let outcome =
                resolve_or_add_series_for_grab(&state, title, false, ReleaseFiles::Listed(vec![]))
                    .await;
            let linked = match &outcome {
                LibraryLinkOutcome::AutoAdded {
                    series,
                    episode_numbers,
                }
                | LibraryLinkOutcome::LinkedByAnilist {
                    series,
                    episode_numbers,
                }
                | LibraryLinkOutcome::LinkedExisting {
                    series,
                    episode_numbers,
                } => Some((series.anilist_id, episode_numbers.clone())),
                _ => None,
            };
            if linked != Some((191788, vec![episode])) {
                wrong.push(format!("{title}, holding {held:?}: {outcome:?}"));
            }
        }
    }
    teardown();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The same with nothing of a season in the title: the show is its first one.
/// Not when AniList has two shows of those letters, or answers another first.
#[tokio::test]
async fn a_show_whose_name_is_written_apart_is_added_and_linked() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let title = "[SubsPlease] Ao Ashi - 12 (1080p) [ABCD1234].mkv";
    let aoashi = (134732, "Aoashi", 24);
    for (hits, added) in [
        (vec![aoashi], vec![134732]),
        (vec![aoashi, (900001, "A Oashi", 12)], vec![]),
        (vec![(900001, "Zoids", 12), aoashi], vec![]),
    ] {
        let mock = al_mock_server().await;
        mount_show(&mock, "Ao Ashi", &hits).await;
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let outcome =
            resolve_or_add_series_for_grab(&state, title, false, ReleaseFiles::Listed(vec![]))
                .await;
        let library = series_ids(&db).await;
        teardown();
        assert_eq!(library, added, "{hits:?}: {outcome:?}");
        if let LibraryLinkOutcome::AutoAdded {
            episode_numbers, ..
        } = outcome
        {
            assert_eq!(episode_numbers, vec![12]);
        }
    }
}

/// The `II` is the show's own name and the tag is its season 5. AniList
/// answers the name with the entry called exactly that, and TVDB's season 5
/// is another. Searched without the `II` the name is the 2001 series, one
/// entry over seven TVDB seasons.
#[tokio::test]
async fn a_numeral_in_the_shows_name_is_not_its_season() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (22, 73532, 1, 1, 26),
        (22, 73532, 5, 1, 27),
        (11371, 254899, 1, 1, 13),
        (140187, 254899, 3, 1, 13),
        (165810, 254899, 4, 1, 13),
        (199068, 254899, 5, 1, 13),
    ])
    .await;
    let later = [
        (140187, "The Prince of Tennis II U-17 World Cup", 13),
        (
            199068,
            "The Prince of Tennis II U-17 WORLD CUP: Final Member Selection Match",
            13,
        ),
    ];
    let with = |first| [vec![first], later.to_vec()].concat();
    mount_show(
        &mock,
        "The Prince of Tennis II",
        &with((11371, "The Prince of Tennis II", 13)),
    )
    .await;
    mount_show(
        &mock,
        "The Prince of Tennis",
        &with((22, "The Prince of Tennis", 178)),
    )
    .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let title = "The Prince of Tennis II S05E03 Men Who Never Give Up 1080p CR WEB-DL AAC2.0 H.264-VARYG (Shin Tennis no Ouji-sama, Multi-Subs)";
    let outcome =
        resolve_or_add_series_for_grab(&state, title, false, ReleaseFiles::Listed(vec![])).await;
    let added = series_ids(&db).await;
    teardown();
    assert_eq!(added, vec![199068], "{outcome:?}");
}

/// `Part 5` is the episode's title. The tag says the season and the episode.
#[tokio::test]
async fn a_part_in_the_episodes_title_is_no_part_of_the_season() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (113415, 377543, 1, 1, 24),
        (145064, 377543, 2, 1, 23),
        (172463, 377543, 3, 1, 12),
    ])
    .await;
    mount_show(
        &mock,
        "JUJUTSU KAISEN",
        &[
            (113415, "JUJUTSU KAISEN", 24),
            (145064, "JUJUTSU KAISEN Season 2", 23),
            (
                172463,
                "JUJUTSU KAISEN Season 3: The Culling Game Part 1",
                12,
            ),
        ],
    )
    .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let title = "JUJUTSU KAISEN S03E11 Tokyo No 1 Colony Part 5 1080p CR WEB-DL AAC2.0 H.264-VARYG";
    let outcome =
        resolve_or_add_series_for_grab(&state, title, false, ReleaseFiles::Listed(vec![])).await;
    let added = series_ids(&db).await;
    teardown();
    assert_eq!(added, vec![172463], "{outcome:?}");
}

/// AniList keeps the show as one entry over every TVDB season, and TVDB's
/// second is its 33 to 53. The pack's files are `S02E01` on, which the import
/// would file as episodes 1 to 21, so it is not the entry's.
#[tokio::test]
async fn a_season_pack_of_a_one_entry_show_does_not_claim_every_episode() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (1735, 79824, 1, 1, 32),
        (1735, 79824, 2, -31, 21),
        (1735, 79824, 3, -52, 18),
    ])
    .await;
    mount_show(&mock, "Naruto Shippuden S02", &[]).await;
    mount_show(
        &mock,
        "Naruto Shippuden",
        &[(1735, "Naruto Shippuden", 500)],
    )
    .await;

    let title =
        "Naruto Shippuden S02 480p NF WEB-DL AAC2.0 H 264 MULTi-Emmid (Multi-Audio, Multi-Subs)";
    for in_library in [false, true] {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        if in_library {
            seed_series(&db, 1735, "Naruto Shippuden").await;
        }
        let before = series_ids(&db).await;
        let outcome =
            resolve_or_add_series_for_grab(&state, title, true, ReleaseFiles::Listed(vec![])).await;
        assert!(
            matches!(outcome, LibraryLinkOutcome::AmbiguousMatch { .. }),
            "in the library: {in_library}, {outcome:?}"
        );
        assert_eq!(series_ids(&db).await, before);
    }
    teardown();
}

/// TVDB's season 5 opens AniList's second Fairy Tail entry, which goes on to
/// the end of season 7. The pack is its first 51 episodes.
#[tokio::test]
async fn a_season_pack_claims_no_more_than_its_season() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (6702, 114801, 1, 1, 48),
        (20626, 114801, 5, 1, 51),
        (20626, 114801, 6, -50, 39),
        (20626, 114801, 7, -89, 12),
    ])
    .await;
    // The release has the year the show began, not the one in this title.
    let mut detail = detail_response(20626, "Fairy Tail (2014)");
    detail["data"]["Media"]["episodes"] = json!(102);
    detail["data"]["Media"]["seasonYear"] = json!(2014);
    detail["data"]["Media"]["relations"]["edges"] = json!([{
        "relationType": "PREQUEL",
        "node": {
            "id": 6702,
            "idMal": null,
            "type": "ANIME",
            "title": { "romaji": "Fairy Tail", "english": "Fairy Tail", "native": "" },
            "coverImage": { "large": "" },
            "format": "TV",
            "status": "FINISHED",
            "episodes": 175,
            "seasonYear": 2009
        }
    }]);
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("Media(id:"))
        .and(body_string_contains("20626"))
        .respond_with(ResponseTemplate::new(200).set_body_json(detail))
        .mount(&mock)
        .await;
    mount_show(
        &mock,
        "Fairy Tail",
        &[(6702, "Fairy Tail", 175), (20626, "Fairy Tail (2014)", 102)],
    )
    .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let title = "[BlackRabbit] Fairy Tail (2009) - S05 [Bluray-1080p][Opus 2.0][Dual Audio][AV1]";
    let added =
        resolve_or_add_series_for_grab(&state, title, true, ReleaseFiles::Listed(vec![])).await;
    let linked =
        resolve_or_add_series_for_grab(&state, title, true, ReleaseFiles::Listed(vec![])).await;
    teardown();
    assert_eq!(series_ids(&db).await, vec![20626]);
    for outcome in [added, linked] {
        match outcome {
            LibraryLinkOutcome::AutoAdded {
                episode_numbers, ..
            }
            | LibraryLinkOutcome::LinkedByAnilist {
                episode_numbers, ..
            } => assert_eq!(episode_numbers, (1..=51).collect::<Vec<i32>>()),
            other => panic!("expected a link, got {other:?}"),
        }
    }
}

/// A disc of a series AniList finds, in the library under another name or not
/// there yet, holds less than the series. What it has none of would read as
/// downloading, and no search would take it.
#[tokio::test]
async fn a_volume_of_a_series_anilist_finds_does_not_claim_every_episode() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    let name = "Sousou no Frieren";
    for asked in [name, "Sousou no Frieren Vol 2"] {
        mount_show(&mock, asked, &[(154587, name, 28)]).await;
    }
    let every: Vec<i32> = (1..=28).collect();
    for (title, expected) in [
        (
            "[ReinForce] Sousou no Frieren Vol 2 (BDRip 1920x1080 x264 FLAC)",
            vec![],
        ),
        ("[Group] Sousou no Frieren [BD 1080p]", every),
    ] {
        for in_library in [false, true] {
            let db = in_memory_pool().await;
            let state = build_test_app_state(db.clone(), None);
            if in_library {
                let id = seed_series(&db, 154587, "Frieren: Beyond Journey's End").await;
                sqlx::query("UPDATE series SET format = 'TV', episodes = 28 WHERE id = ?")
                    .bind(id)
                    .execute(&db)
                    .await
                    .unwrap();
            }
            let files = ReleaseFiles::Listed(vec![]);
            let episodes = match resolve_or_add_series_for_grab(&state, title, true, files).await {
                LibraryLinkOutcome::AutoAdded {
                    episode_numbers, ..
                } if !in_library => episode_numbers,
                LibraryLinkOutcome::LinkedByAnilist {
                    episode_numbers, ..
                } if in_library => episode_numbers,
                other => panic!("in the library: {in_library}, {other:?}"),
            };
            assert_eq!(episodes, expected, "in the library: {in_library}, {title}");
        }
    }
    teardown();
}

// ─── A one-episode hit and a release that holds more ────────────────
//
// Through the two Search-page handlers: the file picker's confirm, which
// has the release's files, and the direct grab, which asks the client.

const HASH: &str = "632e108df43256cb1a0f8ee3286d768fb53e0a11";

/// A client whose download lists `files`. A usenet one (`files` empty)
/// leaves the title as the only word on what the release holds.
#[derive(Default)]
struct FilesClient {
    files: Vec<String>,
    /// Asks answered with no list yet, as while a magnet's metadata is out.
    asks_without_list: usize,
    asked: Arc<AtomicUsize>,
    /// The folder the files were downloaded into, and which of them were.
    finished: Option<(PathBuf, Vec<usize>)>,
    /// The finished files' sizes, or none and each holds its own name.
    sizes: Vec<i64>,
}

impl FilesClient {
    fn listing(files: &[&str]) -> Self {
        Self {
            files: files.iter().map(|f| f.to_string()).collect(),
            ..Self::default()
        }
    }
}

#[async_trait]
impl ryokan::test_support::FakeClient for FilesClient {
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        let Some((folder, _)) = &self.finished else {
            return Ok(vec![]);
        };
        let folder = folder.to_string_lossy().to_string();
        Ok(vec![DownloadItem {
            hash: HASH.into(),
            name: "download".into(),
            size: 1,
            progress: 1.0,
            dlspeed: 0,
            state: "seeding".into(),
            category: "anime".into(),
            eta: 0,
            save_path: folder.clone(),
            content_path: folder,
            state_kind: DownloadItemState::Seeding,
            seeding_done: false,
        }])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        if self.asked.fetch_add(1, Ordering::SeqCst) < self.asks_without_list {
            return Ok(Vec::new());
        }
        Ok(self
            .files
            .iter()
            .enumerate()
            .map(|(index, name)| match &self.finished {
                Some((_, wanted)) => DownloadFile {
                    name: name.clone(),
                    size: self.sizes.get(index).copied().unwrap_or(name.len() as i64),
                    progress: 1.0,
                    wanted: wanted.contains(&index),
                },
                None => DownloadFile {
                    name: name.clone(),
                    size: 1_000_000_000,
                    progress: 0.0,
                    wanted: true,
                },
            })
            .collect())
    }
    fn protocol(&self) -> &'static str {
        if self.files.is_empty() {
            "usenet"
        } else {
            "torrent"
        }
    }
}

/// One AniList film: id, titles, and its relations as `(relation, film)`.
#[derive(Clone)]
struct Film {
    id: i64,
    romaji: &'static str,
    english: &'static str,
    native: &'static str,
    /// One but for the series a film belongs to.
    episodes: i32,
    relations: Vec<(&'static str, Film)>,
}

fn film(id: i64, romaji: &'static str, english: &'static str) -> Film {
    Film {
        id,
        romaji,
        english,
        native: romaji,
        episodes: 1,
        relations: Vec::new(),
    }
}

impl Film {
    fn with(mut self, relation: &'static str, film: Film) -> Self {
        self.relations.push((relation, film));
        self
    }

    fn native(mut self, native: &'static str) -> Self {
        self.native = native;
        self
    }

    fn format(&self) -> &'static str {
        if self.episodes == 1 { "MOVIE" } else { "TV" }
    }

    /// The entry as AniList gives it, relations and all.
    fn json(&self) -> serde_json::Value {
        let mut media = detail_response(self.id, self.romaji)["data"]["Media"].clone();
        media["title"]["english"] = json!(self.english);
        media["title"]["native"] = json!(self.native);
        media["format"] = json!(self.format());
        media["status"] = json!("FINISHED");
        media["episodes"] = json!(self.episodes);
        // The files here are no videos, so their length can't agree with one.
        media["duration"] = json!(null);
        let edges: Vec<_> = self
            .relations
            .iter()
            .map(|(relation, film)| {
                json!({
                    "relationType": relation,
                    "node": {
                        "id": film.id,
                        "idMal": null,
                        "title": {
                            "romaji": film.romaji,
                            "english": film.english,
                            "native": "",
                        },
                        "format": film.format(),
                        "status": "FINISHED",
                        "episodes": film.episodes,
                        "coverImage": { "large": "" },
                        "type": "ANIME",
                        "seasonYear": 2016,
                    },
                })
            })
            .collect();
        media["relations"]["edges"] = json!(edges);
        media
    }
}

/// AniList answering every search with `hit` first, with the details of it
/// and of the entries it is related to.
async fn anilist_naming(hit: &Film) -> MockServer {
    let mock = al_mock_server().await;
    // One entry has other relations from test to test.
    anilist::clear_detail_cache_for_tests().await;
    let neighbors: Vec<_> = hit.relations.iter().map(|(_, film)| film.json()).collect();
    for (query, body) in [
        ("SEARCH_MATCH", json!({ "Page": { "media": [hit.json()] } })),
        ("Media(id:", json!({ "Media": hit.json() })),
        ("id_in", json!({ "Page": { "media": neighbors } })),
    ] {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_string_contains(query))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": body })))
            .mount(&mock)
            .await;
    }
    mock
}

/// AniList's first hit for `Kizumonogatari`: the 2024 film cut from the
/// three of 2016 and 2017, which it lists as its parents.
fn koyomi_vamp() -> Film {
    let part_1 = film(
        9260,
        "Kizumonogatari I: Tekketsu-hen",
        "Kizumonogatari Part 1: Tekketsu",
    );
    let part_2 = film(
        21399,
        "Kizumonogatari II: Nekketsu-hen",
        "Kizumonogatari Part 2: Nekketsu",
    );
    let part_3 = film(
        21400,
        "Kizumonogatari III: Reiketsu-hen",
        "Kizumonogatari Part 3: Reiketsu",
    );
    let first = part_1.clone().with("SEQUEL", part_2.clone());
    let second = part_2
        .clone()
        .with("PREQUEL", part_1)
        .with("SEQUEL", part_3.clone());
    let third = part_3.with("PREQUEL", part_2);
    film(
        181970,
        "Kizumonogatari: Koyomi Vamp",
        "KIZUMONOGATARI -Koyomi Vamp-",
    )
    .with("PARENT", first)
    .with("PARENT", second)
    .with("PARENT", third)
}

const TRILOGY: &str = "[DB] Kizumonogatari (Complete Movie Pack) [10bit BD1080p][HEVC-x265]";
const TRILOGY_FILES: [&str; 3] = [
    "[DB]Kizumonogatari_-_01_(10bit_BD1080p_x265).mkv",
    "[DB]Kizumonogatari_-_02_(10bit_BD1080p_x265).mkv",
    "[DB]Kizumonogatari_-_03_(10bit_BD1080p_x265).mkv",
];

/// The Search page's file picker, open on a batch with its file list in.
async fn seed_search_page_preview(db: &sqlx::SqlitePool, title: &str, files: &[&str]) {
    let metadata = json!({ "title": title, "is_batch": true });
    pending_grabs::create(
        db,
        "pid",
        HASH,
        "qbittorrent",
        None,
        None,
        &metadata.to_string(),
        true,
        None,
    )
    .await
    .unwrap();
    let list: Vec<_> = files
        .iter()
        .map(|name| json!({ "name": name, "size": 1_000_000_000_i64 }))
        .collect();
    pending_grabs::set_file_list(db, "pid", &json!(list).to_string())
        .await
        .unwrap();
}

/// Confirms a picker holding `files` with `wanted` ticked: the answer's
/// `link_status` and `series_title`.
async fn confirm(
    db: &sqlx::SqlitePool,
    title: &str,
    files: &[&str],
    wanted: &[usize],
) -> (Option<String>, Option<String>) {
    let client = FilesClient::listing(files);
    let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
    confirm_in(&state, title, files, wanted).await
}

async fn confirm_in(
    state: &ryokan::AppState,
    title: &str,
    files: &[&str],
    wanted: &[usize],
) -> (Option<String>, Option<String>) {
    seed_search_page_preview(&state.db, title, files).await;
    let Json(result) = grab_confirm(
        State(state.clone()),
        Json(GrabConfirmForm {
            preview_id: "pid".into(),
            wanted_indices: wanted.to_vec(),
            unblock: false,
        }),
    )
    .await
    .expect("confirm");
    assert!(result.ok);
    (result.link_status, result.series_title)
}

/// Grabs a release the Search page did not flag as a batch: the answer's
/// `link_status`.
async fn grab_directly(db: &sqlx::SqlitePool, title: &str, files: &[&str]) -> String {
    let client = FilesClient::listing(files);
    let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
    grab_directly_in(&state, title).await
}

async fn grab_directly_in(state: &ryokan::AppState, title: &str) -> String {
    send_directly(state, title, false).await
}

/// `is_batch`: the Search page's flag. It sends a pack this way with the
/// picker turned off.
async fn send_directly(state: &ryokan::AppState, title: &str, is_batch: bool) -> String {
    let Json(answer) = grab_release(State(state.clone()), Json(grab_form(title, is_batch)))
        .await
        .expect("grab");
    answer["link_status"].as_str().unwrap().to_string()
}

fn grab_form(title: &str, is_batch: bool) -> GrabForm {
    serde_json::from_value(grab_form_json(title, is_batch)).unwrap()
}

fn grab_form_json(title: &str, is_batch: bool) -> serde_json::Value {
    json!({
        "url": format!("magnet:?xt=urn:btih:{HASH}"),
        "title": title,
        "info_hash": HASH,
        "is_batch": is_batch,
    })
}

async fn count_grabs(db: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM grabbed_torrents")
        .fetch_one(db)
        .await
        .unwrap()
}

/// The pack holds the three older films. Linked to the one-film cut, they
/// were filed as its episodes 1, 2 and 3.
#[tokio::test]
async fn a_film_trilogy_is_not_linked_to_the_one_film_cut_of_it() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&koyomi_vamp()).await;

    // Whichever films are ticked, the pack is what it is.
    for wanted in [&[0, 1, 2][..], &[0][..]] {
        let db = in_memory_pool().await;
        seed_series(&db, 21399, "Kizumonogatari Part 2: Nekketsu").await;
        seed_series(&db, 21400, "Kizumonogatari Part 3: Reiketsu").await;
        let (status, title) = confirm(&db, TRILOGY, &TRILOGY_FILES, wanted).await;
        assert_eq!(status.as_deref(), Some("holds_more"));
        assert_eq!(title.as_deref(), Some("KIZUMONOGATARI -Koyomi Vamp-"));
        assert_eq!(count_series(&db).await, 2, "nothing is added");
        assert_eq!(count_grabs(&db).await, 0);
    }
    teardown();
}

/// The same with the one-film cut in the library already, where its own
/// film would have been replaced by the first of the three.
#[tokio::test]
async fn a_film_trilogy_is_not_linked_to_the_one_film_cut_in_the_library() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&koyomi_vamp()).await;

    let db = in_memory_pool().await;
    seed_series(&db, 181970, "KIZUMONOGATARI -Koyomi Vamp-").await;
    let (status, _) = confirm(&db, TRILOGY, &TRILOGY_FILES, &[0, 1, 2]).await;
    teardown();
    assert_eq!(status.as_deref(), Some("holds_more"));
    assert_eq!(count_grabs(&db).await, 0);
}

/// A picker left open is committed by the sweep, which links it the same
/// way.
#[tokio::test]
async fn an_abandoned_picker_on_a_film_trilogy_links_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&koyomi_vamp()).await;

    let db = in_memory_pool().await;
    seed_search_page_preview(&db, TRILOGY, &TRILOGY_FILES).await;
    let row = pending_grabs::get(&db, "pid").await.unwrap().unwrap();
    let state = build_test_app_state(db.clone(), None);
    let names = TRILOGY_FILES.map(String::from).to_vec();
    let grab = commit_grab_and_expand(&state, &row, names, TRILOGY, true).await;
    teardown();
    assert_eq!(grab, Ok(None));
    assert_eq!(count_series(&db).await, 0);
}

// ─── A database too busy to take the series ─────────────────────────

const NEW_PACK: &str = "[Group] Pack Series - 01-03 [1080p]";
const NEW_PACK_FILES: [&str; 3] = [
    "[Group] Pack Series - 01 [1080p].mkv",
    "[Group] Pack Series - 02 [1080p].mkv",
    "[Group] Pack Series - 03 [1080p].mkv",
];

/// The database refuses every new row of `table`, and only that.
async fn refuse_new(db: &sqlx::SqlitePool, table: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER busy BEFORE INSERT ON {table} \
         BEGIN SELECT RAISE(ABORT, 'database is locked'); END"
    )))
    .execute(db)
    .await
    .unwrap();
}

async fn take_new(db: &sqlx::SqlitePool) {
    sqlx::query("DROP TRIGGER busy").execute(db).await.unwrap();
}

/// `(AniList id, episode list)` of every grab.
async fn grabs_of(db: &sqlx::SqlitePool) -> Vec<(i64, String)> {
    sqlx::query_as(
        "SELECT s.anilist_id, g.episode_numbers FROM grabbed_torrents g \
         JOIN series s ON s.id = g.series_id ORDER BY g.id",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// A Search page pick of a series not in the library, while the database
/// can't take the series. The preview is all that says the running torrent
/// is a grab, so it stays: for Confirm, pressed again, and for the walkaway
/// sweep's next pass.
#[tokio::test]
async fn a_pick_whose_series_the_database_refused_is_recorded_on_the_next_try() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    anilist::clear_search_cache_for_tests();
    mount_show(&mock, "Pack Series", &[(990_415, "Pack Series", 3)]).await;

    for walked_away in [false, true] {
        let case = format!("walked away: {walked_away}");
        let db = in_memory_pool().await;
        let client = FilesClient::listing(&NEW_PACK_FILES);
        let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
        seed_search_page_preview(&db, NEW_PACK, &NEW_PACK_FILES).await;
        let confirm = || {
            grab_confirm(
                State(state.clone()),
                Json(GrabConfirmForm {
                    preview_id: "pid".into(),
                    wanted_indices: vec![0, 2],
                    unblock: false,
                }),
            )
        };
        if walked_away {
            pending_grabs::set_wanted_indices(&db, "pid", "[0,2]")
                .await
                .unwrap();
            sqlx::query("UPDATE pending_grabs SET heartbeat_at = 0")
                .execute(&db)
                .await
                .unwrap();
        }

        refuse_new(&db, "series").await;
        if walked_away {
            assert_eq!(grab_sweep::sweep_once(&state).await, Ok(0), "{case}");
        } else {
            let answer = confirm().await;
            let Err((status, message)) = answer else {
                panic!("the running torrent is no grab: {answer:?}");
            };
            assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
            assert!(message.contains("database is locked"), "{message}");
        }
        assert_eq!(count_series(&db).await, 0, "{case}");
        assert!(
            pending_grabs::get(&db, "pid").await.unwrap().is_some(),
            "{case}: nothing else says that the running torrent is a grab"
        );

        take_new(&db).await;
        if walked_away {
            assert_eq!(grab_sweep::sweep_once(&state).await, Ok(1), "{case}");
        } else {
            let Json(result) = confirm().await.expect("the retry commits");
            assert_eq!(result.link_status.as_deref(), Some("added"));
        }
        assert_eq!(
            grabs_of(&db).await,
            [(990_415, "[1,3]".to_string())],
            "{case}"
        );
        assert_eq!(count_series(&db).await, 1, "{case}");
        assert!(
            pending_grabs::get(&db, "pid").await.unwrap().is_none(),
            "{case}"
        );
    }
    teardown();
}

/// The same without the picker, for the series and for the grab's own row:
/// the page is not told that the release was grabbed, and grabbed again it
/// is recorded.
#[tokio::test]
async fn a_direct_grab_the_database_refused_is_not_answered_with_ok() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    anilist::clear_search_cache_for_tests();
    mount_show(&mock, "Pack Series", &[(990_415, "Pack Series", 3)]).await;

    let title = "[Group] Pack Series - 02 [1080p]";
    for table in ["series", "grabbed_torrents"] {
        let db = in_memory_pool().await;
        let client = FilesClient::listing(&["[Group] Pack Series - 02 [1080p].mkv"]);
        let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
        refuse_new(&db, table).await;

        let answer = grab_release(State(state.clone()), Json(grab_form(title, false))).await;

        let Err((status, message)) = answer else {
            panic!("{table}: answered OK with no grab: {answer:?}");
        };
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(message.contains("database is locked"), "{table}: {message}");
        assert_eq!(count_grabs(&db).await, 0, "{table}");

        take_new(&db).await;
        grab_directly_in(&state, title).await;
        assert_eq!(
            grabs_of(&db).await,
            [(990_415, "[2]".to_string())],
            "{table}"
        );
        assert_eq!(count_series(&db).await, 1, "{table}");
    }
    teardown();
}

/// A write lock held by another connection, as SQLite reports it. A series
/// refused for good is no such case: waiting for it would hold the preview
/// open forever.
#[tokio::test]
async fn only_a_busy_database_leaves_the_series_for_another_try() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    anilist::clear_search_cache_for_tests();
    mount_show(&mock, "Pack Series", &[(990_415, "Pack Series", 3)]).await;

    let dir = tempfile::TempDir::new().unwrap();
    let db = ryokan::test_support::lockable_pool(dir.path()).await;
    let state = build_test_app_state(db.clone(), None);
    let link =
        || resolve_or_add_series_for_grab(&state, NEW_PACK, true, ReleaseFiles::Listed(Vec::new()));

    let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let outcome = link().await;
    writer.rollback().await.unwrap();
    assert!(
        matches!(outcome, LibraryLinkOutcome::SeriesNotSaved { .. }),
        "{outcome:?}"
    );

    sqlx::query("CREATE UNIQUE INDEX one_format ON series(format)")
        .execute(&db)
        .await
        .unwrap();
    let other = seed_series(&db, 1, "Other Show").await;
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(other)
        .execute(&db)
        .await
        .unwrap();
    let outcome = link().await;
    assert!(
        matches!(outcome, LibraryLinkOutcome::DetailFetchFailed { .. }),
        "{outcome:?}"
    );

    sqlx::query("DROP INDEX one_format")
        .execute(&db)
        .await
        .unwrap();
    let outcome = link().await;
    teardown();
    assert!(
        matches!(outcome, LibraryLinkOutcome::AutoAdded { .. }),
        "{outcome:?}"
    );
}

/// A trilogy whose title says nothing of being one goes to the client
/// without the picker. The client's file list tells.
#[tokio::test]
async fn a_film_trilogy_grabbed_without_the_picker_links_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&koyomi_vamp()).await;

    let db = in_memory_pool().await;
    let status = grab_directly(
        &db,
        "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]",
        &[
            "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]/[nav1ko] Kizumonogatari 01 [BD 1080p AV1 10-bit OPUS] [96CA9272].mkv",
            "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]/[nav1ko] Kizumonogatari 02 [BD 1080p AV1 10-bit OPUS] [B452022D].mkv",
            "[nav1ko] Kizumonogatari [BD 1080p AV1 10-bit OPUS]/[nav1ko] Kizumonogatari 03 [BD 1080p AV1 10-bit OPUS] [FC61030C].mkv",
        ],
    )
    .await;
    teardown();
    assert_eq!(status, "holds_more");
    assert_eq!(count_series(&db).await, 0);
    assert_eq!(count_grabs(&db).await, 0);
}

/// With no file list, the episode the title names decides. A number that is
/// a film of the franchise is that film's.
#[tokio::test]
async fn with_no_file_list_the_title_says_what_the_release_holds() {
    let _gate = ENV_LOCK.lock().await;
    let mock = anilist_naming(&koyomi_vamp()).await;

    let db = in_memory_pool().await;
    let second = grab_directly(&db, "[MTBB] Kizumonogatari - 02 (BD 1080p)", &[]).await;
    assert_eq!(second, "ambiguous");
    assert_eq!(count_series(&db).await, 0);
    let unnumbered = grab_directly(&db, "[Group] Kizumonogatari (BD 1080p)", &[]).await;
    assert_eq!(unnumbered, "added");
    drop(mock);

    let _mock = anilist_naming(&film(990_010, "Paper Harbor", "Paper Harbor")).await;
    let db = in_memory_pool().await;
    let second = grab_directly(&db, "[Group] Paper Harbor - 02 (BD 1080p)", &[]).await;
    teardown();
    assert_eq!(second, "holds_more");
    assert_eq!(count_series(&db).await, 0);
}

/// AniList's first hit for `Girls und Panzer das Finale`: the third of the
/// films, between the two it lists as its neighbors.
fn das_finale_part_3() -> Film {
    let part_1 = film(
        99_938,
        "Girls und Panzer: Saishuushou 1",
        "Girls und Panzer das Finale - Part 1",
    );
    let part_2 = film(
        107_208,
        "Girls und Panzer: Saishuushou 2",
        "Girls und Panzer das Finale - Part 2",
    );
    let part_4 = film(
        132_420,
        "Girls und Panzer: Saishuushou 4",
        "Girls und Panzer das Finale - Part 4",
    );
    film(
        124_115,
        "Girls und Panzer: Saishuushou 3",
        "Girls und Panzer das Finale - Part 3",
    )
    .with("PREQUEL", part_2.with("PREQUEL", part_1))
    .with("SEQUEL", part_4)
}

/// Films of a run are numbered by their place, so `- 01` is the first film
/// and not the one episode of the third.
#[tokio::test]
async fn the_first_film_of_a_run_is_not_linked_to_the_third() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&das_finale_part_3()).await;

    for (title, answer) in [
        (
            "[SubsPlease] Girls und Panzer das Finale - 01 (1080p) [7B9F3A3C]",
            "ambiguous",
        ),
        ("[Group] Girls und Panzer das Finale - 03 (1080p)", "added"),
        (
            "[Group] Girls und Panzer das Finale Part 3 - 01 (1080p)",
            "added",
        ),
        ("[Group] Girls und Panzer das Finale (1080p)", "added"),
    ] {
        let db = in_memory_pool().await;
        let file = format!("{title}.mkv");
        let status = grab_directly(&db, title, &[&file]).await;
        assert_eq!(status, answer, "{title}");
    }
    teardown();
}

/// A pack with the third film in it is that film's: the import takes the
/// file numbered so, and auto-expand gives the fourth to its own entry. One
/// without it is not.
#[tokio::test]
async fn a_pack_of_a_run_is_linked_when_it_holds_the_film() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&das_finale_part_3()).await;

    for (films, answer) in [(3, "added"), (4, "added"), (2, "holds_more")] {
        let db = in_memory_pool().await;
        let files: Vec<String> = (1..=films)
            .map(|n| format!("[Group] Girls und Panzer das Finale - {n:02} [BD 1080p].mkv"))
            .collect();
        let files: Vec<&str> = files.iter().map(String::as_str).collect();
        let wanted: Vec<usize> = (0..files.len()).collect();
        let (status, _) = confirm(
            &db,
            "[Group] Girls und Panzer das Finale (Movie Pack) [BD 1080p]",
            &files,
            &wanted,
        )
        .await;
        assert_eq!(status.as_deref(), Some(answer), "{films} films");
    }
    teardown();
}

/// A film's own release still links: whatever lies beside the film, no
/// file is numbered as a second one.
#[tokio::test]
async fn a_films_own_batch_is_linked_with_its_extras() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&film(990_001, "Paper Harbor", "Paper Harbor")).await;

    let db = in_memory_pool().await;
    let (status, _) = confirm(
        &db,
        "[Group] Paper Harbor [BD 1080p] [Fin]",
        &[
            "[Group] Paper Harbor [BD 1080p].mkv",
            "[Group] Paper Harbor - Making Of [BD 1080p].mkv",
            "Extras/[Group] Paper Harbor - 02 [BD 1080p].mkv",
            "[Group] Paper Harbor - PV2 [BD 1080p].mkv",
        ],
        &[0, 1, 2, 3],
    )
    .await;
    teardown();
    assert_eq!(status.as_deref(), Some("added"));
    assert_eq!(count_grabs(&db).await, 1);
}

/// A number in the entry's own name is its place in a film series, which
/// is how the film's releases number it.
#[tokio::test]
async fn a_film_numbered_by_its_place_in_the_series_is_linked() {
    let _gate = ENV_LOCK.lock().await;
    let hit = film(
        990_002,
        "Tin Lantern: Kouhen",
        "Tin Lantern Chapter 2: Embers",
    );
    let _mock = anilist_naming(&hit).await;

    let db = in_memory_pool().await;
    let status = grab_directly(
        &db,
        "[Group] Tin Lantern - 02 [1080p]",
        &["[Group] Tin Lantern - 02 [1080p].mkv"],
    )
    .await;
    teardown();
    assert_eq!(status, "added");
}

/// A pack whose second film auto-expand gives to the sequel is linked to
/// the first: every file has a series to go to.
#[tokio::test]
async fn a_pack_of_two_films_is_linked_when_the_second_has_its_own_entry() {
    let _gate = ENV_LOCK.lock().await;
    let sequel = film(990_004, "Glass Orchard Part 2", "Glass Orchard Part 2");
    let hit = film(990_003, "Glass Orchard Part 1", "Glass Orchard Part 1");
    let mock = anilist_naming(&hit.with("SEQUEL", sequel)).await;

    let db = in_memory_pool().await;
    let (status, _) = confirm(
        &db,
        "[Group] Glass Orchard (Movie Pack) [BD 1080p]",
        &[
            "[Group] Glass Orchard - 01 [BD 1080p].mkv",
            "[Group] Glass Orchard - 02 [BD 1080p].mkv",
        ],
        &[0, 1],
    )
    .await;
    assert_eq!(status.as_deref(), Some("added"));
    drop(mock);
    teardown();
}

/// Grabs films whose releases write channel counts, bit depths or the film's
/// place in its series, and expects each to be linked. All but the two last
/// names are real files'. `listed` is whether the client has the file list.
async fn films_with_numbers_in_their_tags_are_linked(listed: bool) {
    let _gate = ENV_LOCK.lock().await;
    let abyss = || {
        film(
            100_643,
            "Made in Abyss: Fukaki Tamashii no Reimei",
            "Made in Abyss: Dawn of the Deep Soul",
        )
    };
    let mut answers = Vec::new();
    for (hit, name) in [
        (
            film(420, "SPRIGGAN", "SPRIGGAN"),
            "Spriggan (1998) (BDRip 1820x984p x265 HEVC TrueHD, AC3x2 5.1x2+2.0)(Dual Audio)[sxales]",
        ),
        (
            film(111_734, "Eiga Given", "Given The Movie"),
            "Given - The Movie (2020) (BDRip 1920x1080p x265 HEVC OPUS 5.1x2)(Dual Audio)[MICO XD]",
        ),
        (
            film(141_902, "ONE PIECE FILM: RED", "One Piece Film: Red"),
            "One.Piece.Film.Red.1080p.Dual.Audio.BDRip.10.bits.DD.x265-EMBER",
        ),
        (
            abyss(),
            "[Rurōni] Made in Abyss ։ Dawn of the Deep Soul (ITA BD 1080p - 5.1ch Dual Audio)",
        ),
        (
            abyss(),
            "[Anime Time] Made In Abyss Movie 3 - Dawn Of The Deep Soul (2020) [BD][Dual Audio][1080p][HEVC 10bit x265][AAC][Multi Sub]",
        ),
        (
            film(990_005, "Paper Harbor", "Paper Harbor"),
            "[Group] Paper Harbor The Movie (BD 1080p HEVC - 10 SDR)",
        ),
        (
            film(990_006, "Tin Lantern", "Tin Lantern"),
            "[Group] Tin Lantern The Movie (BD 1080p HEVC - 10 AAC)",
        ),
    ] {
        let _mock = anilist_naming(&hit).await;
        let file = format!("{name}.mkv");
        let files: &[&str] = if listed { &[&file] } else { &[] };
        let db = in_memory_pool().await;
        let status = grab_directly(&db, name, files).await;
        answers.push((name, status, count_grabs(&db).await));
    }
    teardown();
    let refused: Vec<_> = answers
        .iter()
        .filter(|(_, status, grabs)| status != "added" || *grabs != 1)
        .collect();
    assert!(refused.is_empty(), "{refused:#?}");
}

#[tokio::test]
async fn a_films_file_with_numbers_in_its_tags_is_no_later_episode() {
    films_with_numbers_in_their_tags_are_linked(true).await;
}

#[tokio::test]
async fn a_films_title_with_numbers_in_its_tags_is_no_later_episode() {
    films_with_numbers_in_their_tags_are_linked(false).await;
}

/// A film word before the number says which film it is, not that it is this
/// one: the film's own name has to follow. Three films are still three.
#[tokio::test]
async fn a_pack_of_films_numbered_as_films_is_not_linked_to_one() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&film(990_007, "Paper Harbor", "Paper Harbor")).await;

    let db = in_memory_pool().await;
    let (status, _) = confirm(
        &db,
        "[Group] Paper Harbor (Complete Movie Pack) [BD 1080p]",
        &[
            "[Group] Paper Harbor Movie 1 [BD 1080p].mkv",
            "[Group] Paper Harbor Movie 2 [BD 1080p].mkv",
            "[Group] Paper Harbor Movie 3 [BD 1080p].mkv",
        ],
        &[0, 1, 2],
    )
    .await;
    let single = grab_directly(
        &db,
        "[Group] Paper Harbor Movie 3 [BD 1080p]",
        &["[Group] Paper Harbor Movie 3 [BD 1080p].mkv"],
    )
    .await;
    teardown();
    assert_eq!(status.as_deref(), Some("holds_more"));
    assert_eq!(single, "holds_more");
    assert_eq!(count_series(&db).await, 0);
}

/// A film and the seven parts of its documentary (nyaa 1721783).
fn deep_sea_pack() -> (&'static str, Vec<String>) {
    let mut files = vec!["[DBD-Raws][深海][1080P][BDRip][HEVC-10bit][FLAC].mkv".to_string()];
    files.extend((1..=7).map(|n| {
        format!(
            "幕后纪录片/[DBD-Raws][深海][幕后纪录片][{n:02}][1080P][BDRip][HEVC-10bit][FLAC].mkv"
        )
    }));
    (
        "[DBD-Raws][深海/Deep Sea][正片+幕后纪录][1080P][BDRip][HEVC-10bit][简繁外挂][FLAC][MKV]",
        files,
    )
}

/// A film beside a numbered documentary. The file named as
/// the film is the one the import takes, and the others it leaves.
#[tokio::test]
async fn a_film_beside_a_numbered_documentary_is_linked() {
    let _gate = ENV_LOCK.lock().await;
    let hit = film(990_008, "Shen Hai", "Deep Sea").native("深海");
    let _mock = anilist_naming(&hit).await;

    let (title, files) = deep_sea_pack();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let db = in_memory_pool().await;
    let (status, _) = confirm(&db, title, &files, &[0]).await;
    teardown();
    assert_eq!(status.as_deref(), Some("added"));
    assert_eq!(count_grabs(&db).await, 1);
}

/// The page can be closed while the grab waits for the file list. The
/// client has the release by then, so it is linked all the same.
#[tokio::test]
async fn closing_the_page_during_the_wait_still_records_the_grab() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&film(990_009, "Paper Harbor", "Paper Harbor")).await;

    let db = in_memory_pool().await;
    let client = FilesClient {
        asks_without_list: 1,
        ..FilesClient::listing(&["[Group] Paper Harbor [BD 1080p].mkv"])
    };
    let asked = client.asked.clone();
    let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
    let request = tokio::spawn(grab_release(
        State(state),
        Json(grab_form("[Group] Paper Harbor [BD 1080p]", false)),
    ));
    let wait = Duration::from_millis(20);
    while asked.load(Ordering::SeqCst) == 0 {
        assert!(!request.is_finished(), "the grab never asked for its files");
        tokio::time::sleep(wait).await;
    }
    request.abort();
    assert!(
        request.await.is_err(),
        "the request ended before the page closed"
    );
    for _ in 0..500 {
        if count_grabs(&db).await > 0 {
            break;
        }
        tokio::time::sleep(wait).await;
    }
    teardown();
    assert_eq!(count_grabs(&db).await, 1);
}

/// Re:Zero 2nd Season Part 2 added on the Add New page, its metadata on the
/// way: a library and the task that fetches it, which AniList answers with
/// `answer`.
async fn adding_rezero_part_2(
    answer: ResponseTemplate,
) -> (ryokan::AppState, MockServer, tokio::task::JoinHandle<()>) {
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(answer)
        .mount(&mock)
        .await;
    // TVDB has the second season's two parts as one.
    anibridge::seed_tvdb_ranges_for_tests(&[
        (21355, 305089, 1, 1, 25),
        (108632, 305089, 2, 1, 13),
        (119661, 305089, 2, 14, 25),
    ])
    .await;
    let db = in_memory_pool().await;
    let file = "[EMBER] Re Zero kara Hajimeru Isekai Seikatsu S2 - 15.mkv";
    let state = build_test_app_state(db.clone(), Some(Arc::new(FilesClient::listing(&[file]))));
    let added = library_add::upsert_row(
        &state,
        series::SeriesCore {
            anilist_id: 119661,
            mal_id: None,
            title: REZERO_PART_2,
            title_romaji: REZERO_PART_2,
            title_english: "Re:ZERO -Starting Life in Another World- Season 2 Part 2",
            title_native: "",
            cover_url: "",
            format: "TV",
            status: "FINISHED",
            episodes: Some(12),
            season_year: Some(2021),
            end_year: Some(2021),
        },
    )
    .await
    .unwrap();
    let row = series::get_by_id(&db, added.id).await.unwrap().unwrap();
    let hydrated = library_add::start_hydration_tracked(&state, &row);
    (state, mock, hydrated)
}

const REZERO_PART_2: &str = "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2";

/// A later part grabbed on the Search page while the metadata of its add is
/// still on the way, or could not be fetched. TVDB's `S02E15` is its episode
/// 2, not an episode 15.
#[tokio::test]
async fn a_part_just_added_is_grabbed_under_its_own_episode_number() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mut detail = detail_response(119661, REZERO_PART_2);
    detail["data"]["Media"]["status"] = json!("FINISHED");
    for (case, answer) in [
        (
            "on the way",
            ResponseTemplate::new(200)
                .set_body_json(detail)
                .set_delay(Duration::from_millis(700)),
        ),
        ("refused", ResponseTemplate::new(404)),
    ] {
        let (state, _mock, hydrated) = adding_rezero_part_2(answer).await;
        let title = "[EMBER] Re:Zero kara Hajimeru Isekai Seikatsu S02E15 [Episode-40] [1080p] [HEVC WEBRip] (Re:Zero - Starting Life in Another World)";
        let status = grab_directly_in(&state, title).await;
        hydrated.abort();
        teardown();
        assert_eq!(status, "linked", "{case}");
        let grabbed: String = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(grabbed, "[2]", "{case}");
        assert_eq!(series_ids(&state.db).await, [119661], "{case}");
    }
}

/// The grab's episode list, and the episodes that count as downloading.
async fn claimed(db: &sqlx::SqlitePool, series_id: i64) -> (String, Vec<i32>) {
    let list = sqlx::query_scalar("SELECT episode_numbers FROM grabbed_torrents")
        .fetch_one(db)
        .await
        .unwrap();
    let coming = ryokan::models::episode_tags::downloading_episodes(db, series_id).await;
    let mut coming: Vec<i32> = coming.into_iter().collect();
    coming.sort_unstable();
    (list, coming)
}

/// Grabbed on the Search page with the metadata later than the grab waits.
/// Once it is in, the search that follows an add has to find the episode
/// downloading, or it takes it again.
#[tokio::test]
async fn a_grab_made_before_the_metadata_is_in_gets_its_episodes_with_it() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = al_mock_server().await;
    for (al_id, name, episodes, title, start, expected) in [
        (
            154587,
            "Sousou no Frieren",
            28,
            "[SubsPlease] Sousou no Frieren - 05 (1080p) [ABCD1234].mkv",
            (0, None),
            5,
        ),
        (
            119661,
            REZERO_PART_2,
            12,
            "[EMBER] Re:Zero kara Hajimeru Isekai Seikatsu S02E15 [Episode-40] [1080p] [HEVC WEBRip] (Re:Zero - Starting Life in Another World)",
            (38, Some((2, 13))),
            2,
        ),
    ] {
        let db = in_memory_pool().await;
        let id = seed_series(&db, al_id, name).await;
        sqlx::query("UPDATE series SET format = 'TV', episodes = ? WHERE id = ?")
            .bind(episodes)
            .bind(id)
            .execute(&db)
            .await
            .unwrap();
        let fetching = library_add::begin_fetch_for_tests(&db, id);
        assert_eq!(grab_directly(&db, title, &[title]).await, "linked");
        assert_eq!(claimed(&db, id).await, ("[]".into(), vec![]), "{title}");

        let (offset, tag_season) = start;
        sqlx::query(
            "UPDATE series SET cumulative_prior_episodes = ?, cumulative_offset_source = 'rule', \
             cumulative_offset_season = ?, cumulative_offset_season_prior = ?, \
             cumulative_offset_known = 1 WHERE id = ?",
        )
        .bind(offset)
        .bind(tag_season.map(|(season, _)| season))
        .bind(tag_season.map(|(_, prior)| prior))
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        fetching.done().await;
        let list = format!("[{expected}]");
        assert_eq!(claimed(&db, id).await, (list, vec![expected]), "{title}");
    }
    teardown();
}

/// A library with one TV series in it.
async fn holding_series(al_id: i64, name: &str, episodes: i32) -> (sqlx::SqlitePool, i64) {
    let db = in_memory_pool().await;
    let id = seed_series(&db, al_id, name).await;
    sqlx::query("UPDATE series SET format = 'TV', status = 'FINISHED', episodes = ? WHERE id = ?")
        .bind(episodes)
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    (db, id)
}

/// A pack that names no range, grabbed on the Search page with the picker
/// off. Its episodes have to count as downloading at once, or a search takes
/// them again before the client has listed the files.
#[tokio::test]
async fn a_pack_with_no_range_is_grabbed_for_every_episode() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = al_mock_server().await;
    let title = "[BlackRabbit] Frieren - Beyond Journey's End (2023) - S01 [Bluray-1080p][Opus 2.0][Dual Audio][AV1]";
    let every: Vec<i32> = (1..=28).collect();
    let list = json!(every).to_string();
    for being_added in [false, true] {
        let (db, id) = holding_series(154587, "Frieren: Beyond Journey's End", 28).await;
        let fetching = being_added.then(|| library_add::begin_fetch_for_tests(&db, id));
        let client = FilesClient::listing(&[]);
        let state = build_test_app_state(db.clone(), Some(Arc::new(client)));
        assert_eq!(send_directly(&state, title, true).await, "linked");
        if let Some(fetching) = fetching {
            assert_eq!(claimed(&db, id).await, ("[]".into(), vec![]));
            fetching.done().await;
        }
        assert_eq!(
            claimed(&db, id).await,
            (list.clone(), every.clone()),
            "being added: {being_added}"
        );
    }
    teardown();
}

/// `Show [BD]` says neither that it is a pack nor which episodes it has. The
/// client's file list does.
#[tokio::test]
async fn a_season_that_does_not_read_as_a_pack_gets_its_episodes_from_its_files() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = al_mock_server().await;
    let (db, id) = holding_series(990_500, "Paper Harbor", 12).await;
    let detail = season_detail(&[(990_500, "Paper Harbor")], 0);
    metadata_cache::upsert(&db, id, 990_500, None, &detail)
        .await
        .unwrap();
    let title = "[Group] Paper Harbor [BD 1080p]";
    let files: Vec<String> = (1..=12)
        .map(|n| format!("{title}/[Group] Paper Harbor - {n:02} [BD 1080p].mkv"))
        .collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    assert_eq!(grab_directly(&db, title, &files).await, "linked");
    let every: Vec<i32> = (1..=12).collect();
    let mut recorded = claimed(&db, id).await;
    for _ in 0..100 {
        if recorded.1 == every {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        recorded = claimed(&db, id).await;
    }
    teardown();
    assert_eq!(recorded, (json!(every).to_string(), every));
}

/// The episodes a pack linked to a series of the library is grabbed for.
async fn pack_episodes(db: &sqlx::SqlitePool, title: &str) -> Vec<i32> {
    let state = build_test_app_state(db.clone(), None);
    let files = ReleaseFiles::Listed(vec![]);
    match resolve_or_add_series_for_grab(&state, title, true, files).await {
        LibraryLinkOutcome::LinkedExisting {
            episode_numbers, ..
        } => episode_numbers,
        other => panic!("{title}: {other:?}"),
    }
}

/// A pack that may hold less than its series claims no more than its title
/// says, or nothing: an episode no download brings would read as downloading
/// and no search would take it.
#[tokio::test]
async fn a_pack_that_may_be_less_than_its_series_does_not_claim_it_whole() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (1735, 79824, 1, 1, 32),
        (1735, 79824, 2, -31, 21),
        (1735, 79824, 3, -52, 18),
    ])
    .await;

    // One season of a show that AniList has as one entry.
    let (db, _) = holding_series(1735, "Naruto Shippuden", 500).await;
    let title = "[BlackRabbit] Naruto Shippuden (2007) - S01 [DVD-480p][Opus 2.0][Dual Audio][AV1]";
    assert_eq!(
        pack_episodes(&db, title).await,
        (1..=32).collect::<Vec<i32>>()
    );

    // Discs of it, one or a few.
    let (db, _) = holding_series(20920, "DanMachi", 13).await;
    let title = "[BlurayDesuYo] DanMachi - Vol. 2 (BD 1920x1080 10bit FLAC)";
    assert!(pack_episodes(&db, title).await.is_empty());
    let (db, _) = holding_series(180516, "Umamusume: Cinderella Gray", 13).await;
    let title = "Uma Musume Cinderella Gray S01 1080p BDRip DDP5.1 x264 (Vol 1-3) (Multi-Subs) (Umamusume: Cinderella Gray)";
    assert!(pack_episodes(&db, title).await.is_empty());

    // A part of a season that AniList has not split.
    let (db, _) = holding_series(1, "Show Title", 24).await;
    let title = "[Group] Show Title S01 Part 1 [BD 1080p]";
    assert!(pack_episodes(&db, title).await.is_empty());

    // A season its first part may be all there is of, for the second part.
    let (db, id) = holding_series(119661, REZERO_PART_2, 12).await;
    sqlx::query(
        "UPDATE series SET cumulative_prior_episodes = 38, cumulative_offset_source = 'rule', \
         cumulative_offset_season = 2, cumulative_offset_season_prior = 13, \
         cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    let title = "[Group] Re:Zero kara Hajimeru Isekai Seikatsu S02 [BD 1080p]";
    assert!(pack_episodes(&db, title).await.is_empty());

    // A range the series has no place for.
    let (db, _) = holding_series(2, "Show Title 2nd Season", 13).await;
    let title = "[Group] Show Title S2 - 12~24 [1080p]";
    assert!(pack_episodes(&db, title).await.is_empty());

    // The show's specials.
    let (db, id) = holding_series(3, "Show Title", 12).await;
    let title = "[Group] Show Title S00 [BD 1080p]";
    assert!(pack_episodes(&db, title).await.is_empty());

    // Not the episodes that have not aired.
    let mut airing = season_detail(&[(3, "Show Title")], 0);
    airing.status = "RELEASING".into();
    airing.next_airing_episode = Some(9);
    metadata_cache::upsert(&db, id, 3, None, &airing)
        .await
        .unwrap();
    sqlx::query("UPDATE series SET status = 'RELEASING' WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    let title = "[Group] Show Title S01 [1080p]";
    assert_eq!(
        pack_episodes(&db, title).await,
        (1..=8).collect::<Vec<i32>>()
    );
    teardown();
}

/// A series added again has its metadata, so nothing waits for the fetch
/// that add starts.
#[tokio::test]
async fn a_series_that_has_its_metadata_is_not_held_back() {
    let _gate = ENV_LOCK.lock().await;
    let mock = al_mock_server().await;
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(404).set_delay(Duration::from_secs(20)))
        .mount(&mock)
        .await;
    let db = in_memory_pool().await;
    let id = seed_series(&db, 154587, "Sousou no Frieren").await;
    sqlx::query(
        "UPDATE series SET format = 'TV', episodes = 28, cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    let detail = season_detail(&[(154587, "Sousou no Frieren")], 0);
    metadata_cache::upsert(&db, id, 154587, None, &detail)
        .await
        .unwrap();
    let title = "[SubsPlease] Sousou no Frieren - 05 (1080p) [ABCD1234].mkv";
    let state = build_test_app_state(db.clone(), Some(Arc::new(FilesClient::listing(&[title]))));
    let row = series::get_by_id(&db, id).await.unwrap().unwrap();
    let hydrated = library_add::start_hydration_tracked(&state, &row);
    assert_eq!(grab_directly_in(&state, title).await, "linked");
    assert!(!hydrated.is_finished());
    hydrated.abort();
    teardown();
    assert_eq!(claimed(&db, id).await, ("[5]".into(), vec![5]));
}

// ─── The same, up to what the import lands ──────────────────────────

/// A media root and the database of its library, with post-processing on.
struct Library {
    db: sqlx::SqlitePool,
    root: tempfile::TempDir,
}

/// What the file of a film already in the library holds.
const OWN_FILE: &str = "the library's own file";

impl Library {
    async fn empty() -> Self {
        let library = Self {
            db: in_memory_pool().await,
            root: tempfile::TempDir::new().unwrap(),
        };
        sqlx::query(
            "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
             VALUES (1, 1, ?1, 'hardlink') \
             ON CONFLICT(id) DO UPDATE SET post_processing_enabled = 1, media_root = ?1, \
             post_processing_mode = 'hardlink'",
        )
        .bind(library.root.path().to_string_lossy().to_string())
        .execute(&library.db)
        .await
        .unwrap();
        library
    }

    /// With `film` in it: its file, and its metadata as its first refresh
    /// leaves it.
    async fn holding(film: &Film) -> Self {
        let library = Self::empty().await;
        let id = seed_series(&library.db, film.id, film.english).await;
        // Named as an import names them, which writes no colon.
        let folder = film.english.replace(':', "");
        let name = film.english.replace(':', "_");
        sqlx::query(
            "UPDATE series SET format = 'MOVIE', episodes = 1, title_romaji = ?, \
             title_english = ?, folder_name = ? WHERE id = ?",
        )
        .bind(film.romaji)
        .bind(film.english)
        .bind(&folder)
        .bind(id)
        .execute(&library.db)
        .await
        .unwrap();
        let folder = library.root.path().join(folder).join("Season 01");
        std::fs::create_dir_all(&folder).unwrap();
        let file = format!("{name} - S01E01 - {name}.mkv");
        std::fs::write(folder.join(file), OWN_FILE).unwrap();
        let row = series::get_by_id(&library.db, id).await.unwrap().unwrap();
        ryokan::services::metadata_sync::refresh_series_metadata(&library.db, &row, false)
            .await
            .unwrap();
        library
    }

    /// Grabs `title` on the Search page, through the picker with `wanted`
    /// ticked or directly, and imports the download: the answer's
    /// `link_status`.
    async fn grab(&self, title: &str, files: &[&str], wanted: Option<&[usize]>) -> String {
        self.grab_sized(title, files, &[], wanted).await
    }

    /// [`Self::grab`] with the size the client gives for each file, by which
    /// the import tells a film from what lies beside it.
    async fn grab_sized(
        &self,
        title: &str,
        files: &[&str],
        sizes: &[i64],
        wanted: Option<&[usize]>,
    ) -> String {
        // The import routes a pack once an hour, told by its grab's id, hash
        // and second, which two tests' grabs can share.
        logger::clear_windows_for_tests();
        let download = tempfile::TempDir::new().unwrap();
        let taken = wanted.map_or_else(|| (0..files.len()).collect(), <[usize]>::to_vec);
        for index in &taken {
            let file = download.path().join(files[*index]);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, files[*index]).unwrap();
        }
        let client = FilesClient {
            finished: Some((download.path().to_path_buf(), taken)),
            sizes: sizes.to_vec(),
            ..FilesClient::listing(files)
        };
        let state = build_test_app_state(self.db.clone(), Some(Arc::new(client)));
        let status = match wanted {
            Some(wanted) => confirm_in(&state, title, files, wanted).await.0.unwrap(),
            None => grab_directly_in(&state, title).await,
        };
        // The import routes a pack by the cached metadata, which an added
        // series gets from a task of its own.
        for _ in 0..500 {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM grabbed_torrents g WHERE NOT EXISTS \
                 (SELECT 1 FROM series_metadata_cache m WHERE m.series_id = g.series_id)",
            )
            .fetch_one(&self.db)
            .await
            .unwrap();
            if waiting == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for _ in 0..2 {
            ryokan::services::post_processing::run_once(&state).await;
        }
        status
    }

    /// Every video on disk: its series' folder, and what it holds, which
    /// for an imported one is the name it was downloaded as.
    fn videos(&self) -> Vec<(String, String)> {
        fn walk(folder: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, found);
                } else if path.extension().is_some_and(|e| e == "mkv" || e == "mp4") {
                    found.push(path);
                }
            }
        }
        let mut found = Vec::new();
        walk(self.root.path(), &mut found);
        let mut videos: Vec<_> = found
            .iter()
            .map(|path| {
                let inside = path.strip_prefix(self.root.path()).unwrap();
                let folder = inside.components().next().unwrap().as_os_str();
                (
                    folder.to_string_lossy().to_string(),
                    std::fs::read_to_string(path).unwrap(),
                )
            })
            .collect();
        videos.sort();
        videos
    }
}

/// The second of the das Finale films.
fn das_finale_part_2() -> Film {
    let part_1 = film(
        99_938,
        "Girls und Panzer: Saishuushou 1",
        "Girls und Panzer das Finale - Part 1",
    );
    let part_3 = film(
        124_115,
        "Girls und Panzer: Saishuushou 3",
        "Girls und Panzer das Finale - Part 3",
    );
    film(
        107_208,
        "Girls und Panzer: Saishuushou 2",
        "Girls und Panzer das Finale - Part 2",
    )
    .with("PREQUEL", part_1)
    .with("SEQUEL", part_3)
}

/// The first of them. AniList lists only the second beside it.
fn das_finale_part_1() -> Film {
    let part_2 = das_finale_part_2();
    film(
        99_938,
        "Girls und Panzer: Saishuushou 1",
        "Girls und Panzer das Finale - Part 1",
    )
    .with("SEQUEL", part_2)
}

/// Films ticked in a pack, and those that land, as `(part, film)`. A pick
/// that lands none is refused.
type Pick<'a> = (&'a [usize], &'a [(usize, usize)]);

/// Picks films out of a pack of the first `films` das Finale films, whose
/// match is `hit`.
async fn pick_das_finale_films(hit: Film, films: usize, in_library: bool, picks: &[Pick<'_>]) {
    let entry = |n: usize| format!("Girls und Panzer das Finale - Part {n}");
    let name = |n: usize| format!("[Group] Girls und Panzer das Finale - {n:02} [BD 1080p].mkv");
    let entries: Vec<String> = (1..=films).map(entry).collect();
    let files: Vec<(String, i64)> = (1..=films).map(|n| (name(n), 1_000)).collect();
    let title = "[Group] Girls und Panzer das Finale (Movie Pack) [BD 1080p]";
    pick_films(hit, title, &entries, &files, in_library, picks).await;
}

/// Picks films out of the pack `title`, whose match is `hit`. `files` are
/// the films in order, each with its size, and `entries` their titles.
async fn pick_films(
    hit: Film,
    title: &str,
    entries: &[String],
    files: &[(String, i64)],
    in_library: bool,
    picks: &[Pick<'_>],
) {
    let _gate = ENV_LOCK.lock().await;
    let _mock = anilist_naming(&hit).await;
    // A folder leaves some of a title's punctuation out.
    let words = |name: &str| -> String { name.chars().filter(|c| c.is_alphanumeric()).collect() };
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    let sizes: Vec<i64> = files.iter().map(|(_, size)| *size).collect();
    let mut wrong = Vec::new();
    for (ticked, lands) in picks {
        let library = match in_library {
            true => Library::holding(&hit).await,
            false => Library::empty().await,
        };
        let before = count_series(&library.db).await;
        let wanted: Vec<usize> = ticked.iter().map(|film| film - 1).collect();
        let status = library
            .grab_sized(title, &names, &sizes, Some(&wanted))
            .await;
        let mut expected: Vec<(String, String)> = lands
            .iter()
            .map(|(part, film)| (words(&entries[part - 1]), names[film - 1].to_string()))
            .collect();
        if in_library
            && !lands
                .iter()
                .any(|(part, _)| entries[part - 1] == hit.english)
        {
            expected.push((words(hit.english), OWN_FILE.to_string()));
        }
        expected.sort();
        let mut landed: Vec<(String, String)> = library
            .videos()
            .into_iter()
            .map(|(folder, held)| (words(&folder), held))
            .collect();
        landed.sort();
        let refused = status == "holds_more";
        let nothing_new =
            count_series(&library.db).await == before && count_grabs(&library.db).await == 0;
        if landed != expected || refused != lands.is_empty() || (refused && !nothing_new) {
            wrong.push((ticked, status, landed));
        }
    }
    teardown();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The pack holds the match's own film, so its numbers count the films. A
/// film ticked without that one is no episode 1 of the match.
#[tokio::test]
async fn a_film_picked_from_a_runs_pack_is_not_added_as_another() {
    let hit = das_finale_part_3();
    let refused: [&[usize]; 3] = [&[1], &[1, 2], &[4]];
    pick_das_finale_films(hit, 4, false, &refused.map(|ticked| (ticked, &[][..]))).await;
}

#[tokio::test]
async fn a_film_picked_from_a_runs_pack_does_not_replace_another() {
    let hit = das_finale_part_3();
    let refused: [&[usize]; 3] = [&[1], &[1, 2], &[4]];
    pick_das_finale_films(hit, 4, true, &refused.map(|ticked| (ticked, &[][..]))).await;
}

const WITH_THE_THIRD: [Pick; 2] = [(&[3], &[(3, 3)]), (&[1, 2, 3, 4], &[(3, 3), (4, 4)])];

#[tokio::test]
async fn the_matchs_own_film_picked_from_a_runs_pack_is_imported() {
    pick_das_finale_films(das_finale_part_3(), 4, false, &WITH_THE_THIRD).await;
}

#[tokio::test]
async fn the_library_films_own_file_picked_from_a_runs_pack_is_imported() {
    pick_das_finale_films(das_finale_part_3(), 4, true, &WITH_THE_THIRD).await;
}

/// The match is the last film of the pack, so no number is past its own.
const OF_TWO_FILMS: [Pick; 3] = [(&[1], &[]), (&[2], &[(2, 2)]), (&[1, 2], &[(2, 2)])];

#[tokio::test]
async fn a_pack_that_ends_on_the_match_is_read_the_same_way() {
    pick_das_finale_films(das_finale_part_2(), 2, false, &OF_TWO_FILMS).await;
}

#[tokio::test]
async fn a_pack_that_ends_on_the_library_film_is_read_the_same_way() {
    pick_das_finale_films(das_finale_part_2(), 2, true, &OF_TWO_FILMS).await;
}

/// The match's own film ticked is enough, though auto-expand can't tell
/// whose the later ones are.
const OF_MORE_FILMS: [Pick; 3] = [(&[2], &[(2, 2)]), (&[1, 2], &[(2, 2)]), (&[2, 4], &[])];

#[tokio::test]
async fn the_matchs_own_film_is_imported_whatever_else_the_pack_holds() {
    pick_das_finale_films(das_finale_part_2(), 4, false, &OF_MORE_FILMS).await;
}

#[tokio::test]
async fn the_library_films_own_file_is_imported_whatever_else_the_pack_holds() {
    pick_das_finale_films(das_finale_part_2(), 4, true, &OF_MORE_FILMS).await;
}

/// The same for the first film, whose number is any entry's first episode.
#[tokio::test]
async fn the_first_film_picked_from_a_runs_pack_is_imported() {
    let ticks: [Pick; 3] = [(&[1], &[(1, 1)]), (&[2], &[]), (&[1, 2, 3], &[])];
    pick_das_finale_films(das_finale_part_1(), 3, true, &ticks).await;
}

/// A series' episodes are no run of films, though one has the film's number.
#[tokio::test]
async fn a_series_episode_with_the_films_number_is_not_the_film() {
    let _gate = ENV_LOCK.lock().await;
    let mut hit = film(990_021, "Tin Lantern Movie 3", "Tin Lantern Movie 3");
    let mut series = film(990_020, "Tin Lantern", "Tin Lantern");
    series.episodes = 12;
    hit = hit.with("PARENT", series);
    let _mock = anilist_naming(&hit).await;

    let mut files: Vec<String> = (1..=12)
        .map(|n| format!("[Group] Tin Lantern - {n:02} [BD 1080p].mkv"))
        .collect();
    files.push("[Group] Tin Lantern Movie 3 [BD 1080p].mkv".to_string());
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let library = Library::holding(&hit).await;
    let title = "[Group] Tin Lantern Movie 3 + TV [BD 1080p]";
    let status = library.grab(title, &files, Some(&[2])).await;
    teardown();
    assert_eq!(status, "holds_more");
    let own = (hit.english.to_string(), OWN_FILE.to_string());
    assert_eq!(library.videos(), [own]);
}

/// A film grabbed by itself is told from the one in the library by the same
/// number.
#[tokio::test]
async fn the_first_film_of_a_run_does_not_replace_the_third() {
    let _gate = ENV_LOCK.lock().await;
    let hit = das_finale_part_3();
    let _mock = anilist_naming(&hit).await;

    let part_3 = hit.english.to_string();
    let first = "[SubsPlease] Girls und Panzer das Finale - 01 (1080p) [7B9F3A3C].mkv";
    let library = Library::holding(&hit).await;
    let status = library.grab(first, &[first], None).await;
    assert_eq!(status, "ambiguous");
    assert_eq!(library.videos(), [(part_3.clone(), OWN_FILE.to_string())]);

    let third = "[Group] Girls und Panzer das Finale - 03 (1080p).mkv";
    let status = library.grab(third, &[third], None).await;
    teardown();
    assert_eq!(status, "linked");
    assert_eq!(library.videos(), [(part_3, third.to_string())]);
}

/// Only the documentaries of a film's pack ticked: the file named as the
/// film is no reason to link what doesn't hold it.
#[tokio::test]
async fn a_films_documentaries_picked_without_the_film_are_not_linked() {
    let _gate = ENV_LOCK.lock().await;
    let hit = film(990_008, "Shen Hai", "Deep Sea").native("深海");
    let _mock = anilist_naming(&hit).await;

    let (title, files) = deep_sea_pack();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let db = in_memory_pool().await;
    let (status, _) = confirm(&db, title, &files, &[1, 2, 3, 4, 5, 6, 7]).await;
    teardown();
    assert_eq!(status.as_deref(), Some("holds_more"));
    assert_eq!(count_series(&db).await, 0);
}

/// A film in the library is judged by its cached metadata, so its pack is
/// linked with AniList down.
#[tokio::test]
async fn a_library_films_pack_is_linked_with_anilist_down() {
    let _gate = ENV_LOCK.lock().await;
    let hit = film(990_008, "Shen Hai", "Deep Sea").native("深海");
    let mock = anilist_naming(&hit).await;
    let library = Library::holding(&hit).await;
    drop(mock);
    teardown();

    let (title, files) = deep_sea_pack();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let (status, _) = confirm(&library.db, title, &files, &[0]).await;
    assert_eq!(status.as_deref(), Some("linked"));
}

/// The film numbered `n` of a run, with the ones around it. `run` is each
/// film's AniList id, romaji and English title.
fn film_of(run: &[(i64, &'static str, &'static str)], n: usize) -> Film {
    let bare = |n: usize| {
        let (id, romaji, english) = run[n - 1];
        film(id, romaji, english)
    };
    let mut hit = bare(n);
    if n > 1 {
        let before = bare(n - 1).with("SEQUEL", bare(n));
        hit = hit.with("PREQUEL", before);
    }
    if n < run.len() {
        let mut after = bare(n + 1).with("PREQUEL", bare(n));
        if n + 1 < run.len() {
            after = after.with("SEQUEL", bare(n + 2));
        }
        hit = hit.with("SEQUEL", after);
    }
    hit
}

const DIGIMON_TRI: [(i64, &str, &str); 5] = [
    (
        20802,
        "Digimon Adventure tri. 1: Saikai",
        "Digimon Adventure tri. Chapter 1: Reunion",
    ),
    (
        21500,
        "Digimon Adventure tri. 2: Ketsui",
        "Digimon Adventure tri. Chapter 2: Determination",
    ),
    (
        21596,
        "Digimon Adventure tri. 3: Kokuhaku",
        "Digimon Adventure tri. Chapter 3: Confession",
    ),
    (
        97734,
        "Digimon Adventure tri. 4: Soushitsu",
        "Digimon Adventure tri. Chapter 4: Loss",
    ),
    (
        98402,
        "Digimon Adventure tri. 5: Kyousei",
        "Digimon Adventure tri. Chapter 5: Coexistance",
    ),
];

/// The files of a real pack with their sizes (the AnimeTosho corpus,
/// 431626). No number is read out of these names, and the third film is the
/// biggest, which the import takes for the film when it is ticked alone.
const DIGIMON_TRI_FILES: [(&str, i64); 5] = [
    (
        "[Cleo]Digimon_Adventure_tri_1_Saikai_(Dual Audio_10bit_BD1080p_x265).mkv",
        1_530_604_869,
    ),
    (
        "[Cleo]Digimon_Adventure_tri_2_Ketsui_(Dual Audio_10bit_BD1080p_x265).mkv",
        1_385_457_422,
    ),
    (
        "[Cleo]Digimon_Adventure_tri_3_Kokuhaku_(Dual Audio_10bit_BD1080p_x265).mkv",
        1_571_242_066,
    ),
    (
        "[Cleo]Digimon_Adventure_tri_4_Soushitsu_(Dual Audio_10bit_BD1080p_x265).mkv",
        1_422_019_595,
    ),
    (
        "[Cleo]Digimon_Adventure_tri_5_Kyousei_(Dual Audio_10bit_BD1080p_x265).mkv",
        1_379_438_939,
    ),
];

async fn pick_digimon_films(hit: usize, in_library: bool, picks: &[Pick<'_>]) {
    let entries = DIGIMON_TRI.map(|(_, _, english)| english.to_string());
    let files = DIGIMON_TRI_FILES.map(|(name, size)| (name.to_string(), size));
    let title =
        "[Cleo] Digimon Adventures Tri Movies  [Movie Pack][Dual Audio 10bit BD1080p][HEVC-x265]";
    let hit = film_of(&DIGIMON_TRI, hit);
    pick_films(hit, title, &entries, &files, in_library, picks).await;
}

/// No file has a number to go by, but the match's own is told by its name.
/// Left unticked, what is ticked is another film.
#[tokio::test]
async fn a_film_with_no_number_picked_from_a_runs_pack_is_not_added_as_another() {
    pick_digimon_films(1, false, &[(&[3], &[]), (&[2], &[]), (&[3, 4], &[])]).await;
}

#[tokio::test]
async fn a_film_with_no_number_picked_from_a_runs_pack_does_not_replace_another() {
    for match_ in [1, 2, 4] {
        pick_digimon_films(match_, true, &[(&[3], &[])]).await;
    }
}

const WITH_THE_FIRST: [Pick; 2] = [(&[1], &[(1, 1)]), (&[1, 2, 3, 4, 5], &[(1, 1)])];

#[tokio::test]
async fn the_matchs_own_film_with_no_number_is_imported() {
    pick_digimon_films(1, false, &WITH_THE_FIRST).await;
}

#[tokio::test]
async fn the_library_films_own_file_with_no_number_is_imported() {
    pick_digimon_films(1, true, &WITH_THE_FIRST).await;
    pick_digimon_films(4, true, &[(&[4], &[(4, 4)])]).await;
}

const PERSONA_3: [(i64, &str, &str); 4] = [
    (
        14407,
        "PERSONA 3 THE MOVIE: #1 Spring of Birth",
        "Persona 3 the Movie: #1 Spring of Birth",
    ),
    (
        20736,
        "PERSONA 3 THE MOVIE: #2 Midsummer Knight's Dream",
        "Persona 3 the Movie: #2 Midsummer Knight's Dream",
    ),
    (
        20737,
        "PERSONA 3 THE MOVIE: #3 Falling Down",
        "Persona 3 the Movie: #3 Falling Down",
    ),
    (
        21248,
        "PERSONA 3 THE MOVIE: #4 Winter of Rebirth",
        "Persona 3 the Movie: #4 Winter of Rebirth",
    ),
];

/// `titled`: each file carries its film's title behind its number.
async fn pick_persona_films(hit: usize, titled: bool, in_library: bool, picks: &[Pick<'_>]) {
    let entries = PERSONA_3.map(|(_, _, english)| english.to_string());
    let files: Vec<(String, i64)> = PERSONA_3
        .iter()
        .enumerate()
        .map(|(i, (_, _, english))| {
            let film = english.split_once("#").unwrap().1;
            let subtitle = match titled {
                true => format!(" - {}", &film[2..]),
                false => String::new(),
            };
            let name = format!(
                "[Group] Persona 3 the Movie - {:02}{subtitle} [BD 1080p].mkv",
                i + 1
            );
            (name, 1_000)
        })
        .collect();
    let title =
        "[CBM] Persona 3 the Movie 1-4 Complete (English Subtitled) [BDRip 1080p H.265 10bit]";
    let hit = film_of(&PERSONA_3, hit);
    pick_films(hit, title, &entries, &files, in_library, picks).await;
}

/// The 3 of the show's name is not the first film's place, so `- 03` is not
/// the first film.
const OF_PERSONA_1: [Pick; 3] = [(&[1], &[(1, 1)]), (&[3], &[]), (&[1, 3], &[])];

#[tokio::test]
async fn a_number_of_the_shows_name_adds_no_film_as_another() {
    pick_persona_films(1, false, false, &OF_PERSONA_1).await;
}

#[tokio::test]
async fn a_number_of_the_shows_name_replaces_no_film_with_another() {
    pick_persona_films(1, false, true, &OF_PERSONA_1).await;
}

#[tokio::test]
async fn a_films_place_beside_a_number_of_the_shows_name_is_read() {
    pick_persona_films(2, false, false, &[(&[2], &[(2, 2)]), (&[3], &[])]).await;
    pick_persona_films(3, false, true, &[(&[3], &[(3, 3)]), (&[1], &[])]).await;
}

/// A film ticked without the match's own goes to its own entry when its name
/// says which that is.
#[tokio::test]
async fn a_film_named_with_its_title_goes_to_its_own_entry() {
    pick_persona_films(1, true, true, &[(&[1], &[(1, 1)]), (&[3], &[(3, 3)])]).await;
}

/// Two films whose names differ by how often they have a word.
const BOCCHI_RE: [(i64, &str, &str); 2] = [
    (
        165253,
        "Bocchi the Rock! Re:",
        "BOCCHI THE ROCK! Recap Part 1",
    ),
    (
        171099,
        "Bocchi the Rock! Re:Re:",
        "BOCCHI THE ROCK! Recap Part 2",
    ),
];

/// The files are a real pack's (the AnimeTosho corpus, 562978).
async fn pick_bocchi_films(hit: usize, in_library: bool, picks: &[Pick<'_>]) {
    let entries = BOCCHI_RE.map(|(_, _, english)| english.to_string());
    let files = [
        "Bocchi the Rock! Re (2024).mkv",
        "Bocchi the Rock! Re Re (2024).mkv",
    ]
    .map(|name| (name.to_string(), 1_000));
    let title = match hit {
        1 => "[Group] Bocchi the Rock! Re [Movie 1-2] [BD 1080p]",
        _ => "[Group] Bocchi the Rock! Re Re [Movie 1-2] [BD 1080p]",
    };
    let hit = film_of(&BOCCHI_RE, hit);
    pick_films(hit, title, &entries, &files, in_library, picks).await;
}

#[tokio::test]
async fn a_film_that_says_a_word_twice_does_not_replace_the_one_that_says_it_once() {
    let picks: [Pick; 3] = [(&[1], &[(1, 1)]), (&[2], &[]), (&[1, 2], &[(1, 1)])];
    pick_bocchi_films(1, true, &picks).await;
}

#[tokio::test]
async fn a_film_that_says_a_word_once_is_not_added_as_the_one_that_says_it_twice() {
    pick_bocchi_films(2, false, &[(&[2], &[(2, 2)]), (&[1], &[])]).await;
}

const GUNDAM: [(i64, &str, &str); 3] = [
    (1090, "Kidou Senshi Gundam I", "Mobile Suit Gundam I"),
    (
        1091,
        "Kidou Senshi Gundam II: Ai Senshi-hen",
        "Mobile Suit Gundam II: Soldiers of Sorrow",
    ),
    (
        1092,
        "Kidou Senshi Gundam III: Meguriai Sora-hen",
        "Mobile Suit Gundam III: Encounters in Space",
    ),
];

/// Picks films for the first of the run, whose titles have Roman numerals.
async fn pick_gundam_films(title: &str, files: &[&str], in_library: bool, picks: &[Pick<'_>]) {
    let entries = GUNDAM.map(|(_, _, english)| english.to_string());
    let files: Vec<_> = files.iter().map(|name| (name.to_string(), 1_000)).collect();
    let hit = film_of(&GUNDAM, 1);
    pick_films(hit, title, &entries, &files, in_library, picks).await;
}

/// The files of a real pack (the AnimeTosho corpus, 582991). No title of the
/// films has the year, so none of them is known by its name.
#[tokio::test]
async fn a_film_with_a_roman_numeral_does_not_replace_the_first() {
    let files = [
        "Mobile Suit Gundam 0079 Movie Ⅰ(720x480 H264 AAC).mp4",
        "Mobile Suit Gundam 0079 Movie  II (720x480 H264 AAC).mp4",
        "Mobile Suit Gundam 0079 Movie  III (720x480 H264 AAC).mp4",
        "Mobile Suit Gundam_ Char's Counterattack.mkv",
        "Trailer.mkv",
    ];
    let title = "Mobile Suit Gundam Film I-III dvdrip (jap audio eng sub)";
    let picks: [Pick; 4] = [
        (&[1], &[(1, 1)]),
        (&[2], &[]),
        (&[3], &[]),
        (&[1, 2, 3, 4, 5], &[]),
    ];
    pick_gundam_films(title, &files, true, &picks).await;
}

#[tokio::test]
async fn a_film_with_a_roman_numeral_is_not_added_as_the_first() {
    let films = [
        "[Group] Mobile Suit Gundam Movie I [BD 1080p].mkv",
        "[Group] Mobile Suit Gundam Movie II [BD 1080p].mkv",
    ];
    let title = "[Group] Mobile Suit Gundam (Movie Pack) [BD 1080p]";
    let picks: [Pick; 2] = [(&[1], &[(1, 1)]), (&[2], &[])];
    pick_gundam_films(title, &films, false, &picks).await;
}

/// Two halves of a film, which AniList's titles count only in words.
const FREE_FINAL_STROKE: [(i64, &str, &str); 2] = [
    (
        107203,
        "Free!: the Final Stroke - Zenpen",
        "Free! the Final Stroke: The First Volume",
    ),
    (
        133124,
        "Free!: the Final Stroke - Kouhen",
        "Free! the Final Stroke: The Second Volume",
    ),
];

/// Grabs the half that a release numbers `part`, matched to `hit`.
async fn grab_free_film(hit: usize, part: usize, in_library: bool, lands: bool) {
    let entries = FREE_FINAL_STROKE.map(|(_, _, english)| english.to_string());
    let name = format!("[Group] Free! The Final Stroke - Part {part} [BD 1080p]");
    let files = [(format!("{name}.mkv"), 1_000)];
    let own: [(usize, usize); 1] = [(hit, 1)];
    let lands: &[(usize, usize)] = if lands { &own } else { &[] };
    let hit = film_of(&FREE_FINAL_STROKE, hit);
    pick_films(hit, &name, &entries, &files, in_library, &[(&[1], lands)]).await;
}

#[tokio::test]
async fn a_second_half_is_the_film_its_release_numbers_two() {
    grab_free_film(2, 2, false, true).await;
    grab_free_film(2, 2, true, true).await;
    grab_free_film(1, 1, true, true).await;
}

#[tokio::test]
async fn a_half_is_not_the_film_its_release_numbers_otherwise() {
    for in_library in [false, true] {
        grab_free_film(1, 2, in_library, false).await;
        grab_free_film(2, 1, in_library, false).await;
    }
}

/// With nothing known of the film but its name, an unticked file is no
/// reason to refuse it.
#[tokio::test]
async fn a_film_with_an_unticked_extra_is_linked_with_anilist_down() {
    let _gate = ENV_LOCK.lock().await;
    let _mock = al_mock_server().await;
    let db = in_memory_pool().await;
    let id = seed_series(&db, 990_010, "Paper Harbor").await;
    sqlx::query("UPDATE series SET format = 'MOVIE', episodes = 1 WHERE id = ?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    teardown();
    let files = [
        "[Group] Paper Harbor [BD 1080p].mkv",
        "[Group] Paper Harbor - Stage Greeting [BD 1080p].mkv",
    ];
    let (status, _) = confirm(&db, "[Group] Paper Harbor [BD 1080p]", &files, &[0]).await;
    assert_eq!(status.as_deref(), Some("linked"));
}

const TYBW_S01E49: &str = "[ToonsHub] Bleach Thousand-Year Blood War S01E49 1080p BILI WEB-DL";

/// Mounts the four cours of BLEACH: Thousand-Year Blood War, which TVDB keeps
/// in one season.
async fn mount_tybw(mock: &MockServer) {
    anibridge::seed_mappings_for_tests(
        r#"{
            "anilist:116674": {"tvdb_show:74796:s17": {"1-13": "1-13"}},
            "anilist:159322": {"tvdb_show:74796:s17": {"1-13": "14-26"}},
            "anilist:169755": {"tvdb_show:74796:s17": {"1-14": "27-40"}},
            "anilist:185874": {"tvdb_show:74796:s17": {"1-": "41-"}}
        }"#,
    )
    .await;
    mount_show(
        mock,
        "Bleach Thousand-Year Blood War",
        &[
            (116674, "BLEACH: Thousand-Year Blood War", 13),
            (
                159322,
                "BLEACH: Thousand-Year Blood War - The Separation",
                13,
            ),
            (169755, "BLEACH: Thousand-Year Blood War - The Conflict", 14),
            (185874, "BLEACH: Thousand-Year Blood War - The Calamity", 10),
        ],
    )
    .await;
}

/// Web rips number the cours through under the name of the first, so its
/// number says which entry is added.
#[tokio::test]
async fn a_number_past_the_first_cour_adds_the_one_that_holds_it() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    mount_tybw(&mock).await;

    for in_library in [false, true] {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        if in_library {
            let id = seed_series(&db, 116674, "BLEACH: Thousand-Year Blood War").await;
            sqlx::query("UPDATE series SET episodes = 13 WHERE id = ?")
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
        match resolve_or_add_series_for_grab(
            &state,
            TYBW_S01E49,
            false,
            ReleaseFiles::Listed(vec![]),
        )
        .await
        {
            LibraryLinkOutcome::AutoAdded {
                series,
                episode_numbers,
            } => {
                assert_eq!(series.anilist_id, 185874);
                assert_eq!(episode_numbers, vec![9]);
            }
            other => panic!("expected the fourth cour to be added, got {other:?}"),
        }
    }

    // Tracked, under a name the release's is not matched to.
    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let id = seed_series(&db, 185874, "ZZZZZZZZZZZZZZZZ").await;
    sqlx::query(
        "UPDATE series SET episodes = 10, cumulative_prior_episodes = 40, \
         cumulative_offset_source = 'rule', cumulative_offset_season = 17 WHERE id = ?",
    )
    .bind(id)
    .execute(&db)
    .await
    .unwrap();
    match resolve_or_add_series_for_grab(&state, TYBW_S01E49, false, ReleaseFiles::Listed(vec![]))
        .await
    {
        LibraryLinkOutcome::LinkedByAnilist {
            series,
            episode_numbers,
        } => {
            assert_eq!(series.anilist_id, 185874);
            assert_eq!(episode_numbers, vec![9]);
        }
        other => panic!("expected LinkedByAnilist, got {other:?}"),
    }
    teardown();
}

#[tokio::test]
async fn a_number_past_every_cour_adds_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    mount_tybw(&mock).await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    let title = TYBW_S01E49.replace("S01E49", "S01E51");
    let outcome =
        resolve_or_add_series_for_grab(&state, &title, false, ReleaseFiles::Listed(vec![])).await;
    assert!(
        matches!(outcome, LibraryLinkOutcome::AmbiguousMatch { .. }),
        "{outcome:?}"
    );
    assert_eq!(series_ids(&db).await, Vec::<i64>::new());
    teardown();
}

/// `Part 2 - 13` can be the second part's own last episode or its first
/// counted on from the 12 before it.
#[tokio::test]
async fn a_part_named_beside_a_number_it_has_itself_adds_nothing() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[
        (140960, 405920, 1, 1, 12),
        (142838, 405920, 1, 13, 25),
    ])
    .await;
    for name in ["SPY x FAMILY", "SPY x FAMILY Part 2"] {
        mount_show(
            &mock,
            name,
            &[
                (140960, "SPY x FAMILY", 12),
                (142838, "SPY x FAMILY Cour 2", 13),
            ],
        )
        .await;
    }

    for (title, expected) in [
        ("[Group] SPY x FAMILY Part 2 - 13 [1080p]", None),
        ("[Group] SPY x FAMILY - 13 [1080p]", Some(1)),
        ("[Group] SPY x FAMILY S01E25 [1080p]", Some(13)),
    ] {
        let db = in_memory_pool().await;
        let state = build_test_app_state(db.clone(), None);
        let added = match resolve_or_add_series_for_grab(
            &state,
            title,
            false,
            ReleaseFiles::Listed(vec![]),
        )
        .await
        {
            LibraryLinkOutcome::AutoAdded {
                series,
                episode_numbers,
            } => {
                assert_eq!(series.anilist_id, 142838, "{title}");
                assert_eq!(episode_numbers.len(), 1, "{title}");
                Some(episode_numbers[0])
            }
            LibraryLinkOutcome::AmbiguousMatch { .. } => None,
            other => panic!("{title}: {other:?}"),
        };
        assert_eq!(added, expected, "{title}");
    }
    teardown();
}

/// Nothing follows the one season of this show, so an episode past AniList's
/// count is still its own.
#[tokio::test]
async fn a_number_past_the_end_of_a_show_with_no_sequel_is_its_own() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = al_mock_server().await;
    anibridge::seed_tvdb_ranges_for_tests(&[(900001, 990001, 1, 1, 12)]).await;
    mount_show(&mock, "Neutral Show", &[(900001, "Neutral Show", 12)]).await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db.clone(), None);
    match resolve_or_add_series_for_grab(
        &state,
        "[Group] Neutral Show S01E13 [1080p]",
        false,
        ReleaseFiles::Listed(vec![]),
    )
    .await
    {
        LibraryLinkOutcome::AutoAdded {
            series,
            episode_numbers,
        } => {
            assert_eq!(series.anilist_id, 900001);
            assert_eq!(episode_numbers, vec![13]);
        }
        other => panic!("expected the show to be added, got {other:?}"),
    }
    teardown();
}

/// A film added a moment ago and grabbed before its metadata is in. Its file
/// has no number, so the import files it by the grab's episode alone.
#[tokio::test]
async fn a_film_grabbed_before_its_metadata_is_in_is_imported() {
    let _gate = ENV_LOCK.lock().await;
    let knapsack = film(
        161474,
        "Seishun Buta Yarou wa Randoseru Girl no Yume wo Minai",
        "Rascal Does Not Dream of a Knapsack Kid",
    )
    .with(
        "PREQUEL",
        film(
            154391,
            "Seishun Buta Yarou wa Odekake Sister no Yume wo Minai",
            "Rascal Does Not Dream of a Sister Venturing Out",
        ),
    );
    let _mock = anilist_naming(&knapsack).await;
    let title = "[EMBER] Seishun Buta Yarou wa Randoseru Girl no Yume wo Minai (2023) (Movie) [BDRip] [1080p HEVC  10 bits DDP] (Rascal Does Not Dream of a Knapsack Kid)";
    let file = "Seishun.Buta.Yarou.wa.Randoseru.Girl.no.Yume.wo.Minai.1080p.BDRip.10.bits.DTS.x265-EMBER.mkv";

    for in_the_picker in [false, true] {
        let library = Library::empty().await;
        let id = seed_series(&library.db, knapsack.id, knapsack.english).await;
        sqlx::query(
            "UPDATE series SET format = 'MOVIE', episodes = 1, title_romaji = ?, \
             title_english = ? WHERE id = ?",
        )
        .bind(knapsack.romaji)
        .bind(knapsack.english)
        .bind(id)
        .execute(&library.db)
        .await
        .unwrap();
        let download = tempfile::TempDir::new().unwrap();
        std::fs::write(download.path().join(file), file).unwrap();
        let client = FilesClient {
            finished: Some((download.path().to_path_buf(), vec![0])),
            ..FilesClient::listing(&[file])
        };
        let state = build_test_app_state(library.db.clone(), Some(Arc::new(client)));
        let fetching = library_add::begin_fetch_for_tests(&library.db, id);
        let status = if in_the_picker {
            confirm_in(&state, title, &[file], &[0]).await.0.unwrap()
        } else {
            grab_directly_in(&state, title).await
        };
        assert_eq!(status, "linked");
        if !in_the_picker {
            assert_eq!(claimed(&library.db, id).await, ("[1]".into(), vec![1]));
        }
        ryokan::services::post_processing::run_once(&state).await;
        assert!(library.videos().is_empty());

        let row = series::get_by_id(&library.db, id).await.unwrap().unwrap();
        ryokan::services::metadata_sync::refresh_series_metadata(&library.db, &row, false)
            .await
            .unwrap();
        fetching.done().await;
        assert_eq!(claimed(&library.db, id).await, ("[1]".into(), vec![1]));
        ryokan::services::post_processing::run_once(&state).await;
        assert_eq!(
            library.videos(),
            [(knapsack.english.to_string(), file.to_string())],
            "in the picker: {in_the_picker}"
        );
    }
    teardown();
}
