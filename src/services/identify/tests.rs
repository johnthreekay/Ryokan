//! Each tier and the burden-of-proof rule, on hand-built franchises
//! shaped after real ones (episode counts and years as on AniList).

use super::*;

struct Node {
    id: i64,
    romaji: &'static str,
    english: &'static str,
    format: &'static str,
    episodes: i32,
    year: i32,
}

const fn tv(
    id: i64,
    romaji: &'static str,
    english: &'static str,
    episodes: i32,
    year: i32,
) -> Node {
    Node {
        id,
        romaji,
        english,
        format: "TV",
        episodes,
        year,
    }
}

const fn movie(id: i64, romaji: &'static str, year: i32) -> Node {
    Node {
        id,
        romaji,
        english: "",
        format: "MOVIE",
        episodes: 1,
        year,
    }
}

fn graph(nodes: &[Node], chain: &[(i64, i64)]) -> FranchiseGraph {
    FranchiseGraph {
        nodes: nodes
            .iter()
            .map(|n| GraphNode {
                id: n.id,
                title_romaji: n.romaji.to_string(),
                title_english: n.english.to_string(),
                format: n.format.to_string(),
                episodes: Some(n.episodes),
                season_year: Some(n.year),
                ..GraphNode::default()
            })
            .collect(),
        // `(entry, prequel)`.
        edges: chain
            .iter()
            .map(|&(from, to)| GraphEdge {
                from,
                to,
                relation: "PREQUEL".to_string(),
            })
            .collect(),
        ..FranchiseGraph::default()
    }
}

fn verdict(graph: &FranchiseGraph, target: i64, title: &str) -> Verdict {
    identify(&graph.build(target, &[]).expect("target is a node"), title)
}

#[track_caller]
fn assert_rival(v: Verdict, entry: i64, tier: Tier) {
    match v {
        Verdict::Rival(r) => assert_eq!((r.entry, r.tier), (Some(entry), tier), "{}", r.reason),
        other => panic!("expected a {tier:?} rival {entry}, got {other:?}"),
    }
}

#[track_caller]
fn assert_ambiguous(v: Verdict, entry: i64) {
    match v {
        Verdict::Ambiguous { entry: e, .. } => assert_eq!(e, entry),
        other => panic!("expected ambiguous with {entry}, got {other:?}"),
    }
}

fn jjk() -> FranchiseGraph {
    graph(
        &[
            tv(1, "Jujutsu Kaisen", "JUJUTSU KAISEN", 24, 2020),
            tv(
                2,
                "Jujutsu Kaisen 2nd Season",
                "JUJUTSU KAISEN Season 2",
                23,
                2023,
            ),
            tv(
                3,
                "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
                "JUJUTSU KAISEN Season 3",
                12,
                2026,
            ),
            movie(4, "Gekijouban Jujutsu Kaisen 0", 2021),
        ],
        &[(2, 1), (3, 2), (2, 4)],
    )
}

#[test]
fn names_more_a_sequel_subtitle_vetoes_the_first_season() {
    assert_rival(
        verdict(
            &jjk(),
            1,
            "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08 [1080p CR WEB-DL AVC AAC][MultiSub][96DFDC37]",
        ),
        3,
        Tier::NamesMore,
    );
    // The sequel itself takes it.
    assert_eq!(
        verdict(
            &jjk(),
            3,
            "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08 [1080p CR WEB-DL AVC AAC][MultiSub][96DFDC37]"
        ),
        Verdict::Target
    );
}

#[test]
fn an_absolute_number_only_the_target_holds_is_the_targets() {
    assert_eq!(
        verdict(
            &jjk(),
            3,
            "[SubsPlease] Jujutsu Kaisen - 56 (1080p) [0F106B43].mkv"
        ),
        Verdict::Target
    );
    // The first season's own numbering is its own; a sequel whose names
    // all carry a marker the title doesn't state is no tie.
    assert_eq!(
        verdict(&jjk(), 1, "[Group] Jujutsu Kaisen - 05 (1080p)"),
        Verdict::Target
    );
}

#[test]
fn a_marker_convention_vetoes_a_part_named_only_by_its_marker() {
    let spy = graph(
        &[
            tv(1, "SPY×FAMILY", "SPY x FAMILY", 12, 2022),
            tv(2, "SPY×FAMILY Part 2", "SPY x FAMILY Part 2", 13, 2022),
            tv(3, "SPY×FAMILY Season 2", "SPY x FAMILY Season 2", 12, 2023),
        ],
        &[(2, 1), (3, 2)],
    );
    assert_rival(
        verdict(&spy, 2, "[Group] Spy x Family - 05 (1080p)"),
        1,
        Tier::Marker,
    );
    // Past the first part's count the number is Part 2's absolute one.
    assert_eq!(
        verdict(&spy, 2, "[Group] Spy x Family - 18 (1080p)"),
        Verdict::Target
    );
    // Stating the marker settles it for the part that carries it.
    assert_eq!(
        verdict(&spy, 2, "[Group] Spy x Family Part 2 - 05 (1080p)"),
        Verdict::Target
    );
}

fn jojo() -> FranchiseGraph {
    let mut g = graph(
        &[
            tv(
                1,
                "JoJo no Kimyou na Bouken",
                "JoJo's Bizarre Adventure (2012)",
                26,
                2012,
            ),
            tv(
                2,
                "JoJo no Kimyou na Bouken: Stardust Crusaders",
                "JoJo's Bizarre Adventure: Stardust Crusaders",
                24,
                2014,
            ),
            Node {
                id: 3,
                romaji: "JoJo no Kimyou na Bouken: Steel Ball Run",
                english: "JoJo's Bizarre Adventure: Steel Ball Run",
                format: "ONA",
                episodes: 11,
                year: 2026,
            },
        ],
        &[(2, 1), (3, 2)],
    );
    g.tvdb = vec![
        TvdbRow {
            id: 1,
            tvdb_id: 262954,
            season: 1,
            episode_offset: Some(0),
        },
        TvdbRow {
            id: 2,
            tvdb_id: 262954,
            season: 2,
            episode_offset: Some(0),
        },
        TvdbRow {
            id: 3,
            tvdb_id: 262954,
            season: 6,
            episode_offset: Some(0),
        },
    ];
    g
}

#[test]
fn names_fully_the_franchise_title_is_the_first_entrys() {
    assert_rival(
        verdict(
            &jojo(),
            3,
            "[Group] JoJo no Kimyou na Bouken - 01-03 [1080p]",
        ),
        1,
        Tier::NamesFully,
    );
}

#[test]
fn a_tvdb_season_and_show_year_keep_a_sequel_its_releases() {
    assert_eq!(
        verdict(
            &jojo(),
            3,
            "JoJo's Bizarre Adventure (2012) S06E04 1080p WEB H.264-Trix"
        ),
        Verdict::Target
    );
    assert_eq!(
        verdict(
            &jojo(),
            3,
            "JoJo no Kimyou na Bouken S06E03 1080p WEB H.264 -VARYG (Multi-Subs)"
        ),
        Verdict::Target
    );
}

#[test]
fn without_tvdb_rows_a_season_claim_confirms_no_rival() {
    // The same title with the TVDB rows missing: nothing can say season 6
    // is or isn't the 2012 series', so there is no veto.
    let mut g = jojo();
    g.tvdb.clear();
    assert!(!verdict(&g, 3, "JoJo's Bizarre Adventure (2012) S06E04 1080p WEB").is_veto());
}

fn fruits_basket() -> FranchiseGraph {
    graph(
        &[
            tv(1, "Fruits Basket", "Fruits Basket", 26, 2001),
            tv(2, "Fruits Basket (2019)", "Fruits Basket (2019)", 25, 2019),
            tv(
                3,
                "Fruits Basket 2nd Season",
                "Fruits Basket Season 2",
                25,
                2020,
            ),
        ],
        &[(3, 2)],
    )
}

#[test]
fn structure_a_year_the_target_misses_and_the_remake_fits() {
    assert_rival(
        verdict(
            &fruits_basket(),
            1,
            "[Leopard-Raws] Fruits Basket (2019) - 25 END (TX 1280x720 x264 AAC).mp4",
        ),
        2,
        Tier::Structure,
    );
    // No year: both fit, and the title is the original's name exactly,
    // which is how Sonarr reads it.
    assert_rival(
        verdict(&fruits_basket(), 2, "[Group] Fruits Basket - 05 [1080p]"),
        1,
        Tier::NamesFully,
    );
}

#[test]
fn an_exact_name_decides_a_tie_either_way() {
    // AniList's titles: the remake is `Fruits Basket 1st Season`. Markers
    // aside the two say the same words; the whole name is the remake's.
    let g = graph(
        &[
            tv(120, "Fruits Basket", "Fruits Basket", 26, 2001),
            tv(
                105334,
                "Fruits Basket 1st Season",
                "Fruits Basket: 1st Season",
                25,
                2019,
            ),
        ],
        &[],
    );
    let batch = "[Group] Fruits Basket 1st Season - 01 ~ 25 [1080p][BATCH][Multiple Subtitle]";
    assert_rival(verdict(&g, 120, batch), 105334, Tier::NamesFully);
    assert_eq!(verdict(&g, 105334, batch), Verdict::Target);
    assert_eq!(
        verdict(&g, 120, "[Group] Fruits Basket - 05 [DVD]"),
        Verdict::Target
    );
}

#[test]
fn a_rival_whose_claims_are_unknown_never_vetoes() {
    // The remake's year missing from every field: the title's year
    // confirms nothing, so the 2001 series is not vetoed, only doubted.
    let mut g = fruits_basket();
    g.nodes[1].season_year = None;
    g.nodes[1].title_romaji = "Fruits Basket".to_string();
    g.nodes[1].title_english = "Fruits Basket".to_string();
    let v = verdict(
        &g,
        1,
        "[Leopard-Raws] Fruits Basket (2019) - 25 END (TX 1280x720 x264 AAC).mp4",
    );
    assert!(!v.is_veto(), "{v:?}");
}

#[test]
fn ties_between_same_named_entries_are_ambiguous() {
    let hxh = graph(
        &[
            tv(1, "HUNTER×HUNTER", "Hunter x Hunter", 62, 1999),
            tv(
                2,
                "HUNTER×HUNTER (2011)",
                "Hunter x Hunter (2011)",
                148,
                2011,
            ),
        ],
        &[],
    );
    // The yearless name is the 1999 series' exactly: Sonarr's reading,
    // since TVDB's title for the other is `Hunter x Hunter (2011)` too.
    let title = "[DP] Hunter x Hunter - 003 [Multi Subs][Tri Audio][BDRip][1080p][Hi10][FLAC/EAC3]";
    assert_rival(verdict(&hxh, 2, title), 1, Tier::NamesFully);
    assert_eq!(verdict(&hxh, 1, title), Verdict::Target);
    // An alternate title is the library's scene mapping: with it the name
    // is both entries' exactly, and the tie stands.
    let with_alternate = identify(
        &hxh.build(2, &["Hunter x Hunter".to_string()]).unwrap(),
        title,
    );
    assert_ambiguous(with_alternate, 1);

    let kaguya = graph(
        &[
            tv(
                1,
                "Kaguya-sama wa Kokurasetai: Tensai-tachi no Renai Zunousen",
                "Kaguya-sama: Love is War",
                12,
                2019,
            ),
            tv(
                2,
                "Kaguya-sama wa Kokurasetai?: Tensai-tachi no Renai Zunousen",
                "Kaguya-sama: Love is War?",
                12,
                2020,
            ),
        ],
        &[(2, 1)],
    );
    let title = "[Group] Kaguya-sama wa Kokurasetai - 05 [1080p].mkv";
    assert_ambiguous(verdict(&kaguya, 2, title), 1);
    assert_ambiguous(verdict(&kaguya, 1, title), 2);
}

#[test]
fn another_show_sharing_a_word_is_neither() {
    let mushoku = graph(
        &[
            tv(
                1,
                "Mushoku Tensei: Isekai Ittara Honki Dasu",
                "Mushoku Tensei: Jobless Reincarnation",
                11,
                2021,
            ),
            tv(
                2,
                "Mushoku Tensei II: Isekai Ittara Honki Dasu",
                "Mushoku Tensei: Jobless Reincarnation Season 2",
                12,
                2023,
            ),
        ],
        &[(2, 1)],
    );
    assert_eq!(
        verdict(&mushoku, 1, "[Group] Mushoku no Eiyuu - 05 [1080p]"),
        Verdict::Neither
    );
    assert_eq!(
        verdict(&mushoku, 1, "[Group] Kaiju No. 8 - 05 [1080p]"),
        Verdict::Neither
    );
}

#[test]
fn a_movie_series_part_number_reads_as_its_episode() {
    let kizu = graph(
        &[
            movie(1, "Kizumonogatari I: Tetsuketsu-hen", 2016),
            movie(2, "Kizumonogatari II: Nekketsu-hen", 2016),
            movie(3, "Kizumonogatari III: Reiketsu-hen", 2017),
        ],
        &[(2, 1), (3, 2)],
    );
    let title = "(HI10)_Kizumonogatari_-_02_(BD_720p)_(ReinForce-Tactical).mkv";
    assert_rival(verdict(&kizu, 1, title), 2, Tier::Structure);
    assert_eq!(verdict(&kizu, 2, title), Verdict::Target);
}

/// The number 1 is the first film's, though every film of the run has one
/// episode of its own. AniList's entries and relations.
#[test]
fn the_first_film_of_a_run_is_none_of_the_later_ones() {
    let monogatari: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../tests/fixtures/franchises/monogatari.json"
    ))
    .unwrap();
    let is_another = |target: i64, title: &str| {
        let franchise = monogatari.build(target, &[]).unwrap();
        is_another_film_of_the_run(&franchise, &crate::services::release_title::parse(title))
    };
    let (part_1, part_2, koyomi_vamp, bakemonogatari) = (9260, 21399, 181970, 5081);
    for (target, title, another) in [
        (part_2, "[MTBB] Kizumonogatari - 01 (BD 1080p)", true),
        (part_2, "[MTBB] Kizumonogatari - 02 (BD 1080p)", false),
        (part_1, "[MTBB] Kizumonogatari - 01 (BD 1080p)", false),
        (part_1, "[MTBB] Kizumonogatari - 02 (BD 1080p)", true),
        // No dash says the number is an episode's.
        (part_2, "[Catullus] Kizumonogatari 01", true),
        (part_2, "[Group] Kizumonogatari 02", false),
        (part_1, "[Catullus] Kizumonogatari 01", false),
        // The pack holds the film.
        (part_2, "[Group] Kizumonogatari - 01-03 (BD 1080p)", false),
        (part_2, "[Group] Kizumonogatari - 01-02 (BD 1080p)", false),
        // The film is named, by its number or its own words.
        (part_2, "[Group] Kizumonogatari II - 01 (BD 1080p)", false),
        (
            part_2,
            "[Group] Kizumonogatari Part 2 - 01 (BD 1080p)",
            false,
        ),
        (
            part_2,
            "[Group] Kizumonogatari Nekketsu-hen - 01 (BD 1080p)",
            false,
        ),
        (part_2, "[Group] Kizumonogatari (BD 1080p)", false),
        (part_2, "[Group] Kizumonogatari - S00E01 (BD 1080p)", false),
        // No part of a run, and a series.
        (koyomi_vamp, "[MTBB] Kizumonogatari - 01 (BD 1080p)", false),
        (
            bakemonogatari,
            "[Group] Bakemonogatari - 01 (BD 1080p)",
            false,
        ),
    ] {
        assert_eq!(is_another(target, title), another, "{target}: {title}");
    }
}

/// A film's place is any number of its title that another film's title has a
/// different one in place of. AniList's titles.
#[test]
fn a_films_place_is_the_number_that_tells_it_from_the_others() {
    let films = |titles: &[&'static str]| {
        let nodes: Vec<Node> = titles
            .iter()
            .zip(1..)
            .map(|(title, id)| movie(id, title, 2015))
            .collect();
        let edges: Vec<(i64, i64)> = (2..=nodes.len() as i64).map(|id| (id, id - 1)).collect();
        graph(&nodes, &edges)
    };
    let tri = films(&[
        "Digimon Adventure tri. 1: Saikai",
        "Digimon Adventure tri. 2: Ketsui",
    ]);
    let persona = films(&[
        "PERSONA 3 THE MOVIE: #1 Spring of Birth",
        "PERSONA 3 THE MOVIE: #2 Midsummer Knight's Dream",
    ]);
    let recap = films(&[
        "BOCCHI THE ROCK! Recap Part 1",
        "BOCCHI THE ROCK! Recap Part 2",
    ]);
    let evangelion = films(&[
        "Evangelion: 1.0 You Are (Not) Alone",
        "Evangelion: 2.0 You Can (Not) Advance",
        "Evangelion: 3.0 You Can (Not) Redo",
        "Evangelion: 3.0+1.0 Thrice Upon a Time",
    ]);
    let break_blade = films(&[
        "Break Blade 1: Kakusei no Toki",
        "Break Blade 2: Ketsubetsu no Michi",
    ]);
    let mut crown_handler = films(&[
        "Princess Principal: Crown Handler - Chapter 1",
        "Princess Principal: Crown Handler - Chapter 2",
    ]);
    crown_handler.nodes[0].title_english = "Princess Principal: ~Crown Handler~ 1".to_string();
    crown_handler.nodes[1].title_english = "Princess Principal: ~Crown Handler~ 2".to_string();
    // One film, whose number no other film has a different one of.
    let lone = films(&["Digimon Adventure 02: Diablomon no Gyakushuu"]);
    let tri_01 = "[HorribleSubs] Digimon Adventure tri - 01 [1080p].mkv";
    let persona_01 = "[Group] Persona 3 the Movie - 01 [1080p]";
    let ketsubetsu =
        "[JacobSwaggedUp] Break Blade 2: Ketsubetsu no Michi (BD 1280x720) [MP4 Movie]";
    let coexistence = "[Hayaisubs] Digimon Adventure tri. 5 - Coexistência";
    let handler_1 = "Princess Principal - Crown Handler Chapter 1 + Extras [US BDMV]";
    let handler_4 = "(SKMD) Princess Principal-Crown Handler 4";
    let thrice = "[BDMV] [4KUHD] [US] EVANGELION:3.0+1.11 THRICE UPON A TIME";
    // The number is no place in a set.
    let special = "BOCCHI THE ROCK S06E00 BOCCHI THE ROCK Recap Part 1 1080p CR WEB-DL AAC2.0 H 264-VARYG (Bocchi the Rock!, Multi-Subs)";
    for (franchise, target, title, another) in [
        (&tri, 1, tri_01, false),
        (&tri, 2, tri_01, true),
        (&tri, 2, "[Group] Digimon Adventure tri - 02", false),
        (&tri, 2, "[Group] Digimon Adventure tri. 2 - 01", false),
        (&persona, 1, persona_01, false),
        (&persona, 2, persona_01, true),
        (&evangelion, 1, "[Group] Evangelion 3.33 [BD 1080p]", true),
        (&evangelion, 3, "[Group] Evangelion 3.33 [BD 1080p]", false),
        (&evangelion, 4, thrice, false),
        // The words after the number are none of a film's titles.
        (&break_blade, 1, ketsubetsu, true),
        (&break_blade, 2, ketsubetsu, false),
        (&tri, 1, coexistence, true),
        // A film with no entry yet.
        (&crown_handler, 1, handler_4, true),
        (&crown_handler, 1, handler_1, false),
        (&crown_handler, 2, handler_1, true),
        (&lone, 1, "[Group] Digimon Adventure - 01", false),
        (&recap, 1, special, false),
    ] {
        let franchise = franchise.build(target, &[]).unwrap();
        let parsed = crate::services::release_title::parse(title);
        assert_eq!(
            is_another_film_of_the_run(&franchise, &parsed),
            another,
            "{target}: {title}"
        );
    }
}

/// TVDB numbers a show's films and OVAs together, so the title after the
/// number says which it is.
#[test]
fn a_shows_special_is_told_by_the_title_after_its_number() {
    let show = graph(
        &[
            tv(1, "Show Title", "", 12, 2014),
            movie(2, "Show Title the Movie: The Quiet Harbor", 2017),
            movie(3, "Show Title: Lantern Arc", 2021),
        ],
        &[(2, 1), (3, 2)],
    );
    let film = show.build(2, &[]).unwrap();
    for (file, expected) in [
        (
            "Show Title (2014) - S00E08 - The Quiet Harbor [Bluray-1080p][AV1].mkv",
            Some(SpecialOf::Target),
        ),
        (
            "Show Title - S00E08 [The Quiet Harbor].mkv",
            Some(SpecialOf::Target),
        ),
        (
            "Show.Title.S00E08.The.Quiet.Harbor.1080p.BluRay.x264.mkv",
            Some(SpecialOf::Target),
        ),
        (
            "[Group]_Show_Title_-_S00E08v2_-_The_Quiet_Harbor_[1080p].mkv",
            Some(SpecialOf::Target),
        ),
        (
            "Show Title - S00E09 - Show Title Lantern Arc [1080p].mkv",
            Some(SpecialOf::Another),
        ),
        // The show's name, a kind of special, no title, no season 0.
        (
            "Show Title - S00E09 - Show Title [1080p].mkv",
            Some(SpecialOf::Another),
        ),
        ("Show Title - S00E09 - Movie [1080p].mkv", None),
        ("Show Title - S00E09 - Staff Talk [1080p].mkv", None),
        ("Show Title - S00E08 [1080p].mkv", None),
        ("Show Title - S01E08 - The Quiet Harbor [1080p].mkv", None),
    ] {
        assert_eq!(special_of(&film, file), expected, "{file}");
    }
}

/// Both films are episode 0 of a season no entry is, and their names differ
/// by the part alone.
#[test]
fn an_episode_zero_is_told_by_its_title_and_part() {
    let show = graph(
        &[
            tv(1, "Show Title", "", 12, 2022),
            movie(2, "Show Title Recap Part 1", 2024),
            movie(3, "Show Title Recap Part 2", 2024),
        ],
        &[(2, 1), (3, 2)],
    );
    let of = |id, file| special_of(&show.build(id, &[]).unwrap(), file);
    let second = "Show Title S06E00 Show Title Recap Part 2 1080p.mkv";
    assert_eq!(of(3, second), Some(SpecialOf::Target));
    assert_eq!(of(2, second), Some(SpecialOf::Another));
    let either = "Show Title S06E00 Show Title Recap 1080p.mkv";
    assert_eq!(of(3, either), None);
    assert_eq!(of(3, "Show Title S06E00 1080p.mkv"), None);
    // An episode 10 has its zero behind another digit.
    let tenth = "Show Title S06E10 Show Title Recap Part 2 1080p.mkv";
    assert_eq!(of(3, tenth), None);
}

/// The entries' names have a word that one of them writes apart in its
/// pieces, so the file's title is read the same way.
#[test]
fn a_specials_title_is_told_by_a_word_written_apart() {
    let mut show = graph(
        &[
            tv(1, "Show Title", "Show Title", 26, 2014),
            movie(2, "Show Title the Movie: The Quiet Lighthouse", 2017),
            movie(3, "Show Title the Movie: Lantern Arc", 2021),
        ],
        &[(2, 1), (3, 2)],
    );
    show.nodes[0].synonyms = vec!["Show Title: Light House".to_string()];
    let file = "Show Title - S00E08 - The Quiet Lighthouse [1080p].mkv";
    let of = |id| special_of(&show.build(id, &[]).unwrap(), file);
    assert_eq!(of(2), Some(SpecialOf::Target));
    assert_eq!(of(3), Some(SpecialOf::Another));
}

