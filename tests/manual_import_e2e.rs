//! Library Import against a wiremock AniList (`RYOKAN_ANILIST_API_BASE`):
//! the matcher's query ladder (when AniList returns nothing for `title
//! season N`, the bare title is tried next), the sequel chain, a library
//! with one series per AniList entry, and whole scans of a real folder over
//! a library that already holds the episode.

use std::path::PathBuf;
use std::sync::LazyLock;

use ryokan::services::anibridge;
use ryokan::services::anilist;
use ryokan::services::manual_import::parse::TitleSource;
use ryokan::services::manual_import::{self, CandidateFile, SeriesGroup};
use serde_json::json;
use tokio::sync::Mutex;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

static ENV_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn search_response(entries: &[(i64, &str, &str)]) -> serde_json::Value {
    let media: Vec<serde_json::Value> = entries
        .iter()
        .map(|(id, romaji, english)| {
            json!({
                "id": id,
                "idMal": null,
                "title": { "romaji": romaji, "english": english, "native": "" },
                "coverImage": { "large": "https://example/cover.jpg" },
                "format": "TV",
                "status": "FINISHED",
                "episodes": 12,
                "seasonYear": 2024,
                "averageScore": 80,
            })
        })
        .collect();
    json!({ "data": { "Page": { "media": media } } })
}

fn file(name: &str, ep: i32) -> CandidateFile {
    CandidateFile {
        path: PathBuf::from(name),
        rel_path: name.to_string(),
        file_name: name.to_string(),
        size_bytes: 1,
        parsed_title: Some("Enen no Shouboutai".into()),
        title_source: TitleSource::Filename,
        season: Some(3),
        episode: Some(ep),
        year: None,
        group: None,
        quality_label: "WEB-1080p".into(),
        selected: true,
        unticked_for: None,
        episode_count: 1,
        special: false,
        special_by_place: false,
        source_episode: None,
    }
}

fn group() -> SeriesGroup {
    SeriesGroup {
        key: "enen no shouboutai|s3".into(),
        parsed_title: "Enen no Shouboutai".into(),
        season: Some(3),
        tmdb_season: Some(3),
        year: None,
        query: "Enen no Shouboutai season 3".into(),
        files: vec![file("[Group] Enen no Shouboutai S3 - 18 (1080p).mkv", 18)],
        candidates: Vec::new(),
        pick: None,
        picked_by_hand: false,
        low_confidence: false,
        search_error: None,
        skipped: false,
        existing: None,
        resolved_by_id: false,
        mapping_note: None,
        search_results: Vec::new(),
        monitor: ryokan::services::manual_import::DEFAULT_MONITOR.to_string(),
    }
}

#[tokio::test]
async fn empty_season_query_falls_back_to_the_bare_title_and_ranks_the_sequel() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    // The season-suffixed query comes back empty; the bare title
    // returns the franchise, sequel included.
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("season 3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[])))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
            (1, "Enen no Shouboutai", "Fire Force"),
            (2, "Enen no Shouboutai: Ni no Shou", "Fire Force Season 2"),
            (3, "Enen no Shouboutai: San no Shou", "Fire Force Season 3"),
        ])))
        .with_priority(5)
        .mount(&mock)
        .await;

    let mut g = group();
    manual_import::search_and_rank(&mut g, true).await;
    assert!(g.search_error.is_none(), "{:?}", g.search_error);
    assert_eq!(
        g.query, "Enen no Shouboutai",
        "the query that matched is kept"
    );
    assert_eq!(
        g.picked().map(|e| e.id),
        Some(3),
        "season marker picks the sequel"
    );
    assert!(!g.low_confidence);

    // A typed re-search is searched as typed: no ladder.
    let mut g = group();
    g.query = "Enen no Shouboutai season 3".into();
    manual_import::search_and_rank(&mut g, false).await;
    assert!(g.candidates.is_empty());
    assert!(g.pick.is_none());

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// Detail response with an optional TV SEQUEL edge, in the shape
/// `services::anilist::get_anime_detail` parses.
fn detail_response(id: i64, title: &str, episodes: i32, sequel: Option<i64>) -> serde_json::Value {
    let edges: Vec<serde_json::Value> = sequel
        .map(|sid| {
            vec![json!({
                "relationType": "SEQUEL",
                "node": {
                    "id": sid, "idMal": null,
                    "title": { "romaji": format!("{title} Sequel"), "english": "", "native": "" },
                    "format": "TV", "status": "FINISHED", "episodes": 23,
                    "coverImage": { "large": "" }, "type": "ANIME", "seasonYear": 2023
                }
            })]
        })
        .unwrap_or_default();
    json!({ "data": { "Media": {
        "id": id, "idMal": null,
        "title": { "romaji": title, "english": title, "native": "" },
        "synonyms": [],
        "coverImage": { "large": "", "extraLarge": "" },
        "bannerImage": "",
        "format": "TV", "status": "FINISHED", "episodes": episodes, "duration": 24,
        "season": "FALL", "seasonYear": 2020, "endDate": { "year": 2021 },
        "description": "", "genres": [], "averageScore": 80,
        "nextAiringEpisode": null, "streamingEpisodes": [],
        "relations": { "edges": edges }
    }}})
}

#[tokio::test]
async fn absolute_numbering_walks_the_sequel_chain() {
    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    // Search finds only the first entry; the chain is 101 → 102 → 103.
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[(
            101,
            "Jujutsu Kaisen",
            "JUJUTSU KAISEN",
        )])))
        .mount(&mock)
        .await;
    for (id, eps, seq) in [(101, 24, Some(102)), (102, 23, Some(103)), (103, 24, None)] {
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_string_contains(format!("\"id\":{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(detail_response(
                id,
                "Jujutsu Kaisen",
                eps,
                seq,
            )))
            .mount(&mock)
            .await;
    }

    let mut files = vec![
        file("Jujutsu Kaisen - 10.mkv", 10),
        file("Jujutsu Kaisen - 55.mkv", 55),
        file("Jujutsu Kaisen - 30.mkv", 30),
    ];
    for f in &mut files {
        f.parsed_title = Some("Jujutsu Kaisen".into());
        f.season = None;
    }
    let mut g = group();
    g.parsed_title = "Jujutsu Kaisen".into();
    g.season = None;
    g.tmdb_season = None;
    g.query = "Jujutsu Kaisen".into();
    g.files = files;
    // The search entry advertises 24 episodes, so 55 and 30 overflow.
    manual_import::search_and_rank(&mut g, true).await;
    assert_eq!(g.picked().map(|e| e.id), Some(101));
    let mut out = Vec::new();
    let db = ryokan::test_support::in_memory_pool().await;
    for g in manual_import::mapping::apply_season_mapping(&db, vec![g]).await {
        out.extend(manual_import::mapping::apply_absolute_numbering(g).await);
    }
    assert_eq!(
        out.len(),
        3,
        "{:?}",
        out.iter().map(|g| &g.mapping_note).collect::<Vec<_>>()
    );
    assert_eq!(out[0].picked().map(|e| e.id), Some(101));
    assert_eq!(out[0].files[0].episode, Some(10));
    assert_eq!(out[1].picked().map(|e| e.id), Some(102));
    assert_eq!(
        (out[1].files[0].episode, out[1].files[0].source_episode),
        (Some(6), Some(30))
    );
    assert_eq!(out[2].picked().map(|e| e.id), Some(103));
    assert_eq!(
        (out[2].files[0].episode, out[2].files[0].source_episode),
        (Some(8), Some(55))
    );
    assert_eq!(
        out[2].mapping_note.as_deref(),
        Some("Absolute numbering. Episodes 55 to 55 through the sequel chain")
    );

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

#[tokio::test]
async fn live_search_ranks_hits_and_pick_by_id_promotes_one() {
    use ryokan::services::manual_import::session;
    use ryokan::test_support::{build_test_app_state, in_memory_pool};

    let _gate = ENV_LOCK.lock().await;
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    Mock::given(method("POST"))
        .and(path("/"))
        .and(body_string_contains("SEARCH_MATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(search_response(&[
            // Searches are cached for the whole process: no other test here
            // may search this title.
            (7, "Moon Town", "Moon Town"),
            (8, "Moon Town: Second Quarter", "Moon Town: Second Quarter"),
        ])))
        .mount(&mock)
        .await;

    let db = in_memory_pool().await;
    let state = build_test_app_state(db, None);
    let mut g = group();
    g.candidates = vec![];
    g.pick = None;
    let mut s = ryokan::services::manual_import::ImportSession::new(
        session::mint_id(),
        PathBuf::from("/src"),
        ryokan::services::manual_import::ImportMode::Hardlink,
        false,
        false,
    );
    s.status = ryokan::services::manual_import::SessionStatus::Ready;
    s.groups.push(g);
    let sid = s.id.clone();
    session::insert(&state.import_sessions, s);

    let hits = manual_import::live_search(&state, &sid, 0, "Moon Town")
        .await
        .unwrap();
    assert_eq!(hits.len(), 2);
    let stored = session::get(&state.import_sessions, &sid).unwrap();
    assert_eq!(
        stored.groups[0].search_results.len(),
        2,
        "kept for the pick"
    );
    assert!(stored.groups[0].pick.is_none(), "searching doesn't pick");

    manual_import::pick_by_id(&state, &sid, 0, 8).await.unwrap();
    let stored = session::get(&state.import_sessions, &sid).unwrap();
    assert_eq!(
        stored.groups[0].picked().map(|e| e.id),
        Some(8),
        "promoted from the search results"
    );
    let err = manual_import::pick_by_id(&state, &sid, 0, 9)
        .await
        .unwrap_err();
    assert!(err.contains("Unknown candidate"), "{err}");
    let err = manual_import::live_search(&state, &sid, 0, "  ")
        .await
        .unwrap_err();
    assert!(err.contains("Type a title"), "{err}");

    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// One AniList entry as the search and the detail lookup answer it:
/// `(id, romaji, english, format, episodes, year, sequel)`.
type Media = (
    i64,
    &'static str,
    &'static str,
    &'static str,
    i32,
    i32,
    Option<i64>,
);

