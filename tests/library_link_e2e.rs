//! End-to-end tests for `services::library_link::resolve_or_add_series_for_grab`.
//!
//! Each test points `RYOKAN_ANILIST_API_BASE` at a wiremock, drives the
//! resolver with a release title, and checks the outcome and whether a
//! series row was written.

use std::sync::LazyLock;

use ryokan::models::{config, metadata_cache, series};
use ryokan::services::anilist::{self, AnimeDetail, RelatedEntry};
use ryokan::services::library_link::{LibraryLinkOutcome, resolve_or_add_series_for_grab};
use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};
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
/// rate-limit state. The caller unsets the variable at the end. The
/// fallbacks answer nothing: an added series' metadata is fetched in the
/// background, past the end of the test.
async fn al_mock_server() -> MockServer {
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", "http://127.0.0.1:9");
        std::env::set_var("RYOKAN_KITSU_API_BASE", "http://127.0.0.1:9");
    }
    mock
}

fn teardown() {
    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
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

    let outcome =
        resolve_or_add_series_for_grab(&state, "[Group] Bocchi the Rock! - 01 [1080p].mkv", false)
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

    let outcome =
        resolve_or_add_series_for_grab(&state, "[Group] Frieren - 01 [1080p].mkv", false).await;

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

    let outcome =
        resolve_or_add_series_for_grab(&state, "[Group] Some Series - 01 [1080p].mkv", false).await;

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
        let outcome = resolve_or_add_series_for_grab(&state, release, false).await;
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
        match resolve_or_add_series_for_grab(&state, release, false).await {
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
    let outcome = resolve_or_add_series_for_grab(&state, pack, false).await;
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
            let outcome = resolve_or_add_series_for_grab(&state, release, true).await;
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
        let outcome = resolve_or_add_series_for_grab(&state, release, true).await;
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
        let outcome = resolve_or_add_series_for_grab(&state, later, true).await;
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
    let added = resolve_or_add_series_for_grab(&state, whole, true).await;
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

    let outcome =
        resolve_or_add_series_for_grab(&state, "[Group] Dungeon Meshi - 01 [1080p].mkv", false)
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
    let outcome = resolve_or_add_series_for_grab(&state, release, false).await;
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
    let outcome = resolve_or_add_series_for_grab(&state, release, false).await;

    unsafe {
        std::env::remove_var("JIKAN_API_BASE");
    }
    teardown();
    match outcome {
        LibraryLinkOutcome::LinkedByAnilist { series, .. } => assert_eq!(series.id, only),
        other => panic!("expected LinkedByAnilist, got {other:?}"),
    }
}