/// How often a name has a word, and the film's number, tell two films apart
/// whose words are the same. AniList's entries.
#[test]
fn a_file_is_not_the_films_that_only_a_count_tells_from_its_own() {
    let mut bocchi = graph(
        &[
            tv(1, "Bocchi the Rock!", "BOCCHI THE ROCK!", 12, 2022),
            movie(2, "Bocchi the Rock! Re:", 2024),
            movie(3, "Bocchi the Rock! Re:Re:", 2024),
        ],
        &[(2, 1), (3, 2)],
    );
    bocchi.nodes[1].title_native = "ぼっち・ざ・ろっく！Re:".to_string();
    bocchi.nodes[2].title_native = "ぼっち・ざ・ろっく！ Re:Re:".to_string();
    let gundam = graph(
        &[
            tv(1, "Kidou Senshi Gundam", "Mobile Suit Gundam", 43, 1979),
            Node {
                english: "Mobile Suit Gundam I",
                ..movie(2, "Kidou Senshi Gundam I", 1981)
            },
            Node {
                english: "Mobile Suit Gundam II: Soldiers of Sorrow",
                ..movie(3, "Kidou Senshi Gundam II: Ai Senshi-hen", 1981)
            },
        ],
        &[(2, 1), (3, 2)],
    );
    let mut castle = graph(
        &[
            movie(
                2,
                "Kimetsu no Yaiba: Mugenjou-hen Movie 1 - Akaza Sairai",
                2025,
            ),
            movie(3, "Kimetsu no Yaiba: Mugenjou-hen Part 2", 2027),
        ],
        &[(3, 2)],
    );
    castle.nodes[0].title_english = "Demon Slayer: Kimetsu no Yaiba Infinity Castle".to_string();
    castle.nodes[1].title_english =
        "Demon Slayer: Kimetsu no Yaiba Infinity Castle Part 2".to_string();
    // `sakura` once more than the show has it, and `card` in one word.
    let sakura = graph(
        &[
            tv(1, "Cardcaptor Sakura", "Card Captor Sakura", 70, 1998),
            movie(
                2,
                "Cardcaptor Sakura: Clear Card-hen - Prologue Sakura to Futatsu no Kuma",
                2017,
            ),
        ],
        &[(2, 1)],
    );
    let patema = graph(
        &[Node {
            english: "Patema Inverted",
            ..movie(2, "Sakasama no Patema", 2013)
        }],
        &[],
    );
    let films_named = |graph: &FranchiseGraph, name: &str| -> Vec<i64> {
        let parsed = crate::services::release_title::parse(name);
        let is_named = |id: &i64| names_only_the_target(&graph.build(*id, &[]).unwrap(), &parsed);
        [2, 3]
            .into_iter()
            .filter(|id| graph.nodes.iter().any(|n| n.id == *id))
            .filter(is_named)
            .collect()
    };
    for (graph, name, films) in [
        (&bocchi, "Bocchi the Rock! Re (2024).mkv", &[2][..]),
        (&bocchi, "Bocchi the Rock! Re Re (2024).mkv", &[3]),
        (&bocchi, "ぼっち・ざ・ろっく！Re: [1080p].mkv", &[2]),
        (&bocchi, "ぼっち・ざ・ろっく！ Re:Re: [1080p].mkv", &[3]),
        (&gundam, "Mobile Suit Gundam Movie II.mkv", &[]),
        (&gundam, "Mobile Suit Gundam III.mkv", &[]),
        (
            &gundam,
            "[DBD-Raws][Mobile Suit Gundam The Movie I][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            &[2],
        ),
        (
            &gundam,
            "[DBD-Raws][Mobile Suit Gundam The Movie II Soldiers of Sorrow][1080P][BDRip][HEVC-10bit][FLAC].mkv",
            &[3],
        ),
        (
            &castle,
            "Demon Slayer Kimetsu no Yaiba Infinity Castle.mkv",
            &[2],
        ),
        (
            &castle,
            "Demon Slayer Kimetsu no Yaiba Infinity Castle Part 2.mkv",
            &[3],
        ),
        (
            &sakura,
            "Cardcaptor Sakura Clear Card-hen - Prologue Sakura to Futatsu no Kuma.mkv",
            &[2],
        ),
        (
            &patema,
            "[Underwater] Patema Inverted - Sakasama no Patema (BD 720p) [6CB69C7A].mkv",
            &[2],
        ),
        (&patema, "Patema Inverted Patema.mkv", &[]),
    ] {
        assert_eq!(films_named(graph, name), films, "{name}");
    }
}

/// A second film that its titles count in a word is the one releases number
/// 2, and 1 is the first film's. AniList's entries, but for the last two.
#[test]
fn a_film_called_the_second_half_is_the_one_numbered_two() {
    let pair = |first: &'static str, second: &'static str, native: &str| {
        let mut pair = graph(&[movie(2, first, 2021), movie(3, second, 2022)], &[(3, 2)]);
        pair.nodes[1].title_native = native.to_string();
        pair
    };
    let free = pair(
        "Free!: the Final Stroke - Zenpen",
        "Free!: the Final Stroke - Kouhen",
        "劇場版 Free!–the Final Stroke– 後編",
    );
    let dededede = pair(
        "Dead Dead Demon's Dededededestruction Zenshou",
        "Dead Dead Demon's Dededededestruction Koushou",
        "デッドデッドデーモンズデデデデデストラクション　後章",
    );
    // Only the native title says it.
    let camelot = pair(
        "Fate/Grand Order: Shinsei Entaku Ryouiki Camelot - Wandering; Agateram",
        "Fate/Grand Order: Shinsei Entaku Ryouiki Camelot - Paladin; Agateram",
        "劇場版Fate/Grand Order -神聖円卓領域キャメロット- 後編Paladin; Agateram",
    );
    // Three parts, and a middle part that is another film's.
    let mut three = pair("Tin Lantern: Zenpen", "Tin Lantern: Kouhen", "");
    let mut other = pair("Glass Orchard: Zenpen", "Glass Orchard: Kouhen", "");
    let middle = movie(4, "Tin Lantern: Chuuhen", 2022);
    for graph_ in [&mut three, &mut other] {
        let with_middle = graph(&[movie(4, middle.romaji, middle.year)], &[(4, 2)]);
        graph_.nodes.extend(with_middle.nodes);
        graph_.edges.extend(with_middle.edges);
    }
    let taken = |graph: &FranchiseGraph, target: i64, name: &str| -> Vec<i32> {
        let franchise = graph.build(target, &[]).unwrap();
        (1..=3)
            .filter(|number| {
                let file = format!("{name} Part {number} (2022).mkv");
                let parsed = crate::services::release_title::parse(&file);
                !has_another_films_number(&franchise, &parsed)
            })
            .collect()
    };
    for (graph, name, target, own) in [
        (&free, "Free! The Final Stroke", 2, 1),
        (&free, "Free! The Final Stroke", 3, 2),
        (&dededede, "Dead Dead Demon's Dededede Destruction", 2, 1),
        (&dededede, "Dead Dead Demon's Dededede Destruction", 3, 2),
        (&camelot, "Fate Grand Order Camelot", 3, 2),
        (&three, "Tin Lantern", 2, 1),
        (&three, "Tin Lantern", 4, 2),
        (&three, "Tin Lantern", 3, 3),
        (&other, "Glass Orchard", 3, 2),
    ] {
        assert_eq!(taken(graph, target, name), [own], "{name}: {target}");
    }
}

#[test]
fn a_pack_across_seasons_spans() {
    let mut aot = graph(
        &[
            tv(1, "Shingeki no Kyojin", "Attack on Titan", 25, 2013),
            tv(
                2,
                "Shingeki no Kyojin Season 2",
                "Attack on Titan Season 2",
                12,
                2017,
            ),
            tv(
                3,
                "Shingeki no Kyojin Season 3",
                "Attack on Titan Season 3",
                12,
                2018,
            ),
        ],
        &[(2, 1), (3, 2)],
    );
    aot.nodes[0].title_native = "進撃の巨人".to_string();
    aot.nodes[1].title_native = "進撃の巨人 Season2".to_string();
    aot.nodes[2].title_native = "進撃の巨人 Season3".to_string();
    assert_eq!(
        verdict(&aot, 2, "[Group] 進撃の巨人 S1-S3 [BDRip 1080p]"),
        Verdict::Spans
    );
    // An absolute range across two seasons.
    assert_eq!(
        verdict(&aot, 1, "[Group] Shingeki no Kyojin 01-37 [BD 1080p]"),
        Verdict::Spans
    );
}

/// A series of four seasons, the third cut into two cours TVDB counts as
/// one season, and an OVA of six beside them.
fn four_seasons() -> FranchiseGraph {
    let mut g = graph(
        &[
            tv(1, "Example Show", "", 12, 2012),
            tv(2, "Example Show Season 2", "", 12, 2013),
            tv(3, "Example Show: Long Road", "", 12, 2014),
            tv(4, "Example Show: Long Road - Battle Town", "", 12, 2015),
            tv(5, "Example Show Season 4", "", 12, 2016),
            Node {
                id: 6,
                romaji: "Example Show OVA",
                english: "",
                format: "OVA",
                episodes: 6,
                year: 2010,
            },
        ],
        &[(2, 1), (3, 2), (4, 3), (5, 4)],
    );
    g.edges.push(GraphEdge {
        from: 1,
        to: 6,
        relation: "ALTERNATIVE".to_string(),
    });
    g.tvdb = one_season(&[(3, 0), (4, 12)], 3);
    g
}

#[test]
fn a_pack_spans_only_the_entries_it_runs_through() {
    let g = four_seasons();
    // Two cours of one TVDB season, named by the arc: not the first
    // season's, whose numbers the range overlaps too, nor the OVA's.
    let arc = "[Group] Example Show - Long Road (01-24) [1080p]";
    for target in [1, 2, 5, 6] {
        assert_rival(verdict(&g, target, arc), 3, Tier::Structure);
    }
    // Counted on through the seasons, the first two; and the last three.
    for (title, first, inside) in [
        ("[Group] Example Show 01-24 [1080p]", 1, &[1, 2][..]),
        ("[Group] Example Show 25-60 [1080p]", 3, &[3, 4, 5][..]),
    ] {
        for target in 1..=6 {
            let verdict = verdict(&g, target, title);
            if inside.contains(&target) {
                assert_eq!(verdict, Verdict::Spans, "{target}: {title}");
            } else {
                assert_rival(verdict, first, Tier::Structure);
            }
        }
    }
    for target in [3, 4] {
        assert_eq!(verdict(&g, target, arc), Verdict::Spans, "{target}");
    }
    // An episode 0 beside the season, whose own number it is.
    let with_zero = "[Group] Example Show S2 (00-12) [1080p]";
    assert_rival(verdict(&g, 1, with_zero), 2, Tier::Structure);
    assert_eq!(verdict(&g, 2, with_zero), Verdict::Target);
}

#[test]
fn a_pack_past_the_last_known_episode_spans_the_entries_it_reaches() {
    let g = four_seasons();
    for (title, first, inside) in [
        (
            "[Group] Example Show 01-61 [1080p]",
            1,
            &[1, 2, 3, 4, 5][..],
        ),
        ("[Group] Example Show 40-61 [1080p]", 4, &[4, 5][..]),
    ] {
        for target in 1..=6 {
            let verdict = verdict(&g, target, title);
            if inside.contains(&target) {
                assert_eq!(verdict, Verdict::Spans, "{target}: {title}");
            } else {
                assert_rival(verdict, first, Tier::Structure);
            }
        }
    }
    // A pack that says it brings the OVA.
    let whole = "[Group] Example Show 01-24 + OVA [1080p]";
    assert_eq!(verdict(&g, 6, whole), Verdict::Spans);
}

#[test]
fn the_final_season_is_a_season_of_its_own() {
    let show = graph(
        &[
            tv(1, "Hoshi no Umi", "Sea of Stars", 25, 2013),
            tv(
                2,
                "Hoshi no Umi Season 2",
                "Sea of Stars Season 2",
                12,
                2017,
            ),
            tv(
                3,
                "Hoshi no Umi: The Final Season",
                "Sea of Stars Final Season",
                16,
                2021,
            ),
            tv(
                4,
                "Hoshi no Umi: The Final Season Part 2",
                "Sea of Stars Final Season Part 2",
                12,
                2022,
            ),
            tv(5, "Hoshi no Umi Gaiden: Minato", "", 2, 2015),
        ],
        &[(2, 1), (3, 2), (4, 3)],
    );
    let refused_for = |target: i64, title: &str| {
        let v = verdict(&show, target, title);
        assert!(
            matches!(&v, Verdict::Rival(r) if r.entry == Some(3)),
            "{title} for {target}: {v:?}"
        );
    };
    // Both parts in one box, whose numbers fit neither.
    for boxed in [
        "[Group][Hoshi no Umi: The Final Season][01-28][1080p]",
        "[Group] Hoshi no Umi (The Final Season) 01-28 [1080p]",
    ] {
        refused_for(1, boxed);
        refused_for(2, boxed);
        assert_eq!(verdict(&show, 3, boxed), Verdict::Spans, "{boxed}");
        assert_eq!(verdict(&show, 4, boxed), Verdict::Spans, "{boxed}");
    }
    // Numbers the first season has as well, the words in the name or not.
    for title in [
        "[Group] Hoshi no Umi The Final Season - 08 [1080p]",
        "[Group] Hoshi no Umi (The Final Season) - 08 [1080p]",
        "[Group] Sea of Stars (Hoshi no Umi) - Final Season - 08 [1080p]",
    ] {
        refused_for(1, title);
        assert_eq!(verdict(&show, 3, title), Verdict::Target, "{title}");
    }
    // A pack that lists the other seasons too is a pack across them.
    assert_eq!(
        verdict(
            &show,
            1,
            "[Group] Hoshi no Umi S1-S3 + The Final Season [BD]"
        ),
        Verdict::Spans
    );
    // The first season's own releases, an episode's title included.
    for title in [
        "[Group] Hoshi no Umi - 08 [1080p]",
        "[Group] Hoshi no Umi - S01E12 - The Final Season [1080p]",
    ] {
        assert_eq!(verdict(&show, 1, title), Verdict::Target, "{title}");
    }
    // A spin-off's own word in the name is not the final season's.
    assert_eq!(
        verdict(
            &show,
            5,
            "[Group] Hoshi no Umi Gaiden Minato - The Final Season - 01"
        ),
        Verdict::Target
    );
}

#[test]
fn a_final_season_no_entry_is_named_after_says_nothing() {
    let show = graph(
        &[
            tv(1, "Hoshi no Umi", "Sea of Stars", 25, 2013),
            tv(
                2,
                "Hoshi no Umi Season 2",
                "Sea of Stars Season 2",
                12,
                2017,
            ),
        ],
        &[(2, 1)],
    );
    assert_eq!(
        verdict(
            &show,
            1,
            "[Group] Hoshi no Umi The Final Season - 08 [1080p]"
        ),
        Verdict::Target
    );
    assert_eq!(
        verdict(
            &show,
            1,
            "[Group] Hoshi no Umi The Final Season [01-37][1080p]"
        ),
        Verdict::Spans
    );
}

#[test]
fn a_curated_offset_places_a_special_in_the_absolute_numbering() {
    let mut aot = graph(
        &[
            tv(
                5,
                "Shingeki no Kyojin: The Final Season",
                "Attack on Titan Final Season",
                16,
                2020,
            ),
            tv(
                6,
                "Shingeki no Kyojin: The Final Season Part 2",
                "Attack on Titan Final Season Part 2",
                12,
                2022,
            ),
            Node {
                id: 7,
                romaji: "Shingeki no Kyojin: The Final Season - Kanketsu-hen",
                english: "Attack on Titan: The Final Season - The Final Chapters",
                format: "SPECIAL",
                episodes: 2,
                year: 2023,
            },
        ],
        &[(6, 5), (7, 6)],
    );
    aot.offsets = vec![
        OffsetRow {
            id: 5,
            episodes: 59,
        },
        OffsetRow {
            id: 6,
            episodes: 75,
        },
        OffsetRow {
            id: 7,
            episodes: 87,
        },
    ];
    aot.tvdb = [(5, 0), (6, 16), (7, 28)]
        .iter()
        .map(|&(id, offset)| TvdbRow {
            id,
            tvdb_id: 267440,
            season: 4,
            episode_offset: Some(offset),
        })
        .collect();
    let title = "[Group] Shingeki no Kyojin S04E88 [1080p]";
    assert_eq!(verdict(&aot, 7, title), Verdict::Target);
    assert_rival(verdict(&aot, 6, title), 7, Tier::Structure);
}

/// `(entry, episodes before it)` in one season of one TVDB show.
fn one_season(rows: &[(i64, i32)], season: i32) -> Vec<TvdbRow> {
    rows.iter()
        .map(|&(id, before)| TvdbRow {
            id,
            tvdb_id: 1,
            season,
            episode_offset: Some(before),
        })
        .collect()
}

fn sugar_apple() -> FranchiseGraph {
    let mut graph = graph(
        &[
            tv(
                1,
                "Sugar Apple Fairy Tale",
                "Sugar Apple Fairy Tale",
                12,
                2023,
            ),
            tv(
                2,
                "Sugar Apple Fairy Tale Part 2",
                "Sugar Apple Fairy Tale Part 2",
                12,
                2023,
            ),
        ],
        &[(2, 1)],
    );
    graph.tvdb = one_season(&[(1, 0), (2, 12)], 1);
    graph
}

#[test]
fn a_number_is_the_cours_whose_place_in_the_season_it_is() {
    let graph = sugar_apple();
    for title in [
        "[Yameii] Sugar Apple Fairy Tale - S01E13 [English Dub] [CR WEB-DL 1080p] [E39BD56D]",
        "[Group] Sugar Apple Fairy Tale - 24 [1080p]",
        "[Group] Sugar Apple Fairy Tale 24 [1080p]",
        "[Group] Sugar Apple Fairy Tale - 13-24 [1080p]",
    ] {
        assert_rival(verdict(&graph, 1, title), 2, Tier::Structure);
        assert_eq!(verdict(&graph, 2, title), Verdict::Target, "{title}");
    }
    for title in [
        "[Group] Sugar Apple Fairy Tale - 05 [1080p]",
        "[Group] Sugar Apple Fairy Tale S01E05 [1080p]",
    ] {
        assert_eq!(verdict(&graph, 1, title), Verdict::Target, "{title}");
        assert_rival(verdict(&graph, 2, title), 1, Tier::Structure);
    }
    // A title that says which cour it is counts that cour's own episodes.
    assert_eq!(
        verdict(
            &graph,
            2,
            "[Group] Sugar Apple Fairy Tale Part 2 - 05 [1080p]"
        ),
        Verdict::Target
    );
    assert_eq!(
        verdict(&graph, 1, "[Group] Sugar Apple Fairy Tale - 01-24 [1080p]"),
        Verdict::Spans
    );
}

/// TVDB counts a split season in one run, so its `S02 - 10` is the first
/// part's. A title that says `Part2` counts the second part's own.
/// https://nyaa.si/view/1355135
#[test]
fn a_part_written_as_one_word_keeps_the_second_part_its_numbers() {
    let mut graph = graph(
        &[
            tv(
                21355,
                "Re:Zero kara Hajimeru Isekai Seikatsu",
                "Re:ZERO -Starting Life in Another World-",
                25,
                2016,
            ),
            tv(
                108632,
                "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
                "Re:ZERO -Starting Life in Another World- Season 2",
                13,
                2020,
            ),
            tv(
                119661,
                "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season Part 2",
                "Re:ZERO -Starting Life in Another World- Season 2 Part 2",
                12,
                2021,
            ),
        ],
        &[(108632, 21355), (119661, 108632)],
    );
    graph.tvdb = one_season(&[(108632, 0), (119661, 13)], 2);
    let verdict = |title: &str| verdict(&graph, 119661, title);
    let named = verdict(
        "[NC-Raws] Re：从零开始的异世界生活 第二季 Part2 / Re Zero kara Hajimeru Isekai Seikatsu S02 - 10",
    );
    assert!(!named.is_veto(), "{named:?}");
    assert_rival(
        verdict("[NC-Raws] Re Zero kara Hajimeru Isekai Seikatsu S02 - 10"),
        108632,
        Tier::Structure,
    );
}

#[test]
fn a_cour_whose_count_is_unknown_takes_no_number() {
    let mut graph = sugar_apple();
    graph.nodes[1].episodes = None;
    let title = "[Group] Sugar Apple Fairy Tale - 13 [1080p]";
    assert!(
        !matches!(verdict(&graph, 1, title), Verdict::Rival(r) if r.reason.contains("is Sugar")),
    );
}

#[test]
fn a_cour_no_cached_name_of_which_the_title_says_holds_its_numbers() {
    let mut graph = graph(
        &[
            tv(
                1,
                "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka IV: Shin Shou Meikyuu-hen",
                "Is It Wrong to Try to Pick Up Girls in a Dungeon? IV",
                11,
                2022,
            ),
            tv(
                2,
                "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka IV: Shin Shou Yakusai-hen",
                "Is It Wrong to Try to Pick Up Girls in a Dungeon? IV Part 2",
                11,
                2023,
            ),
        ],
        &[(2, 1)],
    );
    graph.nodes[1].synonyms = vec!["Danmachi IV Part 2".to_string()];
    graph.tvdb = one_season(&[(1, 0), (2, 11)], 4);
    assert_rival(
        verdict(&graph, 2, "[Group] DanMachi S4 - 05 [1080p]"),
        1,
        Tier::Structure,
    );
    assert_eq!(
        verdict(&graph, 2, "[Group] DanMachi S4 - 16 [1080p]"),
        Verdict::Target
    );
}

#[test]
fn names_are_compared_only_on_fields_both_entries_have() {
    // The target has no English title; the rival's English words can't
    // be held against it.
    let kny = graph(
        &[
            tv(1, "Kimetsu no Yaiba", "", 26, 2019),
            tv(
                2,
                "Kimetsu no Yaiba: Yuukaku-hen",
                "Demon Slayer: Kimetsu no Yaiba Entertainment District Arc",
                11,
                2021,
            ),
        ],
        &[(2, 1)],
    );
    let title = "[Group] Demon Slayer Kimetsu no Yaiba - 05 [1080p]";
    assert!(!verdict(&kny, 1, title).is_veto());
    // With an English title of its own, the target says as much.
    let mut full = kny.clone();
    full.nodes[0].title_english = "Demon Slayer: Kimetsu no Yaiba".to_string();
    assert_eq!(verdict(&full, 1, title), Verdict::Target);
}

#[test]
fn the_targets_alternate_titles_count_for_it() {
    let g = jojo();
    let franchise = g
        .build(3, &["JoJo no Kimyou na Bouken".to_string()])
        .unwrap();
    // The user said the franchise title is this series' name too.
    let v = identify(
        &franchise,
        "[Group] JoJo no Kimyou na Bouken - 01-03 [1080p]",
    );
    assert!(!v.is_veto(), "{v:?}");
}

#[test]
fn a_title_with_no_name_is_neither() {
    assert_eq!(
        verdict(&jjk(), 1, "S02E04E05.720p.BluRay-FUTV"),
        Verdict::Neither
    );
}