/// AniList's own entries, titles and counts, for the franchises below.
const MEDIA: &[Media] = &[
    (
        21776,
        "Kobayashi-san Chi no Maidragon",
        "Miss Kobayashi's Dragon Maid",
        "TV",
        13,
        2017,
        Some(107717),
    ),
    (
        107717,
        "Kobayashi-san Chi no Maidragon S",
        "Miss Kobayashi's Dragon Maid S",
        "TV",
        12,
        2021,
        None,
    ),
    (
        136436,
        "Kobayashi-san Chi no Maidragon S: Nippon no Omotenashi (Attend wa Dragon desu)",
        "Miss Kobayashi’s Dragon Maid S: Japanese Hospitality (The Attendant Is a Dragon)",
        "OVA",
        1,
        2022,
        None,
    ),
    (
        132096,
        "Kobayashi-san Chi no Maidragon S: Mini Dra",
        "Miss Kobayashi's Dragon Maid S: Miniature Dragon",
        "ONA",
        16,
        2021,
        None,
    ),
    (
        21355,
        "Re:Zero kara Hajimeru Isekai Seikatsu",
        "Re:ZERO -Starting Life in Another World-",
        "TV",
        25,
        2016,
        Some(108632),
    ),
    (
        108632,
        "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
        "Re:ZERO -Starting Life in Another World- Season 2",
        "TV",
        13,
        2020,
        None,
    ),
    (
        189046,
        "Re:Zero kara Hajimeru Isekai Seikatsu 4th Season",
        "Re:ZERO -Starting Life in Another World- Season 4",
        "TV",
        19,
        2026,
        None,
    ),
    (
        161645,
        "Kusuriya no Hitorigoto",
        "The Apothecary Diaries",
        "TV",
        24,
        2023,
        Some(176301),
    ),
    (
        176301,
        "Kusuriya no Hitorigoto 2nd Season",
        "The Apothecary Diaries Season 2",
        "TV",
        24,
        2025,
        Some(195516),
    ),
    (
        195516,
        "Kusuriya no Hitorigoto 3rd Season",
        "The Apothecary Diaries Season 3",
        "TV",
        12,
        2026,
        None,
    ),
    (
        128712,
        "Tantei wa Mou, Shindeiru.",
        "The Detective Is Already Dead",
        "TV",
        12,
        2021,
        Some(152677),
    ),
    (
        152677,
        "Tantei wa Mou, Shindeiru. Season 2",
        "The Detective Is Already Dead Season 2",
        "TV",
        13,
        2026,
        None,
    ),
    (
        120377,
        "Cyberpunk: Edgerunners",
        "Cyberpunk: Edgerunners",
        "ONA",
        10,
        2022,
        Some(195539),
    ),
    (
        195539,
        "Cyberpunk: Edgerunners 2",
        "Cyberpunk: Edgerunners 2",
        "ONA",
        10,
        2026,
        None,
    ),
    (
        14719,
        "JoJo no Kimyou na Bouken (TV)",
        "JoJo's Bizarre Adventure (TV)",
        "TV",
        26,
        2012,
        None,
    ),
    (
        190327,
        "JoJo no Kimyou na Bouken: Steel Ball Run - 1st STAGE",
        "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE",
        "ONA",
        1,
        2026,
        Some(210482),
    ),
    (
        210482,
        "JoJo no Kimyou na Bouken: Steel Ball Run - 2nd & 3rd STAGE",
        "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
        "ONA",
        11,
        2026,
        None,
    ),
    (
        140960,
        "SPY×FAMILY",
        "SPY x FAMILY",
        "TV",
        12,
        2022,
        Some(142838),
    ),
    (
        142838,
        "SPY×FAMILY Part 2",
        "SPY x FAMILY Cour 2",
        "TV",
        13,
        2022,
        None,
    ),
    (21455, "NEW GAME!", "NEW GAME!", "TV", 12, 2016, Some(98292)),
    (98292, "NEW GAME!!", "NEW GAME!!", "TV", 12, 2017, None),
    (6956, "WORKING!!", "Wagnaria!!", "TV", 13, 2010, Some(10521)),
    (
        10521,
        "WORKING'!!",
        "Wagnaria!!2",
        "TV",
        13,
        2011,
        Some(20819),
    ),
    (20819, "WORKING!!!", "Wagnaria!!3", "TV", 13, 2015, None),
    (5680, "K-ON!", "K-ON!", "TV", 13, 2009, Some(7791)),
    (7791, "K-ON!!", "K-ON! Season 2", "TV", 26, 2010, None),
    (
        136,
        "HUNTER×HUNTER",
        "Hunter x Hunter",
        "TV",
        62,
        1999,
        None,
    ),
    (
        11061,
        "HUNTER×HUNTER (2011)",
        "Hunter x Hunter (2011)",
        "TV",
        148,
        2011,
        None,
    ),
    (120, "Fruits Basket", "Fruits Basket", "TV", 26, 2001, None),
    (
        105334,
        "Fruits Basket: 1st Season",
        "Fruits Basket (2019)",
        "TV",
        25,
        2019,
        None,
    ),
    (
        6702,
        "FAIRY TAIL",
        "Fairy Tail",
        "TV",
        175,
        2009,
        Some(20626),
    ),
    (
        20626,
        "FAIRY TAIL (2014)",
        "Fairy Tail Series 2",
        "TV",
        102,
        2014,
        None,
    ),
    (
        137,
        "HUNTER×HUNTER OVA",
        "Hunter x Hunter: Yorknew City",
        "OVA",
        8,
        2002,
        None,
    ),
    (138, "HUNTER×HUNTER: Greed Island", "", "OVA", 8, 2003, None),
    (269, "BLEACH", "Bleach", "TV", 366, 2004, None),
    (
        2889,
        "BLEACH: The DiamondDust Rebellion - Mou Hitotsu no Hyourinmaru",
        "Bleach the Movie: The DiamondDust Rebellion",
        "MOVIE",
        1,
        2007,
        None,
    ),
    (
        116674,
        "BLEACH: Sennen Kessen-hen",
        "BLEACH: Thousand-Year Blood War",
        "TV",
        13,
        2022,
        Some(159322),
    ),
    (
        159322,
        "BLEACH: Sennen Kessen-hen - Ketsubetsu-tan",
        "BLEACH: Thousand-Year Blood War - The Separation",
        "TV",
        13,
        2023,
        None,
    ),
    (
        235,
        "Meitantei Conan",
        "Detective Conan",
        "TV",
        1100,
        1996,
        None,
    ),
    (
        2512,
        "Meitantei Conan: 16 Nin no Yougisha",
        "Case Closed: 16 Suspects",
        "OVA",
        1,
        2002,
        None,
    ),
    (
        101921,
        "Kaguya-sama wa Kokurasetai: Tensai-tachi no Renai Zunousen",
        "Kaguya-sama: Love is War",
        "TV",
        12,
        2019,
        Some(112641),
    ),
    (
        112641,
        "Kaguya-sama wa Kokurasetai? Tensai-tachi no Renai Zunousen",
        "Kaguya-sama: Love is War?",
        "TV",
        12,
        2020,
        Some(125367),
    ),
    (
        125367,
        "Kaguya-sama wa Kokurasetai: Ultra Romantic",
        "Kaguya-sama: Love is War -Ultra Romantic-",
        "TV",
        13,
        2022,
        Some(151384),
    ),
    (
        151384,
        "Kaguya-sama wa Kokurasetai: First Kiss wa Owaranai",
        "Kaguya-sama: Love is War -The First Kiss That Never Ends-",
        "TV",
        4,
        2023,
        Some(194884),
    ),
    (
        205081,
        "Kaguya-sama wa Kokurasetai: Kanketsu-hen",
        "",
        "MOVIE",
        0,
        2026,
        None,
    ),
    (
        159042,
        "Tensei Shitara Ken Deshita 2nd Season",
        "Reincarnated as a Sword Season 2",
        "ONA",
        12,
        2026,
        None,
    ),
    (
        6746,
        "Durarara!!",
        "Durarara!!",
        "TV",
        24,
        2010,
        Some(20652),
    ),
    (
        20652,
        "Durarara!!×2 Shou",
        "Durarara!! X2",
        "TV",
        12,
        2015,
        None,
    ),
    (
        100643,
        "Made in Abyss: Fukaki Tamashii no Reimei",
        "Made in Abyss: Dawn of the Deep Soul",
        "MOVIE",
        1,
        2020,
        Some(114745),
    ),
    (
        114745,
        "Made in Abyss: Retsujitsu no Ougonkyou",
        "Made in Abyss: The Golden City of the Scorching Sun",
        "TV",
        12,
        2022,
        None,
    ),
    (
        1254,
        "Saint Seiya",
        "Saint Seiya: Knights of the Zodiac",
        "TV",
        114,
        1986,
        None,
    ),
    (
        1253,
        "Saint Seiya: Meiou Hades Meikai-hen",
        "Saint Seiya: The Hades Chapter - Inferno",
        "OVA",
        12,
        2005,
        None,
    ),
    (101425, "Duel Masters!", "", "TV", 51, 2018, Some(113242)),
    (113242, "Duel Masters!!", "", "TV", 51, 2019, None),
    (1685, "Duel Masters", "", "TV", 26, 2002, None),
    (10526, "Duel Masters Zero", "", "TV_SHORT", 25, 2007, None),
    (3444, "The☆Ultraman", "", "TV", 50, 1979, None),
    (3154, "GATCHAMAN", "GATCHAMAN", "OVA", 3, 1994, None),
    (
        2389,
        "Kagaku Ninja-Tai Gatchaman",
        "Gatchaman",
        "TV",
        105,
        1972,
        None,
    ),
    (100663, "ULTRAMAN", "ULTRAMAN", "ONA", 13, 2019, None),
    (
        137667,
        "Guimi Zhi Zhu: Xiaochou Pian",
        "Lord of Mysteries",
        "ONA",
        13,
        2025,
        Some(206874),
    ),
    (
        199448,
        "Guimi Zhi Zhu Specials",
        "Lord of Mysteries Specials",
        "ONA",
        3,
        2026,
        None,
    ),
    (
        161802,
        "Tensei Shitara Slime Datta Ken: Coleus no Yume",
        "That Time I Got Reincarnated as a Slime: Visions of Coleus",
        "OVA",
        3,
        2023,
        None,
    ),
    (
        194884,
        "Kaguya-sama wa Kokurasetai: Otona e no Kaidan",
        "Kaguya-sama: Love Is War -Stairway to Adulthood-",
        "SPECIAL",
        2,
        2025,
        Some(205081),
    ),
    (
        206875,
        "Guimi Zhi Zhu: Caidan",
        "Lord of Mysteries: Chibi Theatre",
        "ONA",
        9,
        2025,
        None,
    ),
    (
        101280,
        "Tensei Shitara Slime Datta Ken",
        "That Time I Got Reincarnated as a Slime",
        "TV",
        24,
        2018,
        None,
    ),
    (
        101921,
        "Kaguya-sama wa Kokurasetai: Tensaitachi no Renai Zunousen",
        "Kaguya-sama: Love is War",
        "TV",
        12,
        2019,
        None,
    ),
    (
        16498,
        "Shingeki no Kyojin",
        "Attack on Titan",
        "TV",
        25,
        2013,
        None,
    ),
    (
        20811,
        "Shingeki no Kyojin Gaiden: Kuinaki Sentaku",
        "Attack on Titan: No Regrets",
        "OVA",
        2,
        2015,
        None,
    ),
    (
        21780,
        "Re:Zero kara Hajimeru Kyuukei Jikan (Break Time)",
        "Re:ZERO ~Starting Break Time From Zero~",
        "TV_SHORT",
        11,
        2016,
        None,
    ),
    (
        113415,
        "Jujutsu Kaisen",
        "JUJUTSU KAISEN",
        "TV",
        24,
        2020,
        None,
    ),
    (
        131573,
        "Jujutsu Kaisen 0",
        "JUJUTSU KAISEN 0",
        "MOVIE",
        1,
        2021,
        None,
    ),
    (1535, "Death Note", "Death Note", "TV", 37, 2006, None),
    (
        18397,
        "Shingeki no Kyojin OVA",
        "Attack on Titan OVA",
        "OVA",
        3,
        2013,
        None,
    ),
    (
        110277,
        "Shingeki no Kyojin: The Final Season",
        "Attack on Titan Final Season",
        "TV",
        16,
        2021,
        None,
    ),
    (
        517,
        "School Rumble Ichi Gakki Hoshuu",
        "School Rumble OVA",
        "OVA",
        2,
        2005,
        Some(846),
    ),
    (
        846,
        "School Rumble Ni Gakki",
        "School Rumble 2nd Term",
        "TV",
        26,
        2006,
        None,
    ),
    (
        21316,
        "High School Fleet",
        "High School Fleet",
        "TV",
        12,
        2016,
        None,
    ),
    (97667, "High School Fleet OVA", "", "OVA", 2, 2017, None),
    (
        696,
        "Tenchi Muyou!",
        "Tenchi Muyo! Tenchi Universe",
        "TV",
        26,
        1995,
        None,
    ),
    (
        539,
        "Tenchi Muyou! Ryououki Dai 1-ki",
        "Tenchi Muyo! Ryo-Ohki",
        "OVA",
        6,
        1992,
        None,
    ),
    (
        30,
        "Shin Seiki Evangelion",
        "Neon Genesis Evangelion",
        "TV",
        26,
        1995,
        Some(32),
    ),
    (
        32,
        "Shin Seiki Evangelion Movie: Air / Magokoro wo, Kimi ni",
        "Neon Genesis Evangelion: The End of Evangelion",
        "MOVIE",
        1,
        1997,
        None,
    ),
    // Not out yet, so AniList has no count: 0 reads as unknown.
    (
        206874,
        "Guimi Zhi Zhu: Wu Mian Ren Pian",
        "",
        "ONA",
        0,
        2027,
        None,
    ),
    (
        103572,
        "Go-toubun no Hanayome",
        "The Quintessential Quintuplets",
        "TV",
        12,
        2019,
        Some(109261),
    ),
    (
        109261,
        "Go-toubun no Hanayome ∬",
        "The Quintessential Quintuplets 2",
        "TV",
        12,
        2021,
        None,
    ),
    (
        20657,
        "Saenai Heroine no Sodatekata",
        "Saekano: How to Raise a Boring Girlfriend",
        "TV",
        13,
        2015,
        Some(21180),
    ),
    (
        21180,
        "Saenai Heroine no Sodatekata ♭",
        "Saekano: How to Raise a Boring Girlfriend ♭",
        "TV",
        11,
        2017,
        None,
    ),
    (
        14713,
        "Kamisama Hajimemashita",
        "Kamisama Kiss",
        "TV",
        13,
        2012,
        Some(20801),
    ),
    (
        20801,
        "Kamisama Hajimemashita◎",
        "Kamisama Kiss◎",
        "TV",
        12,
        2015,
        None,
    ),
    (
        8675,
        "Seitokai Yakuindomo",
        "Seitokai Yakuindomo",
        "TV",
        13,
        2010,
        Some(20448),
    ),
    (
        20448,
        "Seitokai Yakuindomo＊",
        "Seitokai Yakuindomo Season 2",
        "TV",
        13,
        2014,
        None,
    ),
    (
        20843,
        "SHOW BY ROCK!!",
        "Show By Rock!!",
        "TV",
        12,
        2015,
        Some(21476),
    ),
    (
        21476,
        "SHOW BY ROCK!!#",
        "Show By Rock!!#",
        "TV",
        12,
        2016,
        None,
    ),
    (20, "NARUTO", "Naruto", "TV", 220, 2002, Some(1735)),
    (
        1735,
        "NARUTO: Shippuuden",
        "Naruto: Shippuden",
        "TV",
        500,
        2007,
        None,
    ),
    (
        4437,
        "NARUTO: Shippuuden - Kizuna",
        "Naruto Shippuden the Movie: Bonds",
        "MOVIE",
        1,
        2008,
        None,
    ),
    (
        10589,
        "NARUTO: Blood Prison",
        "Naruto Shippuden the Movie: Blood Prison",
        "MOVIE",
        1,
        2011,
        None,
    ),
    (10075, "NARUTO×UT", "", "OVA", 1, 2011, None),
    (155348, "ROAD OF NARUTO", "", "SPECIAL", 1, 2022, None),
    (
        530,
        "Bishoujo Senshi Sailor Moon",
        "Sailor Moon",
        "TV",
        46,
        1992,
        Some(740),
    ),
    (
        740,
        "Bishoujo Senshi Sailor Moon R",
        "Sailor Moon R",
        "TV",
        43,
        1993,
        None,
    ),
    (
        103712,
        "Bishoujo Senshi Sailor Moon: Eternal - Kouhen",
        "Pretty Guardian Sailor Moon Eternal The Movie Part 2",
        "MOVIE",
        1,
        2021,
        None,
    ),
    (
        160850,
        "Bishoujo Senshi Sailor Moon: Cosmos - Kouhen",
        "Pretty Guardian Sailor Moon Cosmos The Movie: Part 2",
        "MOVIE",
        1,
        2023,
        None,
    ),
    (
        150672,
        "[Oshi no Ko]",
        "OSHI NO KO",
        "TV",
        11,
        2023,
        Some(166531),
    ),
    (
        166531,
        "[Oshi no Ko] 2nd Season",
        "OSHI NO KO Season 2",
        "TV",
        13,
        2024,
        Some(182587),
    ),
    (
        182587,
        "[Oshi no Ko] 3rd Season",
        "OSHI NO KO Season 3",
        "TV",
        11,
        2026,
        Some(209827),
    ),
    (
        209827,
        "[Oshi no Ko] Final Season",
        "",
        "TV",
        12,
        2027,
        None,
    ),
    (
        152005,
        "Kyokou Suiri Mini Anime Season 2",
        "",
        "ONA",
        16,
        2022,
        None,
    ),
    (
        145728,
        "Ookami to Koushinryou: MERCHANT MEETS THE WISE WOLF",
        "Spice and Wolf: MERCHANT MEETS THE WISE WOLF",
        "TV",
        25,
        2024,
        None,
    ),
    (
        170892,
        "Jibaku Shounen Hanako-kun 2",
        "Toilet-bound Hanako-kun Season 2",
        "TV",
        12,
        2025,
        None,
    ),
    (
        14751,
        "Bishoujo Senshi Sailor Moon: Crystal",
        "Pretty Guardian Sailor Moon Crystal: Seasons 1-2",
        "ONA",
        26,
        2014,
        Some(21462),
    ),
    (
        21462,
        "Bishoujo Senshi Sailor Moon: Crystal - Death Busters-hen",
        "Pretty Guardian Sailor Moon Crystal: Season 3",
        "TV",
        13,
        2016,
        None,
    ),
    (210, "Ranma 1/2", "Ranma ½", "TV", 18, 1989, None),
    (
        178533,
        "Ranma 1/2 (2024)",
        "Ranma1/2 (2024)",
        "TV",
        12,
        2024,
        Some(185731),
    ),
    (
        185731,
        "Ranma 1/2 (2024) 2nd Season",
        "Ranma1/2 (2024) Season 2",
        "TV",
        12,
        2025,
        None,
    ),
    (
        1293,
        "Urusei Yatsura",
        "Urusei Yatsura",
        "TV",
        195,
        1981,
        None,
    ),
    (
        143277,
        "Urusei Yatsura (2022)",
        "Urusei Yatsura (2022) Seasons 1 & 2",
        "TV",
        23,
        2022,
        Some(155645),
    ),
    (
        155645,
        "Urusei Yatsura (2022) 2nd Season",
        "Urusei Yatsura (2022) Seasons 3 & 4",
        "TV",
        23,
        2024,
        None,
    ),
    (1488, "Area 88", "Area 88", "OVA", 3, 1985, None),
    (
        98129,
        "Area 88 Movie",
        "Area 88 Movie",
        "MOVIE",
        1,
        1985,
        None,
    ),
    (284, "Area 88 (TV)", "", "TV", 12, 2004, None),
    (
        1760,
        "Golgo 13",
        "Golgo 13: The Professional",
        "MOVIE",
        1,
        1983,
        None,
    ),
    (4039, "Golgo 13 (TV)", "", "TV", 50, 2008, None),
    (
        1761,
        "Golgo 13: QUEEN BEE",
        "Golgo 13: Queen Bee",
        "OVA",
        1,
        1998,
        None,
    ),
    (
        8149,
        "Gegege no Kitarou (1968 Movie)",
        "Spooky Kitaro",
        "MOVIE",
        1,
        1968,
        None,
    ),
    (7307, "Gegege no Kitarou (1985)", "", "TV", 108, 1985, None),
    (
        8152,
        "Gegege no Kitarou (1985 Movie)",
        "Spooky Kitaro",
        "MOVIE",
        1,
        1985,
        None,
    ),
    (
        110277,
        "Shingeki no Kyojin: The Final Season",
        "Attack on Titan Final Season",
        "TV",
        16,
        2021,
        Some(131681),
    ),
    (
        131681,
        "Shingeki no Kyojin: The Final Season Part 2",
        "Attack on Titan Final Season Part 2",
        "TV",
        12,
        2022,
        None,
    ),
    (
        21507,
        "Mob Psycho 100",
        "Mob Psycho 100",
        "TV",
        12,
        2016,
        Some(101338),
    ),
    (
        101338,
        "Mob Psycho 100 II",
        "Mob Psycho 100 II",
        "TV",
        13,
        2019,
        None,
    ),
    (
        1577,
        "Taiho Shichauzo",
        "You're Under Arrest!",
        "OVA",
        4,
        1994,
        None,
    ),
    (
        1372,
        "Taiho Shichauzo (TV)",
        "You're Under Arrest! (TV)",
        "TV",
        47,
        1996,
        None,
    ),
    (424, "Dirty Pair", "Dirty Pair", "TV", 24, 1985, None),
    (
        1796,
        "Dirty Pair (Movie)",
        "Dirty Pair: Project Eden",
        "MOVIE",
        1,
        1987,
        None,
    ),
    (170, "SLAM DUNK", "Slam Dunk", "TV", 101, 1993, None),
    (1764, "SLAM DUNK (Movie)", "", "MOVIE", 1, 1994, None),
    (
        121,
        "Hagane no Renkinjutsushi",
        "Fullmetal Alchemist",
        "TV",
        51,
        2003,
        None,
    ),
    (
        430,
        "Hagane no Renkinjutsushi: Shamballa wo Yuku Mono",
        "Fullmetal Alchemist: The Conqueror of Shamballa",
        "MOVIE",
        1,
        2005,
        None,
    ),
    (
        19383,
        "Yami Shibai",
        "Theatre of Darkness: Yamishibai",
        "TV_SHORT",
        13,
        2013,
        None,
    ),
    (
        135108,
        "Yami Shibai 9",
        "Theatre of Darkness: Yamishibai 9",
        "TV_SHORT",
        13,
        2021,
        None,
    ),
    (
        142826,
        "Yami Shibai 10",
        "Theatre of Darkness: Yamishibai 10",
        "TV_SHORT",
        13,
        2022,
        None,
    ),
    (
        203939,
        "Yami Shibai 16",
        "Theatre of Darkness: Yamishibai 16",
        "TV_SHORT",
        13,
        2026,
        None,
    ),
    (213359, "Yami Shibai 17", "", "TV_SHORT", 13, 2026, None),
    (
        1912,
        "Marginal Prince: Gekkeiju no Ouji-tachi",
        "Marginal Prince",
        "TV",
        13,
        2006,
        None,
    ),
    (156854, "THE MARGINAL SERVICE", "", "TV", 12, 2023, None),
    (3661, "Joker: Marginal City", "", "OVA", 1, 1992, None),
    (
        21645,
        "MARGINAL#4: KISS kara Tsukuru Big Bang",
        "MARGINAL #4 the Animation",
        "TV",
        12,
        2017,
        None,
    ),
    (
        18729,
        "Marginal Prince: Gekkeiju no Ouji-tachi - TOKYO Merry-Go-Round",
        "Marginal Prince: Tokyo Merry-Go-Round",
        "SPECIAL",
        1,
        2007,
        None,
    ),
];

/// What AniList's search returns for each query, in its order. Any other
/// query finds nothing.
const SEARCHES: &[(&str, &[i64])] = &[
    (
        "Miss Kobayashi's Dragon Maid",
        &[21776, 107717, 136436, 132096],
    ),
    ("Miss Kobayashi's Dragon Maid S", &[107717, 136436, 132096]),
    (
        "Re ZERO Starting Life in Another World",
        &[21355, 108632, 189046],
    ),
    (
        "Re ZERO Starting Life in Another World- Season 4",
        &[189046],
    ),
    ("The Apothecary Diaries", &[161645, 176301, 195516]),
    ("The Apothecary Diaries Season 3", &[195516]),
    ("Kusuriya no Hitorigoto", &[161645, 176301, 195516]),
    ("Kusuriya no Hitorigoto 3rd Season", &[195516]),
    ("The Detective Is Already Dead", &[128712, 152677]),
    ("The Detective Is Already Dead Season 2", &[152677]),
    ("Tantei wa Mou, Shindeiru", &[128712, 152677]),
    ("Tantei wa Mou, Shindeiru season 2", &[152677]),
    ("Tantei wa Mou, Shindeiru. Season 2", &[152677]),
    ("Cyberpunk Edgerunners 2", &[195539]),
    (
        "JoJo no Kimyou na Bouken - Steel Ball Run",
        &[190327, 210482],
    ),
    (
        "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE",
        &[210482],
    ),
    ("SPY x FAMILY Cour 2", &[142838]),
    ("Case Closed", &[235, 2512]),
    ("Lord of Mysteries", &[137667, 199448, 206874, 206875]),
    ("Sailor Moon Crystal", &[14751, 21462]),
    ("Guimi Zhi Zhu", &[206874, 206875, 199448, 137667]),
    ("Guimi Zhi Zhu Xiaochou Pian", &[137667]),
    ("That Time I Got Reincarnated as a Slime", &[101280, 161802]),
    ("Kaguya-sama Love Is War", &[101921, 112641, 194884]),
    ("Kaguya-sama Stairway to Adulthood", &[194884]),
    ("Tenchi Muyo", &[696, 539]),
    ("Tenchi Muyo! Ryo-Ohki", &[539]),
    ("Evangelion", &[32, 30]),
    ("Neon Genesis Evangelion - The End of Evangelion", &[32]),
    ("Neon Genesis Evangelion", &[30, 32]),
    ("Attack on Titan", &[16498, 20811]),
    ("Shingeki no Kyojin: Kuinaki Sentaku", &[20811]),
    ("Re Zero kara Hajimeru Break Time", &[21780]),
    ("Tensei shitara Slime Datta Ken - Coleus no Yume", &[161802]),
    ("Kaguya-sama wa Kokurasetai - Otona e no Kaidan", &[194884]),
    ("Kaguya-sama wa Kokurasetai - Kaidan", &[194884]),
    ("Kaguya-sama wa Kokurasetai - Ultra Romantic", &[125367]),
    (
        "Kaguya-sama wa Kokurasetai",
        &[125367, 205081, 194884, 151384, 101921, 112641],
    ),
    ("kaguya-sama love is war", &[101921, 112641]),
    ("kaguya-sama love is war season 2", &[112641]),
    ("Reincarnated as a Sword season 2", &[159042]),
    ("Tensei Shitara Ken Deshita season 2", &[159042]),
    ("Durarara!!", &[6746, 20652]),
    ("SPY x FAMILY", &[140960, 142838]),
    ("Jujutsu Kaisen", &[113415, 131573]),
    ("Death Note", &[1535]),
    ("Made in Abyss Movie 3 - Dawn of the Deep Soul", &[100643]),
    ("Saint Seiya", &[1254]),
    ("Saint Seiya The Hades Chapter - Inferno", &[1253]),
    ("Duel Masters!", &[101425, 113242, 1685]),
    ("Duel Masters", &[1685, 101425, 113242]),
    ("The Ultraman", &[100663, 3444]),
    ("Gatchaman", &[3154, 2389]),
    ("New Game!", &[21455, 98292]),
    ("New Game!!", &[98292, 21455]),
    ("Working!!", &[6956, 20819, 10521]),
    ("Working'!!", &[10521, 20819, 6956]),
    ("Working!!!", &[20819, 6956, 10521]),
    ("K-On!", &[5680, 7791]),
    ("K-On!!", &[7791, 5680]),
    ("Hunter x Hunter", &[136, 11061, 138, 137]),
    ("Fruits Basket", &[120, 105334]),
    ("Hunter x Hunter season 2", &[138]),
    ("FAIRY TAIL", &[6702, 20626]),
    ("Fairy Tail season 2", &[20626]),
    ("Bleach", &[269, 116674, 159322, 2889]),
    ("Bleach season 2", &[2889, 159322]),
    ("Go-toubun no Hanayome", &[103572, 109261]),
    ("Go-toubun no Hanayome ∬", &[109261, 103572]),
    ("Saenai Heroine no Sodatekata", &[20657, 21180]),
    ("Saenai Heroine no Sodatekata ♭", &[21180, 20657]),
    ("Kamisama Hajimemashita", &[14713, 20801]),
    ("Kamisama Hajimemashita◎", &[20801, 14713]),
    ("Seitokai Yakuindomo", &[8675, 20448]),
    ("Seitokai Yakuindomo*", &[8675, 20448]),
    ("Seitokai Yakuindomo＊", &[8675, 20448]),
    ("SHOW BY ROCK!!", &[20843, 21476]),
    ("SHOW BY ROCK!!#", &[20843, 21476]),
    ("Naruto", &[20, 10075, 155348, 1735]),
    ("Naruto season 5", &[4437, 10589]),
    ("Sailor Moon", &[530, 740, 14751]),
    ("Sailor Moon season 2", &[103712, 160850, 14751]),
    ("Oshi No Ko", &[150672, 166531, 209827, 182587]),
    ("Oshi No Ko Season 2", &[166531]),
    ("Oshi No Ko Season 3", &[182587]),
    ("Oshi No Ko Final Season", &[209827]),
    ("Marginal", &[1912, 156854, 3661, 21645, 18729]),
    ("Marginal#4", &[1912, 156854, 3661, 21645, 18729]),
    // A season alone finds whichever show lists one first.
    ("Season 2", &[108632]),
    ("Final Season", &[108632]),
    // Nor does the folder shows are kept in say which one it is.
    ("anime Season 2", &[152005]),
    ("Shounen Season 2", &[170892]),
    ("Shounen", &[170892]),
    ("Spice and Wolf", &[145728]),
    ("Shingeki no Kyojin OAD", &[18397]),
    ("School Rumble OVA", &[517]),
    ("High School Fleet", &[21316, 97667]),
    ("High School Fleet OVA", &[97667, 21316]),
    ("Ranma1 2", &[178533, 185731, 210]),
    ("Ranma1 2 Season 2", &[185731, 178533, 210]),
    ("Ranma 1 2", &[210, 185731, 178533]),
    ("Urusei Yatsura", &[1293, 143277, 155645]),
    ("Urusei Yatsura 2nd Season", &[155645, 143277]),
    ("Area 88", &[1488, 98129, 284]),
    ("Golgo 13", &[1760, 4039, 1761]),
    ("Gegege no Kitarou", &[8149, 7307, 8152]),
    // The order is made up: the first entry may be anywhere in it.
    ("Attack on Titan Final Season", &[16498, 110277, 131681]),
    ("Mob Psycho 100", &[21507, 101338]),
    ("Taiho Shichauzo", &[1577, 1372]),
    ("Dirty Pair", &[424, 1796]),
    ("SLAM DUNK", &[170, 1764]),
    ("Fullmetal Alchemist", &[121, 430]),
    ("Yami Shibai season 9", &[135108, 142826, 19383]),
    ("Yami Shibai season 10", &[142826, 203939, 19383]),
    ("Yami Shibai season 16", &[203939, 213359, 19383]),
    ("Yami Shibai season 17", &[213359, 203939, 19383]),
    ("Yami Shibai", &[19383, 135108, 142826, 203939, 213359]),
    ("Yami Shibai 16", &[19383, 213359, 203939]),
];

fn media_json(m: &Media) -> serde_json::Value {
    let &(id, romaji, english, format, episodes, year, sequel) = m;
    let status = |episodes: i32| match episodes {
        0 => "NOT_YET_RELEASED",
        _ => "FINISHED",
    };
    let sequel = MEDIA.iter().find(|s| Some(s.0) == sequel);
    let prequel = MEDIA.iter().find(|s| s.6 == Some(id));
    let edges: Vec<serde_json::Value> = [("SEQUEL", sequel), ("PREQUEL", prequel)]
        .into_iter()
        .filter_map(|(relation, s)| Some((relation, s?)))
        .map(|(relation, s)| {
            json!({
                "relationType": relation,
                "node": {
                    "id": s.0, "idMal": null,
                    "title": { "romaji": s.1, "english": s.2, "native": "" },
                    "format": s.3, "status": status(s.4), "episodes": s.4,
                    "coverImage": { "large": "" }, "type": "ANIME", "seasonYear": s.5
                }
            })
        })
        .collect();
    json!({
        "id": id, "idMal": null,
        "title": { "romaji": romaji, "english": english, "native": "" },
        "synonyms": if id == 235 { json!(["Case Closed"]) } else { json!([]) },
        "coverImage": { "large": "", "extraLarge": "" },
        "bannerImage": "",
        "format": format, "status": status(episodes), "episodes": episodes, "duration": 24,
        "season": "FALL", "seasonYear": year, "endDate": { "year": year },
        "description": "", "genres": [], "averageScore": 80,
        "nextAiringEpisode": null, "streamingEpisodes": [],
        "relations": { "edges": edges }
    })
}

/// Answers a search from [`SEARCHES`] and a detail lookup from [`MEDIA`].
fn answer(req: &wiremock::Request) -> ResponseTemplate {
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
    let find = |id: i64| MEDIA.iter().find(|m| m.0 == id).map(media_json);
    if let Some(q) = body["variables"]["search"].as_str() {
        let media: Vec<serde_json::Value> = SEARCHES
            .iter()
            .find(|(s, _)| s.eq_ignore_ascii_case(q))
            .map(|(_, ids)| ids.iter().filter_map(|id| find(*id)).collect())
            .unwrap_or_default();
        return ok(json!({ "data": { "Page": { "media": media } } }));
    }
    match body["variables"]["id"].as_i64().and_then(find) {
        Some(m) => ok(json!({ "data": { "Media": m } })),
        None => ResponseTemplate::new(404),
    }
}

/// A file as the scan reads it from its path under the scanned folder.
fn scanned(rel: &str) -> CandidateFile {
    let path = PathBuf::from(rel);
    let parsed = manual_import::parse::parse_file(&path);
    CandidateFile {
        file_name: path.file_name().unwrap().to_string_lossy().into_owned(),
        path,
        rel_path: rel.to_string(),
        size_bytes: 1,
        parsed_title: parsed.title,
        title_source: parsed.title_source,
        season: parsed.season,
        episode: parsed.episode,
        year: parsed.year,
        group: parsed.group,
        quality_label: "Unknown".into(),
        selected: true,
        episode_count: parsed.episode_count,
        special: parsed.special,
        special_by_place: parsed.special_by_place,
        source_episode: None,
        unticked_for: None,
    }
}

/// How many of the paths' cards the scan leaves unticked.
async fn unticked(paths: &[&str]) -> usize {
    let (mut groups, _) = manual_import::group_files(paths.iter().map(|p| scanned(p)).collect());
    let db = ryokan::test_support::in_memory_pool().await;
    manual_import::match_groups(&db, &mut groups, &|| false).await;
    groups.iter().filter(|g| g.skipped).count()
}

/// The entry and episode the scan proposes for each path, in order.
async fn proposed(paths: &[&str]) -> Vec<(i64, Option<i32>, bool)> {
    let (mut groups, unmatched) =
        manual_import::group_files(paths.iter().map(|p| scanned(p)).collect());
    assert!(unmatched.is_empty());
    let db = ryokan::test_support::in_memory_pool().await;
    manual_import::match_groups(&db, &mut groups, &|| false).await;
    paths
        .iter()
        .map(|p| {
            let (g, f) = groups
                .iter()
                .find_map(|g| g.files.iter().find(|f| f.rel_path == *p).map(|f| (g, f)))
                .unwrap_or_else(|| panic!("{p} left the review"));
            let id = g.picked().map(|e| e.id).unwrap_or_default();
            (id, f.episode, g.low_confidence)
        })
        .collect()
}

/// AniList over [`MEDIA`], and the published mappings' TMDB rows for it.
async fn start_franchises() -> MockServer {
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        std::env::set_var("JIKAN_API_BASE", "http://127.0.0.1:9");
        std::env::set_var("RYOKAN_KITSU_API_BASE", "http://127.0.0.1:9");
    }
    Mock::given(method("POST"))
        .and(path("/"))
        .respond_with(answer)
        .mount(&mock)
        .await;
    anibridge::seed_tmdb_episode_spans_for_tests(&[
        (69291, 1, 1, 13, 21776, 1),
        (69291, 2, 1, 12, 107717, 1),
        (65942, 1, 1, 25, 21355, 1),
        (65942, 1, 26, 38, 108632, 1),
        (65942, 1, 67, 85, 189046, 1),
        (220542, 1, 1, 24, 161645, 1),
        (220542, 1, 25, 48, 176301, 1),
        (220542, 1, 49, i32::MAX, 195516, 1),
        (117061, 1, 1, 12, 128712, 1),
        (117061, 2, 1, 13, 152677, 1),
        (105248, 1, 1, 10, 120377, 1),
        (105248, 2, 1, 10, 195539, 1),
        (45790, 1, 1, 26, 14719, 1),
        (45790, 6, 1, 1, 190327, 1),
        (45790, 6, 2, 12, 210482, 1),
        (120089, 1, 1, 12, 140960, 1),
        (120089, 1, 13, 25, 142838, 1),
        (30983, 1, 1, i32::MAX, 235, 1),
        // Two entries of a show can hold the same episodes.
        (42444, 1, 1, 12, 1253, 1),
        (42444, 1, 1, 114, 1254, 1),
        (13549, 1, 1, 105, 2389, 1),
        (13549, 1, 1, 3, 3154, 1),
        // Nothing holds `Duel Masters!` or `The☆Ultraman`.
        (46392, 1, 1, 26, 1685, 1),
        (46392, 4, 1, 25, 10526, 1),
        (80795, 1, 1, 13, 100663, 1),
        (67012, 1, 1, 12, 21455, 1),
        (67012, 2, 1, 12, 98292, 1),
        (46153, 1, 1, 13, 6956, 1),
        (46153, 2, 1, 13, 10521, 1),
        (46153, 3, 1, 13, 20819, 1),
        (45952, 1, 1, 62, 136, 1),
        (45952, 2, 1, 8, 137, 1),
        (45952, 3, 1, 8, 138, 1),
        (46298, 1, 1, 62, 11061, 1),
        (46298, 2, 63, 136, 11061, 63),
        (36941, 1, 1, 26, 120, 1),
        (85991, 1, 1, 25, 105334, 1),
        (46261, 1, 1, 48, 6702, 1),
        (30984, 1, 1, 366, 269, 1),
        (30984, 2, 1, 13, 116674, 1),
        (30984, 2, 14, 26, 159322, 1),
        (83121, 1, 1, 12, 101921, 1),
        (83121, 2, 1, 12, 112641, 1),
        (36697, 1, 1, 13, 8675, 1),
        (36697, 2, 1, 13, 20448, 1),
        (65036, 1, 1, 12, 20843, 1),
        (65036, 2, 1, 12, 21476, 1),
        (46260, 1, 1, 52, 20, 1),
        (46260, 2, 53, 104, 20, 53),
        (31910, 1, 1, 32, 1735, 1),
        (31910, 5, 1, 24, 1735, 89),
        (3570, 1, 1, 46, 530, 1),
        (3570, 2, 1, 43, 740, 1),
        (61339, 1, 1, 14, 14751, 1),
        (203737, 1, 1, 11, 150672, 1),
        (203737, 1, 12, 24, 166531, 1),
        (203737, 1, 25, 35, 182587, 1),
        (259140, 1, 1, 12, 178533, 1),
        (259140, 1, 13, 24, 185731, 1),
        (154524, 1, 1, 23, 143277, 1),
        (154524, 1, 24, 46, 155645, 1),
        (34823, 1, 1, 12, 284, 1),
        (42395, 1, 1, 50, 4039, 1),
        (37144, 3, 1, 108, 7307, 1),
        (43032, 1, 1, 4, 1577, 1),
        (67075, 1, 1, 12, 21507, 1),
        (67075, 2, 1, 13, 101338, 1),
        (45930, 1, 1, 101, 170, 1),
        // The show's newest seasons are not in yet, and TVDB lists none.
        (56559, 1, 1, 13, 19383, 1),
        (56559, 9, 1, 13, 135108, 1),
        (56559, 10, 1, 13, 142826, 1),
    ])
    .await;
    // The same shows by TVDB's seasons.
    anibridge::add_tvdb_episode_spans_for_tests(&[
        (318893, 1, 1, 13, 21776, 1),
        (318893, 2, 1, 12, 107717, 1),
        (309532, 1, 1, 12, 21455, 1),
        (309532, 2, 1, 12, 98292, 1),
        (79076, 1, 1, 62, 136, 1),
        (79076, 2, 1, 8, 137, 1),
        (79076, 3, 1, 8, 138, 1),
        (252322, 1, 1, 58, 11061, 1),
        (252322, 2, 1, 78, 11061, 59),
        (114801, 1, 1, 48, 6702, 1),
        (114801, 2, 1, 48, 6702, 49),
        (114801, 5, 1, 51, 20626, 1),
        (74796, 0, 4, 4, 2889, 1),
        (74796, 1, 1, 20, 269, 1),
        (74796, 2, 1, 21, 269, 21),
        (74796, 17, 1, 13, 116674, 1),
        (74796, 17, 14, 26, 159322, 1),
        (354198, 1, 1, 12, 101921, 1),
        (354198, 2, 1, 12, 112641, 1),
        (173271, 1, 1, 13, 8675, 1),
        (173271, 2, 1, 13, 20448, 1),
        (291726, 1, 1, 12, 20843, 1),
        (291726, 2, 1, 12, 21476, 1),
        (78857, 1, 1, 35, 20, 1),
        (78857, 5, 1, 41, 20, 180),
        (79824, 0, 2, 2, 4437, 1),
        (79824, 0, 7, 7, 10589, 1),
        (79824, 1, 1, 32, 1735, 1),
        (79824, 5, 1, 24, 1735, 89),
        (78500, 1, 1, 46, 530, 1),
        (78500, 2, 1, 43, 740, 1),
        (275039, 0, 3, 3, 103712, 1),
        (275039, 0, 5, 5, 160850, 1),
        (275039, 1, 1, 14, 14751, 1),
        (275039, 2, 1, 12, 14751, 15),
        (1429, 0, 1, 3, 18397, 1),
        (1429, 4, 1, 16, 110277, 1),
        // The season opens with the OVA the series followed.
        (80054, 1, 1, 4, 1577, 1),
        (80054, 1, 5, 51, 1372, 1),
        (307375, 1, 1, 12, 21507, 1),
        (307375, 2, 1, 13, 101338, 1),
    ])
    .await;
    mock
}

async fn stop_franchises() {
    anibridge::clear_cache_for_tests().await;
    // Not unset: an import's hydration may still be running, and would ask
    // the real AniList.
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9");
    }
    anilist::reset_state_for_tests();
}

/// Every path is proposed as `(entry, episode)`, with nothing to check.
async fn assert_proposed(expected: &[(&str, i64, i32)]) {
    let paths: Vec<&str> = expected.iter().map(|(p, _, _)| *p).collect();
    for ((path, id, ep), got) in expected.iter().zip(proposed(&paths).await) {
        assert_eq!(got, (*id, Some(*ep), false), "{path}");
    }
}

// Several tests, not one: the AniList client spaces its requests, and nextest
// runs these side by side.

/// One series folder per AniList entry, every file `S01`: Ryokan's own
/// library, where the title's season words say which entry it is.
#[tokio::test]
async fn a_series_per_season_library_matches_the_season_in_the_title() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "Re_ZERO -Starting Life in Another World- Season 4/Season 01/Re_ZERO -Starting Life in Another World- Season 4 - S01E01.mkv",
            189046,
            1,
        ),
        (
            "Re_ZERO -Starting Life in Another World- Season 4/Season 01/Re_ZERO -Starting Life in Another World- Season 4 - S01E19.mkv",
            189046,
            19,
        ),
        (
            "The Apothecary Diaries Season 3/Season 01/The Apothecary Diaries Season 3 - S01E01.mkv",
            195516,
            1,
        ),
        (
            "The Apothecary Diaries Season 3/Season 01/Kusuriya no Hitorigoto 3rd Season - S01E12 - Episode 12.mkv",
            195516,
            12,
        ),
        (
            "The Detective Is Already Dead Season 2/Season 01/The Detective Is Already Dead Season 2 - S01E08 - Episode 8.mkv",
            152677,
            8,
        ),
        (
            "The Detective Is Already Dead Season 2/Season 01/Tantei wa Mou, Shindeiru. Season 2 - S01E11 - Episode 11.mkv",
            152677,
            11,
        ),
        (
            "The Detective Is Already Dead Season 2/Season 01/[SubsPlease] Tantei wa Mou, Shindeiru. S2 - 03 (1080p) [A555AD35].mkv",
            152677,
            3,
        ),
    ])
    .await;
    stop_franchises().await;
}

/// The same library's sequels and spin-offs that no season marker names.
#[tokio::test]
async fn a_series_per_entry_library_matches_the_entry_in_the_title() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "Cyberpunk_ Edgerunners 2/Season 01/Cyberpunk_ Edgerunners 2 - S01E01 - Last Chance for a Slow Dance.mkv",
            195539,
            1,
        ),
        (
            "STEEL BALL RUN JoJo's Bizarre Adventure 1st STAGE/Season 01/[Erai-raws] JoJo no Kimyou na Bouken - Steel Ball Run - 01 [1080p NF WEB-DL AVC AAC][MultiSub][182262FE].mkv",
            190327,
            1,
        ),
        // The release counts on from 1st STAGE's one episode.
        (
            "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE/Season 01/[Erai-raws] JoJo no Kimyou na Bouken - Steel Ball Run - 06 [1080p NF WEBRip HEVC AAC][MultiSub][01519664].mkv",
            210482,
            5,
        ),
        (
            "STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE/Season 01/STEEL BALL RUN JoJo's Bizarre Adventure 2nd - 3rd STAGE - S01E09 - Frightening Monsters, Part 2.mkv",
            210482,
            9,
        ),
        // Both cours are TMDB's season 1.
        (
            "SPY x FAMILY Cour 2/Season 01/SPY x FAMILY Cour 2 - S01E03.mkv",
            142838,
            3,
        ),
    ])
    .await;
    stop_franchises().await;
}

/// TMDB's layout: the show's name, and a season 1 that runs on through the
/// sequels.
#[tokio::test]
async fn a_tmdb_season_one_is_still_mapped_by_its_numbers() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "Re ZERO Starting Life in Another World/Season 01/Re ZERO Starting Life in Another World - S01E05.mkv",
            21355,
            5,
        ),
        (
            "Re ZERO Starting Life in Another World/Season 01/Re ZERO Starting Life in Another World - S01E70.mkv",
            189046,
            4,
        ),
        (
            "The Apothecary Diaries/Season 01/The Apothecary Diaries - S01E30.mkv",
            176301,
            6,
        ),
        // The name TMDB has for Detective Conan. The search's best match for
        // it is a special.
        ("Case Closed/Season 01/Case Closed - S01E05.mkv", 235, 5),
    ])
    .await;

    // A season AniList does not find is flagged, not passed off as the first.
    let got = proposed(&[
        "The Apothecary Diaries Season 9/Season 01/The Apothecary Diaries Season 9 - S01E01.mkv",
    ])
    .await;
    assert!(got[0].2, "{got:?}");
    stop_franchises().await;
}