#[test]
fn a_rival_named_in_full_vetoes_through_numbers_no_frame_holds() {
    // Disney+ numbers the Thousand-Year Blood War cours as one season:
    // S01E43 fits no TYBW entry (13 episodes) and does fit the 2004
    // series' 366, but the title names TYBW in full.
    let g = graph(
        &[
            tv(269, "BLEACH", "Bleach", 366, 2004),
            tv(
                116674,
                "BLEACH: Sennen Kessen-hen",
                "BLEACH: Thousand-Year Blood War",
                13,
                2022,
            ),
        ],
        &[(116674, 269)],
    );
    assert_rival(
        verdict(
            &g,
            269,
            "[ToonsHub] BLEACH Thousand-Year Blood War S01E43 1080p DSNP WEB-DL DUAL AAC2.0 H.264 (BLEACH: Sennen Kessen-hen, Dual-Audio, Multi-Subs)",
        ),
        116674,
        Tier::NamesMore,
    );
    // The series' own release is untouched.
    assert_eq!(verdict(&g, 269, "[G] Bleach - 43 [1080p]"), Verdict::Target);
}

#[test]
fn a_year_the_rival_fails_still_rules_it_out() {
    // AniList's titles: the 1989 series is `Ranma ½` in English, which
    // the title also writes.
    let g = graph(
        &[
            tv(210, "Ranma 1/2", "Ranma ½", 18, 1989),
            tv(178533, "Ranma 1/2 (2024)", "Ranma1/2 (2024)", 12, 2024),
        ],
        &[(178533, 210)],
    );
    let title = "[denisplay] Ranma ½ / Ranma 1/2 (2024) (Season 1) [1080p] [AV1] [Batch]";
    assert!(!verdict(&g, 178533, title).is_veto());
}

#[test]
fn a_sequel_named_exactly_takes_a_title_tagged_with_the_first_season() {
    // One letter apart, which `NameForm` drops, and the group tags every
    // entry `S01`: the tag fits the first series and fails Railgun T, so
    // only the whole name tells them apart.
    let g = graph(
        &[
            tv(
                6213,
                "Toaru Kagaku no Railgun",
                "A Certain Scientific Railgun",
                24,
                2009,
            ),
            tv(
                16049,
                "Toaru Kagaku no Railgun S",
                "A Certain Scientific Railgun S",
                24,
                2013,
            ),
            tv(
                104462,
                "Toaru Kagaku no Railgun T",
                "A Certain Scientific Railgun T",
                25,
                2020,
            ),
        ],
        &[(16049, 6213), (104462, 16049)],
    );
    // With the TVDB seasons known (the tag fails the sequels outright),
    // and without (their data can't say).
    let with_tvdb = FranchiseGraph {
        tvdb: [(6213, 1), (16049, 2), (104462, 3)]
            .into_iter()
            .map(|(id, season)| TvdbRow {
                id,
                tvdb_id: 114921,
                season,
                episode_offset: None,
            })
            .collect(),
        ..g.clone()
    };
    for g in [&g, &with_tvdb] {
        let railgun_t = "[AkihitoSubs] Toaru Kagaku no Railgun T (A Certain Scientific Railgun T) - S01E05 [Multi-Subs][1080p][HEVC][x265][10Bit][AAC][W]";
        assert_rival(verdict(g, 6213, railgun_t), 104462, Tier::NamesFully);
        assert_eq!(verdict(g, 104462, railgun_t), Verdict::Target);
        for (title, entry) in [
            ("[Group] Toaru Kagaku no Railgun T - S01E05 [1080p]", 104462),
            ("[Group] Toaru Kagaku no Railgun S - S01E05 [1080p]", 16049),
            (
                "A Certain Scientific Railgun T S01E05 1080p FUNI WEB-DL AAC2.0 H.264-KS",
                104462,
            ),
        ] {
            assert_rival(verdict(g, 6213, title), entry, Tier::NamesFully);
            assert_eq!(verdict(g, entry, title), Verdict::Target, "{title}");
        }

        // The first series' own tagged release stays its own.
        let railgun = "[Group] Toaru Kagaku no Railgun - S01E05 [1080p]";
        assert_eq!(verdict(g, 6213, railgun), Verdict::Target);
    }
    // And with the seasons known it is not the sequel's.
    assert_rival(
        verdict(
            &with_tvdb,
            104462,
            "[Group] Toaru Kagaku no Railgun - S01E05 [1080p]",
        ),
        6213,
        Tier::Structure,
    );
    // A season tag still moves a title whose name is the first
    // entry's to the season it names.
    let g = graph(
        &[
            tv(1, "Show Title", "", 12, 2020),
            tv(2, "Show Title 2nd Season", "", 12, 2021),
        ],
        &[(2, 1)],
    );
    assert_rival(
        verdict(&g, 1, "[G] Show Title S02E05 [1080p]"),
        2,
        Tier::Structure,
    );
}

/// AniList's three Railgun series.
fn railgun() -> FranchiseGraph {
    graph(
        &[
            tv(
                6213,
                "Toaru Kagaku no Railgun",
                "A Certain Scientific Railgun",
                24,
                2009,
            ),
            tv(
                16049,
                "Toaru Kagaku no Railgun S",
                "A Certain Scientific Railgun S",
                24,
                2013,
            ),
            tv(
                104462,
                "Toaru Kagaku no Railgun T",
                "A Certain Scientific Railgun T",
                25,
                2020,
            ),
        ],
        &[(16049, 6213), (104462, 16049)],
    )
}

#[test]
fn a_season_tag_on_a_pack_does_not_hide_the_sequels_name() {
    // The tag names no episode, so it stays in the name.
    let g = railgun();
    for (title, entry) in [
        ("[Group] Toaru Kagaku no Railgun T S01 [BD 1080p]", 104462),
        ("[Group] Toaru Kagaku no Railgun T S1 [BD 1080p]", 104462),
        (
            "[Group] Toaru Kagaku no Railgun T Season 1 [BD 1080p]",
            104462,
        ),
        (
            "[Group] Toaru Kagaku no Railgun T S01  - 01 ~ 25 [1080p]",
            104462,
        ),
        // The tag after episode numbers or a volume, and a volume alone.
        ("[Group] Toaru Kagaku no Railgun T Vol.8 [BD 1080p]", 104462),
        ("[Group]Toaru_Kagaku_no_Railgun_T_24_ S01 [1080p]", 104462),
        (
            "[Group] Toaru Kagaku no Railgun T Vol.8 S01 [BD 1080p]",
            104462,
        ),
        // The tag between two of the entry's names.
        (
            "[Group] A Certain Scientific Railgun S S01  - Toaru Kagaku no Railgun S [1080p]",
            16049,
        ),
    ] {
        assert_rival(verdict(&g, 6213, title), entry, Tier::NamesFully);
        assert_eq!(verdict(&g, entry, title), Verdict::Target, "{title}");
    }
    for title in [
        "[Group] Toaru Kagaku no Railgun S01 [BD 1080p]",
        "[Group] A Certain Scientific Railgun S01  - Toaru Kagaku no Railgun [1080p]",
        "[Group]_Toaru_Kagaku_no_Railgun_-_01~24_ S01 [1080p]",
    ] {
        assert_eq!(verdict(&g, 6213, title), Verdict::Target, "{title}");
        for sequel in [16049, 104462] {
            assert!(verdict(&g, sequel, title) != Verdict::Target, "{title}");
        }
    }
}

#[test]
fn a_season_tag_that_repeats_the_ordinal_is_no_part_of_the_name() {
    let g = graph(
        &[
            tv(1, "Show Title", "", 12, 2020),
            tv(2, "Show Title 2nd Season", "", 12, 2021),
            tv(3, "Show Title 2nd Season Part 2", "", 12, 2022),
        ],
        &[(2, 1), (3, 2)],
    );
    let title = "[G] Show Title 2nd Season S2 Part 2 [1080p]";
    assert!(verdict(&g, 2, title).is_veto());
    assert_eq!(verdict(&g, 3, title), Verdict::Target);
}

#[test]
fn a_first_season_tag_alone_rules_no_later_entry_out() {
    // As on AniList, with TVDB's seasons, so the tag fails the later
    // entries outright.
    let g = FranchiseGraph {
        tvdb: [(14719, 1), (20474, 2), (20799, 2)]
            .into_iter()
            .map(|(id, season)| TvdbRow {
                id,
                tvdb_id: 262954,
                season,
                episode_offset: None,
            })
            .collect(),
        ..graph(
            &[
                tv(
                    14719,
                    "JoJo no Kimyou na Bouken (TV)",
                    "JoJo's Bizarre Adventure",
                    26,
                    2012,
                ),
                tv(
                    20474,
                    "JoJo no Kimyou na Bouken: Stardust Crusaders",
                    "JoJo's Bizarre Adventure: Stardust Crusaders",
                    24,
                    2014,
                ),
                tv(
                    20799,
                    "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen",
                    "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
                    24,
                    2015,
                ),
            ],
            &[(20474, 14719), (20799, 20474)],
        )
    };
    // The words name the later entry.
    for (title, entry) in [
        (
            "[Group] JoJo no Kimyou na Bouken Stardust Crusaders S01 (BD 1080p)",
            20474,
        ),
        (
            "[Group] JoJo's Bizarre Adventure S01  - Stardust Crusaders [1080p]",
            20474,
        ),
    ] {
        assert_rival(verdict(&g, 14719, title), entry, Tier::NamesMore);
        assert_eq!(verdict(&g, entry, title), Verdict::Target, "{title}");
    }
    let egypt = "[Group] JoJo no Kimyou na Bouken Stardust Crusaders Egypt Hen S01 (BD 1080p)";
    assert_rival(verdict(&g, 20474, egypt), 20799, Tier::NamesMore);
    // Or the year does.
    let by_year = "[Group] JoJo's Bizarre Adventure S01 (2015) Stardust Crusaders [1080p]";
    assert_rival(verdict(&g, 20474, by_year), 20799, Tier::Structure);
}

#[test]
fn a_first_season_tag_still_says_which_entry_where_nothing_else_does() {
    // A run that ends past the season with something counted in, though a
    // longer namesake holds it whole.
    let g = graph(
        &[
            tv(1, "Show Title", "", 25, 2020),
            tv(2, "Show Title 2nd Season", "", 26, 2022),
        ],
        &[(2, 1)],
    );
    assert_eq!(
        verdict(&g, 1, "[G] Show Title S01 [01-26] [BD 1080p]"),
        Verdict::Target
    );
    // A film named as the series: the tag says the series.
    let g = graph(
        &[
            tv(1, "Versailles no Bara", "The Rose of Versailles", 40, 1979),
            Node {
                english: "The Rose of Versailles",
                ..movie(2, "Versailles no Bara (Movie)", 2025)
            },
        ],
        &[(2, 1)],
    );
    assert_eq!(
        verdict(&g, 1, "[G] The Rose of Versailles Season 1 [BD 1080p]"),
        Verdict::Target
    );
}

/// `rows` as `(entry, TVDB show, season, episodes before it)`.
fn placed(graph: FranchiseGraph, rows: &[(i64, i64, i32, i32)]) -> FranchiseGraph {
    FranchiseGraph {
        tvdb: rows
            .iter()
            .map(|&(id, tvdb_id, season, before)| TvdbRow {
                id,
                tvdb_id,
                season,
                episode_offset: Some(before),
            })
            .collect(),
        ..graph
    }
}

#[test]
fn a_first_season_tag_does_not_choose_between_a_series_and_its_remake() {
    let ova = Node {
        format: "OVA",
        ..tv(1, "Show Title", "", 6, 1992)
    };
    for (older, newer) in [
        (
            tv(1, "Show Title", "", 26, 2001),
            tv(2, "Show Title (2019)", "", 25, 2019),
        ),
        (
            tv(1, "Show Title", "", 26, 2001),
            tv(2, "Show Title: 1st Season", "", 25, 2019),
        ),
        (ova, tv(2, "Show Title (TV)", "", 26, 2015)),
    ] {
        let comes_in_volumes = older.format == "TV";
        let remake = graph(&[older, newer], &[]);
        // With TVDB's two shows, and with no TVDB data.
        for (is_placed, g) in [
            (
                true,
                placed(remake.clone(), &[(1, 100, 1, 0), (2, 200, 1, 0)]),
            ),
            (false, remake),
        ] {
            for title in [
                "[Group] Show Title S01 [BD 1080p]",
                "Show.Title.S01.1080p.BluRay.x265-GROUP",
                "[Group] Show Title Season 1 [BD 1080p]",
            ] {
                // An OVA with a TV series beside it has no season 1 but one
                // TVDB gives it.
                if comes_in_volumes || is_placed {
                    assert_ambiguous(verdict(&g, 1, title), 2);
                } else {
                    assert_rival(verdict(&g, 1, title), 2, Tier::Structure);
                }
                let remakes = verdict(&g, 2, title);
                assert!(!remakes.is_veto(), "{title}: {remakes:?}");
            }
            // Nor does a disc volume, asked of the one it names. The other
            // leaves it to a show, not to an OVA, which has no volumes.
            let disc = "[Group] Show Title Vol. 1 [BD 1080p]";
            assert_ambiguous(verdict(&g, 1, disc), 2);
            assert_eq!(verdict(&g, 2, disc).is_veto(), comes_in_volumes);
        }
    }
    // A name that keeps the year is the remake's.
    let g = graph(
        &[
            tv(1, "Show Title", "", 26, 2001),
            tv(2, "Show Title (2019)", "", 25, 2019),
        ],
        &[],
    );
    for title in [
        "[Group] Show Title 2019 S01 [BD 1080p]",
        "[Group] Show Title S01 (2019) [BD 1080p]",
    ] {
        assert!(verdict(&g, 1, title).is_veto(), "{title}");
        assert_eq!(verdict(&g, 2, title), Verdict::Target, "{title}");
    }
}

#[test]
fn a_first_season_tag_still_chooses_where_only_one_entry_has_it() {
    let nodes = [
        tv(1, "Show Title", "", 12, 2021),
        Node {
            format: "ONA",
            ..tv(2, "Show Title (2022)", "", 12, 2022)
        },
    ];
    let g = graph(&nodes, &[(2, 1)]);
    let title = "[Group] Show Title S01 [BD 1080p]";
    // A second cour of the season TVDB files both in, and a sequel with no
    // season 1.
    for rows in [
        &[(1, 100, 1, 0), (2, 100, 1, 12)][..],
        &[(1, 100, 1, 0)][..],
    ] {
        let g = placed(g.clone(), rows);
        assert_eq!(verdict(&g, 1, title), Verdict::Target);
        assert!(verdict(&g, 2, title).is_veto());
    }
}

#[test]
fn a_name_cut_short_does_not_rule_out_a_later_part() {
    let g = placed(
        graph(
            &[
                tv(1, "Show Title", "", 12, 2021),
                tv(2, "Show Title Part 2", "", 12, 2022),
            ],
            &[(2, 1)],
        ),
        &[(1, 100, 1, 0), (2, 100, 1, 12)],
    );
    let title = "[Group] Show Title - Season 01 Part 02 (WEB 1080p)";
    let part = verdict(&g, 2, title);
    assert!(!part.is_veto(), "{part:?}");
    // The tag alone is the season's, whose first cour has the plain name.
    let title = "[Group] Show Title S01 [BD 1080p]";
    assert_eq!(verdict(&g, 1, title), Verdict::Target);
}

#[test]
fn a_film_or_year_listed_beside_the_season_does_not_make_the_pack_the_films() {
    let g = graph(
        &[
            tv(1, "Show Title", "", 25, 2022),
            Node {
                english: "Show Title: The Movie",
                ..movie(2, "Show Title: Subtitle", 2023)
            },
        ],
        &[(2, 1)],
    );
    for title in [
        "[Group] Show Title (Complete) - Season 1, Specials & Movie [BD 1080p] {Batch}",
        "Show Title S01 1080p BluRay x264 [GROUP] (Includes the Movie)",
        "[Group] Show Title (S01+02+Movie) [BD 1080p] - Show Title + Subtitle (2023)",
        "Show Title [Season 01] BROADCAST (June 2023)",
    ] {
        assert_eq!(verdict(&g, 1, title), Verdict::Target, "{title}");
    }
    // Listed by its subtitle, it is named as well as the series.
    let listed = "[Group] Show Title S1+Specials+Subtitle Movie [BD 1080p]";
    assert!(!verdict(&g, 1, listed).is_veto());
    // The film's own name with the tag an indexer added.
    let film = "[Group] Show Title Movie S01 [BD 1080p]";
    assert!(verdict(&g, 1, film).is_veto());
}

#[test]
fn extras_listed_beside_the_season_leave_the_pack_the_series() {
    let extra = |id, romaji, format| Node {
        format,
        ..tv(id, romaji, "", 2, 2015)
    };
    let g = graph(
        &[
            tv(1, "Show Title", "", 12, 2015),
            extra(2, "Show Title (OVA)", "OVA"),
            extra(3, "Show Title Movie", "MOVIE"),
            extra(4, "Show Title × SP", "SPECIAL"),
        ],
        &[(2, 1), (3, 1), (4, 1)],
    );
    for (title, extra) in [
        ("[Group] Show Title S01 + OVA [BD 1080p]", 2),
        ("[Group] Show Title S01+OVA [BD 1080p]", 2),
        ("[Group] Show Title Season 1 + OVAs 1-2 [BD 1080p]", 2),
        ("[Group] Show Title + OVA S01 [BD 1080p]", 2),
        ("[Group] Show Title - S01+OVA [BD 1080p]", 2),
        ("[Group] Show Title S01 + Movie [BD 1080p]", 3),
        ("[Group] Show Title + Movie S01 [BD 1080p]", 3),
        ("[Group] Show Title - S01+Movie [BD 1080p]", 3),
        ("[Group] Show Title S01+SP [BD 1080p]", 4),
        ("[Group] Show Title + SP S01 [BD 1080p]", 4),
    ] {
        assert_eq!(verdict(&g, 1, title), Verdict::Target, "{title}");
        // A film has no seasons, so the name alone says it.
        let tier = match extra {
            3 => Tier::NamesFully,
            _ => Tier::Structure,
        };
        assert_rival(verdict(&g, extra, title), 1, tier);
    }
    // An entry AniList titles by the plural.
    let ovas = graph(
        &[
            tv(1, "Show Title", "", 12, 2015),
            extra(2, "Show Title OVAs", "OVA"),
        ],
        &[(2, 1)],
    );
    for title in [
        "[Group] Show Title S01+OVAs [BD 1080p]",
        "[Group] Show Title S01 + OVAs (2015) [BD 1080p]",
    ] {
        assert_eq!(verdict(&ovas, 1, title), Verdict::Target, "{title}");
        assert_rival(verdict(&ovas, 2, title), 1, Tier::Structure);
    }
    let own = "[Group] Show Title OVAs S01 [BD 1080p]";
    assert!(verdict(&ovas, 1, own).is_veto());
    assert_eq!(verdict(&ovas, 2, own), Verdict::Target);
    // Without a plus the title may be the OVA's own. The OVA alone does not
    // say so.
    for title in [
        "[Group] Show Title S01 OVA [BD 1080p]",
        "[Group] Show Title S01 & OVA [BD 1080p]",
        "[Group] Show Title & OVA S01 [BD 1080p]",
        "[Group] Show Title, OVA S01 [BD 1080p]",
    ] {
        assert!(!verdict(&g, 1, title).is_veto(), "{title}");
        assert_ne!(verdict(&g, 2, title), Verdict::Target, "{title}");
    }
    // And these are.
    for own in [
        "[Group] Show Title OVA S01 [BD 1080p]",
        "[Group] Show Title OVA + Specials S01 [BD 1080p]",
    ] {
        assert_eq!(verdict(&g, 2, own), Verdict::Target, "{own}");
    }
}

#[test]
fn extras_beside_an_added_tag_keep_the_sequels_season() {
    let g = graph(
        &[
            tv(1, "Show Title", "", 12, 2013),
            tv(2, "Show Title II", "", 10, 2014),
        ],
        &[(2, 1)],
    );
    let numbered = graph(
        &[
            tv(1, "Show Title", "", 13, 2014),
            tv(2, "Show Title 2", "", 13, 2014),
        ],
        &[(2, 1)],
    );
    for (g, title) in [
        (&g, "[Group] Show Title II S01 [BD 1080p]"),
        (&g, "[Group] Show Title II S01 + OVA [BD 1080p]"),
        (&g, "[Group] Show Title II + OVA S01 [BD 1080p]"),
        (&numbered, "[Group] Show Title 2 S01+OVA [BD 1080p]"),
        (&numbered, "[Group] Show Title 2 + OVA S01 [BD 1080p]"),
        (
            &numbered,
            "[Group] Show Title 2 + 2 Specials S01 [BD 1080p]",
        ),
    ] {
        assert!(verdict(g, 1, title).is_veto(), "{title}");
        assert_eq!(verdict(g, 2, title), Verdict::Target, "{title}");
    }
}

#[test]
fn a_discs_year_does_not_take_a_first_season_from_its_series() {
    let g = graph(
        &[
            tv(1, "Show Title", "", 13, 2010),
            Node {
                format: "OVA",
                ..tv(2, "Show Title OVA", "", 10, 2020)
            },
        ],
        &[(2, 1)],
    );
    for title in [
        "[Group] Show Title Season 1 BD + Ovas 2020 ver.",
        "[Group] Show Title S01 [BD 2020 1080p]",
    ] {
        assert_eq!(verdict(&g, 1, title), Verdict::Target, "{title}");
    }
}

#[test]
fn a_name_two_entries_share_is_not_one_of_theirs_run_on() {
    let g = graph(
        &[
            tv(1, "Show Title", "Show Title (2017)", 12, 2017),
            tv(2, "Show Title: Subtitle", "Show Title (2017)", 13, 2017),
        ],
        &[(2, 1)],
    );
    for title in [
        "[Group] Show Title 2017 [BD 1080p]",
        "[Group] Show Title 2017 S01 [BD 1080p]",
        "[Group] Show Title 2017 Vol. 3 [BD 1080p]",
    ] {
        let verdict = verdict(&g, 1, title);
        assert!(!verdict.is_veto(), "{title}: {verdict:?}");
    }
}

#[test]
fn a_film_does_not_take_its_namesakes_first_season() {
    // A film titled as the series is but for the year: a pack tagged `S01`
    // is the series', and `tied_entry` says so to the film.
    let g = graph(
        &[
            movie(1, "Show Title", 2013),
            tv(2, "Show Title (2017)", "", 25, 2017),
        ],
        &[],
    );
    let film = g.build(1, &[]).unwrap();
    let parsed = release_title::parse("[Group] Show Title S01 [BD 1080p]");
    assert_eq!(tied_entry(&film, &parsed).map(|tie| tie.entry), Some(2));
}