/// Each path's proposed entry, episode and tick.
async fn ticked(paths: &[&str]) -> Vec<(i64, Option<i32>, bool)> {
    let (mut groups, _) = manual_import::group_files(paths.iter().map(|p| scanned(p)).collect());
    let db = ryokan::test_support::in_memory_pool().await;
    manual_import::match_groups(&db, &mut groups, &|| false).await;
    paths
        .iter()
        .map(|p| {
            groups
                .iter()
                .find_map(|g| {
                    let f = g.files.iter().find(|f| f.rel_path == *p)?;
                    Some((g.picked()?.id, f.episode, f.selected))
                })
                .unwrap_or_else(|| panic!("{p} has no match"))
        })
        .collect()
}

/// A disc release numbers a season's extra episode on from its last, which
/// is no absolute number.
#[tokio::test]
async fn a_number_just_past_the_season_is_not_the_sequels() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let got = ticked(&[
        "[Drag] Durarara!! - 24 (BD 1080p x264 10-bit FLAC) [9D3A0B11].mkv",
        "[Drag] Durarara!! - 25 (BD 1080p x264 10-bit FLAC) [B1E6C410].mkv",
        // Nothing in the name says disc: left to the user.
        "[Anime Time] Durarara!! - 25.mkv",
        // A film's number is its place among the films.
        "Made in Abyss Movie 3 - Dawn of the Deep Soul (2020) [Bluray-1080p].mkv",
    ])
    .await;
    assert_eq!(
        got,
        [
            (6746, Some(24), true),
            (6746, Some(25), true),
            (6746, Some(25), false),
            (100643, Some(3), false),
        ]
    );
    stop_franchises().await;
}

/// A film whose name ends in a number, beside the series of the name before
/// it, and a hand-kept season whose files have only their episodes' titles.
#[tokio::test]
async fn a_name_and_its_number_go_to_the_entry_they_are() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let got = proposed(&[
        "Movies/Jujutsu Kaisen 0 (2021)/Jujutsu Kaisen 0 (2021) [v3] [BD 1080p HEVC Dual-Audio] [Vodes].mkv",
        "Jujutsu Kaisen - 01 [1080p].mkv",
        "Death Note/Season 01/01 - Rebirth.mkv",
        "Death Note/Season 01/02 - Confrontation.mkv",
        "Death Note/Season 01/03 - Dealings.mkv",
    ])
    .await;
    assert_eq!(
        got,
        [
            (131573, Some(1), false),
            (113415, Some(1), false),
            (1535, Some(1), false),
            (1535, Some(2), false),
            (1535, Some(3), false),
        ]
    );
    stop_franchises().await;
}

/// A folder numbered straight through is still split, up to the last
/// episode of each entry.
#[tokio::test]
async fn a_folder_numbered_through_two_cours_is_still_split() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let names: Vec<String> = (1..=25)
        .map(|n| format!("SPY x FAMILY - {n:02} [1080p].mkv"))
        .collect();
    let paths: Vec<&str> = names.iter().map(String::as_str).collect();
    let expected: Vec<(i64, Option<i32>, bool)> = (1..=25)
        .map(|n| match n {
            1..=12 => (140960, Some(n), true),
            _ => (142838, Some(n - 12), true),
        })
        .collect();
    assert_eq!(ticked(&paths).await, expected);
    stop_franchises().await;
}

/// The sequel can't be looked up: whether it holds the numbers past the
/// season's end is not known, so they are the user's to tick.
#[tokio::test]
async fn numbers_past_a_season_wait_when_the_sequel_cannot_be_looked_up() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let mock = start_franchises().await;
    Mock::given(|req: &wiremock::Request| {
        !String::from_utf8_lossy(&req.body).contains("SEARCH_MATCH")
    })
    .respond_with(ResponseTemplate::new(503))
    .with_priority(1)
    .mount(&mock)
    .await;
    let got = ticked(&[
        "SPY x FAMILY - 12 [1080p].mkv",
        "SPY x FAMILY - 32 [1080p].mkv",
    ])
    .await;
    assert_eq!(got, [(140960, Some(12), true), (140960, Some(32), false)]);
    stop_franchises().await;
}

/// Weeklies of a later season, numbered on from the first one, kept under
/// the season's name. The mappings have no such season of the show on TMDB.
#[tokio::test]
async fn a_season_s_absolute_numbers_are_read_under_its_own_folder() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    for folder in [
        "Kusuriya no Hitorigoto",
        "Kusuriya no Hitorigoto S3",
        "Kusuriya no Hitorigoto/Season 03",
    ] {
        let paths = [55, 56, 60].map(|n| {
            format!("{folder}/[ASW] Kusuriya no Hitorigoto - {n} [1080p HEVC x265 10Bit][AAC].mkv")
        });
        assert_proposed(&[
            (&paths[0], 195516, 7),
            (&paths[1], 195516, 8),
            (&paths[2], 195516, 12),
        ])
        .await;
    }
    // A number of the season's own.
    let own = "Kusuriya no Hitorigoto/Season 03/[Group] Kusuriya no Hitorigoto - 05 [1080p].mkv";
    assert_proposed(&[(own, 195516, 5)]).await;
    // Past its end, and in a tag. The season has no such episodes, so the
    // row is one to check.
    let past = [
        "Kusuriya no Hitorigoto/Season 03/[Other] Kusuriya no Hitorigoto - 61 [1080p].mkv",
        "Kusuriya no Hitorigoto/Season 03/Kusuriya no Hitorigoto - S03E55 [1080p].mkv",
    ];
    assert_eq!(
        proposed(&past).await,
        [(195516, Some(61), true), (195516, Some(55), true)]
    );
    // Numbers of the season's own, past its end, and in a tag. The card says
    // to check it: 55 and 61 are no episodes of a season of 12.
    let paths = [
        "Kusuriya no Hitorigoto/Season 03/[Group] Kusuriya no Hitorigoto - 05 [1080p].mkv",
        "Kusuriya no Hitorigoto/Season 03/[Other] Kusuriya no Hitorigoto - 61 [1080p].mkv",
        "Kusuriya no Hitorigoto/Season 03/Kusuriya no Hitorigoto - S03E55 [1080p].mkv",
    ];
    assert_eq!(
        proposed(&paths).await,
        [5, 61, 55].map(|ep| (195516, Some(ep), true))
    );
    stop_franchises().await;
}

/// A sequel no rule and no cached relation knows: AniList's own relations
/// say how many episodes come before it, and a film between two seasons
/// adds none.
#[tokio::test]
async fn an_unknown_sequel_s_offset_is_walked_from_anilist() {
    use ryokan::services::manual_import::mapping::{apply_season_mapping, apply_season_offset};
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    anilist::reset_state_for_tests();
    let mock = MockServer::start().await;
    unsafe {
        std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
    }
    let edge = |id: i64, format: &str, episodes: Option<i32>| {
        json!({
            "relationType": "PREQUEL",
            "node": {
                "id": id, "idMal": null,
                "title": { "romaji": "Show Title", "english": "", "native": "" },
                "format": format, "status": "FINISHED", "episodes": episodes,
                "coverImage": { "large": "" }, "type": "ANIME", "seasonYear": 2020
            }
        })
    };
    // 9503 follows 9502 (13) and a film, 9502 follows 9501 (12). 9603
    // follows an entry with no count.
    for (id, edges) in [
        (
            9503,
            vec![edge(9509, "MOVIE", Some(1)), edge(9502, "TV", Some(13))],
        ),
        (9502, vec![edge(9501, "TV", Some(12))]),
        (9501, vec![]),
        (9603, vec![edge(9602, "TV", None)]),
    ] {
        let mut body = detail_response(id, "Show Title", 12, None);
        body["data"]["Media"]["relations"]["edges"] = json!(edges);
        Mock::given(method("POST"))
            .and(path("/"))
            .and(body_string_contains(format!("\"id\":{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&mock)
            .await;
    }
    anibridge::seed_tmdb_episode_spans_for_tests(&[
        (95, 1, 26, 37, 9503, 1),
        (96, 1, 26, 37, 9603, 1),
    ])
    .await;
    let db = ryokan::test_support::in_memory_pool().await;
    for (id, read) in [(9503, (Some(5), Some(30))), (9603, (Some(30), None))] {
        let mut g = group();
        g.files = vec![file("Show Title/Season 03/[Group] Show Title - 30.mkv", 30)];
        g.candidates = serde_json::from_value(json!([{
            "id": id, "id_mal": null, "title_romaji": "Show Title Season 3",
            "title_english": "", "title_native": "", "cover_url": "", "format": "TV",
            "status": "FINISHED", "status_display": "", "episodes": 12,
            "season_year": 2024, "source": "anilist", "average_score": null
        }]))
        .unwrap();
        g.pick = Some(0);
        let g = apply_season_offset(&db, g).await;
        assert_eq!(
            (g.files[0].episode, g.files[0].source_episode),
            read,
            "{id}"
        );
    }

    // TMDB numbers the season from 1 and has no episode 30 in it, and
    // neither has the entry. Read as its fifth, the file is ticked again;
    // a number that stays past the entry's end is not.
    anibridge::seed_tmdb_episode_spans_for_tests(&[(95, 3, 1, 12, 9503, 1)]).await;
    let mut g = group();
    g.files = vec![
        file("Show Title/Season 03/[Own] Show Title - 03.mkv", 3),
        file("Show Title/Season 03/[Group] Show Title - 30.mkv", 30),
        file("Show Title/Season 03/[Other] Show Title - 45.mkv", 45),
    ];
    g.candidates = serde_json::from_value(json!([{
        "id": 9503, "id_mal": null, "title_romaji": "Show Title Season 3",
        "title_english": "", "title_native": "", "cover_url": "", "format": "TV",
        "status": "FINISHED", "status_display": "", "episodes": 12,
        "season_year": 2024, "source": "anilist", "average_score": null
    }]))
    .unwrap();
    g.pick = Some(0);
    let mut read = Vec::new();
    for g in apply_season_mapping(&db, vec![g]).await {
        read.extend(g.files.iter().map(|f| (f.episode, f.selected)));
    }
    assert_eq!(read, [(Some(3), true), (Some(5), true), (Some(45), false)]);
}

/// `S01` files whose TMDB season 1 is, or looks like, another entry's: the
/// mappings file an OVA over the same episodes, or don't know the show and
/// the search lists a namesake they do know.
#[tokio::test]
async fn a_season_one_stays_with_the_show_it_names() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "[DragsterPS] Saint Seiya S01 [1080p] [Multi-Audio] [Multi-Subs]/[DragsterPS] Saint Seiya S01E03 [1080p] [Multi-Audio] [Multi-Subs] [33D82B70].mkv",
            1254,
            3,
        ),
        (
            "Duel Masters! (2018)/Season 01/[YES] Duel Masters! (2018) - 01 (AniTV 1280x720 AVC AAC).mkv",
            101425,
            1,
        ),
        (
            "The Ultraman (1979)/Season 01/The Ultraman (1979) - S01E05.mkv",
            3444,
            5,
        ),
        // The search picks the OVA, which holds 3 of the series' 105.
        ("Gatchaman/Season 01/Gatchaman - S01E05.mkv", 2389, 5),
    ])
    .await;
    stop_franchises().await;
}

/// `Duel Masters` and `Duel Masters!` are one name but for its mark, and
/// only the first is known to have a season 4. The file stays with the show
/// it names, for a person to look at.
#[tokio::test]
async fn a_season_of_a_namesake_is_flagged_and_unticked() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let path = "Duel Masters! (2018)/Season 04/Duel Masters! (2018) - S04E05.mkv";
    let (mut groups, _) = manual_import::group_files(vec![scanned(path)]);
    let db = ryokan::test_support::in_memory_pool().await;
    manual_import::match_groups(&db, &mut groups, &|| false).await;
    let [g] = &groups[..] else {
        panic!("{} groups", groups.len())
    };
    assert_eq!(g.picked().map(|e| e.id), Some(101425));
    assert!(g.low_confidence && g.skipped, "{:?}", g.mapping_note);
}

/// A web series' `Season 00` numbers its specials: `S00E16` is no episode
/// of the sequel that follows its 13, where a plain `- 17` is. (`- 14` to
/// `- 16` could be a disc's extras.)
#[tokio::test]
async fn a_web_series_specials_are_not_counted_on_to_its_sequel() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let special = "Lord of Mysteries (2025)/Season 00/Lord of Mysteries (2025) - S00E16 (WEBRip-1080p AV1 AAC)-NOGRP.mkv";
    assert_proposed(&[
        (special, 137667, 16),
        (
            "Lord of Mysteries (2025)/Lord of Mysteries - 17.mkv",
            206874,
            4,
        ),
    ])
    .await;
    stop_franchises().await;
}

/// An OVA's files keep their numbers with the OVA: the season folder they
/// are in, and the season that follows the OVA, are the TV series'.
#[tokio::test]
async fn an_ovas_files_are_not_a_tv_seasons_episodes() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let expected = [
        (
            "Attack on Titan/Season 04/[Erai-raws] Shingeki no Kyojin OAD - 08 END [1080p][Multiple Subtitle].mkv",
            18397,
            8,
        ),
        ("School Rumble/School Rumble OVA - 01 (DVD).mkv", 517, 1),
        ("School Rumble/School Rumble OVA - 03 (DVD).mkv", 517, 3),
    ];
    let paths = expected.map(|(path, _, _)| path);
    for ((path, id, ep), got) in expected.into_iter().zip(proposed(&paths).await) {
        assert_eq!((got.0, got.1), (id, Some(ep)), "{path}");
    }
    stop_franchises().await;
}

/// One marked special in the folder does not keep the episodes beside it
/// from the season they are counted on to.
#[tokio::test]
async fn a_special_beside_a_web_seriess_episodes_keeps_none_from_the_sequel() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let expected = [
        (
            "Sailor Moon Crystal/Sailor Moon Crystal - 25.mkv",
            14751,
            25,
        ),
        ("Sailor Moon Crystal/Sailor Moon Crystal - 27.mkv", 21462, 1),
        (
            "Sailor Moon Crystal/Sailor Moon Crystal - 39.mkv",
            21462,
            13,
        ),
        (
            "Sailor Moon Crystal/Sailor Moon Crystal - SP1.mkv",
            14751,
            1,
        ),
    ];
    let paths = expected.map(|(path, _, _)| path);
    for ((path, id, ep), got) in expected.into_iter().zip(proposed(&paths).await) {
        assert_eq!((got.0, got.1), (id, Some(ep)), "{path}");
    }
    stop_franchises().await;
}

/// Every path's match, and whether the file is a special of it.
async fn assert_specials(expected: &[(&str, i64, bool)]) {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let files = expected.iter().map(|(p, _, _)| scanned(p)).collect();
    let (mut groups, _) = manual_import::group_files(files);
    let db = ryokan::test_support::in_memory_pool().await;
    manual_import::match_groups(&db, &mut groups, &|| false).await;
    for (path, id, special) in expected {
        let found = groups.iter().find_map(|g| {
            let f = g.files.iter().find(|f| f.rel_path == *path)?;
            let entry = g.picked()?;
            Some((entry.id, f.is_special_of(entry)))
        });
        assert_eq!(found, Some((*id, *special)), "{path}");
    }
    stop_franchises().await;
}

/// An entry of its own in the show's folder: an OVA and a short.
#[tokio::test]
async fn a_side_entrys_episodes_are_told_from_the_shows_specials() {
    assert_specials(&[
        (
            "Attack on Titan/Specials/[DeadFish] Shingeki no Kyojin: Kuinaki Sentaku - 01 - OVA.mkv",
            20811,
            false,
        ),
        // Past the entry's end, or tagged: a number of the show's.
        (
            "Attack on Titan/Specials/Shingeki no Kyojin: Kuinaki Sentaku - 03.mkv",
            20811,
            true,
        ),
        (
            "Attack on Titan/Specials/Shingeki no Kyojin: Kuinaki Sentaku - S00E02.mkv",
            20811,
            true,
        ),
        (
            "Re ZERO Starting Life in Another World/Season 00/Re Zero kara Hajimeru Break Time - 03.mkv",
            21780,
            false,
        ),
    ])
    .await;
}

/// `Anime/Specials` is no show's folder.
#[tokio::test]
async fn a_specials_folder_can_be_a_collection_of_shows() {
    assert_specials(&[
        // The show's folder is in English, its files are not.
        (
            "Anime/Specials/Kaguya-sama Stairway to Adulthood/[SubsPlease] Kaguya-sama wa Kokurasetai - Otona e no Kaidan - 01 (1080p) [32DA56DA].mkv",
            194884,
            false,
        ),
        // Each show's specials, by the file's own name.
        (
            "Anime/Specials/Lord of Mysteries/[SubsPlease] Lord of Mysteries - Specials - 02 (1080p) [94F7C2CE].mkv",
            137667,
            true,
        ),
        // Nothing says whose specials they are.
        ("Anime/Specials/Lord of Mysteries - 03.mkv", 137667, true),
    ])
    .await;
}

/// A folder called what several entries' names have in common is the show's,
/// and the film kept in it is the film.
#[tokio::test]
async fn a_film_in_a_folder_with_part_of_the_shows_name_is_the_film() {
    assert_specials(&[(
        "Evangelion/Specials/Neon Genesis Evangelion - The End of Evangelion - 01.mkv",
        32,
        false,
    )])
    .await;
}

/// The usual name of a film has no number.
#[tokio::test]
async fn a_film_without_a_number_is_the_film_wherever_it_is_kept() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let film = "Neon Genesis Evangelion - The End of Evangelion";
    let series = "Neon Genesis Evangelion/Season 01/Neon Genesis Evangelion - S01E01.mkv";
    for folder in [
        film,
        "Neon Genesis Evangelion",
        "Neon Genesis Evangelion/Movies",
        "Neon Genesis Evangelion/Specials",
        "Neon Genesis Evangelion/Season 00",
        "Evangelion/Specials",
    ] {
        let path = format!("{folder}/{film} [BD 1080p].mkv");
        let mut got = ticked(&[series, &path]).await;
        got.sort_unstable();
        assert_eq!(got, [(30, Some(1), true), (32, Some(1), true)], "{path}");
    }
    stop_franchises().await;
}

/// In such a folder a number is the match's own only when the match can be
/// no show and no season.
#[tokio::test]
async fn a_folder_with_part_of_the_shows_name_holds_specials() {
    assert_specials(&[
        // Past the entry's end.
        (
            "Kaguya-sama wa Kokurasetai/Specials/Kaguya-sama wa Kokurasetai - Otona e no Kaidan - 03.mkv",
            194884,
            true,
        ),
        // Only a part of the entry's name.
        (
            "Kaguya-sama wa Kokurasetai/Specials/Kaguya-sama wa Kokurasetai - Kaidan - 01.mkv",
            194884,
            true,
        ),
        // A season's extras are numbered under its name as well.
        (
            "Kaguya-sama wa Kokurasetai/Season 00/Kaguya-sama wa Kokurasetai - Ultra Romantic - 02.mkv",
            125367,
            true,
        ),
    ])
    .await;
}

/// The show itself, by its full name in a folder with a part of it.
#[tokio::test]
async fn a_shows_full_name_in_a_folder_with_part_of_it_is_no_episode() {
    assert_specials(&[
        (
            "Guimi Zhi Zhu/Specials/Guimi Zhi Zhu Xiaochou Pian - 12.mkv",
            137667,
            true,
        ),
        // An OVA can be the first of a franchise.
        (
            "Tenchi Muyo/Specials/Tenchi Muyo! Ryo-Ohki - 02.mkv",
            539,
            true,
        ),
    ])
    .await;
}

/// With the folder's show not to be looked up, the file stays a special.
#[tokio::test]
async fn a_specials_folder_nobody_can_look_up_holds_specials() {
    let _gate = ENV_LOCK.lock().await;
    unsafe {
        for base in [
            "RYOKAN_ANILIST_API_BASE",
            "JIKAN_API_BASE",
            "RYOKAN_KITSU_API_BASE",
        ] {
            std::env::set_var(base, "http://127.0.0.1:9");
        }
    }
    let path = "Not Searched Before/Specials/Show OVA/Show - 01.mkv";
    let (mut groups, _) = manual_import::group_files(vec![scanned(path)]);
    let g = &mut groups[0];
    g.candidates = vec![anilist::AnimeEntry {
        id: 1,
        id_mal: None,
        title_romaji: "Show: Side Story".into(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "OVA".into(),
        status: "FINISHED".into(),
        status_display: String::new(),
        episodes: Some(2),
        season_year: None,
        source: "anilist".into(),
        average_score: None,
    }];
    g.pick = Some(0);
    manual_import::specials::settle(g).await;
    assert!(g.files[0].special_by_place);
    unsafe {
        std::env::remove_var("RYOKAN_ANILIST_API_BASE");
    }
    anilist::reset_state_for_tests();
}

/// Seasons whose names differ by punctuation alone, one folder a season
/// with every file numbered from 1: each season is its own series.
#[tokio::test]
async fn seasons_named_apart_by_punctuation_are_matched_apart() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "New Game!/[AV1ARY] New Game! - 01 (BD 1080p AV1 Opus).mkv",
            21455,
            1,
        ),
        (
            "New Game!/[AV1ARY] New Game! - 12 (BD 1080p AV1 Opus).mkv",
            21455,
            12,
        ),
        (
            "New Game!!/[AV1ARY] New Game!! - 01 (BD 1080p AV1 Opus).mkv",
            98292,
            1,
        ),
        (
            "New Game!!/[AV1ARY] New Game!! - 12 (BD 1080p AV1 Opus).mkv",
            98292,
            12,
        ),
        (
            "Working!!/[DB]Working!!_-_01_(10bit_BD1080p_x265).mkv",
            6956,
            1,
        ),
        (
            "Working'!!/[DB]Working'!!_-_01_(10bit_BD1080p_x265).mkv",
            10521,
            1,
        ),
        (
            "Working!!!/[DB]Working!!!_-_01_(10bit_BD1080p_x265).mkv",
            20819,
            1,
        ),
    ])
    .await;

    // AniList's English name for the second one is `K-ON! Season 2`. (Both
    // are flagged: no word of the name is long enough to vouch for it.)
    let got = proposed(&[
        "K-On!/K-On!_Ep01.mkv",
        "K-On!!/K-On!!_Ep01.mkv",
        "K-On!!/K-On!!_Ep26.mkv",
    ])
    .await;
    let got: Vec<_> = got.iter().map(|(id, ep, _)| (*id, *ep)).collect();
    assert_eq!(
        got,
        [(5680, Some(1)), (7791, Some(1)), (7791, Some(26))],
        "K-On! and K-On!!"
    );

    // Ryokan's own library of the same two. TMDB's season 1 is the first
    // entry's, and the punctuation says these files are not.
    assert_proposed(&[
        (
            "NEW GAME!/Season 01/NEW GAME! - S01E01 - Episode 1.mkv",
            21455,
            1,
        ),
        (
            "NEW GAME!!/Season 01/NEW GAME!! - S01E01 - Episode 1.mkv",
            98292,
            1,
        ),
    ])
    .await;
    stop_franchises().await;
}

/// Any other symbol that closes a season's name does the same, here in
/// Ryokan's own names.
#[tokio::test]
async fn seasons_named_apart_by_any_symbol_are_matched_apart() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "Go-toubun no Hanayome/Season 01/Go-toubun no Hanayome - S01E01 - Episode 1.mkv",
            103572,
            1,
        ),
        (
            "Go-toubun no Hanayome ∬/Season 01/Go-toubun no Hanayome ∬ - S01E01 - Episode 1.mkv",
            109261,
            1,
        ),
        (
            "Saenai Heroine no Sodatekata/Season 01/Saenai Heroine no Sodatekata - S01E01 - Episode 1.mkv",
            20657,
            1,
        ),
        (
            "Saenai Heroine no Sodatekata ♭/Season 01/Saenai Heroine no Sodatekata ♭ - S01E01 - Episode 1.mkv",
            21180,
            1,
        ),
        (
            "Kamisama Hajimemashita/Season 01/Kamisama Hajimemashita - S01E01 - Episode 1.mkv",
            14713,
            1,
        ),
        (
            "Kamisama Hajimemashita◎/Season 01/Kamisama Hajimemashita◎ - S01E01 - Episode 1.mkv",
            20801,
            1,
        ),
        (
            "SHOW BY ROCK!!/Season 01/SHOW BY ROCK!! - S01E01 - Episode 1.mkv",
            20843,
            1,
        ),
        (
            "SHOW BY ROCK!!#/Season 01/SHOW BY ROCK!!# - S01E01 - Episode 1.mkv",
            21476,
            1,
        ),
    ])
    .await;
    stop_franchises().await;
}

/// The same in release names: two loose files, and a second season alone.
#[tokio::test]
async fn a_symbol_in_a_release_name_tells_its_season() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        ("Seitokai Yakuindomo - 02.mkv", 8675, 2),
        ("Seitokai Yakuindomo＊ - 02.mkv", 20448, 2),
    ])
    .await;
    for (path, id) in [
        (
            "[LowPower-Raws] Saenai Heroine no Sodatekata ♭ (BD 720P x264 10bit AAC)/01.mkv",
            21180,
        ),
        (
            "Kamisama Hajimemashita◎[BD][Rhythm]/Kamisama Hajimemashita - 01.mkv",
            20801,
        ),
        (
            "[DeadFish] Seitokai Yakuindomo* - 01 [BD][720p][AAC].mp4",
            20448,
        ),
    ] {
        assert_proposed(&[(path, id, 1)]).await;
    }
    stop_franchises().await;
}

/// Shows of one title that only the year tells apart, each its own series.
#[tokio::test]
async fn same_title_shows_are_matched_by_their_year() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    // Both batches as released.
    assert_proposed(&[
        (
            "[Judas] Hunter x Hunter (1999) (Season 1 + OAVs + Greed Island + Final) [DVD 480p][HEVC x265 10bit][Multi-Subs] (Batch)/[Judas] Hunter x Hunter (1999) - S01E01.mkv",
            136,
            1,
        ),
        (
            "[Judas] Hunter x Hunter (1999) (Season 1 + OAVs + Greed Island + Final) [DVD 480p][HEVC x265 10bit][Multi-Subs] (Batch)/[Judas] Hunter x Hunter (1999) - S01E12.mkv",
            136,
            12,
        ),
        (
            "[Judas] Hunter x Hunter (2011) (Complete Series + Movies) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs] (Batch)/[Judas] Hunter x Hunter (2011) - S01E002.mkv",
            11061,
            2,
        ),
        (
            "[Judas] Hunter x Hunter (2011) (Complete Series + Movies) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs] (Batch)/[Judas] Hunter x Hunter (2011) - S01E015.mkv",
            11061,
            15,
        ),
    ])
    .await;

    // Sonarr's layout: only the newer show has a year, and with some naming
    // settings only on its folder.
    assert_proposed(&[
        (
            "Hunter x Hunter/Season 1/Hunter x Hunter - S01E01 - DVD.mkv",
            136,
            1,
        ),
        (
            "Hunter x Hunter (2011)/Season 1/Hunter x Hunter (2011) - S01E02 - Bluray-1080p.mkv",
            11061,
            2,
        ),
        (
            "Fruits Basket/Season 1/Fruits Basket - S01E03 - DVD.mkv",
            120,
            3,
        ),
        (
            "Fruits Basket (2019)/Season 1/Fruits Basket - S01E03 - Bluray-1080p.mkv",
            105334,
            3,
        ),
        // Ryokan's own library: TMDB's season 1 is the first show's.
        (
            "FAIRY TAIL/Season 01/FAIRY TAIL - S01E04 - Episode 4.mkv",
            6702,
            4,
        ),
        (
            "FAIRY TAIL (2014)/Season 01/FAIRY TAIL (2014) - S01E04 - Episode 4.mkv",
            20626,
            4,
        ),
    ])
    .await;
    stop_franchises().await;
}

/// AniList's own `(TV)` or `(1985 Movie)` behind the name, and a number the
/// name itself ends in.
#[tokio::test]
async fn a_note_or_a_number_in_the_name_tells_its_show() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        ("Area 88/Area 88 - 02.mkv", 1488, 2),
        ("Area 88 (TV)/Season 01/Area 88 (TV) - S01E05.mkv", 284, 5),
        ("Area 88 (TV)/Season 01/S01E06.mkv", 284, 6),
        (
            "Golgo 13 (TV)/Season 01/Golgo 13 (TV) - S01E05.mkv",
            4039,
            5,
        ),
        ("Golgo 13 (TV)/Season 01/Golgo 13 - S01E06.mkv", 4039, 6),
        (
            "Gegege no Kitarou (1985)/Season 01/Gegege no Kitarou (1985) - S01E05.mkv",
            7307,
            5,
        ),
    ])
    .await;
    // The series' own numbers, though TVDB's season 1 opens with the OVA.
    assert_proposed(&[
        ("Taiho Shichauzo/Taiho Shichauzo - 02.mkv", 1577, 2),
        (
            "Taiho Shichauzo (TV)/Season 01/Taiho Shichauzo (TV) - S01E02.mkv",
            1372,
            2,
        ),
        (
            "Taiho Shichauzo (TV)/Season 01/Taiho Shichauzo (TV) - S01E07.mkv",
            1372,
            7,
        ),
    ])
    .await;
    // The year says the same.
    assert_proposed(&[
        ("Area 88 (2004)/Area 88 (2004) - 05.mkv", 284, 5),
        ("Golgo 13 (2008)/Golgo 13 (2008) - 05.mkv", 4039, 5),
        (
            "Mob Psycho 100 (2016)/Season 02/Mob Psycho 100 (2016) - S02E05.mkv",
            101338,
            5,
        ),
    ])
    .await;
    let film = "Gegege no Kitarou (1985 Movie)/Gegege no Kitarou (1985 Movie).mkv";
    assert_eq!(proposed(&[film]).await, [(8152, Some(1), false)]);
    // The search knows no film of the name, so what it has is to be checked.
    let film = "Urusei Yatsura (Movie)/Urusei Yatsura (Movie).mkv";
    assert_eq!(proposed(&[film]).await, [(1293, None, true)]);
    stop_franchises().await;
}

/// A film kept with its series under AniList's name for it is a card of its
/// own and that card's one episode, and says nothing about the episodes
/// beside it.
#[tokio::test]
async fn a_film_beside_a_series_does_not_take_its_episodes() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_eq!(
        proposed(&[
            "Dirty Pair/Dirty Pair - 05.mkv",
            "Dirty Pair/Dirty Pair - 06.mkv",
            "Dirty Pair/Dirty Pair - 07.mkv",
            "Dirty Pair/Dirty Pair (Movie).mkv",
        ])
        .await,
        [
            (424, Some(5), false),
            (424, Some(6), false),
            (424, Some(7), false),
            (1796, Some(1), false),
        ]
    );
    assert_eq!(
        proposed(&[
            "Dirty Pair (1985)/Season 01/Dirty Pair (1985) - S01E05.mkv",
            "Dirty Pair (1985)/Season 01/Dirty Pair (1985) - S01E06.mkv",
            "Dirty Pair (1985)/Dirty Pair (Movie).mkv",
        ])
        .await,
        [
            (424, Some(5), false),
            (424, Some(6), false),
            (1796, Some(1), false),
        ]
    );
    assert_eq!(
        proposed(&[
            "SLAM DUNK/Season 01/SLAM DUNK - S01E05.mkv",
            "SLAM DUNK/Season 01/SLAM DUNK - S01E06.mkv",
            "SLAM DUNK/Season 01/SLAM DUNK - S01E07.mkv",
            "SLAM DUNK/Movies/SLAM DUNK (Movie).mkv",
        ])
        .await,
        [
            (170, Some(5), false),
            (170, Some(6), false),
            (170, Some(7), false),
            (1764, Some(1), false),
        ]
    );
    // The OVA's file is the OVA's though a `(TV)` file lies beside it.
    assert_proposed(&[
        ("Area 88/Area 88 - 02.mkv", 1488, 2),
        ("Area 88/Area 88 (TV) - 05.mkv", 284, 5),
    ])
    .await;
    // AniList has no film of that name: the film is to be checked, the
    // series is not.
    assert_eq!(
        proposed(&[
            "Fullmetal Alchemist/Fullmetal Alchemist - 05.mkv",
            "Fullmetal Alchemist/Fullmetal Alchemist - 06.mkv",
            "Fullmetal Alchemist/[Exiled-Destiny] Fullmetal Alchemist (Movie) [Dual Audio].mkv",
        ])
        .await,
        [
            (121, Some(5), false),
            (121, Some(6), false),
            (121, None, true),
        ]
    );
    stop_franchises().await;
}

/// AniList names this show's seasons by a bare number, and the mappings do
/// not have the newest.
#[tokio::test]
async fn a_late_season_named_by_a_bare_number_is_matched() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "[MariMax] Yami Shibai Season 17 (Theatre of Darkness) - Episode 05 [ENG SUB].mkv",
            213359,
            5,
        ),
        ("Yami Shibai/Season 16/Yami Shibai - S16E05.mkv", 203939, 5),
        ("Yami Shibai/Season 10/Yami Shibai - S10E05.mkv", 142826, 5),
        ("Yami Shibai/Season 09/Yami Shibai - S09E05.mkv", 135108, 5),
        ("Yami Shibai/Season 01/Yami Shibai - S01E05.mkv", 19383, 5),
    ])
    .await;
    // Ryokan's own library names the folder by the entry, which AniList may
    // list last.
    assert_proposed(&[(
        "Yami Shibai 16/Season 01/Yami Shibai 16 - S01E05.mkv",
        203939,
        5,
    )])
    .await;
    stop_franchises().await;
}

/// Season words behind the year that tells the show from its namesake.
#[tokio::test]
async fn a_season_behind_the_year_is_the_seasons_entry() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    // One scan of all of them: no two shows may share a row.
    assert_proposed(&[
        (
            "Ranma 1_2 (1989)/Season 01/Ranma 1_2 (1989) - S01E05.mkv",
            210,
            5,
        ),
        (
            "Ranma1_2 (2024)/Season 01/Ranma1_2 (2024) - S01E05.mkv",
            178533,
            5,
        ),
        (
            "Ranma1_2 (2024) Season 2/Season 01/Ranma1_2 (2024) Season 2 - S01E05.mkv",
            185731,
            5,
        ),
        (
            "Urusei Yatsura (2022)/Season 01/Urusei Yatsura (2022) - S01E05.mkv",
            143277,
            5,
        ),
        (
            "Urusei Yatsura (2022) 2nd Season/Season 01/Urusei Yatsura (2022) 2nd Season - S01E05.mkv",
            155645,
            5,
        ),
        ("Attack on Titan (2013)/Final Season/05.mkv", 110277, 5),
        (
            "Attack on Titan (2013) Final Season/Season 01/Attack on Titan (2013) Final Season - S01E06.mkv",
            110277,
            6,
        ),
    ])
    .await;
    stop_franchises().await;
}

/// Sonarr's seasons are TVDB's. Bleach's `S02` there is the 2004 show's
/// second arc, where TMDB's is Thousand-Year Blood War, and `S17` is that.
#[tokio::test]
async fn a_sonarr_library_is_read_by_tvdbs_seasons() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "Bleach/Season 1/Bleach - S01E01 - The Day I Became a Shinigami SDTV.mkv",
            269,
            1,
        ),
        // Season 17 is TVDB's alone, so the `Season 2` beside it is too.
        (
            "Bleach/Season 2/Bleach - S02E01 - Enter! The World of the Shinigami SDTV.mkv",
            269,
            21,
        ),
        (
            "Bleach/Season 17/Bleach - S17E01 - The Blood Warfare WEBDL-1080p.mkv",
            116674,
            1,
        ),
        (
            "Bleach/Season 17/Bleach - S17E15 - WEBDL-1080p.mkv",
            159322,
            2,
        ),
        // AniList's only answer to `Hunter x Hunter season 2` is the 1999
        // show's season 3, and that show has a season 2 as well.
        (
            "Hunter x Hunter (2011)/Season 2/Hunter x Hunter (2011) - S02E05 - Bluray-1080p.mkv",
            11061,
            63,
        ),
        (
            "Hunter x Hunter/Season 2/Hunter x Hunter - S02E05 - DVD.mkv",
            137,
            5,
        ),
    ])
    .await;
    // The start of the show and nothing else. Sonarr's own names say that
    // the seasons are TVDB's.
    let first = "Bleach/Season 1/Bleach - S01E20 - Gin Ichimaru's Shadow SDTV.mkv";
    let second = "Bleach/Season 2/Bleach - S02E21 - Reunion, Ichigo and Rukia SDTV.mkv";
    for paths in [&[first, second][..], &[second]] {
        let rows = [(first, 269, 20), (second, 269, 41)];
        assert_proposed(&rows[2 - paths.len()..]).await;
        assert_eq!(unticked(paths).await, 0, "{paths:?}");
    }
    // Release names as they are, each alone.
    for (path, id, ep) in [
        (
            "Bleach.S17E01-E26.MULTi.1080p.BluRay.x265-KAF/Bleach.S17E02.MULTi.1080p.BluRay.x265-KAF.mkv",
            116674,
            2,
        ),
        ("[Judas] Bleach - S17E06.mkv", 116674, 6),
        // The absolute number beside the tag says whose season 2 it is.
        (
            "Season 02 The Entry/Bleach (2004) - S02E14 - 034 - Title.mkv",
            269,
            34,
        ),
        // The later series, which TVDB calls season 5.
        ("[G] Fairy Tail S2 - 05 [1080p].mkv", 20626, 5),
    ] {
        assert_proposed(&[(path, id, ep)]).await;
    }
    stop_franchises().await;
}

/// AniList answers `Naruto season 5` with films of the sequel series and
/// `Sailor Moon season 2` with ones of the remake, which have a season of
/// that number too. The season is read from the show the title names.
#[tokio::test]
async fn a_later_season_is_the_named_shows_and_not_its_search_results() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let naruto = ("Naruto/Season 5/Naruto - S05E01.mkv", 20, 180);
    let sailor_moon = ("Sailor Moon/Season 2/Sailor Moon - S02E01.mkv", 740, 1);
    assert_proposed(&[naruto]).await;
    assert_proposed(&[sailor_moon]).await;
    assert_proposed(&[
        ("Naruto/Season 1/Naruto - S01E01.mkv", 20, 1),
        naruto,
        ("Sailor Moon/Season 1/Sailor Moon - S01E01.mkv", 530, 1),
        sailor_moon,
    ])
    .await;
    stop_franchises().await;
}