#[test]
fn a_name_that_runs_on_decides_only_by_more_than_a_format_word() {
    // `Show + OVA` is the series with its OVA, not the entry titled
    // `Show OVA`, though the two clean to one name.
    let g = FranchiseGraph {
        nodes: vec![
            GraphNode {
                id: 1,
                title_romaji: "Uchi no Maid ga Uzasugiru!".to_string(),
                format: "TV".to_string(),
                episodes: Some(12),
                season_year: Some(2018),
                ..GraphNode::default()
            },
            GraphNode {
                id: 2,
                title_romaji: "Uchi no Maid ga Uzasugiru! OVA".to_string(),
                format: "OVA".to_string(),
                episodes: Some(1),
                season_year: Some(2019),
                ..GraphNode::default()
            },
        ],
        edges: vec![GraphEdge {
            from: 1,
            to: 2,
            relation: "SIDE_STORY".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    assert!(!verdict(&g, 1, "BD Uchi no Maid ga Uzasugiru! + OVA").is_veto());

    // Nor does a shorter title of the series, which the rest of its own
    // name stands after.
    let blade = |id, title: &str, short: &str, format: &str, episodes| GraphNode {
        id,
        title_romaji: title.to_string(),
        synonyms: vec![short.to_string()],
        format: format.to_string(),
        episodes: Some(episodes),
        season_year: Some(2009),
        ..GraphNode::default()
    };
    let g = FranchiseGraph {
        nodes: vec![
            blade(
                4719,
                "Queen's Blade: Rurou no Senshi",
                "Queen's Blade",
                "TV",
                12,
            ),
            blade(
                6704,
                "Queen's Blade: Rurou no Senshi Specials",
                "Queen's Blade Specials",
                "SPECIAL",
                6,
            ),
        ],
        edges: vec![GraphEdge {
            from: 4719,
            to: 6704,
            relation: "SIDE_STORY".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let pack = "[Group] Queen's Blade: Rurou no Senshi + Specials [BD 1080p]";
    assert!(!verdict(&g, 4719, pack).is_veto());

    // A generic word (`Ni`, `X`) is all that tells some sequels apart.
    let g = graph(
        &[
            tv(6347, "Baka to Test to Shoukanjuu", "", 13, 2010),
            tv(8516, "Baka to Test to Shoukanjuu Ni!", "", 13, 2011),
        ],
        &[(8516, 6347)],
    );
    let sequel = "[Group] Baka to Test to Shoukanjuu Ni! S01 [BD 1080p]";
    assert_rival(verdict(&g, 6347, sequel), 8516, Tier::NamesFully);

    // A later season's tag is the title's own word on its season: the
    // first season's English name with `S02` is the second season's.
    let g = FranchiseGraph {
        tvdb: [(18897, 1), (20876, 2)]
            .into_iter()
            .map(|(id, season)| TvdbRow {
                id,
                tvdb_id: 275670,
                season,
                episode_offset: None,
            })
            .collect(),
        ..graph(
            &[
                tv(18897, "Nisekoi", "Nisekoi: False Love", 20, 2014),
                tv(20876, "Nisekoi:", "", 12, 2015),
            ],
            &[(20876, 18897)],
        )
    };
    assert!(
        !verdict(
            &g,
            20876,
            "[Group] Nisekoi - False Love - S02 [Bluray-1080p][Opus 2.0][AV1]"
        )
        .is_veto()
    );
}

#[test]
fn a_title_that_is_the_sequels_name_exactly_is_not_the_first_seasons_by_its_marker() {
    // A disc set titled in brackets: the Roman numeral is no season
    // there (`release_title` reads one at top level only), but the name
    // is the second season's word for word, so the marker tier must not
    // hand it to the first.
    let g = graph(
        &[
            tv(21507, "Mob Psycho 100", "Mob Psycho 100", 12, 2016),
            tv(101338, "Mob Psycho 100 II", "Mob Psycho 100 II", 13, 2019),
            tv(140439, "Mob Psycho 100 III", "Mob Psycho 100 III", 12, 2022),
        ],
        &[(101338, 21507), (140439, 101338)],
    );
    let title = "[Group][Mob Psycho 100 II][モブサイコ100 II][1080p][Vol.1-Vol.6 Fin][BDMV]";
    assert!(
        !verdict(&g, 101338, title).is_veto(),
        "{:?}",
        verdict(&g, 101338, title)
    );
    assert!(verdict(&g, 21507, title).is_veto());
    assert!(verdict(&g, 140439, title).is_veto());
    // The first season's own name is still not the second season's.
    let first = "[Group][Mob Psycho 100][モブサイコ100][1080p][Vol.1-Vol.6 Fin][BDMV]";
    assert_rival(verdict(&g, 101338, first), 21507, Tier::Marker);
}

#[test]
fn a_name_that_runs_on_into_a_side_shows_words_names_the_side_show() {
    // A disc pack of the season's chibi shorts writes the season's full
    // name, then the shorts' own words: taken as the season's episodes
    // 1-8, eight two-minute shorts replaced them on disk.
    let node = |id, romaji: &str, english: &str, synonym: &str, format: &str, episodes| GraphNode {
        id,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        synonyms: vec![synonym.to_string()],
        format: format.to_string(),
        episodes: Some(episodes),
        season_year: Some(2026),
        ..GraphNode::default()
    };
    let edge = |from, to, relation: &str| GraphEdge {
        from,
        to,
        relation: relation.to_string(),
    };
    let g = FranchiseGraph {
        nodes: vec![
            node(
                163134,
                "Re:Zero kara Hajimeru Isekai Seikatsu 3rd Season",
                "Re:ZERO -Starting Life in Another World- Season 3",
                "",
                "TV",
                16,
            ),
            node(
                189046,
                "Re:Zero kara Hajimeru Isekai Seikatsu 4th Season",
                "Re:ZERO -Starting Life in Another World- Season 4",
                "",
                "TV",
                19,
            ),
            node(
                210687,
                "Re:Zero kara Hajimeru Kyuukei Jikan (Break Time) 4th Season",
                "",
                "Re:ZERO ~Starting Break Time From Zero~ Season 4",
                "ONA",
                19,
            ),
        ],
        edges: vec![
            edge(189046, 163134, "PREQUEL"),
            edge(189046, 210687, "SIDE_STORY"),
            edge(210687, 189046, "PARENT"),
        ],
        ..FranchiseGraph::default()
    };
    for title in [
        "[Group] Re⁚Zero kara Hajimeru Isekai Seikatsu S4 - Break Time Vol. 1 & Vol. 2 - Episode 1-8 [BD 1920x1080 x264 FLAC]",
        "[Group] Re⁚Zero kara Hajimeru Isekai Seikatsu S4 - Break Time 01 [BD 1920x1080 x264 FLAC].mkv",
        "[Group] Re Zero kara Hajimeru Isekai Seikatsu 4th Season - Break Time - 03 [1080p]",
    ] {
        assert_rival(verdict(&g, 189046, title), 210687, Tier::NamesFully);
        // The season's words in it keep it from the shorts as well.
        assert_rival(verdict(&g, 210687, title), 189046, Tier::NamesFully);
    }
    // The season's own releases, and one word the shorts' names hold.
    for title in [
        "[Group] Re Zero kara Hajimeru Isekai Seikatsu 4th Season - 05 (1080p)",
        "[Group] Re Zero kara Hajimeru Isekai Seikatsu S4 - 01-08 [BD 1080p]",
        "[Group] Re Zero kara Hajimeru Isekai Seikatsu 4th Season - Time - 05 (1080p)",
    ] {
        assert_eq!(verdict(&g, 189046, title), Verdict::Target, "{title}");
    }
}

#[test]
fn a_special_named_without_its_last_subtitle_is_not_the_series_episode() {
    // nyaa.si 726102 and 749022: the special's name up to its subtitle.
    let node = |id, romaji: &str, english: &str, format: &str, episodes, year| GraphNode {
        id,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        format: format.to_string(),
        episodes,
        season_year: Some(year),
        ..GraphNode::default()
    };
    let edge = |to, relation: &str| GraphEdge {
        from: 21,
        to,
        relation: relation.to_string(),
    };
    let g = FranchiseGraph {
        nodes: vec![
            node(21, "ONE PIECE", "ONE PIECE", "TV", None, 1999),
            node(
                21230,
                "ONE PIECE: Episode of Sabo - 3-Kyoudai no Kizuna Kiseki no Saikai to Uketsugareru Ishi",
                "One Piece - Episode of Sabo: Bond of Three Brothers - A Miraculous Reunion and an Inherited Will",
                "SPECIAL",
                Some(1),
                2015,
            ),
            node(
                141902,
                "ONE PIECE FILM: RED",
                "One Piece Film: Red",
                "MOVIE",
                Some(1),
                2022,
            ),
            node(171630, "THE ONE PIECE", "THE ONE PIECE", "", Some(7), 2027),
        ],
        edges: vec![
            edge(21230, "SUMMARY"),
            edge(141902, "SIDE_STORY"),
            edge(171630, "ALTERNATIVE"),
        ],
        ..FranchiseGraph::default()
    };
    for title in [
        "[HorribleSubs] One Piece - Episode of Sabo - 01 [1080p].mkv",
        "[HorribleSubs] One Piece - Episode of Sabo - 01 [480p].mkv",
        "[Animok] One Piece - Episode of Sabo - 01 [720p] [by mlouka].mp4",
    ] {
        assert_rival(verdict(&g, 21, title), 21230, Tier::NamesFully);
        assert!(!verdict(&g, 21230, title).is_veto(), "{title}");
    }
    // The series' weeklies stay its own, a film's kind word (`FILM`) names
    // no film, and an episode's title that shares a word names no special.
    for title in [
        "[HorribleSubs] One Piece - 01 [1080p].mkv",
        "One Piece - 1178 [1080p][HEVC x265 10bit][Multi-Subs] (Weekly)",
        "One Piece S01E1173 1080p NF WEB-DL AAC2.0 H.264-VARYG (Multi-Subs)",
        "[Group] One Piece - Episode 01 [1080p].mkv",
        "[Group] One Piece - 737 - Birth of the Legend, Sabo [1080p].mkv",
    ] {
        assert!(!verdict(&g, 21, title).is_veto(), "{title}");
    }
}

#[test]
fn seasons_named_by_their_marks_alone_are_told_apart_by_them() {
    // `K-On` keeps no word `NameForm` counts, so only the marks say which
    // season a release is.
    let kon = graph(
        &[
            tv(5680, "K-ON!", "K-ON!", 13, 2009),
            tv(7791, "K-ON!!", "K-ON! Season 2", 26, 2010),
        ],
        &[(7791, 5680)],
    );
    let second = "[SHiN-gx] K-ON!! - 05 [1280x720 h.264 AAC][320A961D].mkv";
    assert_rival(verdict(&kon, 5680, second), 7791, Tier::NamesFully);
    assert!(!verdict(&kon, 7791, second).is_veto());
    // Fewer marks than the target's prove nothing (groups drop them),
    // but the two are a tie.
    assert_ambiguous(verdict(&kon, 7791, "[Group] K-On! - 05 [720p].mkv"), 5680);
    // A season tag hides neither the marks nor their absence.
    let tagged = "[Group] K-On!! S01 [BD 1080p]";
    assert_rival(verdict(&kon, 5680, tagged), 7791, Tier::NamesFully);
    assert!(!verdict(&kon, 7791, tagged).is_veto());
    assert!(!verdict(&kon, 5680, "[Group] K-On! S01 [BD 1080p]").is_veto());
    // No marks at all: either season's, as before.
    assert!(!verdict(&kon, 5680, "[Group] K-On - 05 [720p].mkv").is_veto());
    assert!(!verdict(&kon, 7791, "[Group] K-On - 05 [720p].mkv").is_veto());

    let maou = graph(
        &[
            tv(
                15809,
                "Hataraku Maou-sama!",
                "The Devil is a Part-Timer!",
                13,
                2013,
            ),
            tv(
                130592,
                "Hataraku Maou-sama!!",
                "The Devil is a Part-Timer! Season 2",
                12,
                2022,
            ),
        ],
        &[(130592, 15809)],
    );
    let second = "[Erai-raws] Hataraku Maou-sama!! - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][RUS]";
    assert_rival(verdict(&maou, 15809, second), 130592, Tier::NamesFully);
    assert!(!verdict(&maou, 130592, second).is_veto());
    assert_ambiguous(
        verdict(&maou, 130592, "[Group] Hataraku Maou-sama! - 05 [720p]"),
        15809,
    );
    // A season tag beside the dropped mark still makes it the target's.
    assert_eq!(
        verdict(
            &maou,
            130592,
            "[EMBER] Hataraku Maou-sama! S02E05 [1080p] [HEVC WEBRip] (Hataraku Maou-sama!! | The Devil Is a Part-Timer! Season 2)"
        ),
        Verdict::Target
    );

    let working = graph(
        &[
            tv(6956, "WORKING!!", "Wagnaria!!", 13, 2010),
            tv(10521, "WORKING'!!", "Wagnaria!!2", 13, 2011),
            tv(20819, "WORKING!!!", "Wagnaria!!3", 13, 2015),
        ],
        &[(10521, 6956), (20819, 10521)],
    );
    let third = "[Group] Working!!! - 05 [1080p].mkv";
    assert_rival(verdict(&working, 6956, third), 20819, Tier::NamesFully);
    // `!!!` is no `'!!` with a mark dropped.
    assert_rival(verdict(&working, 10521, third), 20819, Tier::NamesFully);
    let first = "[Group] Working!! - 05 [1080p].mkv";
    assert_ambiguous(verdict(&working, 20819, first), 6956);
    assert!(!verdict(&working, 6956, first).is_veto());
}

/// A tie the marks alone make: only the automatic paths ask, and only when
/// nothing else in the title says which season it is.
#[test]
fn another_seasons_exact_name_is_that_seasons_unless_the_title_says_more() {
    let exactly = |g: &FranchiseGraph, target: i64, title: &str| {
        let franchise = g.build(target, &[]).expect("target is a node");
        named_by_marks_alone(&franchise, &release_title::parse(title))
    };
    let kon = graph(
        &[
            tv(5680, "K-ON!", "K-ON!", 13, 2009),
            tv(7791, "K-ON!!", "K-ON! Season 2", 26, 2010),
        ],
        &[(7791, 5680)],
    );
    let maou = graph(
        &[
            tv(
                15809,
                "Hataraku Maou-sama!",
                "The Devil is a Part-Timer!",
                13,
                2013,
            ),
            tv(
                130592,
                "Hataraku Maou-sama!!",
                "The Devil is a Part-Timer! Season 2",
                12,
                2022,
            ),
        ],
        &[(130592, 15809)],
    );
    let new_game = graph(
        &[
            tv(21455, "NEW GAME!", "NEW GAME!", 12, 2016),
            tv(98292, "NEW GAME!!", "NEW GAME!!", 12, 2017),
        ],
        &[(98292, 21455)],
    );
    for (g, first, second, name, titles) in [
        (
            &kon,
            5680,
            7791,
            "K-ON!",
            &[
                "[Group] K-ON! - 05 [720p].mkv",
                "[Group] K-ON! [BD 1080p]",
                "[Group] K-ON! (2009) [BD 1080p]",
                "[Group] K-ON! S01 [BD 1080p]",
            ][..],
        ),
        (
            &maou,
            15809,
            130592,
            "Hataraku Maou-sama!",
            &[
                "[Group] Hataraku Maou-sama! - 05 [720p]",
                "[Group] Hataraku Maou-sama! [BD 1080p]",
            ],
        ),
        (
            &new_game,
            21455,
            98292,
            "NEW GAME!",
            &[
                "[Group] New Game! - 05 [1080p]",
                "[Group] New Game! [BD 1080p]",
            ],
        ),
    ] {
        for title in titles {
            assert_eq!(exactly(g, second, title).as_deref(), Some(name), "{title}");
            assert_eq!(exactly(g, first, title), None, "{title}");
        }
    }
    for (g, second, title) in [
        // A later season, by its number or its word.
        (&kon, 7791, "[Group] K-ON! S2 - 05 [720p].mkv"),
        (&kon, 7791, "[Group] K-ON! 2nd Season [BD 1080p]"),
        (&kon, 7791, "[Group] K-ON! Second Season [BD 1080p]"),
        (&maou, 130592, "[Group] Hataraku Maou-sama! S02E05 [1080p]"),
        (&new_game, 98292, "[Group] New Game! Season 2 [BD 1080p]"),
        // The target's year.
        (&kon, 7791, "[Group] K-ON! (2010) [BD 1080p]"),
        (&new_game, 98292, "[Group] New Game! (2017) - 05 [1080p]"),
        // A number past the first season's end.
        (&kon, 7791, "[Group] K-ON! - 20 [720p].mkv"),
        (&maou, 130592, "[Group] Hataraku Maou-sama! - 20 [1080p]"),
        // The target's own name beside it.
        (&kon, 7791, "[Group] K-ON! | K-ON!! - 05 [720p].mkv"),
        // No mark at all, and the target's own marks.
        (&kon, 7791, "[Group] K-ON - 05 [720p].mkv"),
        (&new_game, 98292, "[Group] New Game - 05 [1080p]"),
        (&kon, 7791, "[Group] K-ON!! - 05 [720p].mkv"),
    ] {
        assert_eq!(exactly(g, second, title), None, "{title}");
    }
}

#[test]
fn a_note_that_finishes_an_entrys_name_names_that_entry() {
    // The words that tell the two cours apart are in the note only.
    let g = graph(
        &[
            tv(
                20474,
                "JoJo no Kimyou na Bouken: Stardust Crusaders",
                "JoJo's Bizarre Adventure: Stardust Crusaders",
                24,
                2014,
            ),
            tv(
                20799,
                "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen",
                "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
                24,
                2015,
            ),
        ],
        &[(20799, 20474)],
    );
    let noted =
        "[Group] JoJo's Bizarre Adventure Stardust Crusaders (Battle In Egypt) Episode 01 [1080p]";
    assert_rival(verdict(&g, 20474, noted), 20799, Tier::NamesFully);
    assert_eq!(verdict(&g, 20799, noted), Verdict::Target);
    // A pack is read the same way.
    let pack =
        "[Group] JoJo's Bizarre Adventure Stardust Crusaders (Battle In Egypt) (01-24) [BD 1080p]";
    assert_rival(verdict(&g, 20474, pack), 20799, Tier::NamesFully);

    // So are the words the name goes on with past a bracketed note.
    let carried_on = "[Group] JoJo's Bizarre Adventure Stardust Crusaders (JoJo no Kimyou na Bouken) - Battle in Egypt (Eps 1-24 + Specials)";
    assert_rival(verdict(&g, 20474, carried_on), 20799, Tier::NamesFully);
    assert_eq!(verdict(&g, 20799, carried_on), Verdict::Target);

    // A note that finishes only half the name finishes nothing, and
    // neither does one whose words are the target's own.
    for title in [
        "[Group] JoJo's Bizarre Adventure Stardust Crusaders (Egypt) - 05 [1080p]",
        "[Group] JoJo's Bizarre Adventure Stardust Crusaders (JoJo no Kimyou na Bouken) - 05 [1080p]",
        "[Group] JoJo's Bizarre Adventure Stardust Crusaders - 05 [1080p]",
        "[Group] JoJo's Bizarre Adventure Stardust Crusaders (JoJo no Kimyou na Bouken) - Full Series (Eps 1-24)",
        "[Group] JoJo's Bizarre Adventure Stardust Crusaders (JoJo no Kimyou na Bouken) - 05 - Battle in Egypt [1080p]",
    ] {
        assert_eq!(verdict(&g, 20474, title), Verdict::Target, "{title}");
    }

    // A note that writes a whole name again is an alternate title, not
    // the name carried on: it vetoes nothing.
    let keroro = graph(
        &[
            tv(516, "Keroro Gunsou", "Sgt. Frog", 358, 2004),
            tv(20543, "Keroro", "", 23, 2014),
        ],
        &[(20543, 516)],
    );
    let alternate = "[Group] KERORO - S01E01 (Keroro Gunsou) [WEB 1080p]";
    assert!(!verdict(&keroro, 20543, alternate).is_veto());

    // A note listing the target's part beside the rival's is a pack of
    // both, not the rival's name carried on.
    let mut arise = graph(
        &[
            Node {
                id: 20776,
                romaji: "Koukaku Kidoutai ARISE Specials",
                english: "Ghost in the Shell: Arise Specials",
                format: "SPECIAL",
                episodes: 4,
                year: 2013,
            },
            Node {
                id: 18989,
                romaji: "Koukaku Kidoutai ARISE: ANOTHER MISSION",
                english: "Ghost in the Shell: Arise - Another Mission",
                format: "SPECIAL",
                episodes: 1,
                year: 2013,
            },
        ],
        &[],
    );
    arise.nodes[0].synonyms = vec!["Logicoma Beat".to_string()];
    let both =
        "[Group] Ghost in the Shell Arise Specials (Logicoma Beat & Another Mission) (BD 1080p)";
    assert!(!verdict(&arise, 20776, both).is_veto());

    // An alternate title in a note is every entry's: the second season
    // keeps its release though the note is the first season's name.
    let aot = graph(
        &[
            tv(16498, "Shingeki no Kyojin", "Attack on Titan", 25, 2013),
            tv(
                20958,
                "Shingeki no Kyojin Season 2",
                "Attack on Titan Season 2",
                12,
                2017,
            ),
        ],
        &[(20958, 16498)],
    );
    let alternate = "[Group] Shingeki no Kyojin S2 (Attack on Titan) - 05 [1080p]";
    assert!(!verdict(&aot, 20958, alternate).is_veto());
}

/// AniList's 1997 Pocket Monsters and its sequel. The 2019 series is
/// further along the chain than a fresh library's caches reach, and the
/// 2023 one hangs off it by no edge the walk takes: neither is here.
fn pocket_monsters() -> FranchiseGraph {
    let mut g = graph(
        &[
            tv(527, "Pocket Monsters", "Pokémon", 276, 1997),
            tv(
                1564,
                "Pocket Monsters Advanced Generation",
                "Pokémon the Series: Ruby and Sapphire",
                192,
                2002,
            ),
        ],
        &[(1564, 527)],
    );
    g.nodes[0].end_year = Some(2002);
    g.nodes[1].end_year = Some(2006);
    g
}

#[track_caller]
fn assert_other_show(v: Verdict, name: &str) {
    match v {
        Verdict::Rival(r) => assert_eq!(
            (r.entry, r.title.as_str(), r.tier),
            (None, name, Tier::Structure),
            "{}",
            r.reason
        ),
        other => panic!("expected {name}, got {other:?}"),
    }
}

#[test]
fn a_year_the_target_had_ended_by_is_another_show_with_no_rival_in_reach() {
    let g = pocket_monsters();
    for title in [
        "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
        "[Some-Stuffs] Pocket Monsters (2023) 162 (1080p HEVC 10-bit) [9F1F267C]",
        "[Some-Stuffs] Pocket Monsters (2023) 157 (1080p) v2 [CE2064AE]",
        "[NanakoRaws] Pocket Monsters (2023) - 056 (1080p).mkv (include JPsub)",
        "[Some-Stuffs] Pocket Monsters (2023) 001-136 (1080p) [Batch]",
        "[Some-Stuffs] Pocket Monsters (2023) 137-150 (1080p) [Mini-Batch]",
    ] {
        assert_other_show(verdict(&g, 527, title), "Pocket Monsters (2023)");
    }
    assert_other_show(
        verdict(
            &g,
            527,
            "[Some-Stuffs] Pocket Monsters (2019) (1080p) 001-070 [Mini-Batch] (PM19 | PM2019 | Pokemon 2019 | Pokémon Journeys The Series)",
        ),
        "Pocket Monsters (2019)",
    );
    // The series' own releases, with its own year or none.
    for title in [
        "Pocket Monsters - 161 - Miltank!! Revenge Battle.mkv",
        "[SOSSubs] Pocket Monsters (Pokemon) - Full Original Series",
        "[Group] Pocket Monsters (1997) - 161 [480p]",
        "[Group] Pocket Monsters (1997-2002) 001-276 [480p]",
        // A disc's year, in its metadata.
        "[Group] Pocket Monsters - 161 [BD 2019]",
    ] {
        assert_eq!(verdict(&g, 527, title), Verdict::Target, "{title}");
    }
}

/// AniList's 2023 Pocket Monsters, on the air, and the one entry it
/// links to: no older series of the name is in reach.
fn horizons() -> FranchiseGraph {
    let mut g = graph(
        &[
            tv(
                158871,
                "Pocket Monsters (2023)",
                "Pokémon Horizons: The Series",
                0,
                2023,
            ),
            Node {
                id: 162147,
                romaji: "Pokémon Concierge",
                english: "Pokémon Concierge",
                format: "ONA",
                episodes: 8,
                year: 2023,
            },
        ],
        &[],
    );
    g.nodes[0].episodes = None;
    g.nodes[0].synonyms = vec![
        "Pocket Monsters: Liko to Roy no Tabidachi".to_string(),
        "Pokémon (2023)".to_string(),
    ];
    g.edges = vec![GraphEdge {
        from: 162147,
        to: 158871,
        relation: "PARENT".to_string(),
    }];
    g
}

/// AniList's 2019 series, on the chain of the 1997 one through its sequel.
fn journeys() -> FranchiseGraph {
    let mut g = pocket_monsters();
    let mut later = graph(
        &[tv(
            112153,
            "Pocket Monsters (2019)",
            "Pokémon Journeys: The Series",
            136,
            2019,
        )],
        &[(112153, 1564)],
    );
    later.nodes[0].end_year = Some(2022);
    g.nodes.append(&mut later.nodes);
    g.edges.append(&mut later.edges);
    g
}

#[test]
fn a_series_titled_with_a_year_is_not_the_one_of_another_year() {
    for title in [
        "[Pokefans] Pocket Monsters (2019) 01-40",
        "[Pokefans] Pocket Monsters (2019) 121-136",
        "[Some-Stuffs] Pocket Monsters (2019) (1080p) 001-070 [Mini-Batch] (PM19 | PM2019 | Pokemon 2019 | Pokémon Journeys The Series)",
        "[shincaps] Pocket Monsters (2019) - 033-034",
    ] {
        assert_other_show(
            verdict(&horizons(), 158871, title),
            "Pocket Monsters (2019)",
        );
        assert_eq!(verdict(&journeys(), 112153, title), Verdict::Target);
    }
    // A year past the 2019 series' last, which is no year to spare here.
    for title in [
        "[Some-Stuffs] Pocket Monsters (2023) 005 (1080p)",
        "[Some-Stuffs] Pocket Monsters (2023) 001-136 (1080p) [Batch]",
    ] {
        assert_other_show(
            verdict(&journeys(), 112153, title),
            "Pocket Monsters (2023)",
        );
        assert!(!verdict(&horizons(), 158871, title).is_veto(), "{title}");
    }
    let Verdict::Rival(r) = verdict(
        &horizons(),
        158871,
        "[Pokefans] Pocket Monsters (2019) 01-40",
    ) else {
        unreachable!()
    };
    assert_eq!(
        r.reason,
        "the title says 2019, and Pocket Monsters (2023) is of 2023"
    );
}

#[test]
fn a_year_that_can_be_the_titled_series_own_rules_nothing_out() {
    // During the run, and a premiere the winter before.
    for title in [
        "[Group] Pocket Monsters (2021) - 90 (1080p)",
        "[Group] Pocket Monsters (2018) - 05 (1080p)",
        "[Group] Pocket Monsters (2019-2022) 001-136 [Batch]",
    ] {
        let verdict = verdict(&journeys(), 112153, title);
        assert!(!verdict.is_veto(), "{title}: {verdict:?}");
    }
    // A pack of everything of the name.
    let all = "[Group] Pocket Monsters (1997-2023) [Complete]";
    assert!(!verdict(&horizons(), 158871, all).is_veto());
    // The first season's year on a later one of its chain, which the tiers
    // compare as before.
    let title = "[Group] Pocket Monsters (1997) - 1200 (1080p)";
    let mut g = journeys();
    g.offsets = vec![OffsetRow {
        id: 112153,
        episodes: 1100,
    }];
    let judged = verdict(&g, 112153, title);
    assert!(!judged.is_veto(), "{judged:?}");
    // A year the user gave the series.
    let title = "[Pokefans] Pocket Monsters (2019) 01-40";
    let named = horizons()
        .build(158871, &["Pocket Monsters (2019)".to_string()])
        .unwrap();
    assert!(!identify(&named, title).is_veto());
}

#[test]
fn a_pack_over_before_the_series_began_holds_nothing_of_it() {
    let g = graph(&[tv(1, "Blue Summer", "", 12, 2018)], &[]);
    let Verdict::Rival(rival) = verdict(&g, 1, "[Group] Blue Summer [2004-2005] Complete [DVD]")
    else {
        panic!("a pack of 2004 and 2005 is not the series of 2018");
    };
    assert_eq!(
        (rival.entry, rival.title.as_str(), rival.reason.as_str()),
        (
            None,
            "Blue Summer (2004)",
            "the title says 2004 to 2005, before Blue Summer began"
        )
    );
    assert!(verdict(&g, 1, "[Group] Blue Summer (2004 - 2016) [BD]").is_veto());
    for title in [
        // The year before is a premiere in December, as elsewhere.
        "[Group] Blue Summer (2016-2017) [BD]",
        "[Group] Blue Summer (2004-2018) [BD]",
        // A later year beside the span is in the pack.
        "[Group] Blue Summer (2004-2005) + (2018) [BD]",
        // One year is the first season's by habit.
        "[Group] Blue Summer (2004) Complete [DVD]",
    ] {
        assert_eq!(verdict(&g, 1, title), Verdict::Target, "{title}");
    }

    let title = "[Group] Blue Summer [2004-2005] Complete [DVD]";
    let named = g.build(1, &["Blue Summer (2005)".to_string()]).unwrap();
    assert_eq!(identify(&named, title), Verdict::Target);
    let mut undated = g;
    undated.nodes[0].season_year = None;
    assert_eq!(verdict(&undated, 1, title), Verdict::Target);
}

/// The three series AniList calls Pocket Monsters, all seasons of one show
/// of 1997 on TVDB. Nothing links the 2023 one to the others, and a library
/// that holds them brings them together. The 2019 one is on the chain of the
/// 1997 one once the walk has read that far (`linked`).
fn one_show_on_tvdb(linked: bool) -> FranchiseGraph {
    let mut g = journeys();
    if !linked {
        g.edges.retain(|e| e.from != 112153);
    }
    let of_2023 = horizons();
    g.nodes.extend(of_2023.nodes);
    g.edges.extend(of_2023.edges);
    g.tvdb = [
        (527, 1, Some(0)),
        (527, 2, Some(-82)),
        (527, 3, Some(-118)),
        (527, 4, Some(-159)),
        (527, 5, Some(-211)),
        (1564, 6, Some(0)),
        (112153, 19, Some(0)),
        (158871, 20, None),
    ]
    .map(|(id, season, episode_offset)| TvdbRow {
        id,
        tvdb_id: 76703,
        season,
        episode_offset,
    })
    .to_vec();
    g
}

#[test]
fn a_year_of_one_show_is_no_other_series_tvdb_files_with_it() {
    let of_1997 = [
        "Pocket Monsters (1997) [TSHS] episode 072 [BF917360].mp4",
        "Pocket Monsters (1997) episodes 062-065, 071-072 [TSHS] English subtitled",
        "[AriesArtist] Pokemon (1997) EP018 Beauty and The Beach [ENG DUB RECONSTRUCTION]",
        "[Group] Pocket Monsters (1997-2002) 001-276 [480p]",
    ];
    let of_2019 = [
        "[Pokefans] Pocket Monsters (2019) 01-40 [RUS SUB, 1080p]",
        "[Some-Stuffs] Pocket Monsters (2019) (1080p) 071-136 [Mini-Batch] (PM19 | PM2019 | Pokemon 2019 | Pokémon Journeys The Series)",
    ];
    #[track_caller]
    fn is_the_ones(g: &FranchiseGraph, title: &str, own: i64, others: &[i64]) {
        let parsed = release_title::parse(title);
        assert_eq!(verdict(g, own, title), Verdict::Target, "{title}");
        assert_eq!(later(g, own, title, None), None, "{title}");
        assert!(is_target_by_year(&g.build(own, &[]).unwrap(), &parsed));
        for &other in others {
            assert_rival(verdict(g, other, title), own, Tier::Structure);
            assert!(!is_target_by_year(&g.build(other, &[]).unwrap(), &parsed));
        }
    }
    for linked in [true, false] {
        let g = one_show_on_tvdb(linked);
        for title in of_1997 {
            is_the_ones(&g, title, 527, &[112153, 158871]);
        }
        for title in of_2019 {
            is_the_ones(&g, title, 112153, &[527, 158871]);
        }
        let of_2023 = "[Some-Stuffs] Pocket Monsters (2023) 005 (1080p)";
        assert!(!verdict(&g, 158871, of_2023).is_veto());
    }
    // With no 1997 series in reach, the show begins with the 2019 one.
    let mut g = one_show_on_tvdb(false);
    g.nodes.retain(|n| ![527, 1564].contains(&n.id));
    g.tvdb.retain(|row| ![527, 1564].contains(&row.id));
    for title in of_2019 {
        is_the_ones(&g, title, 112153, &[158871]);
    }
}

#[test]
fn a_shows_first_year_on_a_later_season_of_the_same_name_rules_nothing_out() {
    let mut g = graph(
        &[
            tv(1, "Example Show", "Example Show", 24, 2006),
            tv(2, "Example Show'", "Example Show (2011)", 12, 2011),
        ],
        &[(2, 1)],
    );
    g.nodes[0].end_year = Some(2007);
    g.nodes[1].end_year = Some(2011);
    g.tvdb = [(1, 1), (2, 2)]
        .map(|(id, season)| TvdbRow {
            id,
            tvdb_id: 9,
            season,
            episode_offset: Some(0),
        })
        .to_vec();
    // The season, a number counted on past the first one, and packs that go
    // on to the second.
    for title in [
        "[Group] Example Show (2006) S02E05 [1080p]",
        "[Group] Example Show (2006) - 30 [1080p]",
        "[Group] Example Show (2006) S01-S02 [BD 1080p]",
        "[Group] Example Show (2006) 01-36 [BD 1080p]",
        "[Group] Example Show (2006-2011) [Complete] [BD 1080p]",
        "[Group] Example Show (2006-2010) [Complete] [BD 1080p]",
    ] {
        let judged = verdict(&g, 2, title);
        assert!(!judged.is_veto(), "{title}: {judged:?}");
    }
    let first = "[Group] Example Show (2006) - 05 [1080p]";
    assert_rival(verdict(&g, 2, first), 1, Tier::Structure);
    assert_eq!(verdict(&g, 1, first), Verdict::Target);
    // Not when the user calls the second one that.
    let named = g.build(2, &["Example Show (2006)".to_string()]).unwrap();
    assert!(!identify(&named, first).is_veto());
}

/// A sequel named by a letter the tokens drop is still the title's, whatever
/// year of the show stands beside its name.
#[test]
fn a_sequel_named_by_a_letter_keeps_its_name_beside_the_shows_first_year() {
    let mut g = graph(
        &[
            tv(
                6213,
                "Toaru Kagaku no Railgun",
                "A Certain Scientific Railgun",
                24,
                2009,
            ),
            tv(
                104462,
                "Toaru Kagaku no Railgun T",
                "A Certain Scientific Railgun T",
                25,
                2020,
            ),
        ],
        &[(6213, 104462)],
    );
    g.nodes[0].end_year = Some(2010);
    g.nodes[1].end_year = Some(2020);
    g.tvdb = [(6213, 1), (104462, 3)]
        .map(|(id, season)| TvdbRow {
            id,
            tvdb_id: 114921,
            season,
            episode_offset: Some(0),
        })
        .to_vec();
    for title in [
        "[Group] Toaru Kagaku no Railgun T (2009) - 05 [1080p]",
        "[Group] A Certain Scientific Railgun T (2009) 01-12 [BD 1080p]",
    ] {
        assert_eq!(verdict(&g, 104462, title), Verdict::Target, "{title}");
        assert_rival(verdict(&g, 6213, title), 104462, Tier::NamesFully);
    }
    // The first season's own name stays the first season's.
    let first = "[Group] Toaru Kagaku no Railgun (2009) - 05 [1080p]";
    assert_eq!(verdict(&g, 6213, first), Verdict::Target);
    assert!(verdict(&g, 104462, first).is_veto());
}

/// The packs of older series that SOSSubs titles with the name they share.
const OLDER_SERIES_PACKS: [&str; 5] = [
    "[SOSSubs] Pocket Monsters (Pokemon) - Full Diamond & Pearl (Eps 1-193 + Movies 10-23 + Specials and Bonus Content) ENG SOFTSUB",
    "[SOSSubs] Pocket Monsters (Pokemon) - Full Advanced Generation Series (Eps 1-192 + Movies 6-9 + Specials and Bonus Content) SOFTSUB",
    "[SOSSubs] Pocket Monsters (Pokemon) - Full Original Series (Eps 1-279 + Movies 1-5, 20-22 + Specials and Bonus Content) SOFTSUB",
    "[SOSSubs] Pocket Monsters (Pokemon) - Indigo League (Eps 01-82 + Movie 01, 20 & 21) HARDSUB",
    "[SOSSubs] Pocket Monsters (Pokemon) - Orange League (Eps 083 - 118 + Ep 61, Movie 02, Mystery Dungeon 1-3, & Specials)  [UPDATED]",
];

#[test]
fn a_bare_name_carried_on_is_not_the_show_titled_with_a_year() {
    let g = horizons();
    for title in OLDER_SERIES_PACKS {
        match verdict(&g, 158871, title) {
            Verdict::Rival(r) => {
                assert_eq!((r.entry, r.tier), (None, Tier::NamesFully), "{title}");
                assert!(r.title.starts_with("Pocket Monsters "), "{}", r.title);
            }
            other => panic!("{title}: {other:?}"),
        }
    }
    let Verdict::Rival(r) = verdict(&g, 158871, OLDER_SERIES_PACKS[0]) else {
        unreachable!()
    };
    assert_eq!(r.title, "Pocket Monsters Full Diamond & Pearl");
    assert_eq!(
        r.reason,
        "the title goes on with diamond pearl, which no name of Pocket Monsters (2023) has"
    );

    // The bare name with nothing after it is the series' as before, and so
    // are words that are its own, a pack's word for itself, and its year.
    for title in [
        "[Group] Pocket Monsters - 161 (1080p)",
        "[Group] Pocket Monsters (Pokemon) - 161 (1080p)",
        "[Group] Pocket Monsters (Pokemon) - 161 - Long Road (1080p)",
        "[Group] Pocket Monsters (Pokemon) - Full Horizons Series (Eps 1-136)",
        "[Group] Pocket Monsters (Pokemon) - Liko to Roy no Tabidachi (Eps 1-45)",
        "[Group] Pocket Monsters (Pokemon) - Full Series (Eps 1-136)",
        "[Group] Pocket Monsters 2023 (Pokemon) - Long Road (Eps 1-45)",
        "[Group] Pocket Monsters (Pokemon) - Long Road (Eps 1-45) [2023]",
        "[Some-Stuffs] Pocket Monsters (2023) 001-136 (1080p) [Batch]",
    ] {
        assert!(!verdict(&g, 158871, title).is_veto(), "{title}");
    }
}

#[test]
fn a_carried_on_name_is_compared_as_usual_when_the_bare_name_is_known() {
    let pack = OLDER_SERIES_PACKS[3];
    // A title the user gave the series.
    let alternate = ["Pocket Monsters".to_string()];
    let franchise = horizons().build(158871, &alternate).unwrap();
    assert!(!identify(&franchise, pack).is_veto());
    // The older series in reach: its name says whose the pack is.
    let mut g = horizons();
    g.nodes.extend(pocket_monsters().nodes);
    g.edges.push(GraphEdge {
        from: 158871,
        to: 527,
        relation: "ALTERNATIVE".to_string(),
    });
    g.nodes[0].episodes = Some(162);
    assert_rival(verdict(&g, 158871, pack), 527, Tier::NamesFully);
    // Numbers only the target has are its own arc's.
    let arc = "[Group] Fairy Tail (FT) - Long Road (Eps 234-265)";
    let mut fairy_tail = graph(
        &[
            tv(6702, "FAIRY TAIL", "Fairy Tail", 175, 2009),
            tv(20626, "FAIRY TAIL (2014)", "Fairy Tail Series 2", 102, 2014),
        ],
        &[(20626, 6702)],
    );
    assert_eq!(verdict(&fairy_tail, 20626, arc), Verdict::Target);
    // Numbers no entry has are no reason to take it for the later show.
    let past = "[Group] Fairy Tail (FT) - Long Road (Eps 1-180)";
    assert!(verdict(&fairy_tail, 20626, past).is_veto());
    assert_eq!(verdict(&fairy_tail, 6702, past), Verdict::Spans);
    fairy_tail.nodes[1].episodes = None;
    assert!(verdict(&fairy_tail, 20626, past).is_veto());
    // A target with no year in its titles: the words may be its arc's.
    let g = pocket_monsters();
    assert!(!verdict(&g, 527, pack).is_veto());
    // A number that is part of the name is no year of the show.
    let mut g = graph(&[tv(163135, "Maou 2099", "DEMON LORD 2099", 12, 2024)], &[]);
    let title = "[Group] Maou (Demon Lord) - Long Road (Eps 1-12)";
    assert!(!verdict(&g, 163135, title).is_veto());
    g.nodes[0].title_romaji = "Maou (2024)".to_string();
    assert!(verdict(&g, 163135, title).is_veto());
}

#[test]
fn a_late_year_rules_nothing_out_when_the_run_may_not_be_over() {
    let title = "[Group] Pocket Monsters (2023) - 162 (1080p)";
    // Still airing, or no end year known.
    let mut airing = pocket_monsters();
    airing.nodes[0].end_year = None;
    assert_eq!(verdict(&airing, 527, title), Verdict::Target);
    // A disc the year after the run.
    let mut alone = pocket_monsters();
    alone.nodes.truncate(1);
    alone.edges.clear();
    let disc = "[Group] Pocket Monsters (2003) - 162 [DVD]";
    assert_eq!(verdict(&alone, 527, disc), Verdict::Target);
    // A year one of the entry's own titles carries.
    let mut named = pocket_monsters();
    named.nodes[0].synonyms = vec!["Pocket Monsters (2023)".to_string()];
    assert_eq!(verdict(&named, 527, title), Verdict::Target);
    // Or an alternate title the user gave the series.
    let alternate = ["Pocket Monsters (2023)".to_string()];
    let franchise = pocket_monsters().build(527, &alternate).unwrap();
    assert_eq!(identify(&franchise, title), Verdict::Target);
}

#[test]
fn a_first_seasons_year_on_a_later_season_rules_nothing_out() {
    // `[GapMoe] Attack on Titan S02 (2013)`: the show's year.
    let mut g = graph(
        &[
            tv(1, "Shingeki no Kyojin", "Attack on Titan", 25, 2013),
            tv(
                2,
                "Shingeki no Kyojin Season 2",
                "Attack on Titan Season 2",
                12,
                2017,
            ),
        ],
        &[(2, 1)],
    );
    for (node, end) in g.nodes.iter_mut().zip([2013, 2017]) {
        node.end_year = Some(end);
    }
    let title = "[GapMoe] Attack on Titan S02 (2013) (1080p BluRay AV1 Dual-Audio Opus 2.0)";
    assert!(!verdict(&g, 2, title).is_veto());
}

#[test]
fn a_late_year_names_the_entry_of_that_year_when_its_data_is_thin() {
    // The remake's episode count is unknown, so it does not fit every
    // claim: its year still says whose the release is.
    let mut g = graph(
        &[
            tv(120, "Fruits Basket", "Fruits Basket", 26, 2001),
            tv(
                105334,
                "Fruits Basket 1st Season",
                "Fruits Basket",
                25,
                2019,
            ),
        ],
        &[],
    );
    g.edges = vec![GraphEdge {
        from: 120,
        to: 105334,
        relation: "ALTERNATIVE".to_string(),
    }];
    g.nodes[0].end_year = Some(2001);
    g.nodes[1].episodes = None;
    let title = "[Leopard-Raws] Fruits Basket (2019) - 25 END (TX 1280x720 x264 AAC).mp4";
    assert_rival(verdict(&g, 120, title), 105334, Tier::Structure);
}

#[test]
fn a_pack_dated_after_every_entry_does_not_span_them() {
    // Neither 2008-2009 season holds 25 episodes, so an undated pack is
    // one across both.
    let mut g = graph(
        &[
            tv(2966, "Ookami to Koushinryou", "Spice and Wolf", 13, 2008),
            tv(
                5341,
                "Ookami to Koushinryou II",
                "Spice and Wolf II",
                12,
                2009,
            ),
        ],
        &[(5341, 2966)],
    );
    for (node, end) in g.nodes.iter_mut().zip([2008, 2009]) {
        node.end_year = Some(end);
    }
    let undated = "[Group] Spice and Wolf 01-25 [1080p]";
    assert_eq!(verdict(&g, 2966, undated), Verdict::Spans);
    let dated = "[Group] Spice and Wolf (2024) 01-25 [1080p]";
    assert_other_show(verdict(&g, 2966, dated), "Spice and Wolf (2024)");
    // A pack that ends in the second season's year still spans.
    let second = "[Group] Spice and Wolf (2009) 01-25 [1080p]";
    assert_eq!(verdict(&g, 2966, second), Verdict::Spans);
}

#[test]
fn a_pack_of_several_seasons_dated_after_the_run_is_another_shows() {
    // The remake is in reach, so its year is some entry's.
    let mut g = graph(
        &[
            tv(120, "Fruits Basket", "Fruits Basket", 26, 2001),
            tv(
                105334,
                "Fruits Basket 1st Season",
                "Fruits Basket",
                25,
                2019,
            ),
        ],
        &[],
    );
    g.edges = vec![GraphEdge {
        from: 120,
        to: 105334,
        relation: "ALTERNATIVE".to_string(),
    }];
    g.nodes[0].end_year = Some(2001);
    g.nodes[1].end_year = Some(2019);
    for title in [
        "[sekkusu&ok] Fruits Basket (2019) S1 & S2 & S3 (The Final) - [Multi-Subs + VOSTFR] [1080p WEB-DL]",
        "[EMBER] Fruits Basket (2019-2022) (Season 1+2+3+Movie) (Complete) [BDRip] [1080p Dual Audio HEVC 10 bits] (Batch)",
    ] {
        assert_rival(verdict(&g, 120, title), 105334, Tier::Structure);
        assert_eq!(verdict(&g, 105334, title), Verdict::Spans, "{title}");
    }
    // A range no entry holds alone is dated the same way, and is no
    // single entry's.
    let range = "[Group] Fruits Basket (2019) 01-50 [1080p]";
    assert_other_show(verdict(&g, 120, range), "Fruits Basket (2019)");
    assert_eq!(verdict(&g, 105334, range), Verdict::Spans);
    // The 2001 series' year, or none, says nothing against it.
    for title in [
        "[Group] Fruits Basket (2001) S1 & S2 [480p]",
        "[Group] Fruits Basket S1 & S2 & S3 [1080p]",
    ] {
        assert_eq!(verdict(&g, 120, title), Verdict::Spans, "{title}");
    }
}

#[test]
fn a_pack_is_dated_by_its_first_season_on_one_chain_too() {
    // AniList has the 1979 series as the sequel of the 1973 one.
    let mut g = graph(
        &[
            tv(501, "Doraemon", "", 26, 1973),
            tv(2471, "Doraemon (1979)", "", 1787, 1979),
        ],
        &[(2471, 501)],
    );
    g.nodes[0].end_year = Some(1973);
    g.nodes[1].end_year = Some(2005);
    let later = "Doraemon (1979) - S01-S04 - Hindi+Tamil+Telugu dub (India) [ATTKC]";
    assert_rival(verdict(&g, 501, later), 2471, Tier::Structure);
    assert_eq!(verdict(&g, 2471, later), Verdict::Spans);

    // A pack from the first season on is every season's, and so is one
    // dated the year after it (Tokyo Ghoul began and ended in 2014).
    let mut g = graph(
        &[
            tv(16498, "Shingeki no Kyojin", "Attack on Titan", 25, 2013),
            tv(
                20958,
                "Shingeki no Kyojin Season 2",
                "Attack on Titan Season 2",
                12,
                2017,
            ),
        ],
        &[(20958, 16498)],
    );
    for (node, end) in g.nodes.iter_mut().zip([2013, 2017]) {
        node.end_year = Some(end);
    }
    let whole = "[EMBER] Shingeki no Kyojin (2013-2021) (Season 1+2+3+4 {Part 1}) [BDRip] [1080p Dual Audio HEVC 10 bits] (Attack on Titan)";
    for id in [16498, 20958] {
        assert_eq!(verdict(&g, id, whole), Verdict::Spans, "{id}");
    }

    let mut g = graph(
        &[
            tv(20605, "Tokyo Ghoul", "Tokyo Ghoul", 12, 2014),
            tv(20850, "Tokyo Ghoul √A", "Tokyo Ghoul √A", 12, 2015),
        ],
        &[(20850, 20605)],
    );
    for (node, end) in g.nodes.iter_mut().zip([2014, 2015]) {
        node.end_year = Some(end);
    }
    let late = "[Deadmau- RAWS] Tokyo Ghoul / 東京喰種-トーキョーグール- (2015-2018) [S01-04 + OVA] [RUS] + [JAP] [XviD] BDRip 400p";
    assert_eq!(verdict(&g, 20605, late), Verdict::Spans);
}

#[test]
fn a_films_year_behind_the_seasons_dates_no_pack() {
    let mut g = graph(
        &[
            tv(1, "Show", "", 12, 2013),
            tv(2, "Show Season 2", "", 12, 2017),
            tv(3, "Show Season 3", "", 12, 2018),
            movie(4, "Show: Lost City", 2018),
            movie(5, "Show: Last City", 2020),
            tv(6, "Show Zero", "", 12, 2015),
            movie(7, "Show Zero: Dawn", 2015),
        ],
        &[(2, 1), (3, 2), (4, 3), (5, 4)],
    );
    for (id, relation) in [(6, "ALTERNATIVE"), (7, "SIDE_STORY")] {
        g.edges.push(GraphEdge {
            from: 1,
            to: id,
            relation: relation.to_string(),
        });
    }
    for node in &mut g.nodes {
        node.end_year = node.season_year;
    }
    for title in [
        "[Group] Show S01-S03 + Movie Last City 2020 [1080p]",
        "[Group] Show S1+S2+S3 + Last City Movie (2020) [1080p]",
        // The third season is of that year too, and no pack's first.
        "[Group] Show S01-S03 + Film 2018 [1080p]",
    ] {
        assert_eq!(verdict(&g, 1, title), Verdict::Spans, "{title}");
    }
    for title in [
        // The franchise has no film of that year: another show's pack.
        "[Group] Show S01-S03 + Movie 2024 [1080p]",
        // A series that is its own first season began that year.
        "[Group] Show Zero S01-S03 + Movie 2015 [1080p]",
        // The year is not behind the film.
        "[Group] Show (2020) S01-S03 + Movie [1080p]",
        "[Group] Show S01-S03 (2020) + Movie [1080p]",
    ] {
        assert!(verdict(&g, 1, title).is_veto(), "{title}");
    }
}

/// AniList's three Doraemon series, each the sequel of the one before.
/// The 1979 one ended in the year the 2005 one began, which is on the air
/// with no episode count.
fn doraemon() -> FranchiseGraph {
    let mut g = graph(
        &[
            tv(501, "Doraemon", "", 26, 1973),
            Node {
                format: "TV_SHORT",
                ..tv(2471, "Doraemon (1979)", "Doraemon", 1787, 1979)
            },
            tv(8687, "Doraemon (2005)", "", 0, 2005),
        ],
        &[(2471, 501), (8687, 2471)],
    );
    for (node, end) in g.nodes.iter_mut().zip([Some(1973), Some(2005), None]) {
        node.end_year = end;
        node.title_native = "ドラえもん".to_string();
    }
    g.nodes[2].title_native = "ドラえもん (2005)".to_string();
    g.nodes[2].episodes = None;
    g
}

#[test]
fn the_year_beside_the_name_is_the_show_that_began_in_it() {
    let g = doraemon();
    for title in [
        "[Ommex] Doraemon (2005) Episode 946 [ENG SUB][1080p x265 AAC]",
        "[NanakoRaws] Doraemon (2005) - 946 (NBN TV 1080p HEVC AAC)",
        "[NanakoRaws] Doraemon (2005) S01E935 (NBN TV 1080p HEVC AAC)",
        "[Xera] Doraemon (2005) - 857 (Story 1448 + 1228) (1080p) [90BC292B]",
        "[ZG] Doraemon (2005) 143 (720p)",
        "[shincaps] Doraemon (2005) - 001 (CS-EX1 1440x1080 MPEG2 AAC).ts",
        "[Ommex] Doraemon (2005) Episodes 922-935 [ENG SUB][1080p x265 AAC]",
    ] {
        assert_eq!(verdict(&g, 8687, title), Verdict::Target, "{title}");
        assert_rival(verdict(&g, 2471, title), 8687, Tier::Structure);
        // Nor is it the 1979 series', seen from the first one.
        assert_rival(verdict(&g, 501, title), 8687, Tier::Structure);
        let is_dated = |id| {
            is_target_by_year(
                &g.build(id, &[]).unwrap(),
                &crate::services::release_title::parse(title),
            )
        };
        assert!(is_dated(8687) && !is_dated(2471), "{title}");
    }
    for title in [
        "[BlueMoon] Doraemon (1979) - 1769 [480p][647B1F17].mkv",
        "[NanakoRaws] Doraemon (1979) - 1661-1668 (EX-CS2 TV 1080p HEVC AAC)",
        // A year of the run that no show began in.
        "[NanakoRaws] Doraemon (1980) - 1670+768 (EX-CS2 1440x1080 x265 AAC).mkv",
        "Doraemon - 0480 - Peach Boy Dumplings [Orange-Flash]",
    ] {
        assert_eq!(verdict(&g, 2471, title), Verdict::Target, "{title}");
        assert_rival(
            verdict(&g, 8687, title),
            2471,
            if title.contains("(19") {
                Tier::Structure
            } else {
                Tier::NamesFully
            },
        );
    }
}

#[test]
fn a_later_shows_year_stands_whatever_its_numbers() {
    // TVDB files both under one show, the 2014 series as seasons 5 to 7.
    // Some groups call it season 2.
    let mut g = graph(
        &[
            tv(6702, "FAIRY TAIL", "Fairy Tail", 175, 2009),
            tv(20626, "FAIRY TAIL (2014)", "Fairy Tail (2014)", 102, 2014),
        ],
        &[(20626, 6702)],
    );
    g.nodes[0].end_year = Some(2013);
    g.nodes[1].end_year = Some(2016);
    let season = |id, season, before: i32| TvdbRow {
        id,
        tvdb_id: 114801,
        season,
        episode_offset: Some(-before),
    };
    g.tvdb = vec![
        season(6702, 1, 0),
        season(6702, 2, 48),
        season(6702, 3, 96),
        season(6702, 4, 150),
        season(20626, 5, 0),
        season(20626, 6, 51),
        season(20626, 7, 90),
    ];
    let own = |id, title: &str| assert_eq!(verdict(&g, id, title), Verdict::Target, "{title}");
    // Numbers that don't fit the 2014 series: another show, not named.
    let misnumbered = "[Chinurarete Subs]Fairy Tail - S2 (2014) - 102 [10BIT][GERSUB]";
    assert_other_show(verdict(&g, 6702, misnumbered), "Fairy Tail - S2 (2014)");
    own(20626, misnumbered);
    let weekly = "[DeadFish] Fairy Tail (2014) - 102 [720p][AAC].mp4";
    assert_rival(verdict(&g, 6702, weekly), 20626, Tier::Structure);
    own(20626, weekly);
    // A pack of its seasons is none across the two series.
    let pack = "[hose] Fairy Tail Season 5-7 (BD 1080p x264 Hi10P FLAC) [Dual Audio] | Fairy Tail Series 2 | FAIRY TAIL (2014)";
    assert_rival(verdict(&g, 6702, pack), 20626, Tier::Structure);
    let both = "[Judas] Fairy Tail (2009-2014) (Seasons 1-8 + OVAs) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs] (Batch)";
    assert_eq!(verdict(&g, 6702, both), Verdict::Spans);
    // The first series' year is on its own seasons.
    own(
        6702,
        "[BlackRabbit] Fairy Tail (2009) - S02 [Bluray-1080p][Opus 2.0][Dual Audio][AV1]",
    );
}

#[test]
fn a_year_of_the_run_is_a_later_shows_only_when_the_title_is_its_whole_name() {
    // On the air from 2003 to 2006.
    let with = |other: Node| {
        let mut g = graph(&[tv(1, "Show", "", 100, 2003), other], &[(2, 1)]);
        g.nodes[0].end_year = Some(2006);
        g
    };
    let title = "[Group] Show (2005) - 45 [480p]";
    let later = with(tv(2, "Show", "", 50, 2005));
    assert_rival(verdict(&later, 1, title), 2, Tier::Structure);
    // A later season's marker or a word of its name the title doesn't
    // say (one letter is a word), a film, and a show that began in
    // another year.
    for other in [
        tv(2, "Show 2nd Season", "", 50, 2005),
        tv(2, "Show 2nd Cour", "", 50, 2005),
        tv(2, "Show Gaiden", "", 50, 2005),
        tv(2, "Show Z", "", 50, 2005),
        movie(2, "Show", 2005),
        tv(2, "Show", "", 50, 2004),
    ] {
        let v = verdict(&with(other), 1, title);
        assert!(!v.is_veto(), "{v:?}");
    }
    // The user gave the series that year.
    let alternate = ["Show (2005)".to_string()];
    let named = later.build(1, &alternate).unwrap();
    assert!(!identify(&named, title).is_veto());
    // Nothing says when the series began.
    let mut undated = later;
    undated.nodes[0].season_year = None;
    assert!(!verdict(&undated, 1, title).is_veto());
}

#[test]
fn a_year_of_the_run_stays_with_the_series_only_the_name_says() {
    // `Show G` ran into the year `Show` began again in.
    let mut g = graph(
        &[
            tv(1, "Show G", "", 48, 2017),
            tv(2, "Show (2018)", "Show", 52, 2018),
        ],
        &[(2, 1)],
    );
    g.nodes[0].end_year = Some(2018);
    g.nodes[0].title_native = "番組G".to_string();
    g.nodes[1].title_native = "番組".to_string();
    for title in [
        "[Group] Show G (2018) - 14 [1080p]",
        "[Group] Show G S01 (2018) - 14 [1080p]",
        "[Group] Show G Season 1 (2018) [1080p]",
        "[Group] 番組G (2018) - 14 [1080p]",
    ] {
        let v = verdict(&g, 1, title);
        assert!(!v.is_veto(), "{title}: {v:?}");
    }
    // Words neither goes by say nothing of the earlier one.
    for title in [
        "[Group] Show (2018) - 14 [1080p]",
        "[Group] Show S01 (2018) - 14 [1080p]",
        "[Group] New Show (2018) - 14 [1080p]",
        "[Group] 番組 (2018) - 14 [1080p]",
    ] {
        assert_rival(verdict(&g, 1, title), 2, Tier::Structure);
        assert_eq!(verdict(&g, 2, title), Verdict::Target, "{title}");
    }
}

#[test]
fn a_season_or_format_the_title_says_keeps_the_year_from_a_series_without_it() {
    // A sequel told apart by a mark alone, and the first season on a disc
    // of the next year.
    let seasons = |sequel: &'static str| {
        let mut g = graph(
            &[tv(1, "Show", "", 12, 2014), tv(2, sequel, "", 12, 2015)],
            &[(2, 1)],
        );
        g.nodes[0].end_year = Some(2014);
        g.nodes[1].end_year = Some(2015);
        g.tvdb = [(1, 1), (2, 2)]
            .map(|(id, season)| TvdbRow {
                id,
                tvdb_id: 9,
                season,
                episode_offset: Some(0),
            })
            .to_vec();
        g
    };
    let marked = seasons("Show!");
    for title in [
        "[Group] Show (2015) (Season 1) [BDRip]",
        "[Group] Show S01E05 (2015) [1080p]",
    ] {
        let v = verdict(&marked, 1, title);
        assert!(!v.is_veto(), "{title}: {v:?}");
    }
    let bare = "[Group] Show (2015) - 05 [1080p]";
    assert_rival(verdict(&marked, 1, bare), 2, Tier::Structure);
    // A year in the sequel's own title is its name, whatever season a
    // group calls it.
    let dated = seasons("Show (2015)");
    assert_other_show(
        verdict(&dated, 1, "[Group] Show (2015) - S01E05 [1080p]"),
        "Show (2015)",
    );

    let ova = Node {
        format: "OVA",
        ..tv(1, "Show", "", 12, 2008)
    };
    let mut g = graph(&[ova, tv(2, "Show", "", 12, 2010)], &[(2, 1)]);
    g.nodes[0].end_year = Some(2015);
    let v = verdict(&g, 1, "[Group] Show OVA (2010) - 05 [720p]");
    assert!(!v.is_veto(), "{v:?}");
    let v = verdict(&g, 1, "[Group] Show (2010) - 05 [720p]");
    assert_rival(v, 2, Tier::Structure);
}

/// A 2004 series that ended in 2011 and its 2026 remake, on the air with no
/// episode count, as AniList has them: the remake is an `ALTERNATIVE`, and
/// so is a 2014 short whose name is one word of the series'.
fn keroro() -> FranchiseGraph {
    let mut g = graph(
        &[
            tv(516, "Keroro Gunsou", "Sgt. Frog", 358, 2004),
            tv(20543, "Keroro", "", 23, 2014),
            tv(216557, "Keroro Gunsou☆", "KERORO☆", 0, 2026),
        ],
        &[],
    );
    g.nodes[0].end_year = Some(2011);
    g.nodes[0].title_native = "ケロロ軍曹".to_string();
    g.nodes[0].synonyms = vec!["Sergeant Frog".to_string()];
    g.nodes[1].format = "TV_SHORT".to_string();
    g.nodes[1].end_year = Some(2014);
    g.nodes[2].episodes = None;
    g.nodes[2].title_native = "ケロロ軍曹☆".to_string();
    g.nodes[2].synonyms = vec!["Sgt. Frog☆".to_string()];
    g.edges = [20543, 216557]
        .map(|to| GraphEdge {
            from: 516,
            to,
            relation: "ALTERNATIVE".to_string(),
        })
        .to_vec();
    g
}

/// A 1994 series and its 2026 remake, which AniList titles with the year.
fn rayearth() -> FranchiseGraph {
    let remake = "Magic Knight Rayearth (2026)";
    let original = "Magic Knight Rayearth";
    let mut g = graph(
        &[
            tv(435, original, original, 20, 1994),
            tv(1563, "Magic Knight Rayearth II", "", 29, 1995),
            tv(178868, remake, remake, 0, 2026),
        ],
        &[(1563, 435)],
    );
    g.nodes[0].end_year = Some(1995);
    g.nodes[0].synonyms = vec!["Mahou Kishi Rayearth".to_string()];
    g.nodes[1].end_year = Some(1995);
    g.nodes[2].episodes = None;
    g.edges.push(GraphEdge {
        from: 435,
        to: 178868,
        relation: "ALTERNATIVE".to_string(),
    });
    g
}

fn later(
    graph: &FranchiseGraph,
    target: i64,
    title: &str,
    posted: impl Into<Option<i32>>,
) -> Option<String> {
    let franchise = graph.build(target, &[]).expect("target is a node");
    later_namesake(&franchise, &release_title::parse(title), posted.into()).map(|tie| tie.title)
}

#[test]
fn a_remakes_release_that_says_so_is_not_the_originals() {
    let g = keroro();
    for title in [
        "[SubsPlease] Keroro Gunsou (2026) - 11 (1080p) [C54BEC78].mkv",
        "[Erai-raws] Keroro Gunsou (2026) - 11 [1080p CR WEB-DL AVC AAC][MultiSub][2FA0AF8C]",
    ] {
        assert_rival(verdict(&g, 516, title), 216557, Tier::Structure);
    }
    // Named by a synonym, or by the one word that is the 2014 short's name.
    for title in [
        "[ToonsHub] Sgt Frog 2026 S01E11 1080p CR WEB-DL AAC2.0 H.264 (Keroro Gunsou☆, Multi-Subs)",
        "[Gecko] KERORO☆ - S01E11 (ケロロ軍曹☆; Keroro Gunsou☆) [IQ.WEB-DL 1080P AVC, AAC, M-SUB][DD503E5A]",
    ] {
        assert!(verdict(&g, 516, title).is_veto(), "{title}");
    }
    let g = rayearth();
    for title in [
        "[SubsPlease] Magic Knight Rayearth (2026) - 05 (1080p) [D91F3830].mkv",
        "[ToonsHub] Magic Knight Rayearth 2026 S01E05 1080p CR WEB-DL AAC2.0 H.264 (Multi-Subs)",
        "[Judas] Mahou Kishi Rayearth (2026) (Magic Knight Rayearth) - S01E05 [1080p][HEVC x265 10bit][Multi-Subs] (Weekly)",
        "[Ironclad] Magic Knight Rayearth - S01E05 [WEB.1080p.AV1] | Magic Knight Rayearth (2026) (Multi-Subs) (Weekly)",
    ] {
        assert!(verdict(&g, 435, title).is_veto(), "{title}");
    }
}

#[test]
fn a_release_posted_since_a_remake_began_may_be_the_remakes() {
    let g = keroro();
    for title in [
        "[Doomdos] - Keroro Gunsou - S01E11 [1080p IQ WEB-DL] [Keroro]",
        "[Doomdos] - Keroro Gunsou☆ - S01E01 [1080p IQIYI WEB-DL] [Keroro☆]",
        "[ANi] Sgt Frog /  KERORO 軍曹☆ - 11 [1080P][Baha][WEB-DL][AAC AVC][CHT][MP4]",
    ] {
        // Nothing in the title says which of the two it is.
        assert!(!verdict(&g, 516, title).is_veto(), "{title}");
        for posted in [Some(2026), Some(2027), None] {
            assert_eq!(
                later(&g, 516, title, posted).as_deref(),
                Some("Keroro Gunsou☆ (2026)"),
                "{title}"
            );
        }
        // The remake itself takes them.
        assert_eq!(later(&g, 216557, title, 2026), None, "{title}");
    }
    let g = rayearth();
    for title in [
        "[Shiniori-Raws] Magic Knight Rayearth - 08 (AMZN WEB-DL 1920x1080 x265 10bit EAC3)",
        "[ANi] Magic Knight Rayearth /  魔法騎士雷阿斯 - 07 [1080P][Baha][WEB-DL][AAC AVC][CHT][MP4]",
    ] {
        assert_eq!(verdict(&g, 435, title), Verdict::Target, "{title}");
        assert_eq!(
            later(&g, 435, title, 2026).as_deref(),
            Some("Magic Knight Rayearth (2026)"),
            "{title}"
        );
    }
}

#[test]
fn a_release_the_remake_cannot_be_stays_the_originals() {
    let g = keroro();
    // Posted before the remake began. The 2014 short began earlier, but
    // the title says more than its name.
    for (title, posted) in [
        ("Keroro Gunsou - 011 (DVD 640x480 wmv9).avi", 2010),
        ("[Doremi-KERORO] Keroro Gunsou 104-129", 2013),
        ("[3mperorNero] Sgt. Frog Funimation Dub H265 10 bit", 2020),
        (
            "[Erai-raws] Keroro Gunsou - 001 ~ 358 [480p][BATCH] [ENG]",
            2024,
        ),
        // Whatever it is called, in 2025 there was no remake.
        ("[Group] Keroro Gunsou - S01E11 [1080p]", 2025),
    ] {
        assert_eq!(later(&g, 516, title, posted), None, "{title}");
    }
    // Posted after, and the title says it is the original.
    for title in [
        "[Group] Keroro Gunsou (2004) - 11 [480p]",
        "[Group] Keroro Gunsou S02E11 [480p]",
    ] {
        assert_eq!(later(&g, 516, title, 2026), None, "{title}");
    }
    let g = rayearth();
    for title in [
        "[Khaoklong] Magic Knight Rayearth (1994) S01-S02 [BD Remux 1080p AVC] [Dual Audio]",
        "[Group] Magic Knight Rayearth II - 05 [1080p]",
    ] {
        for target in [435, 1563] {
            assert_eq!(later(&g, target, title, 2026), None, "{title}");
        }
    }
    // An episode past the remake's count, once it has one.
    let mut g = keroro();
    g.nodes[2].episodes = Some(26);
    g.nodes[2].end_year = Some(2027);
    let title = "[Group] Keroro Gunsou - 150 [480p]";
    assert_eq!(later(&g, 516, title, 2028), None);
}

#[test]
fn only_a_later_series_off_the_main_chain_is_a_namesake() {
    let title = "[Group] Keroro Gunsou - 01 [1080p]";
    let with = |change: fn(&mut FranchiseGraph)| {
        let mut g = keroro();
        change(&mut g);
        later(&g, 516, title, 2026)
    };
    assert!(with(|_| {}).is_some());
    // The series' own next season under the same name (`K-ON!!`).
    assert_eq!(with(|g| g.edges[1].relation = "SEQUEL".to_string()), None);
    assert_eq!(with(|g| g.nodes[2].format = "MOVIE".to_string()), None);
    assert_eq!(with(|g| g.nodes[2].format = "OVA".to_string()), None);
    // Not known to have ended, or to have begun.
    assert_eq!(with(|g| g.nodes[0].end_year = None), None);
    assert_eq!(with(|g| g.nodes[2].season_year = None), None);
    // Both on the air at once.
    assert_eq!(with(|g| g.nodes[2].season_year = Some(2011)), None);
}

/// The Zettai Karen Children series, its OVA and the later spin-off, with
/// AniList's titles, relations and counts.
fn zettai_karen() -> FranchiseGraph {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/franchises/zettai-karen-children.json"
    ))
    .expect("the fixture is a graph")
}

#[test]
fn a_spin_off_is_no_later_show_for_a_title_that_says_ova() {
    let g = zettai_karen();
    let ova = "[DrK] Zettai Karen Children - OVA (BDRip 1920x1080 x264 FLAC)";
    assert_eq!(verdict(&g, 7745, ova), Verdict::Target);
    for posted in [Some(2010), Some(2018), None] {
        assert_eq!(later(&g, 7745, ova, posted), None, "{posted:?}");
    }
    // Without the word, or with the spin-off's name, nothing changes. A
    // season 0 tag can be the name a show goes by.
    for unsaid in [
        "[Group] Zettai Karen Children - 01 [1080p]",
        "Zettai Karen Children [Season 0] [1080p] [Group] [01]",
    ] {
        assert!(later(&g, 7745, unsaid, 2018).is_some(), "{unsaid}");
    }
    let spin_off = "[Group] Zettai Karen Children - The Unlimited - Hyoubu Kyousuke - 01 [1080p]";
    assert!(verdict(&g, 7745, spin_off).is_veto());

    // A remake under the show's own name may have an OVA too: the title
    // could be either's.
    let mut remade = zettai_karen();
    let later_show = remade.nodes.iter_mut().find(|n| n.id == 16005).unwrap();
    later_show.title_romaji = "Zettai Karen Children (2013)".to_string();
    later_show.title_english = String::new();
    later_show.title_native = String::new();
    assert_eq!(
        later(&remade, 7745, ova, 2018).as_deref(),
        Some("Zettai Karen Children (2013)")
    );
    // And one whose subtitle is the OVA's own.
    let later_show = remade.nodes.iter_mut().find(|n| n.id == 16005).unwrap();
    later_show.title_romaji =
        "Zettai Karen Children: Aitazousei! Ubawareta Mirai? (2013)".to_string();
    assert!(later(&remade, 7745, ova, 2018).is_some());
}

/// The 1996 Rurouni Kenshin, its 2023 remake (`ALTERNATIVE`) and the
/// remake's two sequels, with AniList's titles, relations and counts.
fn kenshin() -> FranchiseGraph {
    let edge = |from, to, relation: &str| GraphEdge {
        from,
        to,
        relation: relation.to_string(),
    };
    let mut g = graph(
        &[
            tv(
                45,
                "Rurouni Kenshin: Meiji Kenkaku Romantan",
                "Rurouni Kenshin",
                94,
                1996,
            ),
            tv(
                142877,
                "Rurouni Kenshin: Meiji Kenkaku Romantan (2023)",
                "Rurouni Kenshin (2023)",
                24,
                2023,
            ),
            tv(
                171637,
                "Rurouni Kenshin: Meiji Kenkaku Romantan - Kyoto Douran",
                "Rurouni Kenshin -Kyoto Disturbance-",
                23,
                2024,
            ),
        ],
        &[(171637, 142877)],
    );
    g.nodes[0].synonyms = vec!["Rurouni Kenshin: Meiji Swordsman Romantic Story".to_string()];
    for (node, end) in g.nodes.iter_mut().zip([1998, 2023, 2025]) {
        node.end_year = Some(end);
    }
    g.edges.extend([
        edge(45, 142877, "ALTERNATIVE"),
        edge(142877, 45, "ALTERNATIVE"),
        edge(142877, 171637, "SEQUEL"),
        edge(171637, 188665, "SEQUEL"),
    ]);
    // Announced: no count, no year.
    g.nodes.push(GraphNode {
        id: 188665,
        title_romaji: "Rurouni Kenshin: Meiji Kenkaku Romantan 3rd Season".to_string(),
        format: "TV".to_string(),
        ..GraphNode::default()
    });
    g
}

/// The remake's second season as its groups title it, and the name of the
/// file in the first torrent.
const KYOTO_DOURAN: [&str; 3] = [
    "[Erai-raws] Rurouni Kenshin: Meiji Kenkaku Romantan - Kyoto Douran - 21 [1080p CR WEBRip HEVC EAC3][MultiSub][00FB19D1]",
    "[Erai-raws] Rurouni Kenshin - Kyoto Douran - 21 [1080p CR WEBRip HEVC EAC3][MultiSub][00FB19D1].mkv",
    "[New-raws] Rurouni Kenshin Meiji Kenkaku Romantan - Kyoto Douran - 05 [1080p] [CR].mkv",
];

#[test]
fn a_remakes_second_season_is_not_the_originals() {
    // The original's franchise as the loader walks it.
    let walked = kenshin().around(45).expect("45 is a node");
    for title in KYOTO_DOURAN {
        assert_rival(verdict(&walked, 45, title), 171637, Tier::NamesMore);
        let own = kenshin().around(171637).unwrap();
        assert_eq!(verdict(&own, 171637, title), Verdict::Target, "{title}");
    }
    // The original's own releases stay its own.
    for title in [
        "(Hi10)_Rurouni_Kenshin_-_03_(480p)_(DragonFox).mkv",
        "[Group] Rurouni Kenshin - 62 [DVD 480p].mkv",
    ] {
        assert!(!verdict(&walked, 45, title).is_veto(), "{title}");
    }
}

/// The remake's first season as two groups post it: no year, the original's
/// name, and a season 1 the original has as well.
#[test]
fn a_remakes_first_season_may_be_the_remakes() {
    let whole = kenshin();
    // Before the remake's own relations are cached.
    let mut fresh = kenshin();
    fresh.nodes.retain(|n| matches!(n.id, 45 | 142877));
    let remake = "Rurouni Kenshin: Meiji Kenkaku Romantan (2023)";
    for title in [
        "Rurouni Kenshin S01E20 Meiji Swordsman Romantic Story Act Zero Part One 1080p CR WEB-DL AAC2.0 H 264-VARYG (Rurouni Kenshin: Meiji Kenkaku Romantan, Dual-Audio, Multi-Subs)",
        "Rurouni Kenshin S01E21 Meiji Swordsman Romantic Story Act Zero Part Two 1080p CR WEB-DL AAC2.0 H 264-VARYG (Rurouni Kenshin: Meiji Kenkaku Romantan, Dual-Audio, Multi-Subs)",
        "Rurouni Kenshin - Meiji Kenkaku Romantan - S01E23 - MULTi 1080p WEB x264 -NanDesuKa (CR).mkv (Japanese, Spanish, English, Portuguese, Hindi Dubs)",
        "Rurouni Kenshin - Meiji Kenkaku Romantan - S01E24 - MULTi 1080p WEB x264 -NanDesuKa (CR).mkv (Japanese, Spanish, Portuguese, English, Hindi Dubs)",
    ] {
        for g in [&whole, &fresh] {
            assert!(!verdict(g, 45, title).is_veto(), "{title}");
            for posted in [Some(2024), None] {
                assert_eq!(
                    later(g, 45, title, posted).as_deref(),
                    Some(remake),
                    "{title}"
                );
            }
        }
        assert_eq!(later(&whole, 142877, title, 2024), None, "{title}");
    }
    for (title, posted) in [
        (
            "[S-A] Rurouni Kenshin - 01 [R2][x264-ogg][EDC05826].mkv",
            2008,
        ),
        ("[AHSH] Rurouni Kenshin - 03 [480p].mkv", 2014),
        // More episodes than the remake has.
        (
            "[Erai-raws] Rurouni Kenshin - Meiji Kenkaku Romantan - 01 ~ 94 [480p][BATCH][Multiple Subtitle]",
            2024,
        ),
    ] {
        for g in [&whole, &fresh] {
            assert!(!verdict(g, 45, title).is_veto(), "{title}");
            assert_eq!(later(g, 45, title, posted), None, "{title}");
        }
    }
}

#[test]
fn a_tie_between_two_names_that_both_stop_short_of_the_titles_is_seen() {
    // Before the remake's own relations are cached: only the entries the
    // original's detail names.
    let mut known = kenshin();
    known.nodes.retain(|n| matches!(n.id, 45 | 142877));
    known
        .edges
        .retain(|e| matches!((e.from, e.to), (45, 142877) | (142877, 45)));
    let franchise = known.build(45, &[]).unwrap();
    let past = |title: &str| {
        let parsed = release_title::parse(title);
        match identify_parsed(&franchise, &parsed) {
            Verdict::Ambiguous { entry, .. } => {
                assert_eq!(entry, 142877, "{title}");
                names_past_a_tie(&franchise, entry, &parsed)
            }
            other => panic!("{title}: {other:?}"),
        }
    };
    for title in KYOTO_DOURAN {
        assert!(past(title), "{title}");
    }
    // Every word is one of the tied entries'.
    assert!(!past(
        "[Group] Meiji Kenkaku Romantan: Rurouni Kenshin - 05 [1080p].mkv"
    ));
    for title in [
        // The original's name exactly: no tie to begin with.
        "[Group] Rurouni Kenshin - 05 [1080p].mkv",
        // An episode title after the number is no part of the name.
        "[Group] Rurouni Kenshin - 05 - The Reverse-Blade Sword [1080p].mkv",
    ] {
        assert_eq!(identify(&franchise, title), Verdict::Target, "{title}");
    }
    let parsed = release_title::parse(KYOTO_DOURAN[0]);
    assert!(!names_past_a_tie(&franchise, 171637, &parsed), "unknown");
    // An alternate title on the series claims the words.
    let named = known
        .build(45, &["Rurouni Kenshin Kyoto Douran".to_string()])
        .unwrap();
    assert!(!names_past_a_tie(&named, 142877, &parsed));
}

/// Real Nyaa titles, seasons 1 and 2 only: a pack of the two for either,
/// and nothing of the third season.
#[test]
fn a_pack_of_earlier_seasons_does_not_span_a_later_one() {
    let mob = graph(
        &[
            tv(1, "Mob Psycho 100", "Mob Psycho 100", 12, 2016),
            tv(2, "Mob Psycho 100 II", "Mob Psycho 100 II", 13, 2019),
            tv(3, "Mob Psycho 100 III", "Mob Psycho 100 III", 12, 2022),
        ],
        &[(2, 1), (3, 2)],
    );
    for title in [
        "[Judas] Mob Psycho 100 (Seasons 1-2 + OVA + Specials) [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs] (Batch)",
        "Mob Psycho 100 - S1 + S2 (Batch, HEVC, Dual Audio, 1080p)",
    ] {
        assert_eq!(verdict(&mob, 1, title), Verdict::Spans, "{title}");
        assert_eq!(verdict(&mob, 2, title), Verdict::Spans, "{title}");
        assert_rival(verdict(&mob, 3, title), 1, Tier::Structure);
    }
    // A pack that holds the third season is a pack for it as well.
    let whole = "[Group] Mob Psycho 100 (Seasons 1-3) [BD 1080p] (Batch)";
    for target in [1, 2, 3] {
        assert_eq!(verdict(&mob, target, whole), Verdict::Spans, "{target}");
    }
}

/// AniList has the remake as an ALTERNATIVE of the first series.
#[test]
fn a_pack_of_seasons_a_remake_does_not_have_is_the_first_shows() {
    let mut g = graph(
        &[
            tv(2043, "Cat's♥Eye", "Cat's Eye", 36, 1983),
            tv(
                146310,
                "Cat's♥Eye 2nd Season",
                "Cat's Eye Season 2",
                37,
                1984,
            ),
            tv(184718, "Cat's♥Eye (2025)", "Cat's Eye (2025)", 12, 2025),
        ],
        &[(146310, 2043)],
    );
    g.edges.push(GraphEdge {
        from: 2043,
        to: 184718,
        relation: "ALTERNATIVE".to_string(),
    });
    let both = "[LoreLoli] Cat's Eye Season 1 + Season 2 (BD 1080p x264 Hi10P FLAC) | Cat's♥Eye";
    assert_rival(verdict(&g, 184718, both), 2043, Tier::Structure);
    for first_show in [2043, 146310] {
        assert_eq!(verdict(&g, first_show, both), Verdict::Spans);
    }
    // With a second season of its own it can be the remake's.
    g.nodes.push(GraphNode {
        id: 4,
        title_romaji: "Cat's♥Eye (2025) 2nd Season".to_string(),
        format: "TV".to_string(),
        season_year: Some(2026),
        ..GraphNode::default()
    });
    g.edges.push(GraphEdge {
        from: 4,
        to: 184718,
        relation: "PREQUEL".to_string(),
    });
    assert_eq!(verdict(&g, 184718, both), Verdict::Spans);
}

/// A pack counts seasons. A film beside them has none, and an entry whose
/// season the caches don't give may be one of them: neither is refused.
#[test]
fn a_pack_of_seasons_leaves_an_entry_of_no_known_season_alone() {
    let g = graph(
        &[
            tv(1, "Alpha Bravo", "", 12, 2016),
            tv(2, "Alpha Bravo 2nd Season", "", 12, 2018),
            movie(3, "Alpha Bravo Movie 3", 2020),
        ],
        &[(2, 1), (3, 2)],
    );
    let title = "[Group] Alpha Bravo (Seasons 1-2 + Movies) [BD 1080p] (Batch)";
    assert_eq!(verdict(&g, 3, title), Verdict::Spans);
}

/// A first season's disc volume is the first season's, whatever its
/// number. Real titles, and sequels whose real AniList synonyms end in the
/// number ("Kisekoi 2", "... мире 4").
#[test]
fn a_volume_number_is_no_season_marker() {
    let mut darling = graph(
        &[
            tv(
                132405,
                "Sono Bisque Doll wa Koi wo Suru",
                "My Dress-Up Darling",
                12,
                2022,
            ),
            tv(
                154768,
                "Sono Bisque Doll wa Koi wo Suru Season 2",
                "My Dress-Up Darling Season 2",
                12,
                2025,
            ),
        ],
        &[(154768, 132405)],
    );
    darling.nodes[1].synonyms = vec![
        "Sono Kisekae Ningyou wa Koi wo suru".to_string(),
        "Kisekoi 2".to_string(),
    ];
    let mut rezero = graph(
        &[
            tv(
                21355,
                "Re:Zero kara Hajimeru Isekai Seikatsu",
                "Re:ZERO -Starting Life in Another World-",
                25,
                2016,
            ),
            tv(
                189046,
                "Re:Zero kara Hajimeru Isekai Seikatsu 4th Season",
                "Re:ZERO -Starting Life in Another World- Season 4",
                19,
                2026,
            ),
        ],
        &[(189046, 21355)],
    );
    rezero.nodes[0].synonyms = vec!["ReZero".to_string(), "Re Zero".to_string()];
    rezero.nodes[1].synonyms = vec!["Re:ZERO – Жизнь с нуля в альтернативном мире 4".to_string()];
    let mut kaijuu = graph(
        &[
            tv(153288, "Kaijuu 8-gou", "Kaiju No. 8", 12, 2024),
            tv(
                178754,
                "Kaijuu 8-gou 2nd Season",
                "Kaiju No. 8 Season 2",
                11,
                2025,
            ),
        ],
        &[(178754, 153288)],
    );
    kaijuu.nodes[0].synonyms = vec!["8Kaijuu".to_string(), "KAIJU No. EIGHT".to_string()];
    kaijuu.nodes[1].synonyms = vec!["KAIJU No. EIGHT 2".to_string()];
    for (g, first, sequel, title) in [
        (
            &darling,
            132405,
            154768,
            "[NAFT] Sono Bisque Doll wa Koi wo Suru Vol.2 (My Dress-Up Darling 03-04) (BDRip 1080p AV1 10bit) [Dual-Audio]",
        ),
        (
            &darling,
            132405,
            154768,
            "[NAFT] Sono Bisque Doll wa Koi wo Suru Vol.3 (My Dress-Up Darling 05-06) (BDRip 1080p AV1 10bit) [Dual-Audio]",
        ),
        (
            &rezero,
            21355,
            189046,
            "[Doki] Re Zero kara Hajimeru Isekai Seikatsu - Vol 4 (1920x1080 Hi10P BD FLAC)",
        ),
        (
            &rezero,
            21355,
            189046,
            "[BlurayDesuYo] Re Zero kara Hajimeru Isekai Seikatsu - Vol. 4-5 (BD 1280x720 10bit AAC)",
        ),
        (
            &kaijuu,
            153288,
            178754,
            "[Almighty] Kaijuu 8-gou Vol.1 & 2 [BD 1920x1080 x264 10bit FLAC][Multiple subs]",
        ),
    ] {
        assert_eq!(verdict(g, first, title), Verdict::Target, "{title}");
        let v = verdict(g, sequel, title);
        assert!(v.is_veto(), "{title}: {v:?}");
    }
    // A sequel's own volume is the sequel's, whatever its number: the
    // volume is neither another season nor a part of this one.
    for (g, first, sequel, title) in [
        (
            &darling,
            132405,
            154768,
            "[Group] Sono Bisque Doll wa Koi wo Suru Season 2 Vol.1 [BD 1080p]",
        ),
        (
            &rezero,
            21355,
            189046,
            "[Almighty] Re:Zero kara Hajimeru Isekai Seikatsu S4 - Vol.2 [BD 1920x1080 x264 FLAC][Multi Subs]",
        ),
    ] {
        assert_eq!(verdict(g, sequel, title), Verdict::Target, "{title}");
        assert_rival(verdict(g, first, title), sequel, Tier::Structure);
    }
}

/// A disc volume of a season named by its marks: the marks still decide,
/// not the volume's number (AniList's synonym for WORKING'!! is "Working!!
/// 2").
#[test]
fn a_volume_leaves_a_name_told_apart_by_its_marks() {
    let mut g = graph(
        &[
            tv(6956, "WORKING!!", "Wagnaria!!", 13, 2010),
            tv(10521, "WORKING'!!", "Wagnaria!!2", 13, 2011),
            tv(20819, "WORKING!!!", "Wagnaria!!3", 13, 2015),
        ],
        &[(10521, 6956), (20819, 10521)],
    );
    g.nodes[1].synonyms = vec!["Working!! 2".to_string()];
    for title in [
        "[BlurayDesuYo] Working!!! - Vol. 1 (BD 1920x1080 10bit FLAC)",
        "[BlurayDesuYo] Working!!! - Vol. 2 (1920x1080 10bit FLAC)",
    ] {
        for other in [6956, 10521] {
            let v = verdict(&g, other, title);
            assert!(
                matches!(&v, Verdict::Rival(r) if r.entry == Some(20819)),
                "{other} {title}: {v:?}"
            );
        }
        let own = verdict(&g, 20819, title);
        assert!(!own.is_veto(), "{title}: {own:?}");
    }
}

/// An entry named by its own volume number keeps it, however the release
/// writes the word.
#[test]
fn a_volume_number_in_the_entrys_name_still_tells_it_apart() {
    let g = graph(
        &[
            tv(1, "Alpha Bravo", "", 9, 2021),
            tv(2, "Alpha Bravo Volume 2", "", 9, 2023),
            tv(3, "Alpha Bravo Volume 3", "", 9, 2025),
        ],
        &[(2, 1), (3, 2)],
    );
    for title in [
        "[Group] Alpha Bravo Volume 3 - 01 ~ 09 [1080p] [BATCH]",
        "[Group] Alpha Bravo Vol. 03 - 01 ~ 09 [1080p] [BATCH]",
    ] {
        assert_eq!(verdict(&g, 3, title), Verdict::Target, "{title}");
        for other in [1, 2] {
            let v = verdict(&g, other, title);
            assert!(v.is_veto(), "{other} {title}: {v:?}");
        }
    }
}

/// A film's volume number is no more than one word of its name: it does
/// not take a series' disc of that number (AniList calls the second
/// Naruto film "Naruto THE Movie vol.2").
#[test]
fn a_films_volume_number_does_not_take_a_series_disc() {
    let mut g = graph(
        &[
            tv(20, "NARUTO", "Naruto", 220, 2002),
            tv(1735, "NARUTO: Shippuuden", "Naruto: Shippuden", 500, 2007),
            movie(
                936,
                "NARUTO: Dai Gekitotsu! Maboroshi no Chitei Iseki Dattebayo",
                2005,
            ),
        ],
        &[(1735, 20), (936, 20)],
    );
    g.nodes[2].synonyms = vec!["Naruto THE Movie vol.2".to_string()];
    let title = "[uP] Naruto Shippuden - Vol.02 (BDRip 1080p x264 AAC Multi)";
    assert_eq!(verdict(&g, 1735, title), Verdict::Target);
}

/// Only a show comes out in disc volumes: the 2013 film whose name the
/// disc's is without its volume does not take the TV series' disc. Nor
/// does a name two entries both have speak against one of them (AniList
/// gives `Gintama. (2017)` to both).
#[test]
fn a_volume_is_read_off_a_shows_name_and_not_a_films() {
    let witch = graph(
        &[
            tv(
                21858,
                "Little Witch Academia (TV)",
                "Little Witch Academia",
                25,
                2017,
            ),
            movie(14349, "Little Witch Academia", 2013),
        ],
        &[(21858, 14349)],
    );
    let disc = "[Asenshi] Little Witch Academia - Volume 5 [BD 810p AAC]";
    let v = verdict(&witch, 21858, disc);
    assert!(!v.is_veto(), "{v:?}");

    let mut gintama = graph(
        &[
            tv(97889, "Gintama.", "Gintama Season 4", 12, 2017),
            tv(
                99714,
                "Gintama.: Porori-hen",
                "Gintama.: Slip Arc",
                13,
                2017,
            ),
        ],
        &[(99714, 97889)],
    );
    for node in &mut gintama.nodes {
        node.synonyms = vec!["Gintama. (2017)".to_string()];
    }
    let disc = "[ReinForce] Gintama. 2017 Vol 3 (BDRip 1920x1080 x264 FLAC)";
    let v = verdict(&gintama, 97889, disc);
    assert!(!v.is_veto(), "{v:?}");
}

/// The 1997 Berserk as its franchise walk finds it: AniList links it to
/// the films that retell it, and the 2016 series, whose later season was
/// numbered on from it, to the last of those.
fn berserk() -> FranchiseGraph {
    let mut g = graph(
        &[
            tv(33, "Kenpuu Denki Berserk", "Berserk", 25, 1997),
            movie(12115, "Berserk: Ougon Jidai-hen III - Kourin", 2013),
            tv(21560, "Berserk", "Berserk (2016)", 12, 2016),
            tv(97643, "Berserk 2", "Berserk 2", 12, 2017),
        ],
        &[(97643, 21560)],
    );
    for (node, end) in g.nodes.iter_mut().zip([1998, 2013, 2016, 2017]) {
        node.end_year = Some(end);
    }
    for (from, to, relation) in [(33, 12115, "ALTERNATIVE"), (12115, 21560, "SEQUEL")] {
        g.edges.push(GraphEdge {
            from,
            to,
            relation: relation.to_string(),
        });
    }
    g.around(33).expect("the 1997 series is a node")
}

#[test]
fn a_remake_reached_past_another_telling_is_a_later_show() {
    let g = berserk();
    let franchise = g.build(33, &[]).unwrap();
    assert!(franchise.entry(21560).is_some_and(|e| !e.on_chain));
    for (title, posted) in [
        ("[HorribleSubs] Berserk - 05 [1080p].mkv", 2016),
        ("Berserk - 05 (1280x720 HEVC2 AAC).mkv", 2016),
        ("Berserk 01-12 (1280x720 HEVC2 AAC) (Batch)", 2016),
        (
            "[Erai-raws] Berserk - 05 [1080p][Multiple Subtitle][10B2A837].mkv",
            2017,
        ),
    ] {
        // The name alone is either's: no veto.
        assert!(!verdict(&g, 33, title).is_veto(), "{title}");
        assert_eq!(
            later(&g, 33, title, posted).as_deref(),
            Some("Berserk (2016)"),
            "{title}"
        );
    }
    // What only the 1997 series can be.
    for (title, posted) in [
        ("[DeadFish] Berserk - Batch [BD][720p][MP4][AAC]", 2013),
        ("[Group] Berserk 01-25 [1080p]", 2018),
        ("[Group] Berserk (1997) - 05 [1080p]", 2019),
        (
            "[Erai-raws] Kenpuu Denki Berserk - 01 ~ 25 [1080p NF WEBRip HEVC AAC][MultiSub] [BATCH]",
            2025,
        ),
        (
            "Kenpuu Denki Berserk [BD JP, 1080p, x264 10-bit, AAC] [DEXA]",
            2018,
        ),
    ] {
        assert_eq!(later(&g, 33, title, posted), None, "{title}");
    }
}

#[test]
fn a_remakes_later_season_numbered_on_from_it_is_the_remakes() {
    let g = berserk();
    let title = "[HorribleSubs] Berserk - 17 [720p].mkv";
    for posted in [Some(2017), None] {
        assert_eq!(
            later(&g, 33, title, posted).as_deref(),
            Some("Berserk (2016)")
        );
    }
    // The remake had 12 episodes until its second season began.
    assert_eq!(later(&g, 33, title, 2016), None);
    // And has 24 with it.
    let last = "[Group] Berserk - 25 [720p]";
    assert_eq!(later(&g, 33, last, 2018), None);
    // A pack of both seasons is the remake's, one of the original's 25 is
    // not.
    for (pack, show) in [
        (
            "[Group] Berserk (01-24) [1080p] (Batch)",
            Some("Berserk (2016)"),
        ),
        (
            "[Group] Berserk (13-24) [1080p] (Batch)",
            Some("Berserk (2016)"),
        ),
        ("[Group] Berserk (01-25) [1080p] (Batch)", None),
        ("[Group] Berserk (05-24) [1080p] (Batch)", None),
    ] {
        assert_eq!(later(&g, 33, pack, 2018).as_deref(), show, "{pack}");
    }
}

/// Attack on Titan with the Chinese name as the alternate title of
/// `target`, which a person adds to find Chinese releases.
fn aot_with_the_chinese_name(target: i64) -> Franchise {
    graph(
        &[
            tv(16498, "Shingeki no Kyojin", "Attack on Titan", 25, 2013),
            tv(
                20958,
                "Shingeki no Kyojin Season 2",
                "Attack on Titan Season 2",
                12,
                2017,
            ),
            tv(
                110277,
                "Shingeki no Kyojin: The Final Season",
                "Attack on Titan Final Season",
                16,
                2020,
            ),
            tv(
                131681,
                "Shingeki no Kyojin: The Final Season Part 2",
                "Attack on Titan Final Season Part 2",
                12,
                2022,
            ),
            Node {
                id: 146984,
                romaji: "Shingeki no Kyojin: The Final Season - Kanketsu-hen Zenpen",
                english: "Attack on Titan Final Season THE FINAL CHAPTERS Special 1",
                format: "SPECIAL",
                episodes: 1,
                year: 2023,
            },
        ],
        &[
            (20958, 16498),
            (110277, 20958),
            (131681, 110277),
            (146984, 131681),
        ],
    )
    .build(
        target,
        &["进击的巨人".to_string(), "進擊的巨人".to_string()],
    )
    .unwrap()
}

#[test]
fn an_alternate_title_leaves_the_final_season_its_own() {
    for (target, title) in [
        (
            16498,
            "[DBD-Raws][进击的巨人 最终季/Shingeki no Kyojin: The Final Season/進撃の巨人 The Final Season][01-28TV全集+完结篇+特典映像][1080P][BDRip][HEVC-10bit][简繁日双语外挂][FLAC][MKV](Attack on Titan The Final Season)",
        ),
        (
            20958,
            "[NC-Raws] 进击的巨人 The Final Season Part 2 / Kyojin F Part 2 - 04 (B-Global 1920x1080 AVC AAC MKV)",
        ),
        (
            20958,
            "[NC-Raws] 进击的巨人 The Final Season Part 2（泰配版） / Thai ver. - 01 (B-Global 1920x1080 HEVC AAC MKV)",
        ),
    ] {
        let v = identify(&aot_with_the_chinese_name(target), title);
        assert!(
            matches!(v, Verdict::Rival(_)),
            "{title} for {target}: {v:?}"
        );
    }
}

#[test]
fn an_alternate_title_leaves_the_final_seasons_first_part_its_own() {
    let title = "[BlurayDesuYo] Shingeki no Kyojin (The Final Season) - Part 1 (BD 1920x1080 x265 10bit FLAC)";
    let v = identify(&aot_with_the_chinese_name(131681), title);
    assert!(
        matches!(&v, Verdict::Rival(r) if r.entry == Some(110277)),
        "{v:?}"
    );
}

#[test]
fn a_part_named_beside_the_final_season_is_that_parts() {
    // The part in brackets of its own, or a word.
    for title in [
        "[7³ACG x Sakurato] Shingeki no Kyojin 進撃の巨人 The Final Season (Part.2) [BDRip 1080p x265 FLAC]",
        "[Marchi&NB] Shingeki no Kyojin, The Final Season [Part Two] - Bluray (Arabic Subtitle)",
    ] {
        let v = identify(&aot_with_the_chinese_name(110277), title);
        assert!(
            matches!(&v, Verdict::Rival(r) if r.entry == Some(131681)),
            "{title}: {v:?}"
        );
        let v = identify(&aot_with_the_chinese_name(131681), title);
        assert_eq!(v, Verdict::Target, "{title}");
    }
    // Refused for another season in the name of the part it is.
    let title = "[naiyas] Attack on Titan - Shingeki no Kyojin (The Final Season Part 2) - (WEBDL 1080p HEVC - 10 AAC Multiple Subtitle)";
    for target in [16498, 20958] {
        let v = identify(&aot_with_the_chinese_name(target), title);
        assert!(
            matches!(&v, Verdict::Rival(r) if r.entry == Some(131681)),
            "{target}: {v:?}"
        );
    }
    // A part no entry is named after is not the first one's either: RSS
    // hands a refused release to the entry the refusal names.
    let title =
        "[SubsPlease] Shingeki no Kyojin - The Final Season Part 3 - 02 (1080p) [49B60365].mkv";
    let v = identify(&aot_with_the_chinese_name(131681), title);
    assert!(
        !matches!(&v, Verdict::Rival(r) if r.entry == Some(110277)),
        "{v:?}"
    );
    // Both parts in one box.
    let title = "[Group] Shingeki no Kyojin (The Final Season Part 1+2) 01-28 [1080p]";
    for target in [110277, 131681] {
        let v = identify(&aot_with_the_chinese_name(target), title);
        assert_eq!(v, Verdict::Spans, "{target}");
    }
}

#[test]
fn an_alternate_title_does_not_make_the_final_season_its_later_parts() {
    // By the Chinese name every entry of the final season looks alike. The
    // numbers are the first part's.
    for (target, title) in [
        (
            146984,
            "[酷漫404][进击的巨人.最终季][1080P][WEB][02][日配][简中日特效字幕(内嵌+外挂)][MKV][字幕组招人內详]",
        ),
        (
            131681,
            "[酷漫404][进击的巨人.最终季][1080P][WEB][02][日配][简中日特效字幕(内嵌+外挂)][MKV][字幕组招人內详]",
        ),
        (
            131681,
            "[酷漫404][进击的巨人.最终季][1080P][WEB][01-16][日配][简日对白字幕+特效注解字幕(内嵌+外挂)][HEVC-10bit AAC][MKV][字幕组招人內详]",
        ),
    ] {
        let v = identify(&aot_with_the_chinese_name(target), title);
        assert!(
            matches!(&v, Verdict::Rival(r) if r.entry == Some(110277)),
            "{title}: {v:?}"
        );
        let v = identify(&aot_with_the_chinese_name(110277), title);
        assert!(!v.is_veto(), "{title}: {v:?}");
    }
    // The special's own, its full name in brackets.
    let title = "[台配] 进击的巨人 The Final Season 完结篇  (Attack on Titan: The Final Season - Kanketsu-hen) (Mandarin Chinese Dub) [繁字][CHT][國語][国语][中文配音][中配版] (Season 4 Part 3) (Shingeki no Kyojin) (進擊的巨人 完結篇)";
    let v = identify(&aot_with_the_chinese_name(146984), title);
    assert_eq!(v, Verdict::Target);
    // The second part's own: a number only it has, and its part.
    for title in [
        "[Group][进击的巨人.最终季][76][1080p]",
        "[Group][进击的巨人.最终季 Part 2][02][1080p]",
    ] {
        let v = identify(&aot_with_the_chinese_name(131681), title);
        assert!(!v.is_veto(), "{title}: {v:?}");
    }
}

#[test]
fn an_alternate_title_beside_the_series_name_keeps_the_final_seasons_parts_apart() {
    // (the alternate title, the entry it is set on, another part's release)
    for (alternate, target, title) in [
        // Part 1's sixteen episodes and part 2's twelve, for a special.
        (
            "Shingeki no Kyojin",
            146984,
            "[BlurayDesuYo] Shingeki no Kyojin (The Final Season) - Part 1 (BD 1920x1080 x265 10bit FLAC)",
        ),
        (
            "Shingeki no Kyojin",
            162314,
            "[ShouryuuReppa] Shingeki no Kyojin (The Final Season Part 2) 1080p [HEVC][x265][10bit][AAC]",
        ),
        // The other special's file.
        (
            "Shingeki no Kyojin",
            162314,
            "[Raze] Shingeki no Kyojin (Attack on Titan) - The Final Season Part 3 - Part 1 x265 10bit 1080p 143.8561fps.mkv",
        ),
        (
            "AoT",
            162314,
            "[SubsPlease] Shingeki no Kyojin - The Final Season Part 3 - 01 (1080p) [16A521B0].mkv",
        ),
        // Hand-written: part 1's pack, named like the DBD-Raws box.
        (
            "进击的巨人",
            131681,
            "[Group] 进击的巨人 最终季 / Shingeki no Kyojin The Final Season [01-16][1080p]",
        ),
        // The specials' files, for the twelve episodes of part 2.
        (
            "Shingeki no Kyojin",
            131681,
            "[SubsPlease] Shingeki no Kyojin - The Final Season Part 3 - 02 (1080p) [49B60365].mkv",
        ),
        (
            "Shingeki no Kyojin",
            131681,
            "[BDMV] Shingeki no Kyojin The Final Season Ep. 88-89 [ITA]",
        ),
        // Part 1's pack, dated by the year it began.
        (
            "Attack on Titan",
            131681,
            "Attack on Titan/Shingeki no Kyojin The Final Season/Season 4/S04 - 2020 1080p WEBRip 10bits x265-Rapta",
        ),
        // The first special's file, the second called what both are.
        (
            "Shingeki no Kyojin: The Final Season Part 3",
            162314,
            "[Raze] Shingeki no Kyojin (Attack on Titan) - The Final Season Part 3 - Part 1 x265 10bit 1080p 143.8561fps.mkv",
        ),
    ] {
        let graph: FranchiseGraph = serde_json::from_str(include_str!(
            "../../../tests/fixtures/franchises/shingeki-no-kyojin.json"
        ))
        .unwrap();
        let franchise = graph.build(target, &[alternate.to_string()]).unwrap();
        let v = identify(&franchise, title);
        assert!(v != Verdict::Target, "{alternate} on {target}: {title}");
    }
}

#[test]
fn an_alternate_title_leaves_each_part_of_the_final_season_its_own_releases() {
    let graph: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../tests/fixtures/franchises/shingeki-no-kyojin.json"
    ))
    .unwrap();
    for alternate in [
        "Shingeki no Kyojin",
        "Attack on Titan",
        "Attack on Titan Season 4",
        "Attack on Titan Final Season",
    ] {
        for (target, title) in [
            (
                110277,
                "[BlurayDesuYo] Shingeki no Kyojin (The Final Season) - Part 1 (BD 1920x1080 x265 10bit FLAC)",
            ),
            (
                131681,
                "[ShouryuuReppa] Shingeki no Kyojin (The Final Season Part 2) 1080p [HEVC][x265][10bit][AAC]",
            ),
            (
                131681,
                "[Anime Time] Attack on Titan (Season 4) Part 2 [Dual Audio][BD][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch] Shingeki No Kyojin The Final Season",
            ),
            (
                146984,
                "[SubsPlease] Shingeki no Kyojin - The Final Season Part 3 - 01 (1080p) [16A521B0].mkv",
            ),
            (
                162314,
                "Attack.on.Titan/Shingeki.no.Kyojin.The.Final.Season.Part.4.The.Final.Chapters.Special.2.1080p.CR.WEBRip.x264-Rapta",
            ),
        ] {
            let franchise = graph.build(target, &[alternate.to_string()]).unwrap();
            let v = identify(&franchise, title);
            assert_eq!(v, Verdict::Target, "{alternate} on {target}: {title}");
        }
    }
}

/// Prowlarr's `S01` behind the words is no word on the season: they are.
#[test]
fn an_added_first_season_tag_does_not_hide_the_final_season() {
    let mut show = graph(
        &[
            tv(1, "Hoshi no Umi", "Sea of Stars", 25, 2013),
            tv(
                2,
                "Hoshi no Umi Season 2",
                "Sea of Stars Season 2",
                12,
                2017,
            ),
            tv(
                3,
                "Hoshi no Umi: The Final Season",
                "Sea of Stars Final Season",
                16,
                2021,
            ),
        ],
        &[(2, 1), (3, 2)],
    );
    show.tvdb = [(1, 1), (2, 2), (3, 3)]
        .into_iter()
        .map(|(id, season)| TvdbRow {
            id,
            tvdb_id: 9,
            season,
            episode_offset: Some(0),
        })
        .collect();
    for title in [
        "[Group] Hoshi no Umi: The Final Season S01 [BD 1080p]",
        "[Group] Hoshi no Umi (The Final Season) S01 [BD 1080p]",
        "[Group] Hoshi no Umi The Final Season S01  - 01 ~ 16 [1080p]",
    ] {
        for other in [1, 2] {
            let v = verdict(&show, other, title);
            assert!(
                matches!(&v, Verdict::Rival(r) if r.entry == Some(3)),
                "{title} for {other}: {v:?}"
            );
        }
        assert_eq!(verdict(&show, 3, title), Verdict::Target, "{title}");
    }
}

#[test]
fn a_running_series_titled_with_its_year_keeps_a_later_years_releases() {
    // A real pack of 2026 (nyaa 2118493), and the series is still airing.
    let mut g = graph(&[tv(8687, "Doraemon (2005)", "Doraemon", 0, 2005)], &[]);
    g.nodes[0].episodes = None;
    let pack = "[Ommex] Doraemon Winter 2026 (Episode 897-908) English Subbed Batch";
    assert_eq!(verdict(&g, 8687, pack), Verdict::Target);
    let episode = "[Group] Pocket Monsters (2025) - 120 (1080p)";
    assert_eq!(verdict(&horizons(), 158871, episode), Verdict::Target);
    // An earlier year is still another show's.
    let earlier = "[Pokefans] Pocket Monsters (2019) 01-40";
    assert_other_show(
        verdict(&horizons(), 158871, earlier),
        "Pocket Monsters (2019)",
    );
}

#[test]
fn a_first_season_tag_on_a_pack_does_not_hide_whose_it_is() {
    let g = four_seasons();
    let arc = "[Group] Example Show S01 - Long Road (01-24) [1080p]";
    for target in [1, 2, 5, 6] {
        assert_rival(verdict(&g, target, arc), 3, Tier::Structure);
    }
    for target in [3, 4] {
        assert!(!verdict(&g, target, arc).is_veto(), "{target}");
    }
}

/// Two series of one name, as every group but AniList may number them.
fn numbered_sequel(first: &'static str, sequel: &'static str) -> FranchiseGraph {
    graph(
        &[
            tv(1, first, first, 24, 2020),
            tv(2, sequel, sequel, 12, 2023),
        ],
        &[(2, 1)],
    )
}

#[test]
fn the_number_a_name_ends_in_is_the_season() {
    let g = numbered_sequel("First Show", "First Show 2nd Season");
    for title in [
        "[Group] First Show 2 - 01 (1080p)",
        "[Group][First Show 2][01][1080p][JPSC].mp4",
        "[Group] First Show 2 - 01 ~ 12 [1080p] [BATCH]",
        "[Group] First Show 2 (01-12) [1080p]",
        "[Group] First Show 2 [BD 1080p] [Batch]",
    ] {
        assert_rival(verdict(&g, 1, title), 2, Tier::Structure);
        assert_eq!(verdict(&g, 2, title), Verdict::Target, "{title}");
    }
    // A sequel numbered in another way is the same season.
    let roman = numbered_sequel("First Show", "First Show II");
    let title = "[Group] First Show 2 - 01 (1080p)";
    assert_rival(verdict(&roman, 1, title), 2, Tier::Structure);
    assert_eq!(verdict(&roman, 2, title), Verdict::Target);
}

/// British releases count a season as a series.
#[test]
fn a_series_number_after_the_name_is_the_season() {
    let g = graph(
        &[
            tv(
                1575,
                "Code Geass: Hangyaku no Lelouch",
                "Code Geass: Lelouch of the Rebellion",
                25,
                2006,
            ),
            tv(
                2904,
                "Code Geass: Hangyaku no Lelouch R2",
                "Code Geass: Lelouch of the Rebellion R2",
                25,
                2008,
            ),
        ],
        &[(2904, 1575)],
    );
    let title = "[Baka-Subs] Code Geass Series 2 Episode 01";
    assert!(verdict(&g, 1575, title).is_veto());
    assert!(!verdict(&g, 2904, title).is_veto());
    let first = "[Group] Code Geass Episode 01";
    assert!(!verdict(&g, 1575, first).is_veto());
}

#[test]
fn a_season_the_franchise_lacks_is_still_not_the_first() {
    let alone = graph(&[tv(1, "First Show", "First Show", 24, 2020)], &[]);
    let v = verdict(&alone, 1, "[Group] First Show 2 - 01 (1080p)");
    assert!(
        matches!(&v, Verdict::Rival(r) if r.entry.is_none() && r.title == "First Show 2"),
        "{v:?}"
    );
    // A number too high for a season is more likely the pack's first
    // episode.
    let pack = "[Group] First Show 11 - 20 [Batch]";
    assert_eq!(verdict(&alone, 1, pack), Verdict::Target);
}

/// Groups pad an episode, not a season.
#[test]
fn a_padded_number_after_the_name_is_a_packs_first_episode() {
    let g = numbered_sequel("First Show", "First Show 2nd Season");
    for title in [
        "[Group] First Show 02 - 04 [BD]",
        "[Group] First Show 05 - 08 [BD]",
    ] {
        assert_eq!(verdict(&g, 1, title), Verdict::Target, "{title}");
    }
}

#[test]
fn a_number_of_the_entrys_own_name_is_no_season() {
    let g = graph(&[tv(1177, "Alien 9", "Alien 9", 4, 2001)], &[]);
    let title = "[Group] Alien 9 - 03 [DVD]";
    assert_eq!(verdict(&g, 1177, title), Verdict::Target);

    let g = numbered_sequel("Digimon Adventure", "Digimon Adventure 02");
    let title = "[Group] Digimon Adventure 02 - 03 (1080p)";
    assert_eq!(verdict(&g, 2, title), Verdict::Target);
    assert!(verdict(&g, 1, title).is_veto());

    let g = graph(
        &[
            tv(21507, "Mob Psycho 100", "Mob Psycho 100", 12, 2016),
            tv(101338, "Mob Psycho 100 II", "Mob Psycho 100 II", 13, 2019),
        ],
        &[(101338, 21507)],
    );
    let first = "[Group] Mob Psycho 100 - 01 [1080p]";
    assert_eq!(verdict(&g, 21507, first), Verdict::Target);
    let second = "[Group] Mob Psycho 100 2 - 01 [1080p]";
    assert_rival(verdict(&g, 21507, second), 101338, Tier::Structure);
}

/// `Hataraku Maou-sama!!` has no part in its name, and its sequel is the
/// second part of the same season.
#[test]
fn a_series_continued_by_its_second_part_is_the_first() {
    let g = graph(
        &[
            tv(
                130592,
                "Hataraku Maou-sama!!",
                "The Devil is a Part-Timer! Season 2",
                12,
                2022,
            ),
            tv(
                155168,
                "Hataraku Maou-sama!! 2nd Season",
                "The Devil is a Part-Timer! Season 2 Part 2",
                12,
                2023,
            ),
        ],
        &[(155168, 130592)],
    );
    let second = "[Erai-raws] Hataraku Maou-sama!! Part 2 - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][ITA][RUS]";
    assert_rival(verdict(&g, 130592, second), 155168, Tier::Structure);
    assert_eq!(verdict(&g, 155168, second), Verdict::Target);
    let first = "[Erai-raws] Hataraku Maou-sama!! - 05 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][FRE][RUS]";
    assert_eq!(verdict(&g, 130592, first), Verdict::Target);
}

#[test]
fn a_word_only_a_relative_writes_apart_is_the_same_word() {
    let mut g = graph(
        &[
            tv(134732, "Aoashi", "Aoashi", 24, 2022),
            tv(191788, "Aoashi 2nd Season", "Aoashi Season 2", 24, 2026),
        ],
        &[(191788, 134732)],
    );
    let of = |g: &FranchiseGraph| g.build(191788, &[]).unwrap();
    assert_eq!(respelled(&of(&g), "Aoashi 2nd Season"), None);
    g.nodes[0].synonyms = vec!["Ao Ashi - Playmaker".to_string()];
    assert_eq!(
        respelled(&of(&g), "Aoashi 2nd Season").as_deref(),
        Some("ao ashi 2nd Season")
    );
    assert_eq!(respelled(&of(&g), "Another Show"), None);
    let second = "[SubsPlease] Ao Ashi S2 - 12 (480p) [166B9FF3].mkv";
    assert_eq!(verdict(&g, 191788, second), Verdict::Target);
    assert!(verdict(&g, 134732, second).is_veto());
    // The first season's, under either spelling.
    for title in [
        "[Group] Ao Ashi - 12 [1080p].mkv",
        "[Group] Aoashi - 12 [1080p].mkv",
    ] {
        assert_eq!(verdict(&g, 134732, title), Verdict::Target, "{title}");
        assert!(verdict(&g, 191788, title).is_veto(), "{title}");
    }
}

#[test]
fn a_relatives_file_is_told_by_a_name_written_apart() {
    let mut g = graph(
        &[
            tv(4898, "Kuroshitsuji", "Black Butler", 24, 2008),
            tv(179054, "Kuroshitsuji: Midori no Majo-hen", "", 13, 2025),
        ],
        &[(179054, 4898)],
    );
    let episodes = |name: &str| -> Vec<String> {
        (1..=13)
            .map(|n| format!("[Group] {name} - {n:02} [1080p].mkv"))
            .collect()
    };
    let own = episodes("Kuroshitsuji");
    let arc = episodes("Kuroshitsuji - Midori no Majo-hen");
    for synonym in [None, Some("Kuro Shitsuji".to_string())] {
        g.nodes[1].synonyms = synonym.into_iter().collect();
        let first = g.build(4898, &[]).unwrap();
        assert!(another_series_by_name(&first, &arc[4]).is_some());
        assert!(another_series_by_name(&first, &own[4]).is_none());
        let owners = files_of_other_entries(&first, &[&own[..], &arc[..]].concat(), "", None);
        let owners = owners.files;
        assert!(owners[..13].iter().all(Option::is_none), "{owners:?}");
        assert!(
            owners[13..]
                .iter()
                .all(|o| matches!(o, Some(FileOwner::Entry(e)) if e.id == 179054)),
            "{owners:?}"
        );
    }
}