/// The same season numbers from a library that follows TMDB, and ones
/// nothing settles.
#[tokio::test]
async fn an_unclear_season_is_unticked() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        ("Bleach/Season 1/Bleach - S01E150.mkv", 269, 150),
        ("Bleach/Season 2/Bleach - S02E01.mkv", 116674, 1),
        ("Bleach/Season 2/Bleach - S02E15.mkv", 159322, 2),
    ])
    .await;

    let db = ryokan::test_support::in_memory_pool().await;
    for path in [
        // Either site's season 2.
        "Bleach/Season 2/Bleach - S02E01.mkv",
        // A season neither site has: it is not the 2004 show's episode 1.
        "Bleach/Season 18/Bleach - S18E01.mkv",
        // Past what the mappings know of the season.
        "Bleach/Season 17/Bleach - S17E41.mkv",
        // Both shows of the name have a season 2, and no year says which.
        "Hunter x Hunter/Season 2/Hunter x Hunter - S02E05 - DVD.mkv",
    ] {
        let (mut groups, _) = manual_import::group_files(vec![scanned(path)]);
        manual_import::match_groups(&db, &mut groups, &|| false).await;
        let seen: Vec<_> = groups
            .iter()
            .map(|g| (g.skipped, g.low_confidence))
            .collect();
        assert_eq!(seen, [(true, true)], "{path}");
    }

    // The folders beside it that give a year leave no show over for it.
    let got = proposed(&[
        "a/Hunter x Hunter (1999)/Season 2/Hunter x Hunter (1999) - S02E05.mkv",
        "a/Hunter x Hunter (2011)/Season 2/Hunter x Hunter (2011) - S02E05.mkv",
        "b/Hunter x Hunter/Season 2/Hunter x Hunter - S02E05.mkv",
    ])
    .await;
    assert_eq!(got[0], (137, Some(5), false));
    assert_eq!(got[1], (11061, Some(63), false));
    assert!(got[2].2, "{got:?}");
    stop_franchises().await;
}

/// Correcting an unclear season by hand: the files get their numbers in the
/// entry that was picked, not the ones the season gave them.
#[tokio::test]
async fn an_entry_picked_for_a_season_gets_its_own_numbers() {
    use ryokan::services::manual_import::{ImportMode, ImportSession, SessionStatus, session};
    use ryokan::test_support::{build_test_app_state, in_memory_pool};

    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let state = build_test_app_state(in_memory_pool().await, None);
    let review = async |paths: &[&str], matched: bool| {
        let files = paths.iter().map(|p| scanned(p)).collect();
        let (mut groups, _) = manual_import::group_files(files);
        if matched {
            manual_import::match_groups(&state.db, &mut groups, &|| false).await;
        }
        assert_eq!(groups.len(), 1);
        let mut s = ImportSession::new(
            session::mint_id(),
            PathBuf::from("/src"),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        s.groups = groups;
        let id = s.id.clone();
        session::insert(&state.import_sessions, s);
        id
    };
    let row = |id: &str| {
        let g = session::get(&state.import_sessions, id).unwrap().groups[0].clone();
        let episodes: Vec<_> = g.files.iter().filter_map(|f| f.episode).collect();
        (g.picked().map(|e| e.id), episodes, g.skipped)
    };

    let id = review(&["Bleach/Season 2/Bleach - S02E01.mkv"], true).await;
    assert_eq!(row(&id), (Some(116674), vec![1], true));
    manual_import::live_search(&state, &id, 0, "Bleach")
        .await
        .unwrap();
    manual_import::pick_by_id(&state, &id, 0, 269)
        .await
        .unwrap();
    assert_eq!(row(&id), (Some(269), vec![21], false), "TVDB's season 2");
    manual_import::pick_by_id(&state, &id, 0, 116674)
        .await
        .unwrap();
    assert_eq!(row(&id), (Some(116674), vec![1], false), "TMDB's");
    manual_import::research_group(&state, &id, 0, "Bleach")
        .await
        .unwrap();
    assert_eq!(row(&id), (Some(269), vec![21], false), "a typed title");
    let picked_by_hand =
        |id: &str| session::get(&state.import_sessions, id).unwrap().groups[0].picked_by_hand;
    assert!(picked_by_hand(&id), "the title typed is the series'");
    // The best hit for something else is a guess.
    manual_import::research_group(&state, &id, 0, "Bleach Halloween Special")
        .await
        .unwrap();
    assert!(!picked_by_hand(&id));

    // An entry that has only some of the files stays unticked.
    let both = [
        "Bleach/Season 17/Bleach - S17E01.mkv",
        "Bleach/Season 17/Bleach - S17E15.mkv",
    ];
    let id = review(&both, false).await;
    manual_import::live_search(&state, &id, 0, "Bleach")
        .await
        .unwrap();
    manual_import::pick_by_id(&state, &id, 0, 116674)
        .await
        .unwrap();
    assert_eq!(row(&id), (Some(116674), vec![1, 15], true));
    stop_franchises().await;
}

mod imports {
    use super::*;
    use ryokan::AppState;
    use ryokan::models::config::{Config, save_config};
    use ryokan::models::{episode_tags, series};
    use ryokan::services::manual_import::{
        ImportMode, ImportOptions, ImportReport, ImportSession, SessionStatus, import, session,
    };
    use ryokan::services::source::classify_release_sync;
    use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use std::path::Path;
    use std::time::Duration;

    struct Library {
        _tmp: tempfile::TempDir,
        media: PathBuf,
        src: PathBuf,
        state: AppState,
    }

    /// A media root, a folder to import, and no recycle bin (the default).
    async fn library() -> Library {
        let tmp = tempfile::tempdir().unwrap();
        let (media, src) = (tmp.path().join("media"), tmp.path().join("src"));
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        let db = in_memory_pool().await;
        let cfg = Config {
            media_root: media.to_string_lossy().into_owned(),
            recycle_bin_path: String::new(),
            ..Config::default()
        };
        save_config(&db, &cfg).await.unwrap();
        Library {
            _tmp: tmp,
            media,
            src,
            state: build_test_app_state(db, None),
        }
    }

    /// A video whose content is its own name, so a copy can be told by it.
    fn put(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        std::fs::write(path, name).unwrap();
    }

    /// The names the videos under `dir` were released under, sorted.
    fn videos(dir: &Path) -> Vec<String> {
        let mut found: Vec<String> = walkdir::WalkDir::new(dir)
            .into_iter()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "mkv"))
            .map(|e| std::fs::read_to_string(e.path()).unwrap())
            .collect();
        found.sort();
        found
    }

    /// Scan `l.src`, as the wizard does, up to the review.
    async fn scan(l: &Library, mode: ImportMode) -> String {
        scan_with(l, mode, false).await
    }

    async fn scan_with(l: &Library, mode: ImportMode, hidden: bool) -> String {
        let s = ImportSession::new(session::mint_id(), l.src.clone(), mode, false, hidden);
        let id = s.id.clone();
        manual_import::start_preview(&l.state, s).await;
        for _ in 0..600 {
            match session::get(&l.state.import_sessions, &id).unwrap().status {
                SessionStatus::Ready => return id,
                SessionStatus::Scanning => tokio::time::sleep(Duration::from_millis(50)).await,
                other => panic!("{other:?}"),
            }
        }
        panic!("the scan did not finish");
    }

    async fn confirm(l: &Library, id: String) -> ImportReport {
        let opts = ImportOptions {
            hydrate_metadata: false,
        };
        import::run_import(l.state.clone(), id, opts).await.unwrap()
    }

    /// A release's sample clip carries the episode's own name and quality.
    #[tokio::test]
    async fn a_release_imports_its_episode_and_not_its_sample() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let name = "kaguya-sama.love.is.war.s02e03.1080p.web.h264-skyanime";
        let release = l
            .src
            .join("KAGUYA-SAMA.LOVE.IS.WAR.S02E03.1080p.WEB.H264-SKYANiME");
        put(&release.join(format!("{name}.mkv")));
        put(&release.join(format!("Sample/{name}.sample.mkv")));

        let id = scan(&l, ImportMode::Copy).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        assert_eq!(s.stats.skipped_samples, 1);
        let report = confirm(&l, id).await;

        assert_eq!(report.files_written, 1, "{:?}", report.groups);
        assert_eq!(videos(&l.media), [format!("{name}.mkv")]);
        stop_franchises().await;
    }

    /// No provider answers while the import runs: the new series' details are
    /// asked for again, as those of any other add.
    #[tokio::test]
    async fn the_details_of_a_new_series_are_asked_for_again() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        put(&l.src.join("Death Note/Death Note - 01.mkv"));
        let id = scan(&l, ImportMode::Copy).await;
        stop_franchises().await;
        unsafe {
            for base in [
                "RYOKAN_ANILIST_API_BASE",
                "JIKAN_API_BASE",
                "RYOKAN_KITSU_API_BASE",
            ] {
                std::env::set_var(base, "http://127.0.0.1:9");
            }
        }

        let opts = ImportOptions {
            hydrate_metadata: true,
        };
        let report = import::run_import(l.state.clone(), id, opts).await.unwrap();

        assert_eq!(report.files_written, 1, "{:?}", report.groups);
        let mut owed = Vec::new();
        for _ in 0..100 {
            owed = series::with_hydration_pending(&l.state.db).await.unwrap();
            if !owed.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let owed: Vec<i64> = owed.iter().map(|(s, _)| s.anilist_id).collect();
        assert_eq!(owed, [1535]);
        unsafe {
            std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        }
        anilist::reset_state_for_tests();
    }

    /// The files under the media root by path, less the name of the show's
    /// own folder.
    fn placed(l: &Library) -> Vec<String> {
        let mut found: Vec<String> = walkdir::WalkDir::new(&l.media)
            .into_iter()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "mkv"))
            .map(|e| {
                let rel = e.path().strip_prefix(&l.media).unwrap();
                rel.iter()
                    .skip(1)
                    .map(|c| c.to_str().unwrap())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .collect();
        found.sort();
        found
    }

    async fn completed(l: &Library, anilist_id: i64) -> Vec<i32> {
        let row = series::get_by_anilist_id(&l.state.db, anilist_id)
            .await
            .unwrap()
            .unwrap();
        let mut held: Vec<i32> = episode_tags::get_for_series(&l.state.db, row.id)
            .await
            .unwrap()
            .into_iter()
            .filter(|(_, t)| t.state == "completed")
            .map(|(n, _)| n)
            .collect();
        held.sort();
        held
    }

    /// A release's `Season 00` beside a library that holds the web series'
    /// real episode 12 at a lower quality. AniList lists the series as an
    /// ONA, where the special `S00E12` used to replace it.
    #[tokio::test]
    async fn a_season_00_folder_replaces_no_episode_of_a_web_series() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let mut l = library().await;
        let real = "[SubsPlease] Lord of Mysteries - 12 (480p) [6B8732FC].mkv";
        put(&l.src.join("have").join(real));
        let base = l.src.clone();
        l.src = base.join("have");
        let id = scan(&l, ImportMode::Copy).await;
        confirm(&l, id).await;
        assert_eq!(placed(&l), [format!("Season 01/{real}")]);

        l.src = base.join("breeze");
        let specials: Vec<String> = [4, 12, 16]
            .iter()
            .map(|n| {
                format!("Lord of Mysteries (2025) - S00E{n:02} (WEBRip-1080p AV1 AAC)-NOGRP.mkv")
            })
            .collect();
        for name in &specials {
            put(&l.src.join("Lord of Mysteries (2025)/Season 00").join(name));
        }
        let id = scan(&l, ImportMode::Copy).await;
        let report = confirm(&l, id).await;

        assert_eq!(
            (
                report.series_created,
                report.files_written,
                report.files_replaced,
                report.files_failed
            ),
            (0, 3, 0, 0),
            "{report:?}"
        );
        let mut expected = vec![format!("Season 01/{real}")];
        expected.extend(specials.iter().map(|n| format!("Specials/{n}")));
        assert_eq!(placed(&l), expected);
        assert_eq!(completed(&l, 137667).await, [12]);
        stop_franchises().await;
    }

    /// The whole show at once, then its specials folder scanned by itself:
    /// the special is never the missing episode 2.
    #[tokio::test]
    async fn a_specials_folder_fills_no_missing_episode_of_a_web_series() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let mut l = library().await;
        let real = "[SubsPlease] Lord of Mysteries - 12 (720p) [D1CC2281].mkv";
        let special = "[SubsPlease] Lord of Mysteries - Specials - 02 (1080p) [94F7C2CE].mkv";
        let show = l.src.join("Lord of Mysteries (2025)");
        put(&show.join("Season 01").join(real));
        put(&show.join("Season 00").join(special));
        let both = [format!("Season 01/{real}"), format!("Specials/{special}")];

        let id = scan(&l, ImportMode::Copy).await;
        let report = confirm(&l, id).await;
        assert_eq!((report.files_written, report.files_failed), (2, 0));
        assert_eq!(placed(&l), both);
        assert_eq!(completed(&l, 137667).await, [12]);

        l.src = show.join("Season 00");
        // Emptied, not made again: another folder in its place would be an
        // unmounted share's.
        for show in std::fs::read_dir(&l.media).unwrap().flatten() {
            std::fs::remove_dir_all(show.path()).unwrap();
        }
        let id = scan(&l, ImportMode::Copy).await;
        confirm(&l, id).await;
        assert_eq!(placed(&l), both[1..]);
        stop_franchises().await;
    }

    const SKYANIME: &str = "kaguya-sama.love.is.war.s02e03.1080p.web.h264-skyanime.mkv";

    /// A folder a Mac wrote to over the network, scanned with hidden files
    /// included: beside each video is a `._` file with its whole name.
    #[tokio::test]
    async fn a_macs_own_files_are_no_copies_of_the_episodes() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let folder = l.src.join(".anime/Kaguya-sama Love is War");
        put(&folder.join(SKYANIME));
        std::fs::write(folder.join(format!("._{SKYANIME}")), vec![0u8; 4096]).unwrap();

        let id = scan_with(&l, ImportMode::Move, true).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        assert_eq!(s.stats.files, 1);
        let report = confirm(&l, id).await;

        assert_eq!(report.files_written, 1, "{:?}", report.groups);
        assert_eq!(videos(&l.media), [SKYANIME]);
        stop_franchises().await;
    }

    /// A name in Shift-JIS, as an old archive leaves it, can't be kept in
    /// the library. The video stays where it is, and the log names it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_name_that_is_not_utf8_is_left_out_and_logged() {
        use std::os::unix::ffi::OsStrExt;
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let old = b"kaguya-sama.love.is.war.s02e04.\x82\xa9\x82\xae\x82\xe2.1080p.web.mkv";
        let old = l.src.join(std::ffi::OsStr::from_bytes(old));
        std::fs::write(&old, "an old name").unwrap();
        put(&l.src.join(SKYANIME));

        let id = scan(&l, ImportMode::Move).await;
        let report = confirm(&l, id).await;

        assert_eq!(report.files_written, 1, "{:?}", report.groups);
        assert_eq!(videos(&l.media), [SKYANIME]);
        let without_a_type: Vec<_> = walkdir::WalkDir::new(&l.media)
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file() && e.path().extension().is_none())
            .map(|e| e.into_path())
            .collect();
        assert_eq!(without_a_type, Vec::<PathBuf>::new());
        assert!(old.exists(), "left where it is");
        let detail: String = sqlx::query_scalar(
            "SELECT detail FROM logs WHERE level = 'warn' AND message LIKE '%not valid UTF-8'",
        )
        .fetch_one(&l.state.db)
        .await
        .unwrap();
        assert!(detail.contains("s02e04"), "{detail}");
        stop_franchises().await;
    }

    /// One episode twice, under the show's English and Japanese names, moved
    /// in: the better copy is imported and the other stays where it was.
    #[tokio::test]
    async fn of_two_cards_for_one_episode_the_better_copy_is_imported() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let better = "[SubsPlus+] Reincarnated as a Sword - S02E12 (ADN WEB-DL 1080p AVC AAC) [D4FB94C9].mkv";
        let worse = "[SubsPlease] Tensei Shitara Ken Deshita S2 - 12 (480p) [92810F8E].mkv";
        put(&l.src.join("Reincarnated as a Sword").join(better));
        put(&l.src.join("Tensei Shitara Ken Deshita").join(worse));

        let id = scan(&l, ImportMode::Move).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        assert_eq!(s.groups.len(), 2, "one card a name");
        let report = confirm(&l, id).await;

        assert_eq!(
            (report.files_written, report.files_replaced),
            (1, 0),
            "{report:?}"
        );
        assert_eq!(videos(&l.media), [better]);
        assert_eq!(videos(&l.src), [worse]);
        let row = series::get_by_anilist_id(&l.state.db, 159042)
            .await
            .unwrap()
            .unwrap();
        let tags = episode_tags::get_for_series(&l.state.db, row.id)
            .await
            .unwrap();
        assert_eq!(tags[&12].quality_tag, "WEB-1080p");
        stop_franchises().await;
    }

    /// The first season's disc pack, with the sequel in the library at a
    /// lower quality: the pack's `- 25` stays with its season and the
    /// sequel keeps its episode 1.
    #[tokio::test]
    async fn a_first_seasons_extra_leaves_the_sequel_alone() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let kept = "[3asq Upload Team] Durarara!!x2 Shou - 01 [BD 720p 10bit x265].mkv";
        put(&l.media.join("Durarara!! X2/Season 01").join(kept));
        let sequel = seed_series(&l.state.db, 20652, "Durarara!! X2").await;
        let class = classify_release_sync(kept, None);
        episode_tags::record_grab(&l.state.db, sequel, 1, &class, kept, "", 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&l.state.db, sequel, &[1])
            .await
            .unwrap();
        let pack = [
            "[Drag] Durarara!! - 24 (BD 1080p x264 10-bit FLAC) [9D3A0B11].mkv",
            "[Drag] Durarara!! - 25 (BD 1080p x264 10-bit FLAC) [B1E6C410].mkv",
        ];
        for name in pack {
            put(&l.src.join(name));
        }

        let id = scan(&l, ImportMode::Hardlink).await;
        let report = confirm(&l, id).await;

        assert_eq!(report.files_replaced, 0, "{report:?}");
        assert_eq!(videos(&l.media.join("Durarara!! X2")), [kept]);
        assert_eq!(videos(&l.media.join("Durarara!!")), pack);
        stop_franchises().await;
    }

    /// The 2018 show beside a library that holds the 2002 one at a lower
    /// quality, with no recycle bin to bring an episode back from.
    #[tokio::test]
    async fn a_show_the_mappings_lack_replaces_nothing_of_its_namesake() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let old = "[Eng Sub] Duel Masters (2002) - 01 [DVD x265 10bit AC3] v3.mkv";
        let new = "[YES] Duel Masters! (2018) - 01 (AniTV 1280x720 AVC AAC).mkv";
        put(&l.src.join(old));
        let id = scan(&l, ImportMode::Move).await;
        assert_eq!(confirm(&l, id).await.files_written, 1);
        put(&l.src.join("Duel Masters! (2018)/Season 01").join(new));

        let id = scan(&l, ImportMode::Copy).await;
        let report = confirm(&l, id).await;

        assert_eq!(
            (report.files_written, report.files_replaced),
            (1, 0),
            "{report:?}"
        );
        assert_eq!(videos(&l.media), [old, new]);
        for (id, title) in [(1685, old), (101425, new)] {
            let row = series::get_by_anilist_id(&l.state.db, id).await.unwrap();
            let row = row.unwrap_or_else(|| panic!("{id} has no series"));
            assert_eq!(videos(&l.media.join(&row.folder_name)), [title]);
        }
        stop_franchises().await;
    }

    /// AniList turns the scan's search away, and MAL answers it. The OVA's
    /// detail is still cached from its own import, so a mapping through the
    /// MAL id would find it.
    #[tokio::test]
    async fn a_match_from_mal_replaces_nothing_of_the_ova_on_its_episodes() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let anilist_mock = start_franchises().await;
        anibridge::seed_mal_ids_for_tests(&[(1253, 1253), (1254, 1254)]).await;
        let l = library().await;
        let ova = "Saint Seiya_ The Hades Chapter - Inferno - S01E03 [DVD].mkv";
        let new =
            "[DragsterPS] Saint Seiya S01E03 [1080p] [Multi-Audio] [Multi-Subs] [33D82B70].mkv";
        put(&l.src.join(ova));
        let id = scan(&l, ImportMode::Move).await;
        assert_eq!(confirm(&l, id).await.files_written, 1);
        anilist::get_anime_detail(1253).await.unwrap();

        Mock::given(body_string_contains("SEARCH_MATCH"))
            .respond_with(ResponseTemplate::new(503))
            .with_priority(1)
            .mount(&anilist_mock)
            .await;
        let mal_mock = MockServer::start().await;
        unsafe {
            std::env::set_var("JIKAN_API_BASE", mal_mock.uri());
        }
        Mock::given(method("GET"))
            .and(path("/anime"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{
                "mal_id": 1254,
                "title": "Saint Seiya",
                "title_english": "Saint Seiya: Knights of the Zodiac",
                "type": "TV",
                "status": "Finished Airing",
                "episodes": 114,
                "year": 1986,
            }]})))
            .mount(&mal_mock)
            .await;
        put(&l
            .src
            .join("[DragsterPS] Saint Seiya S01 [1080p] [Multi-Audio] [Multi-Subs]")
            .join(new));

        let id = scan(&l, ImportMode::Copy).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        let picked: Vec<_> = s.groups.iter().map(|g| g.picked().map(|e| e.id)).collect();
        assert_eq!(picked, [Some(-1254)]);
        assert!(!s.groups[0].low_confidence, "MAL's match is no guess");
        let report = confirm(&l, id).await;

        assert_eq!(
            (report.files_written, report.files_replaced),
            (1, 0),
            "{report:?}"
        );
        assert_eq!(videos(&l.media), [ova, new]);
        unsafe {
            std::env::remove_var("JIKAN_API_BASE");
        }
        stop_franchises().await;
    }

    /// The same for a later season that only one of the folders dates. The
    /// cards stay apart, since a year can mean another show.
    #[tokio::test]
    async fn of_a_dated_and_an_undated_season_the_better_copy_is_imported() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let better = "Bleach.S17E02.MULTi.1080p.BluRay.x265-KAF.mkv";
        let worse = "Bleach (2004) - S17E02 - Episode 2 HDTV-720p.mkv";
        let release = "Bleach.S17E01-E26.MULTi.1080p.BluRay.x265-KAF";
        put(&l.src.join(release).join(better));
        put(&l.src.join("Bleach (2004)/Season 17").join(worse));

        let id = scan(&l, ImportMode::Move).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        let cards: Vec<_> = s
            .groups
            .iter()
            .map(|g| (g.picked().map(|e| e.id), g.skipped))
            .collect();
        assert_eq!(cards, [(Some(116674), false), (Some(116674), false)]);
        let report = confirm(&l, id).await;

        assert_eq!(
            (report.files_written, report.files_replaced),
            (1, 0),
            "{report:?}"
        );
        assert_eq!(videos(&l.media), [better]);
        assert_eq!(videos(&l.src), [worse]);
        stop_franchises().await;
    }

    /// Later seasons numbered on from the first, while AniList is down: MAL's
    /// first season has none of the numbers.
    #[tokio::test]
    async fn a_match_from_mal_takes_no_later_seasons_episodes() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let anilist_mock = start_franchises().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .with_priority(1)
            .mount(&anilist_mock)
            .await;
        let mal_mock = MockServer::start().await;
        unsafe {
            std::env::set_var("JIKAN_API_BASE", mal_mock.uri());
        }
        Mock::given(method("GET"))
            .and(path("/anime"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{
                "mal_id": 50265,
                "title": "Spy x Family",
                "title_english": "Spy x Family",
                "type": "TV",
                "status": "Finished Airing",
                "episodes": 12,
                "year": 2022,
            }]})))
            .mount(&mal_mock)
            .await;
        let l = library().await;
        for name in [
            "[SubsPlease] Spy x Family - 32 (1080p) [DA259138].mkv",
            "[SubsPlease] Spy x Family - 43 (1080p) [E1048BCE].mkv",
            "[SubsPlease] Spy x Family - 50 (1080p) [42C2C63B].mkv",
        ] {
            put(&l.src.join(name));
        }
        let id = scan(&l, ImportMode::Copy).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        assert_eq!(s.groups.len(), 1);
        let g = &s.groups[0];
        assert_eq!(g.picked().map(|e| e.id), Some(-50265));
        assert!(g.low_confidence, "one to check");
        assert!(g.files.iter().all(|f| !f.selected));
        assert_eq!(confirm(&l, id).await.files_written, 0);
        assert!(videos(&l.media).is_empty());
        unsafe {
            std::env::remove_var("JIKAN_API_BASE");
        }
        stop_franchises().await;
    }

    /// MAL id, title, English title, type, episodes, year.
    type MalEntry = (
        i64,
        &'static str,
        &'static str,
        &'static str,
        Option<i32>,
        i32,
    );

    /// AniList down, and MAL answering every search with `entries`. The
    /// caller keeps the server.
    async fn only_mal(anilist_mock: &MockServer, entries: &[MalEntry]) -> MockServer {
        // MAL's answers are kept there too.
        anilist::clear_search_cache_for_tests();
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .with_priority(1)
            .mount(anilist_mock)
            .await;
        let data: Vec<serde_json::Value> = entries
            .iter()
            .map(|(id, title, english, kind, episodes, year)| {
                json!({
                    "mal_id": id,
                    "title": title,
                    "title_english": english,
                    "type": kind,
                    "status": "Finished Airing",
                    "episodes": episodes,
                    "year": year,
                })
            })
            .collect();
        let mal_mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/anime"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": data })))
            .mount(&mal_mock)
            .await;
        unsafe {
            std::env::set_var("JIKAN_API_BASE", mal_mock.uri());
        }
        mal_mock
    }

    async fn stop_only_mal() {
        anilist::clear_search_cache_for_tests();
        // Not unset, as in `stop_franchises`.
        unsafe {
            std::env::set_var("JIKAN_API_BASE", "http://127.0.0.1:9");
        }
        stop_franchises().await;
    }

    const STEEL_BALL_RUN: MalEntry = (
        61469,
        "Steel Ball Run: JoJo no Kimyou na Bouken",
        "Steel Ball Run: JoJo's Bizarre Adventure",
        "ONA",
        None,
        2026,
    );
    /// What MAL answers with beside [`STEEL_BALL_RUN`], in its order.
    const OTHER_JOJO: [MalEntry; 4] = [
        (
            14719,
            "JoJo no Kimyou na Bouken (TV)",
            "JoJo's Bizarre Adventure (2012)",
            "TV",
            Some(26),
            2012,
        ),
        (
            20899,
            "JoJo no Kimyou na Bouken Part 3: Stardust Crusaders",
            "JoJo's Bizarre Adventure: Stardust Crusaders",
            "TV",
            Some(24),
            2014,
        ),
        (
            666,
            "JoJo no Kimyou na Bouken",
            "JoJo's Bizarre Adventure",
            "OVA",
            Some(6),
            1993,
        ),
        (
            665,
            "JoJo no Kimyou na Bouken: Adventure",
            "JoJo's Bizarre Adventure",
            "OVA",
            Some(7),
            2000,
        ),
    ];

    fn put_steel_ball_run(l: &Library) {
        for name in [
            "02 [1080p NF WEB-DL AVC AAC][MultiSub][78128421]",
            "03 [1080p NF WEB-DL AVC AAC][MultiSub][A4673D2C]",
            "04 [1080p NF WEB-DL AVC AAC][MultiSub][CE60799F]",
            "05 [1080p NF WEB-DL AVC AAC][MultiSub][9867D87D]",
            "06 [1080p NF WEB-DL AVC AAC][MultiSub][95DE4991]",
        ] {
            put(&l.src.join(format!(
                "[Erai-raws] JoJo no Kimyou na Bouken - Steel Ball Run - {name}.mkv"
            )));
        }
    }

    /// MAL has the show's name the other way round, and an OVA is called
    /// what the files begin with.
    #[tokio::test]
    async fn a_match_from_mal_is_found_by_its_name_turned_around() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let anilist_mock = start_franchises().await;
        let mut answer = vec![STEEL_BALL_RUN];
        answer.extend(OTHER_JOJO);
        let _mal_mock = only_mal(&anilist_mock, &answer).await;
        let l = library().await;
        put_steel_ball_run(&l);

        let id = scan(&l, ImportMode::Copy).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        assert_eq!(s.groups.len(), 1);
        let g = &s.groups[0];
        assert_eq!(g.picked().map(|e| e.id), Some(-61469));
        assert!(!g.low_confidence, "its whole name is no guess");
        assert!(g.files.iter().all(|f| f.selected));
        assert_eq!(confirm(&l, id).await.files_written, 5);
        assert_eq!(completed(&l, -61469).await, [2, 3, 4, 5, 6]);
        stop_only_mal().await;
    }

    /// The 0 is the film's name, and its file has no number.
    #[tokio::test]
    async fn a_film_with_one_file_is_imported() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        put(&l
            .src
            .join("[Beatrice-Raws] Jujutsu Kaisen 0 [BDRip 1920x804 HEVC FLAC].mkv"));

        let id = scan(&l, ImportMode::Copy).await;
        assert_eq!(confirm(&l, id).await.files_written, 1);
        assert_eq!(completed(&l, 131573).await, [1]);
        stop_franchises().await;
    }

    /// AniList failing for a moment doesn't leave the card to MAL.
    #[tokio::test]
    async fn a_card_is_matched_on_anilist_when_its_first_two_tries_fail() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anilist::clear_search_cache_for_tests();
        let anilist_mock = start_franchises().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(2)
            .with_priority(1)
            .mount(&anilist_mock)
            .await;
        let l = library().await;
        put(&l
            .src
            .join("[SubsPlease] Bleach - 01 (1080p) [0A1B2C3D].mkv"));

        let id = scan(&l, ImportMode::Copy).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        assert_eq!(s.groups[0].picked().map(|e| e.id), Some(269));

        // A typed search has someone waiting, who can search again.
        anilist::clear_search_cache_for_tests();
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&anilist_mock)
            .await;
        assert!(
            manual_import::live_search(&l.state, &id, 0, "Bleach")
                .await
                .is_err()
        );
        stop_only_mal().await;
    }

    /// The same for an entry looked up by its id. One AniList doesn't have is
    /// not asked for again.
    #[tokio::test]
    async fn a_lookup_in_a_scan_is_tried_three_times() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        anilist::clear_detail_cache_for_tests().await;
        let anilist_mock = start_franchises().await;
        let fails = |status: u16, times: u64| {
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .up_to_n_times(times)
                .with_priority(1)
                .mount(&anilist_mock)
        };
        fails(500, 1).await;
        assert!(anilist::get_anime_detail(269).await.is_err());
        fails(500, 2).await;
        let found = anilist::patiently(anilist::get_anime_detail(269)).await;
        assert_eq!(found.unwrap().id, 269);
        fails(404, 1).await;
        let gone = anilist::patiently(anilist::get_anime_detail(116674)).await;
        assert!(gone.unwrap_err().starts_with("AniList not found"));
        stop_franchises().await;
    }

    /// The same files when MAL's answer leaves the show out. The best of the
    /// rest is another series, and an import must not make it.
    #[tokio::test]
    async fn a_doubtful_match_from_mal_is_left_unticked() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let anilist_mock = start_franchises().await;
        let _mal_mock = only_mal(&anilist_mock, &OTHER_JOJO).await;
        let l = library().await;
        put_steel_ball_run(&l);

        let id = scan(&l, ImportMode::Copy).await;
        let group = || {
            let s = session::get(&l.state.import_sessions, &id).unwrap();
            s.groups[0].clone()
        };
        let g = group();
        assert_eq!(g.picked().map(|e| e.id), Some(-666));
        assert!(g.low_confidence && !g.skipped, "one to check");
        assert!(g.files.iter().all(|f| !f.selected));
        // Another match has them ticked again.
        manual_import::pick_by_id(&l.state, &id, 0, -14719)
            .await
            .unwrap();
        assert!(group().files.iter().all(|f| f.selected));
        manual_import::pick_by_id(&l.state, &id, 0, -666)
            .await
            .unwrap();
        assert_eq!(confirm(&l, id).await.files_written, 0);
        assert!(videos(&l.media).is_empty());
        let made = series::get_by_anilist_id(&l.state.db, -666).await.unwrap();
        assert!(made.is_none());
        stop_only_mal().await;
    }

    /// MAL's name says no season 6, so the row is unticked. Ticking it takes
    /// the files.
    #[tokio::test]
    async fn a_later_season_from_mal_is_taken_by_ticking_its_row() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let anilist_mock = start_franchises().await;
        let _mal_mock = only_mal(&anilist_mock, &[STEEL_BALL_RUN]).await;
        let l = library().await;
        for n in [11, 12] {
            put(&l.src.join(format!(
                "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E{n} [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly].mkv"
            )));
        }

        let id = scan(&l, ImportMode::Copy).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        let g = &s.groups[0];
        assert_eq!(g.picked().map(|e| e.id), Some(-61469));
        assert!(g.low_confidence && g.skipped, "one to check");
        session::update(&l.state.import_sessions, &id, |s| {
            s.groups[0].skipped = false;
        });
        assert_eq!(confirm(&l, id).await.files_written, 2);
        stop_only_mal().await;
    }

    /// A number past the end puts that file in doubt, not the match.
    #[tokio::test]
    async fn a_match_from_mal_keeps_the_files_of_its_own_season() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let anilist_mock = start_franchises().await;
        let first_season = (50265, "Spy x Family", "Spy x Family", "TV", Some(12), 2022);
        let _mal_mock = only_mal(&anilist_mock, &[first_season]).await;
        let l = library().await;
        put(&l
            .src
            .join("[SubsPlease] Spy x Family - 07 (1080p) [AA592311].mkv"));
        put(&l
            .src
            .join("[SubsPlease] Spy x Family - 32 (1080p) [DA259138].mkv"));

        let id = scan(&l, ImportMode::Copy).await;
        let s = session::get(&l.state.import_sessions, &id).unwrap();
        let g = &s.groups[0];
        assert_eq!(g.picked().map(|e| e.id), Some(-50265));
        assert!(g.low_confidence);
        let ticks: Vec<_> = g.files.iter().map(|f| (f.episode, f.selected)).collect();
        assert_eq!(ticks, [(Some(7), true), (Some(32), false)]);
        stop_only_mal().await;
    }

    /// What an import of `files` leaves under the media root and which
    /// episodes of `id` it holds, with `have` imported first.
    async fn imported(id: i64, have: &[&str], files: &[&str]) -> (Vec<String>, Vec<i32>, usize) {
        let mut l = library().await;
        let base = l.src.clone();
        let mut replaced = 0;
        for (dir, names) in [("have", have), ("new", files)] {
            if names.is_empty() {
                continue;
            }
            l.src = base.join(dir);
            names.iter().for_each(|f| put(&l.src.join(f)));
            let s = scan(&l, ImportMode::Copy).await;
            replaced = confirm(&l, s).await.files_replaced;
        }
        (placed(&l), completed(&l, id).await, replaced)
    }

    const COLEUS: [&str; 2] = [
        "[ASW] Tensei shitara Slime Datta Ken - Coleus no Yume - 01 [1080p HEVC x265 10Bit][AAC].mkv",
        "[ASW] Tensei shitara Slime Datta Ken - Coleus no Yume - 02 [1080p HEVC x265 10Bit][AAC].mkv",
    ];
    const OTONA: [&str; 2] = [
        "[SubsPlease] Kaguya-sama wa Kokurasetai - Otona e no Kaidan - 01 (1080p) [32DA56DA].mkv",
        "[SubsPlease] Kaguya-sama wa Kokurasetai - Otona e no Kaidan - 02 (720p) [FEA2AEF9].mkv",
    ];

    /// An OVA or special with an AniList entry of its own, kept in the
    /// show's specials folder under the name it was released with: the
    /// name and the number are that entry's.
    #[tokio::test]
    async fn a_side_entry_in_its_shows_specials_folder_keeps_its_episodes() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        for (id, folder, names) in [
            (
                161802,
                "That Time I Got Reincarnated as a Slime/Season 00",
                COLEUS,
            ),
            (194884, "Kaguya-sama Love Is War/Specials", OTONA),
            // The start of all the show's names, and none of them in full.
            (194884, "Kaguya-sama wa Kokurasetai/Specials", OTONA),
            (194884, "Kaguya-sama wa Kokurasetai/Season 00", OTONA),
        ] {
            let rel = names.map(|n| format!("{folder}/{n}"));
            let got = imported(id, &[], &rel.each_ref().map(String::as_str)).await;
            let expected = names.map(|n| format!("Season 01/{n}")).to_vec();
            assert_eq!(got, (expected, vec![1, 2], 0), "{folder}");
        }
        stop_franchises().await;
    }

    /// The show's folder, a release's own folder in it and the file name one
    /// show in two languages. AniList's first answer for the Chinese name is
    /// the sequel.
    #[tokio::test]
    async fn a_specials_folder_in_another_language_replaces_no_episode() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let real = "[SubsPlease] Lord of Mysteries - 12 (480p) [6B8732FC].mkv";
        for (folder, special) in [
            (
                "Lord of Mysteries (2025)/Season 00",
                "Guimi Zhi Zhu - 12 [1080p].mkv",
            ),
            (
                "Lord of Mysteries (2025)/Specials/Guimi Zhi Zhu Specials [1080p]",
                "Guimi Zhi Zhu - Specials - 12 [1080p].mkv",
            ),
            (
                "Guimi Zhi Zhu/Specials",
                "Lord of Mysteries - 12 [1080p].mkv",
            ),
            (
                "Guimi Zhi Zhu/Specials/Lord of Mysteries Specials [1080p]",
                "Lord of Mysteries - 12 [1080p].mkv",
            ),
        ] {
            let got = imported(137667, &[real], &[&format!("{folder}/{special}")]).await;
            let expected = vec![format!("Season 01/{real}"), format!("Specials/{special}")];
            assert_eq!(got, (expected, vec![12], 0), "{folder}");
        }
        stop_franchises().await;
    }

    /// The OVA's second file, matched by hand to the show whose real episode
    /// 2 the library holds at a lower quality.
    #[tokio::test]
    async fn an_ova_picked_as_the_show_replaces_no_episode() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let mut l = library().await;
        let real = "[Group] High School Fleet - 02 (WEB 480p).mkv";
        let ova = "High School Fleet OVA - 02 (BD 1080p) [Anarchy].mkv";
        let base = l.src.clone();
        l.src = base.join("have");
        put(&l.src.join(real));
        let id = scan(&l, ImportMode::Copy).await;
        assert_eq!(confirm(&l, id).await.files_written, 1);

        l.src = base.join("ova");
        put(&l.src.join(ova));
        let id = scan(&l, ImportMode::Copy).await;
        let picked = || {
            let s = session::get(&l.state.import_sessions, &id).unwrap();
            let entry = s.groups[0].picked().unwrap();
            let file = &s.groups[0].files[0];
            (entry.id, file.episode, file.is_special_of(entry))
        };
        assert_eq!(picked(), (97667, Some(2), false));
        // To the show, back to the OVA, and to the show again.
        for (pick, special) in [(21316, true), (97667, false), (21316, true)] {
            manual_import::pick_by_id(&l.state, &id, 0, pick)
                .await
                .unwrap();
            assert_eq!(picked(), (pick, Some(2), special));
        }
        let report = confirm(&l, id).await;

        assert_eq!(
            (report.files_written, report.files_replaced),
            (1, 0),
            "{report:?}"
        );
        assert_eq!(
            placed(&l),
            [format!("Season 01/{real}"), format!("Specials/{ova}")]
        );
        assert_eq!(completed(&l, 21316).await, [2]);
        stop_franchises().await;
    }

    /// Files called only what the show, its sequel, its specials and its
    /// shorts are all called. AniList's first answer for the name is the
    /// sequel, which is not out, and its second the shorts.
    #[tokio::test]
    async fn a_franchises_bare_name_is_the_show_and_not_its_unaired_sequel() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let special = "Guimi Zhi Zhu - 12 [1080p].mkv";
        for (folder, place) in [
            ("Guimi Zhi Zhu/Season 00", "Specials"),
            ("Guimi Zhi Zhu/Specials", "Specials"),
            ("Season 00", "Specials"),
            ("Guimi Zhi Zhu", "Season 01"),
        ] {
            let l = library().await;
            put(&l.src.join(folder).join(special));
            let id = scan(&l, ImportMode::Copy).await;
            let report = confirm(&l, id).await;
            assert_eq!(
                (report.series_created, report.files_written),
                (1, 1),
                "{folder}: {report:?}"
            );
            assert_eq!(placed(&l), [format!("{place}/{special}")], "{folder}");
            let held = if place == "Specials" {
                vec![]
            } else {
                vec![12]
            };
            assert_eq!(completed(&l, 137667).await, held, "{folder}");
        }
        stop_franchises().await;
    }

    /// A second season named in full replaces no episode of the first, by a
    /// release's name or by the one Ryokan gives a file, where TMDB's season
    /// 1 is the first season.
    #[tokio::test]
    async fn a_sequel_named_in_full_takes_no_episode_of_the_first_season() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        let held = [
            "Miss Kobayashi's Dragon Maid - 11 [WEB 480p].mkv",
            "Miss Kobayashi's Dragon Maid - 12 [WEB 480p].mkv",
        ];
        for name in held {
            put(&l.src.join(name));
        }
        let id = scan(&l, ImportMode::Move).await;
        confirm(&l, id).await;

        for (name, created) in [
            (
                "[Golumpa] Miss Kobayashi's Dragon Maid S - 11 (Kobayashi-san Chi no Maid Dragon S) [English Dub] [FuniDub 1080p x264 AAC] [MKV] [A3B12267].mkv",
                1,
            ),
            (
                "Miss Kobayashi's Dragon Maid S/Season 01/Miss Kobayashi's Dragon Maid S - S01E12 - WEBDL-1080p.mkv",
                0,
            ),
        ] {
            put(&l.src.join(name));
            let id = scan(&l, ImportMode::Move).await;
            let report = confirm(&l, id).await;
            assert_eq!(
                (
                    report.series_created,
                    report.files_written,
                    report.files_replaced
                ),
                (created, 1, 0),
                "{name}: {report:?}"
            );
        }
        let library = videos(&l.media);
        assert!(
            held.iter().all(|name| library.iter().any(|v| v == name)),
            "{library:?}"
        );
        assert_eq!(completed(&l, 21776).await, vec![11, 12]);
        assert_eq!(completed(&l, 107717).await, vec![11, 12]);
        stop_franchises().await;
    }

    /// Whether a file in a specials folder is an episode follows the match
    /// picked by hand.
    #[tokio::test]
    async fn a_hand_pick_settles_the_specials_folder_again() {
        let _gate = ENV_LOCK.lock().await;
        let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
        let _mock = start_franchises().await;
        let l = library().await;
        put(&l
            .src
            .join("Kaguya-sama Love Is War/Specials")
            .join(OTONA[0]));
        let id = scan(&l, ImportMode::Copy).await;
        manual_import::live_search(&l.state, &id, 0, "Kaguya-sama Love Is War")
            .await
            .unwrap();
        for (pick, special) in [(101921, true), (194884, false)] {
            manual_import::pick_by_id(&l.state, &id, 0, pick)
                .await
                .unwrap();
            let s = session::get(&l.state.import_sessions, &id).unwrap();
            let g = &s.groups[0];
            let entry = g.picked().unwrap();
            assert_eq!(entry.id, pick);
            assert_eq!(g.files[0].is_special_of(entry), special, "{pick}");
        }
        stop_franchises().await;
    }
}

/// A library holding episode `ep` of one AniList series as a WEB-1080p
/// file, and a folder to import beside it.
struct Library {
    _tmp: tempfile::TempDir,
    _mock: MockServer,
    src: PathBuf,
    held: PathBuf,
    state: ryokan::AppState,
}

impl Library {
    async fn holding(al_id: i64, romaji: &str, english: &str, held_file: &str, ep: i32) -> Self {
        use ryokan::models::{config, episode_tags};
        use ryokan::services::source;
        use ryokan::test_support::{build_test_app_state, in_memory_pool, seed_series};

        anilist::reset_state_for_tests();
        let mock = MockServer::start().await;
        unsafe {
            std::env::set_var("RYOKAN_ANILIST_API_BASE", mock.uri());
        }
        Mock::given(method("POST"))
            .and(body_string_contains("SEARCH_MATCH"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(search_response(&[(al_id, romaji, english)])),
            )
            .mount(&mock)
            .await;

        let tmp = tempfile::tempdir().unwrap();
        let (media, src) = (tmp.path().join("media"), tmp.path().join("src"));
        std::fs::create_dir_all(&src).unwrap();
        let db = in_memory_pool().await;
        config::save_config(
            &db,
            &config::Config {
                media_root: media.to_string_lossy().into_owned(),
                recycle_bin_path: tmp.path().join("bin").to_string_lossy().into_owned(),
                ..config::Config::default()
            },
        )
        .await
        .unwrap();
        let sid = seed_series(&db, al_id, english).await;
        // Both of the entry's names, as an add stores them: a Replace
        // retires only a file under a name of the series.
        sqlx::query("UPDATE series SET title_romaji = ?, title_english = ? WHERE id = ?")
            .bind(romaji)
            .bind(english)
            .bind(sid)
            .execute(&db)
            .await
            .unwrap();
        let held = media.join(english).join("Season 01").join(held_file);
        std::fs::create_dir_all(held.parent().unwrap()).unwrap();
        std::fs::write(&held, b"held").unwrap();
        let class = source::classify_release_sync("Show - 01 [WEB 1080p].mkv", None);
        episode_tags::record_grab(&db, sid, ep, &class, held_file, "", 1, false)
            .await
            .unwrap();
        episode_tags::mark_completed(&db, sid, &[ep]).await.unwrap();
        Self {
            _tmp: tmp,
            _mock: mock,
            src,
            held,
            state: build_test_app_state(db, None),
        }
    }

    fn add(&self, rel: &str, bytes: usize) {
        let path = self.src.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0u8; bytes]).unwrap();
    }

    /// Scan `src` as the page does and wait for the preview.
    async fn scan(&self) -> manual_import::ImportSession {
        use manual_import::{SessionStatus, session};
        let s = manual_import::ImportSession::new(
            session::mint_id(),
            self.src.clone(),
            manual_import::ImportMode::Copy,
            false,
            false,
        );
        let id = s.id.clone();
        manual_import::start_preview(&self.state, s).await;
        for _ in 0..600 {
            let s = session::get(&self.state.import_sessions, &id).unwrap();
            match s.status {
                SessionStatus::Ready => return s,
                SessionStatus::ScanFailed(e) => panic!("{e}"),
                _ => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            }
        }
        panic!("the scan did not finish");
    }

    async fn import(&self, id: &str) -> manual_import::ImportReport {
        manual_import::import::run_import(
            self.state.clone(),
            id.to_string(),
            manual_import::ImportOptions {
                hydrate_metadata: false,
            },
        )
        .await
        .unwrap()
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("RYOKAN_ANILIST_API_BASE");
        }
        anilist::reset_state_for_tests();
    }
}

const HELD_DANDADAN: &str =
    "[Anime Time] Dandadan - 04 [Dual Audio][1080p][HEVC 10bit x265][AAC][Multi Sub].mkv";

#[tokio::test]
async fn a_disc_interview_does_not_replace_the_episode_of_its_number() {
    let _gate = ENV_LOCK.lock().await;
    let lib = Library::holding(171018, "Dandadan", "DAN DA DAN", HELD_DANDADAN, 4).await;
    lib.add(
        "[RUBaDUB][1080p] DAN DA DAN - S01 Interview 4 [BD x265 10bit SUB AC3][0CA85CD2].mkv",
        9,
    );
    let s = lib.scan().await;
    assert_eq!(s.groups.len(), 1);
    assert_eq!(s.groups[0].picked().map(|e| e.id), Some(171018));
    assert!(s.groups[0].existing.is_some());
    assert_eq!(s.groups[0].files[0].episode, None);

    let report = lib.import(&s.id).await;
    assert_eq!((report.files_replaced, report.files_written), (0, 0));
    assert!(lib.held.exists(), "the real episode stays");
}

#[tokio::test]
async fn an_unsure_match_replaces_an_episode_only_when_ticked() {
    use ryokan::services::manual_import::session;

    let _gate = ENV_LOCK.lock().await;
    let lib = Library::holding(171018, "Dandadan", "DAN DA DAN", HELD_DANDADAN, 4).await;
    // A label no list knows.
    lib.add("[Group] DAN DA DAN - Cast Visit 04 [BD 1080p].mkv", 9);
    let s = lib.scan().await;
    assert!(s.groups[0].low_confidence);
    assert!(!s.groups[0].files[0].selected);
    let report = lib.import(&s.id).await;
    assert_eq!((report.files_replaced, report.files_written), (0, 0));
    assert!(lib.held.exists(), "the real episode stays");

    let s = lib.scan().await;
    session::update(&lib.state.import_sessions, &s.id, |s| {
        s.groups[0].files[0].set_selected(true);
    });
    let report = lib.import(&s.id).await;
    assert_eq!(report.files_replaced, 1);
    assert!(!lib.held.exists());
}

#[tokio::test]
async fn a_corrected_match_imports_the_files_the_wrong_one_left_out() {
    use ryokan::services::manual_import::session;

    let _gate = ENV_LOCK.lock().await;
    let lib = Library::holding(171018, "Dandadan", "DAN DA DAN", HELD_DANDADAN, 4).await;
    for ep in 3..=6 {
        lib.add(
            &format!("[Group] DAN DA DAN - Cast Visit 0{ep} [BD 1080p].mkv"),
            9,
        );
    }
    let s = lib.scan().await;
    let wrong = s.groups[0].picked().unwrap().clone();
    assert_eq!(wrong.id, 171018);
    let ticks = |s: &manual_import::ImportSession| -> Vec<bool> {
        s.groups[0].files.iter().map(|f| f.selected).collect()
    };
    assert_eq!(ticks(&s), [true, false, true, true]);

    // The user leaves one file out and picks a hit of the picker's search.
    session::update(&lib.state.import_sessions, &s.id, |s| {
        s.groups[0].files[3].set_selected(false);
        s.groups[0].search_results.push(anilist::AnimeEntry {
            id: 999,
            title_romaji: "Cast Visit".into(),
            title_english: "Cast Visit".into(),
            ..wrong
        });
    });
    manual_import::pick_by_id(&lib.state, &s.id, 0, 999)
        .await
        .unwrap();
    let s = session::get(&lib.state.import_sessions, &s.id).unwrap();
    assert_eq!(ticks(&s), [true, true, true, false]);
    let report = lib.import(&s.id).await;
    assert_eq!((report.files_written, report.files_replaced), (3, 0));
    assert!(lib.held.exists());
}

#[tokio::test]
async fn a_film_cut_into_tv_episodes_imports_them() {
    let _gate = ENV_LOCK.lock().await;
    let lib = Library::holding(
        151384,
        "Kaguya-sama wa Kokurasetai: First Kiss wa Owaranai",
        "Kaguya-sama: Love is War -The First Kiss That Never Ends-",
        "held - 04 [WEB 480p].mkv",
        4,
    )
    .await;
    for name in [
        "[Erai-raws] kaguya movie - 01 [480p][Multiple Subtitle][FBC43F8B].mkv",
        "[Erai-raws] kaguya movie - 02 [480p][Multiple Subtitle][B5A1A0B1].mkv",
        "[Erai-raws] kaguya movie - 03 [480p][Multiple Subtitle][B205C83F].mkv",
        "[Erai-raws] kaguya movie - 04 [480p][Multiple Subtitle][1A6DEFB9].mkv",
    ] {
        lib.add(name, 9);
    }
    let s = lib.scan().await;
    assert_eq!(s.groups[0].picked().map(|e| e.id), Some(151384));
    assert!(s.groups[0].low_confidence);
    let episodes: Vec<_> = s.groups[0].files.iter().map(|f| f.episode).collect();
    assert_eq!(episodes, [Some(1), Some(2), Some(3), Some(4)]);
    let report = lib.import(&s.id).await;
    assert_eq!((report.files_written, report.files_replaced), (3, 0));
    assert!(lib.held.exists());
}

#[tokio::test]
async fn a_better_episode_still_replaces_the_librarys() {
    let _gate = ENV_LOCK.lock().await;
    let lib = Library::holding(171018, "Dandadan", "DAN DA DAN", HELD_DANDADAN, 4).await;
    lib.add("[Group] DAN DA DAN - 04 [BD 1080p].mkv", 9);
    let s = lib.scan().await;
    assert!(!s.groups[0].low_confidence);
    let report = lib.import(&s.id).await;
    assert_eq!(report.files_replaced, 1);
    assert!(!lib.held.exists());
}

/// A show whose own name is in brackets, which is where a release's group
/// goes. Ryokan names its files with the brackets kept.
#[tokio::test]
async fn a_show_named_in_brackets_is_matched_by_that_name() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "[Oshi No Ko]/Season 01/[Oshi No Ko] - S01E01.mkv",
            150672,
            1,
        ),
        (
            "[Oshi No Ko] Season 2/Season 01/[Oshi No Ko] Season 2 - S01E01.mkv",
            166531,
            1,
        ),
        // No show in the file name: the series folder has it.
        ("[Oshi No Ko] Season 2/Season 01/S01E02.mkv", 166531, 2),
        (
            "[Oshi No Ko] Season 3/Season 01/[Oshi No Ko] Season 3 - S01E11.mkv",
            182587,
            11,
        ),
        (
            "[Oshi no Ko] Final Season/Season 01/[Oshi no Ko] Final Season - S01E01.mkv",
            209827,
            1,
        ),
    ])
    .await;

    // Nothing says which show this is, so nothing is searched.
    let (groups, unmatched) = manual_import::group_files(vec![
        scanned("Season 2 - S01E01.mkv"),
        scanned("Final Season/01.mkv"),
        scanned("Plex/Anime/[Oshi No Ko] Season 2/S01E05.mkv"),
    ]);
    assert!(groups.is_empty(), "{groups:?}");
    assert_eq!(unmatched.len(), 3);
    stop_franchises().await;
}

/// The same show scanned from above the folder it is kept in, which is no
/// show, whatever it is called.
#[tokio::test]
async fn the_folder_shows_are_kept_in_is_not_the_show() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    assert_proposed(&[
        (
            "data/media/anime/[Oshi No Ko]/Season 01/S01E05.mkv",
            150672,
            5,
        ),
        (
            "data/media/anime/[Oshi No Ko] Season 2/Season 01/S01E05.mkv",
            166531,
            5,
        ),
        (
            "Shounen/[Oshi No Ko] Season 2/Season 01/S01E06.mkv",
            166531,
            6,
        ),
        ("Shounen/[Oshi No Ko] Season 2 - S01E07.mkv", 166531, 7),
    ])
    .await;
    // Either could be the show here. The folder is proposed, to check.
    for (path, id) in [
        ("Shounen/[Oshi No Ko]/Season 01/S01E05.mkv", 170892),
        ("Spice and Wolf/[Group] - S01E05.mkv", 145728),
    ] {
        assert_eq!(proposed(&[path]).await, [(id, Some(5), true)], "{path}");
    }
    // A file that has the folder's name settles it.
    let got = proposed(&[
        "Spice and Wolf/[Group] - S01E05.mkv",
        "Spice and Wolf/[Group] Spice and Wolf - S01E06.mkv",
    ])
    .await;
    assert_eq!(got, [(145728, Some(5), false), (145728, Some(6), false)]);
    stop_franchises().await;
}

/// The show's name ends in a number behind a `#`. Without it the search's
/// first answer is another show, which starts with the same word.
#[tokio::test]
async fn a_show_with_a_number_sign_in_its_name_is_matched_by_all_of_it() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    let from_a_disc = "Marginal#4/Marginal#4 - Kiss kara Tsukuru Big Bang - 04 [BD 1080p].mkv";
    let from_tv =
        "Marginal#4/[HorribleSubs] Marginal#4 - Kiss kara Tsukuru Big Bang - 05 [1080p].mkv";
    assert_proposed(&[(from_a_disc, 21645, 4), (from_tv, 21645, 5)]).await;
    assert_eq!(unticked(&[from_a_disc, from_tv]).await, 0);
    stop_franchises().await;
}

/// The same show where the search only gets "Marginal", because a space or a
/// colon stands beside the number. Each file on its own.
#[tokio::test]
async fn a_number_sign_apart_from_the_name_is_still_the_shows() {
    let _gate = ENV_LOCK.lock().await;
    let _mappings = anibridge::TEST_CACHE_LOCK.lock().await;
    let _mock = start_franchises().await;
    for (path, episode) in [
        (
            "MARGINAL #4 the Animation/Season 01/MARGINAL #4 the Animation - S01E04.mkv",
            4,
        ),
        (
            "MARGINAL#4: KISS kara Tsukuru Big Bang/MARGINAL#4: KISS kara Tsukuru Big Bang - S01E05.mkv",
            5,
        ),
        ("Marginal #4 - Kiss kara Tsukuru Big Bang - 05.mkv", 5),
        ("Marginal#4 - 07 Title.mkv", 7),
        ("[G] MARGINAL #4 the Animation - 04.mkv", 4),
        // Only the folder has the name.
        ("MARGINAL #4 the Animation BD 1080p/01.mkv", 1),
    ] {
        assert_proposed(&[(path, 21645, episode)]).await;
        assert_eq!(unticked(&[path]).await, 0, "{path}");
    }
    stop_franchises().await;
}
