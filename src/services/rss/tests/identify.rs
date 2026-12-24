//! The matcher's winner goes through `identify`: another entry of its
//! franchise that fits the release better takes it when it is a tracked
//! series the release also matches, and nothing does otherwise.

use super::super::*;
use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode, OffsetRow, TvdbRow};

fn series(id: i64, anilist_id: i64, title: &str, episodes: i32, year: i32) -> series::Series {
    series::Series {
        is_adult: false,
        id,
        anilist_id,
        mal_id: None,
        title: title.to_string(),
        title_romaji: title.to_string(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        episodes: Some(episodes),
        season_year: Some(year),
        end_year: Some(year),
        folder_name: title.to_string(),
        monitor_mode: "all".to_string(),
        allow_upgrades: true,
        allow_pt_upgrades: false,
        custom_query_tokens: String::new(),
        restrict_to_uploader: String::new(),
        alternate_titles: String::new(),
        only_groups: String::new(),
        cumulative_prior_episodes: 0,
        cumulative_offset_source: String::new(),
        cumulative_offset_season: None,
        cumulative_offset_season_prior: None,
        episode_numbering: String::new(),
        monitor_mode_manual_override: false,
        user_score: None,
        added_at: String::new(),
    }
}

fn item(title: &str) -> RssItem {
    let fields = release_title::release_fields(title);
    RssItem {
        usenet: None,
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: fields.group,
        resolution: fields.resolution,
        is_batch: fields.is_batch,
        categories: Vec::new(),
        posted: None,
        size_bytes: 0,
        source: RssSource::Nyaa,
    }
}

fn node(id: i64, romaji: &str, format: &str, episodes: i32, year: i32) -> GraphNode {
    GraphNode {
        id,
        title_romaji: romaji.to_string(),
        format: format.to_string(),
        episodes: Some(episodes),
        season_year: Some(year),
        end_year: Some(year),
        ..GraphNode::default()
    }
}

/// Jujutsu Kaisen (113415) and its third season (172463).
fn jjk() -> FranchiseGraph {
    FranchiseGraph {
        nodes: vec![
            node(113415, "Jujutsu Kaisen", "TV", 24, 2020),
            node(
                172463,
                "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
                "TV",
                12,
                2026,
            ),
        ],
        edges: vec![GraphEdge {
            from: 172463,
            to: 113415,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    }
}

fn meta(row: &series::Series, graph: &FranchiseGraph) -> SeriesMeta {
    let franchise = graph.build(row.anilist_id, &[]).map(Arc::new);
    SeriesMeta::from_series(row).with_franchise(franchise)
}

const SEQUEL_RELEASE: &str = "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08 [1080p CR WEB-DL AVC AAC][MultiSub][96DFDC37]";

#[test]
fn a_release_the_franchise_gives_an_untracked_entry_matches_nothing() {
    let first = series(1, 113415, "Jujutsu Kaisen", 24, 2020);
    let all = vec![meta(&first, &jjk())];
    // The release names the first season and no more, by its absolute
    // number: the plain matcher takes it for the first season...
    let release = item("[Group] Jujutsu Kaisen - 06 (2026) (1080p) [ABCD1234].mkv");
    assert!(best_series_match(&release, &all).is_some_and(|m| m.series.id == 1));
    // ...the franchise says the year is the untracked third season's.
    match identified_series_match(&release, &all) {
        SeriesMatch::LooksLike { winner, rival } => {
            assert_eq!(winner.series.id, 1);
            assert_eq!(rival.entry, Some(172463));
        }
        _ => panic!("expected the third season to be named"),
    }
    // A release under the third season's own name names more than the
    // first season, so the matcher gives it to no row at all.
    assert!(best_series_match(&item(SEQUEL_RELEASE), &all).is_none());
    // The first season's own releases still match.
    assert!(
        identified_series_match(&item("[Group] Jujutsu Kaisen - 06 (1080p)"), &all)
            .found()
            .is_some_and(|m| m.series.id == 1)
    );
}

#[test]
fn a_tracked_rival_takes_the_release() {
    let first = series(1, 113415, "Jujutsu Kaisen", 24, 2020);
    let third = series(
        2,
        172463,
        "Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen",
        12,
        2026,
    );
    let graph = jjk();
    let all = vec![meta(&first, &graph), meta(&third, &graph)];
    // Under its own name the third season takes the release outright:
    // it names more than the first season.
    let found = best_series_match(&item(SEQUEL_RELEASE), &all).expect("its own name");
    assert_eq!(found.series.id, 2);
    assert_eq!(found.resolved_eps.iter().copied().collect::<Vec<_>>(), [8]);

    // Two rows one name fits: Fruits Basket and its 2019 remake. The
    // oldest row wins the tie...
    let original = series(1, 120, "Fruits Basket", 26, 2001);
    let remake = series(2, 105334, "Fruits Basket (2019)", 25, 2019);
    let graph = FranchiseGraph {
        nodes: vec![
            node(120, "Fruits Basket", "TV", 26, 2001),
            node(105334, "Fruits Basket (2019)", "TV", 25, 2019),
        ],
        edges: vec![GraphEdge {
            from: 120,
            to: 105334,
            relation: "ALTERNATIVE".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let all = vec![meta(&original, &graph), meta(&remake, &graph)];
    let release = item("[Leopard-Raws] Fruits Basket (2019) - 25 END (TX 1280x720 x264 AAC).mp4");
    assert!(best_series_match(&release, &all).is_some_and(|m| m.series.id == 1));
    // ...and the remake, whose year it is, takes it from there.
    let found = identified_series_match(&release, &all)
        .found()
        .expect("the remake takes it");
    assert_eq!(found.series.id, 2);
    assert_eq!(found.resolved_eps.iter().copied().collect::<Vec<_>>(), [25]);
}

#[test]
fn a_year_only_the_remake_fits_drops_the_release_for_the_original() {
    let original = series(1, 120, "Fruits Basket", 26, 2001);
    let graph = FranchiseGraph {
        nodes: vec![
            node(120, "Fruits Basket", "TV", 26, 2001),
            node(105334, "Fruits Basket (2019)", "TV", 25, 2019),
        ],
        edges: vec![GraphEdge {
            from: 120,
            to: 105334,
            relation: "ALTERNATIVE".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let all = vec![meta(&original, &graph)];
    let remake = item("[Leopard-Raws] Fruits Basket (2019) - 25 END (TX 1280x720 x264 AAC).mp4");
    assert!(matches!(
        identified_series_match(&remake, &all),
        SeriesMatch::LooksLike { .. }
    ));
    // The history reads it the same way.
    let mut history = CanonicalHistory::default();
    history.insert_title(&remake.title, &all);
    assert!(history.items.is_empty());
    // The original's own releases still match.
    assert!(
        identified_series_match(&item("[Group] Fruits Basket - 25 [DVD]"), &all)
            .found()
            .is_some()
    );
}

#[test]
fn without_a_franchise_the_matcher_is_unchanged() {
    let first = series(1, 113415, "Jujutsu Kaisen", 24, 2020);
    let all = vec![SeriesMeta::from_series(&first)];
    let release = item(SEQUEL_RELEASE);
    assert_eq!(
        identified_series_match(&release, &all)
            .found()
            .map(|m| m.series.id),
        best_series_match(&release, &all).map(|m| m.series.id)
    );
}

/// Kaguya-sama's first two seasons: English titles that clean to the
/// same name (`Kaguya-sama: Love is War` and `... Love is War?`), and
/// both fit an episode 5.
fn kaguya() -> FranchiseGraph {
    let node = |id, romaji: &str, english: &str, year| GraphNode {
        title_english: english.to_string(),
        ..node(id, romaji, "TV", 12, year)
    };
    FranchiseGraph {
        nodes: vec![
            node(
                101921,
                "Kaguya-sama wa Kokurasetai: Tensai-tachi no Renai Zunousen",
                "Kaguya-sama: Love is War",
                2019,
            ),
            node(
                112641,
                "Kaguya-sama wa Kokurasetai?: Tensai-tachi no Renai Zunousen",
                "Kaguya-sama: Love is War?",
                2020,
            ),
        ],
        edges: vec![GraphEdge {
            from: 112641,
            to: 101921,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    }
}

#[test]
fn a_release_two_tracked_series_fit_alike_goes_to_neither() {
    let mut first = series(
        1,
        101921,
        "Kaguya-sama wa Kokurasetai: Tensai-tachi no Renai Zunousen",
        12,
        2019,
    );
    first.title_english = "Kaguya-sama: Love is War".to_string();
    let mut second = series(
        2,
        112641,
        "Kaguya-sama wa Kokurasetai?: Tensai-tachi no Renai Zunousen",
        12,
        2020,
    );
    second.title_english = "Kaguya-sama: Love is War?".to_string();
    let graph = kaguya();
    let release = item("[Group] Kaguya-sama - Love is War - 05 [1080p].mkv");

    // One of them tracked: the tie is with an entry the library doesn't
    // have, and the release is the tracked season's.
    let alone = vec![meta(&first, &graph)];
    assert!(
        identified_series_match(&release, &alone)
            .found()
            .is_some_and(|m| m.series.id == 1)
    );

    // Both tracked: Sonarr's ambiguous release.
    let both = vec![meta(&first, &graph), meta(&second, &graph)];
    assert!(best_series_match(&release, &both).is_some());
    match identified_series_match(&release, &both) {
        SeriesMatch::Tied { reason, .. } => {
            assert!(reason.starts_with("Fits Kaguya-sama"), "{reason}");
            assert!(reason.ends_with("also in the library"), "{reason}");
        }
        _ => panic!("expected the release to fit both tracked seasons"),
    }
}

/// Another film of the same name, from a general indexer's Movies: a
/// year the film cannot have keeps the release from it, as RSS and
/// autobrr read it. A year either side of the film's is its own.
#[test]
fn a_film_dated_another_year_is_not_the_librarys_film() {
    let mut film = series(1, 16662, "Kaze Tachinu", 1, 2013);
    film.title_english = "The Wind Rises".to_string();
    film.format = "MOVIE".to_string();
    let graph = FranchiseGraph {
        nodes: vec![GraphNode {
            title_english: "The Wind Rises".to_string(),
            ..node(16662, "Kaze Tachinu", "MOVIE", 1, 2013)
        }],
        ..FranchiseGraph::default()
    };
    let all = vec![meta(&film, &graph)];
    let episodes = |title: &str| {
        let mut eps: Vec<i32> = identified_series_match(&item(title), &all)
            .found()
            .map(|m| m.resolved_eps.iter().copied().collect())
            .unwrap_or_default();
        eps.sort_unstable();
        eps
    };
    for title in [
        "The Wind Rises 1976 1080p WEB-DL AAC2.0 H.264-NOGRP",
        "The.Wind.Rises.2019.1080p.BluRay.x264-GRP",
    ] {
        assert_eq!(episodes(title), Vec::<i32>::new(), "{title}");
    }
    for title in [
        "The.Wind.Rises.2013.1080p.BluRay.x264-GRP",
        "The.Wind.Rises.2014.1080p.BluRay.x264-GRP",
        "[Group] Kaze Tachinu [BD 1080p]",
    ] {
        assert_eq!(episodes(title), vec![1], "{title}");
    }
}

/// AniList's 1997 Pocket Monsters and, in a graph of its own, the 2023
/// series: AniList links them by no edge the franchise walk takes.
fn pocket_monsters() -> [(series::Series, FranchiseGraph); 2] {
    let alone = |node: GraphNode| FranchiseGraph {
        nodes: vec![node],
        ..FranchiseGraph::default()
    };
    let mut original = series(14, 527, "Pocket Monsters", 276, 1997);
    original.title_english = "Pokémon".to_string();
    original.end_year = Some(2002);
    let mut original_node = node(527, "Pocket Monsters", "TV", 276, 1997);
    original_node.title_english = "Pokémon".to_string();
    original_node.end_year = Some(2002);
    let mut horizons = series(15, 158871, "Pocket Monsters (2023)", 162, 2023);
    horizons.title_english = "Pokémon Horizons: The Series".to_string();
    horizons.end_year = Some(2026);
    let mut horizons_node = node(158871, "Pocket Monsters (2023)", "TV", 162, 2023);
    horizons_node.title_english = "Pokémon Horizons: The Series".to_string();
    horizons_node.end_year = Some(2026);
    [
        (original, alone(original_node)),
        (horizons, alone(horizons_node)),
    ]
}

const HORIZONS_RELEASES: &[(&str, std::ops::RangeInclusive<i32>)] = &[
    (
        "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
        161..=161,
    ),
    (
        "[Some-Stuffs] Pocket Monsters (2023) 157 (1080p) v2 [CE2064AE]",
        157..=157,
    ),
    (
        "[NanakoRaws] Pocket Monsters (2023) - 056 (1080p).mkv (include JPsub)",
        56..=56,
    ),
    (
        "[Some-Stuffs] Pocket Monsters (2023) 137-150 (1080p) [Mini-Batch]",
        137..=150,
    ),
];

#[test]
fn a_later_shows_release_is_not_the_ended_series_of_that_name() {
    let [(original, graph), _] = pocket_monsters();
    let all = vec![meta(&original, &graph)];
    for (title, _) in HORIZONS_RELEASES {
        // The name alone fits the 1997 series...
        assert!(
            best_series_match(&item(title), &all).is_some_and(|m| m.series.id == 14),
            "{title}"
        );
        // ...the year does not.
        match identified_series_match(&item(title), &all) {
            SeriesMatch::LooksLike { rival, .. } => {
                assert_eq!(rival.title, "Pocket Monsters (2023)", "{title}")
            }
            _ => panic!("taken for the 1997 series: {title}"),
        }
    }
    let own = item("[Group] Pocket Monsters - 161 [480p]");
    assert!(
        identified_series_match(&own, &all)
            .found()
            .is_some_and(|m| m.series.id == 14)
    );
}

#[test]
fn a_tracked_series_of_the_titles_year_takes_the_release() {
    let [(original, graph), (horizons, horizons_graph)] = pocket_monsters();
    let all = vec![meta(&original, &graph), meta(&horizons, &horizons_graph)];
    for (title, episodes) in HORIZONS_RELEASES {
        let found = identified_series_match(&item(title), &all)
            .found()
            .unwrap_or_else(|| panic!("no series took {title}"));
        assert_eq!(found.series.id, 15, "{title}");
        assert_eq!(found.alias_score, 1.0, "{title}");
        assert_eq!(found.resolved_eps, episodes.clone().collect(), "{title}");
    }
    // The same once the 1997 series' chain is cached up to an untracked
    // entry of 2023 that fits the lower numbers.
    let mut chain = graph.clone();
    chain.nodes.push(node(
        158870,
        "Pocket Monsters: Mezase Pokémon Master",
        "TV",
        11,
        2023,
    ));
    chain.edges.push(GraphEdge {
        from: 158870,
        to: 527,
        relation: "PREQUEL".to_string(),
    });
    let cached = vec![meta(&original, &chain), meta(&horizons, &horizons_graph)];
    for (title, episode) in [
        ("[Some-Stuffs] Pocket Monsters (2023) 005 (1080p)", 5),
        (
            "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
            161,
        ),
    ] {
        let found = identified_series_match(&item(title), &cached)
            .found()
            .unwrap_or_else(|| panic!("no series took {title}"));
        assert_eq!(found.series.id, 15, "{title}");
        assert_eq!(found.resolved_eps, HashSet::from([episode]), "{title}");
    }
    // That 2023 entry does not take them in the 2023 series' place.
    let mezase = series(
        16,
        158870,
        "Pocket Monsters: Mezase Pokémon Master",
        11,
        2023,
    );
    let spin_off = vec![meta(&original, &chain), meta(&mezase, &chain)];
    for title in [
        "[Some-Stuffs] Pocket Monsters (2023) 005 (1080p)",
        "[Some-Stuffs] Pocket Monsters (2023) 161 (1080p) [5E78C435]",
    ] {
        assert!(
            identified_series_match(&item(title), &spin_off)
                .found()
                .is_none_or(|m| m.alias_score < 1.0),
            "{title}"
        );
    }
    // A third show of the name, of a year no row has, is nobody's.
    assert!(matches!(
        identified_series_match(
            &item("[Some-Stuffs] Pocket Monsters (2019) (1080p) 001-070 [Mini-Batch]"),
            &all
        ),
        SeriesMatch::LooksLike { .. }
    ));
    // With no year in the title the 1997 series keeps its own, whichever of
    // the two was added first.
    let own = item("[Group] Pocket Monsters - 161 [480p]");
    let mut added_later = original.clone();
    added_later.id = 17;
    let later = vec![meta(&added_later, &graph), meta(&horizons, &horizons_graph)];
    for (rows, id) in [(&all, 14), (&later, 17)] {
        assert_eq!(
            identified_series_match(&own, rows)
                .found()
                .map(|m| m.series.id),
            Some(id)
        );
    }
}

/// The Devil is a Part-Timer!'s 2022 and 2023 cours, one season of 24 to
/// the groups and TVDB, with the 2013 series before them.
fn maou_sama() -> FranchiseGraph {
    let node = |id, romaji: &str, english: &str, episodes, year, synonyms: &[&str]| GraphNode {
        title_english: english.to_string(),
        synonyms: synonyms.iter().map(|s| s.to_string()).collect(),
        ..node(id, romaji, "TV", episodes, year)
    };
    let tvdb = |id, season, before| TvdbRow {
        id,
        tvdb_id: 267435,
        season,
        episode_offset: Some(before),
    };
    let prequel = |from, to| GraphEdge {
        from,
        to,
        relation: "PREQUEL".to_string(),
    };
    FranchiseGraph {
        nodes: vec![
            node(
                15809,
                "Hataraku Maou-sama!",
                "The Devil is a Part-Timer!",
                13,
                2013,
                &[],
            ),
            node(
                130592,
                "Hataraku Maou-sama!!",
                "The Devil is a Part-Timer! Season 2",
                12,
                2022,
                &["Hataraku Maou-sama! 2nd Season"],
            ),
            node(
                155168,
                "Hataraku Maou-sama!! 2nd Season",
                "The Devil is a Part-Timer! Season 2 (Sequel)",
                12,
                2023,
                &[],
            ),
        ],
        edges: vec![prequel(130592, 15809), prequel(155168, 130592)],
        tvdb: vec![tvdb(15809, 1, 0), tvdb(130592, 2, 0), tvdb(155168, 2, 12)],
        ..FranchiseGraph::default()
    }
}

#[test]
fn a_second_cours_running_number_is_not_the_first_cours_episode() {
    let row = |id, anilist_id, romaji: &str, english: &str, year, before| {
        let mut row = series(id, anilist_id, romaji, 12, year);
        row.title_english = english.to_string();
        row.cumulative_prior_episodes = before;
        row
    };
    let first = row(
        1,
        130592,
        "Hataraku Maou-sama!!",
        "The Devil is a Part-Timer! Season 2",
        2022,
        13,
    );
    let second = row(
        2,
        155168,
        "Hataraku Maou-sama!! 2nd Season",
        "The Devil is a Part-Timer! Season 2 (Sequel)",
        2023,
        12,
    );
    let graph = maou_sama();
    let alone = vec![meta(&first, &graph)];
    let both = vec![meta(&first, &graph), meta(&second, &graph)];
    let taken = |title: &str, all: &[SeriesMeta]| {
        identified_series_match(&item(title), all).found().map(|m| {
            let mut episodes: Vec<i32> = m.resolved_eps.iter().copied().collect();
            episodes.sort_unstable();
            (m.series.id, episodes)
        })
    };
    // Counted over every season, 22 is the first cour's 9.
    for title in [
        "[Chihiro] Hataraku Maou-sama!! 22 [1080p Hi10P AAC][4ADF2D98].mkv",
        "[Anime Time] Hataraku Maou-sama!! - 14 [1080p][HEVC 10bit x265][AAC][Multi Sub] [Weekly] (The Devil is a Part-Timer! Season 2)",
        "[SubsPlease] Hataraku Maou-sama S2 - 14 (1080p) [6BCA86F4].mkv",
    ] {
        assert_eq!(taken(title, &alone), None, "{title}");
        // Never the first cour's, with both in the library either.
        assert!(
            taken(title, &both).is_none_or(|(id, _)| id == 2),
            "{title}: {:?}",
            taken(title, &both)
        );
    }
    for title in [
        "[Chihiro] Hataraku Maou-sama!! 05 [1080p Hi10P AAC][ABCD1234].mkv",
        "[SubsPlease] Hataraku Maou-sama S2 - 05 (1080p) [D793F956].mkv",
    ] {
        assert_eq!(taken(title, &alone), Some((1, vec![5])), "{title}");
        assert_eq!(taken(title, &both), Some((1, vec![5])), "{title}");
    }
}

/// A first cour with an episode 0: AniList counts 13 episodes, the groups
/// number them 0 to 12, and 13 is the second cour's first.
#[test]
fn a_cour_with_an_episode_0_leaves_13_to_the_next_one() {
    // (franchise, the first cour and its offset, the second, `- 13`, a
    // title of the first cour's episode 5)
    let cases = [
        (
            include_str!("../../../../tests/fixtures/franchises/mushoku-tensei.json"),
            (146065, 23),
            166873,
            "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
            "[SubsPlease] Mushoku Tensei S2 - 05 (1080p) [E691CDB3].mkv",
        ),
        (
            include_str!("../../../../tests/fixtures/franchises/fate-zero.json"),
            (19603, 25),
            20792,
            "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 13 [1080p].mkv",
            "[HorribleSubs] Fate Stay Night - Unlimited Blade Works - 05 [1080p].mkv",
        ),
        (
            include_str!("../../../../tests/fixtures/franchises/tales-of-zestiria.json"),
            (21221, 0),
            97645,
            "[HorribleSubs] Tales of Zestiria the X - 13 [1080p].mkv",
            "[HorribleSubs] Tales of Zestiria the X - 05 [1080p].mkv",
        ),
    ];
    // Each with the episode 0 left out, and as AniList counts it: what a
    // library's caches hold while the mappings are not loaded.
    let as_counted = |mut graph: FranchiseGraph| {
        for node in &mut graph.nodes {
            let Some(count) = node.counted_with_zero.take() else {
                continue;
            };
            node.episodes = Some(count);
            for row in graph.tvdb.iter_mut().filter(|r| r.id == node.id) {
                row.episode_offset = row.episode_offset.map(|o| o - 1);
            }
        }
        graph
    };
    let cases = cases
        .into_iter()
        .flat_map(|(json, first, second, next, own)| {
            let graph: FranchiseGraph = serde_json::from_str(json).unwrap();
            [as_counted(graph.clone()), graph].map(|graph| (graph, first, second, next, own))
        });
    for (graph, (first, before), second, next, own) in cases {
        let row = |id, anilist_id, before| {
            let node = graph.nodes.iter().find(|n| n.id == anilist_id).unwrap();
            let mut row = series(
                id,
                anilist_id,
                &node.title_romaji,
                node.episodes.unwrap(),
                node.season_year.unwrap(),
            );
            row.title_english = node.title_english.clone();
            row.cumulative_prior_episodes = before;
            row
        };
        let first = row(1, first, before);
        // Where TVDB has the second cour, as its row stores it.
        let placed = graph.tvdb.iter().find(|r| r.id == second).unwrap();
        let mut second = row(2, second, 12);
        second.cumulative_offset_season = Some(placed.season);
        second.cumulative_offset_season_prior = placed.episode_offset;
        let taken = |title: &str, tracked: &[&series::Series]| {
            let all: Vec<SeriesMeta> = tracked.iter().map(|s| meta(s, &graph)).collect();
            identified_series_match(&item(title), &all)
                .found()
                .map(|m| {
                    let mut episodes: Vec<i32> = m.resolved_eps.iter().copied().collect();
                    episodes.sort_unstable();
                    (m.series.id, episodes)
                })
        };
        assert_eq!(taken(next, &[&first]), None, "{next}");
        let found = Some((2, vec![1]));
        assert_eq!(taken(next, &[&second]), found, "{next}");
        assert_eq!(taken(next, &[&first, &second]), found, "{next}");
        assert_eq!(taken(own, &[&first]), Some((1, vec![5])), "{own}");
        assert_eq!(taken(own, &[&second]), None, "{own}");
    }
}

/// The 1996 Rurouni Kenshin tracked, its 2023 remake and the remake's
/// second season not. `hydrated`: whether the caches hold the remake's own
/// relations yet, which name the second season.
fn kenshin(hydrated: bool) -> Vec<SeriesMeta> {
    let edge = |from, to, relation: &str| GraphEdge {
        from,
        to,
        relation: relation.to_string(),
    };
    let name = "Rurouni Kenshin: Meiji Kenkaku Romantan";
    let mut graph = FranchiseGraph {
        nodes: vec![
            node(45, name, "TV", 94, 1996),
            node(142877, &format!("{name} (2023)"), "TV", 24, 2023),
        ],
        edges: vec![edge(45, 142877, "ALTERNATIVE")],
        ..FranchiseGraph::default()
    };
    if hydrated {
        graph.nodes.push(node(
            171637,
            &format!("{name} - Kyoto Douran"),
            "TV",
            23,
            2024,
        ));
        graph.edges.push(edge(142877, 171637, "SEQUEL"));
    }
    let graph = graph.around(45).expect("45 is a node");
    vec![meta(&series(1, 45, name, 94, 1996), &graph)]
}

#[test]
fn a_remakes_second_season_does_not_go_to_the_original() {
    for title in [
        "[Erai-raws] Rurouni Kenshin: Meiji Kenkaku Romantan - Kyoto Douran - 07 [1080p CR WEB-DL AVC AAC][MultiSub][FD084604]",
        "[New-raws] Rurouni Kenshin Meiji Kenkaku Romantan - Kyoto Douran - 08 [1080p] [CR].mkv",
    ] {
        // The matcher alone gives it to the original...
        let all = kenshin(true);
        assert!(best_series_match(&item(title), &all).is_some(), "{title}");
        // ...the franchise knows whose it is...
        match identified_series_match(&item(title), &all) {
            SeriesMatch::LooksLike { rival, .. } => {
                assert_eq!(rival.entry, Some(171637), "{title}")
            }
            _ => panic!("{title}: expected the second season to be named"),
        }
        // ...and before it does, the title still says more than the
        // original's name and the remake's.
        match identified_series_match(&item(title), &kenshin(false)) {
            SeriesMatch::Tied { reason, .. } => {
                assert!(reason.ends_with("says more than either"), "{reason}");
            }
            _ => panic!("{title}: expected a tie nobody takes"),
        }
    }
    // A release of the shared name alone is still the tracked series'.
    for hydrated in [false, true] {
        let release = item("[Group] Rurouni Kenshin: Meiji Kenkaku Romantan - 07 [DVD 480p].mkv");
        assert!(
            identified_series_match(&release, &kenshin(hydrated))
                .found()
                .is_some_and(|m| m.series.id == 1)
        );
    }
}

/// One entry of a franchise as AniList and TVDB have it: id, names,
/// format, episodes, year, TVDB seasons, and the entry it follows.
struct Entry {
    id: i64,
    romaji: &'static str,
    english: &'static str,
    format: &'static str,
    episodes: i32,
    year: i32,
    tvdb: &'static [i32],
    after: Option<i64>,
}

/// The entry the release goes to with the `library` rows added in that
/// order, each told what the whole franchise is.
fn taken_by(entries: &[Entry], library: &[i64], title: &str) -> Option<i64> {
    let graph = FranchiseGraph {
        nodes: entries
            .iter()
            .map(|e| GraphNode {
                title_english: e.english.to_string(),
                ..node(e.id, e.romaji, e.format, e.episodes, e.year)
            })
            .collect(),
        edges: entries
            .iter()
            .filter_map(|e| {
                Some(GraphEdge {
                    from: e.id,
                    to: e.after?,
                    relation: if e.format == "OVA" {
                        "PARENT"
                    } else {
                        "PREQUEL"
                    }
                    .to_string(),
                })
            })
            .collect(),
        tvdb: entries
            .iter()
            .flat_map(|e| {
                e.tvdb.iter().map(|&season| TvdbRow {
                    id: e.id,
                    tvdb_id: 1,
                    season,
                    episode_offset: Some(0),
                })
            })
            .collect(),
        ..FranchiseGraph::default()
    };
    let rows: Vec<SeriesMeta> = (1..)
        .zip(library)
        .map(|(row, id)| {
            let e = entries.iter().find(|e| e.id == *id).unwrap();
            let mut s = series(row, e.id, e.romaji, e.episodes, e.year);
            s.title_english = e.english.to_string();
            s.format = e.format.to_string();
            meta(&s, &graph)
        })
        .collect();
    identified_series_match(&item(title), &rows)
        .found()
        .map(|m| m.series.anilist_id)
}

const ONE_PUNCH_MAN: [Entry; 3] = [
    Entry {
        id: 21087,
        romaji: "One Punch Man",
        english: "One-Punch Man",
        format: "TV",
        episodes: 12,
        year: 2015,
        tvdb: &[1],
        after: None,
    },
    Entry {
        id: 21416,
        romaji: "One Punch Man OVA",
        english: "One-Punch Man OVA",
        format: "OVA",
        episodes: 6,
        year: 2016,
        tvdb: &[0],
        after: Some(21087),
    },
    Entry {
        id: 97668,
        romaji: "One Punch Man 2",
        english: "One-Punch Man Season 2",
        format: "TV",
        episodes: 12,
        year: 2019,
        tvdb: &[2],
        after: Some(21087),
    },
];

/// An OVA's name has no season number either, and it is no first season:
/// the import filed the first season's episodes 1 to 6 as the OVA's.
#[test]
fn a_pack_of_seasons_is_not_for_an_ova_beside_them() {
    let title = "[Judas] One Punch Man (Seasons 1-2 + OVAs + Specials) [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs] (Batch)";
    for (library, wanted) in [
        (&[97668, 21416, 21087][..], Some(21087)),
        (&[21416, 21087], Some(21087)),
        (&[21416, 97668], Some(97668)),
        (&[21416], None),
    ] {
        assert_eq!(
            taken_by(&ONE_PUNCH_MAN, library, title),
            wanted,
            "{library:?}"
        );
    }
}

/// One season with its OVAs is the show's as well: the pack was taken as the
/// OVA's, claiming the season's twelve episodes. What the OVA's name says more
/// than the show's tells the two apart, and the OVA's own pack is still its.
#[test]
fn a_pack_of_one_season_is_not_for_an_ova_beside_it() {
    let hellsing = [
        Entry {
            id: 270,
            romaji: "Hellsing",
            english: "Hellsing",
            format: "TV",
            episodes: 13,
            year: 2001,
            tvdb: &[1],
            after: None,
        },
        Entry {
            id: 777,
            romaji: "Hellsing Ultimate",
            english: "Hellsing Ultimate",
            format: "OVA",
            episodes: 10,
            year: 2006,
            tvdb: &[],
            after: Some(270),
        },
    ];
    let second = [
        Entry {
            id: 97668,
            romaji: "One Punch Man 2",
            english: "One-Punch Man Season 2",
            format: "TV",
            episodes: 12,
            year: 2019,
            tvdb: &[2],
            after: None,
        },
        Entry {
            id: 108945,
            romaji: "One Punch Man 2 OVA",
            english: "One-Punch Man Season 2 OVA",
            format: "OVA",
            episodes: 6,
            year: 2019,
            tvdb: &[0],
            after: Some(97668),
        },
    ];
    // No show is related: nothing is cached for it yet.
    let unrelated = [Entry {
        id: 21416,
        romaji: "One Punch Man OVA",
        english: "One-Punch Man OVA",
        format: "OVA",
        episodes: 6,
        year: 2016,
        tvdb: &[],
        after: None,
    }];
    let season_1 = "[0x539] One Punch Man S01 (Season 1 + OVAs + OAD)";
    let season_2 = "[Group] One Punch Man S02 (Season 2 + OVAs) [BD 1080p]";
    let ovas = "[Group] One Punch Man OVA 01-06 [BD 1080p]";
    let ultimate = "[Group] Hellsing Ultimate S01 [BD 1080p]";
    for (entries, library, title, wanted) in [
        (&ONE_PUNCH_MAN[..], &[21416][..], season_1, None),
        (&ONE_PUNCH_MAN, &[21416, 21087], season_1, Some(21087)),
        (&ONE_PUNCH_MAN, &[21087, 21416], season_1, Some(21087)),
        (&ONE_PUNCH_MAN, &[21416], ovas, Some(21416)),
        (&ONE_PUNCH_MAN, &[21087, 21416], ovas, Some(21416)),
        (&unrelated, &[21416], season_1, None),
        (&unrelated, &[21416], ovas, Some(21416)),
        (&second, &[108945], season_2, None),
        (&second, &[108945, 97668], season_2, Some(97668)),
        (&hellsing, &[777], ultimate, Some(777)),
        (&hellsing, &[270, 777], ultimate, Some(777)),
    ] {
        assert_eq!(
            taken_by(entries, library, title),
            wanted,
            "{title} {library:?}"
        );
    }
}

/// Specials whose name is the show's once a mark or a bracket is gone from it,
/// before the show is cached: AniList relates them to the film alone.
#[test]
fn a_season_is_not_for_specials_with_the_shows_name() {
    let entries = [
        Entry {
            id: 131520,
            romaji: "Go-toubun no Hanayome Movie",
            english: "The Quintessential Quintuplets Movie",
            format: "MOVIE",
            episodes: 1,
            year: 2022,
            tvdb: &[],
            after: None,
        },
        Entry {
            id: 177191,
            romaji: "Go-toubun no Hanayome *",
            english: "The Quintessential Quintuplets Specials 2",
            format: "SPECIAL",
            episodes: 2,
            year: 2024,
            tvdb: &[0],
            after: Some(131520),
        },
        Entry {
            id: 20740,
            romaji: "Yamada-kun to 7-nin no Majo (OVA)",
            english: "Yamada and the Seven Witches (OVA)",
            format: "OVA",
            episodes: 2,
            year: 2014,
            tvdb: &[0],
            after: None,
        },
        Entry {
            id: 1372,
            romaji: "Taiho Shichauzo (TV)",
            english: "You're Under Arrest! (TV)",
            format: "TV",
            episodes: 47,
            year: 1996,
            tvdb: &[1],
            after: None,
        },
        Entry {
            id: 1577,
            romaji: "Taiho Shichauzo",
            english: "You're Under Arrest!",
            format: "OVA",
            episodes: 4,
            year: 1994,
            tvdb: &[0],
            after: Some(1372),
        },
    ];
    for (id, title, taken) in [
        (
            1577,
            "You're.Under.Arrest.1994.S01.1080p.BluRay.Dual-Audio.Opus.2.0.x265-YURASUKA (Taiho Shichau zo OVA)",
            true,
        ),
        (
            1577,
            "You're Under Arrest - Equipières de choc - S01 PART1 VOSTFR [DVD REMUX R2J] -LTPD",
            false,
        ),
        (
            177191,
            "[Judas] Go-toubun no Hanayome (The Quintessential Quintuplets) (Season 1) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs]",
            false,
        ),
        (
            177191,
            "[Group] Go-toubun no Hanayome S01E01-12 [BD 1080p]",
            false,
        ),
        (177191, "[Group] Go-toubun no Hanayome * [BD 1080p]", true),
        (
            20740,
            "[SCY] Yamada-kun and the Seven Witches (2015) - Season 1 (S01) (BD 1080p x264 10-bit Hi10P FLAC 2.0) [Dual-Audio] | Yamada-kun to 7-nin no Majo",
            false,
        ),
        (
            20740,
            "[Group] Yamada-kun to 7-nin no Majo OVA 01-02 [BD 1080p]",
            true,
        ),
    ] {
        assert_eq!(
            taken_by(&entries, &[id], title),
            taken.then_some(id),
            "{title}"
        );
    }
}

/// `The Final Season` is the fourth by TVDB alone. A pack from the first
/// season on goes to the first: for the fourth the import finds two files
/// for one episode and fails.
#[test]
fn a_pack_of_seasons_is_not_first_for_a_later_one_named_by_its_arc() {
    let titan = [
        Entry {
            id: 16498,
            romaji: "Shingeki no Kyojin",
            english: "Attack on Titan",
            format: "TV",
            episodes: 25,
            year: 2013,
            tvdb: &[1],
            after: None,
        },
        Entry {
            id: 110277,
            romaji: "Shingeki no Kyojin: The Final Season",
            english: "Attack on Titan Final Season",
            format: "TV",
            episodes: 16,
            year: 2021,
            tvdb: &[4],
            after: Some(16498),
        },
    ];
    for title in [
        "[Anime Time] Attack On Titan (Complete Series) (S01-S04+OVA) [Dual Audio][BD][1080p][HEVC 10bit x265][AAC][Eng Sub] [Batch] (Shingeki no Kyojin)",
        "[Ari-M] Shingeki no Kyojin - Attack on Titan Complete Series (S1-S2-S3-S4) [CR & Funi Web-dl & BD 1080p x265][Multisub]-HEVC",
        "[EMBER] Shingeki no Kyojin (2013-2021) (Season 1+2+3+4 {Part 1}) [BDRip] [1080p Dual Audio HEVC 10 bits] (Attack on Titan)",
    ] {
        for library in [[110277, 16498], [16498, 110277]] {
            assert_eq!(taken_by(&titan, &library, title), Some(16498), "{title}");
        }
    }
    // Nothing of the fourth season in it.
    let first_three = "[HorribleSubs] Shingeki no Kyojin S1 + S2 + S3 [1080p] (Unofficial Batch)";
    assert_eq!(taken_by(&titan, &[110277], first_three), None);
}

/// The entries a new row's metadata names are the ones right beside it, so
/// the season the pack is for need not be known to say it is not this one.
#[test]
fn a_pack_of_seasons_is_not_for_a_row_tvdb_puts_outside_it() {
    let last = [Entry {
        id: 110277,
        romaji: "Shingeki no Kyojin: The Final Season",
        english: "Attack on Titan Final Season",
        format: "TV",
        episodes: 16,
        year: 2021,
        tvdb: &[4],
        after: None,
    }];
    for (title, wanted) in [
        (
            "[HorribleSubs] Shingeki no Kyojin S1 + S2 + S3 [1080p] (Unofficial Batch)",
            None,
        ),
        (
            "[Ari-M] Shingeki no Kyojin - Attack on Titan Complete Series (S1-S2-S3-S4) [CR & Funi Web-dl & BD 1080p x265][Multisub]-HEVC",
            Some(110277),
        ),
    ] {
        assert_eq!(taken_by(&last, &[110277], title), wanted, "{title}");
    }
}

/// A show no name of which gives a season is in the pack by the seasons
/// TVDB splits it into, and the remake's second season is not the one the
/// old show's pack means.
#[test]
fn a_pack_of_seasons_is_for_the_show_tvdb_splits_into_them() {
    let ranma = [
        Entry {
            id: 149939,
            romaji: "Ranma 1/2: Nettou-hen",
            english: "Ranma ½ (1989)",
            format: "TV",
            episodes: 143,
            year: 1989,
            tvdb: &[2, 3, 4, 5, 6, 7],
            after: None,
        },
        Entry {
            id: 185731,
            romaji: "Ranma 1/2 (2024) 2nd Season",
            english: "Ranma1/2 (2024) Season 2",
            format: "TV",
            episodes: 12,
            year: 2025,
            tvdb: &[2],
            after: None,
        },
    ];
    let title = "[BBT-RMX] Ranma ½ Seasons 2-7 (BD 1080p x264 Hi10P FLAC) | Ranma ½ (1989) | Ranma 1/2: Nettou-hen";
    for library in [&[149939, 185731][..], &[149939]] {
        assert_eq!(
            taken_by(&ranma, library, title),
            Some(149939),
            "{library:?}"
        );
    }

    let shippuuden = [Entry {
        id: 1735,
        romaji: "NARUTO: Shippuuden",
        english: "Naruto: Shippuden",
        format: "TV",
        episodes: 500,
        year: 2007,
        tvdb: &[1, 8, 9, 10, 21, 22],
        after: None,
    }];
    let title = "[Koten_Gars] Naruto Shippuden (Seasons 8-21, Final v2) {F} [iTunes][h.264][1080p][AC3] (Dual Audio)";
    assert_eq!(taken_by(&shippuuden, &[1735], title), Some(1735));

    let slayer = [
        Entry {
            id: 101922,
            romaji: "Kimetsu no Yaiba",
            english: "Demon Slayer: Kimetsu no Yaiba",
            format: "TV",
            episodes: 26,
            year: 2019,
            tvdb: &[1],
            after: None,
        },
        Entry {
            id: 145139,
            romaji: "Kimetsu no Yaiba: Katanakaji no Sato-hen",
            english: "Demon Slayer: Kimetsu no Yaiba Swordsmith Village Arc",
            format: "TV",
            episodes: 11,
            year: 2023,
            tvdb: &[4],
            after: Some(101922),
        },
    ];
    let title = "[Tenrai-Sensei] Demon Slayer - Kimetsu no Yaiba S4+S5 [BD][1080p][HEVC 10bit x265][Dual Audio]  Katanakaji no Sato-hen (Swordsmith Village Arc) | Hashira Geiko-hen (Hashira Training Arc)";
    for (library, wanted) in [
        (&[145139][..], Some(145139)),
        (&[101922, 145139], Some(145139)),
        (&[101922], None),
    ] {
        assert_eq!(taken_by(&slayer, library, title), wanted, "{library:?}");
    }
}

/// An OVA TVDB numbers as seasons is one of a pack's, and a first season
/// nothing gives a number for still wins over a later one.
#[test]
fn a_pack_of_seasons_reaches_an_ova_series_and_an_unnumbered_first_season() {
    let galactic = [Entry {
        id: 820,
        romaji: "Ginga Eiyuu Densetsu",
        english: "Legend of the Galactic Heroes",
        format: "OVA",
        episodes: 110,
        year: 1988,
        tvdb: &[1, 2, 3, 4],
        after: None,
    }];
    let title = "[Group] Ginga Eiyuu Densetsu (Seasons 1-4) [BD 1080p] (Batch)";
    assert_eq!(taken_by(&galactic, &[820], title), Some(820));

    let alpha = [
        Entry {
            id: 1,
            romaji: "Alpha Bravo",
            english: "",
            format: "ONA",
            episodes: 12,
            year: 2019,
            tvdb: &[],
            after: None,
        },
        Entry {
            id: 2,
            romaji: "Alpha Bravo 2nd Season",
            english: "",
            format: "ONA",
            episodes: 12,
            year: 2021,
            tvdb: &[],
            after: Some(1),
        },
    ];
    let title = "[Group] Alpha Bravo (Seasons 1-2) [1080p] (Batch)";
    for library in [[2, 1], [1, 2]] {
        assert_eq!(taken_by(&alpha, &library, title), Some(1), "{library:?}");
    }
}

/// A first season's disc volume is not the sequel's by its number: the
/// sequel's AniList names hold a bare "Kisekoi 2".
#[test]
fn a_volume_of_the_first_season_is_not_the_sequels() {
    let mut graph = FranchiseGraph {
        nodes: vec![
            node(132405, "Sono Bisque Doll wa Koi wo Suru", "TV", 12, 2022),
            node(
                154768,
                "Sono Bisque Doll wa Koi wo Suru Season 2",
                "TV",
                12,
                2025,
            ),
        ],
        edges: vec![GraphEdge {
            from: 154768,
            to: 132405,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    graph.nodes[1].synonyms = vec!["Kisekoi 2".to_string()];
    let first = series(2, 132405, "Sono Bisque Doll wa Koi wo Suru", 12, 2022);
    let second = series(
        1,
        154768,
        "Sono Bisque Doll wa Koi wo Suru Season 2",
        12,
        2025,
    );
    let release = item(
        "[NAFT] Sono Bisque Doll wa Koi wo Suru Vol.2 (My Dress-Up Darling 03-04) (BDRip 1080p AV1 10bit) [Dual-Audio]",
    );
    // The first season is not in the library: nothing takes its volume.
    let only_second = [meta(&second, &graph)];
    assert!(
        identified_series_match(&release, &only_second)
            .found()
            .is_none()
    );
    // It is, whichever row is older: its own.
    let both = [meta(&second, &graph), meta(&first, &graph)];
    assert!(
        identified_series_match(&release, &both)
            .found()
            .is_some_and(|m| m.series.id == 2)
    );
    // The sequel's own volume is still the sequel's.
    let own = item("[Group] Sono Bisque Doll wa Koi wo Suru Season 2 Vol.2 [BD 1080p]");
    assert!(
        identified_series_match(&own, &both)
            .found()
            .is_some_and(|m| m.series.id == 1)
    );
}

/// `Railgun T` is not in Railgun's names, so its discs are never the
/// first season's: T's episodes 7 to 9 were filed as the first season's.
#[test]
fn a_volume_of_a_sequel_told_by_one_letter_is_the_sequels() {
    let railgun = [
        Entry {
            id: 6213,
            romaji: "Toaru Kagaku no Railgun",
            english: "A Certain Scientific Railgun",
            format: "TV",
            episodes: 24,
            year: 2009,
            tvdb: &[1],
            after: None,
        },
        Entry {
            id: 16049,
            romaji: "Toaru Kagaku no Railgun S",
            english: "A Certain Scientific Railgun S",
            format: "TV",
            episodes: 24,
            year: 2013,
            tvdb: &[2],
            after: Some(6213),
        },
        Entry {
            id: 104462,
            romaji: "Toaru Kagaku no Railgun T",
            english: "A Certain Scientific Railgun T",
            format: "TV",
            episodes: 25,
            year: 2020,
            tvdb: &[3],
            after: Some(16049),
        },
    ];
    let t = "[Misaka-Fans] Toaru Kagaku no Railgun T Vol.3 BDRip [x265 Ma10p FLAC AAC]";
    let s = "[Subara] Toaru Kagaku no Railgun S Volume 1-3 (BD 1280x720 Hi10p AAC)";
    for (title, library, wanted) in [
        (t, &[6213, 104462][..], Some(104462)),
        (t, &[104462, 6213], Some(104462)),
        (t, &[6213, 16049, 104462], Some(104462)),
        (t, &[6213], None),
        (s, &[6213, 16049], Some(16049)),
        (s, &[6213], None),
    ] {
        assert_eq!(
            taken_by(&railgun, library, title),
            wanted,
            "{library:?} {title}"
        );
    }
}

/// The sequel is `One Punch Man 2` and the disc `One Punch Man - Vol.02`.
#[test]
fn a_volume_named_as_the_first_season_exactly_is_not_the_sequels() {
    for title in [
        "[ARRG] One Punch Man - Vol.02 (Dual Audio) [BD 1080p FLAC]_Rokey",
        "[SallySubs] One Punch Man - Vol.02 [BD 1080p FLAC]",
    ] {
        for (library, wanted) in [
            (&[97668][..], None),
            (&[97668, 21087], Some(21087)),
            (&[21087, 97668], Some(21087)),
        ] {
            assert_eq!(
                taken_by(&ONE_PUNCH_MAN, library, title),
                wanted,
                "{library:?} {title}"
            );
        }
    }
}

/// The specials TVDB files in season 0 are an AniList entry of their own,
/// and the ONA beside it is season 1.
#[test]
fn a_season_zero_release_is_no_episode_of_the_series_beside_the_specials() {
    let ona = |id, anilist_id, romaji: &str, english: &str, episodes| series::Series {
        format: "ONA".to_string(),
        title_english: english.to_string(),
        ..series(id, anilist_id, romaji, episodes, 2025)
    };
    let main = ona(
        1,
        137667,
        "Guimi Zhi Zhu: Xiaochou Pian",
        "Lord of Mysteries",
        13,
    );
    let specials = ona(
        2,
        199448,
        "Guimi Zhi Zhu Specials",
        "Lord of Mysteries Specials",
        3,
    );
    let placed = |id, season, offset| TvdbRow {
        id,
        tvdb_id: 464419,
        season,
        episode_offset: Some(offset),
    };
    let graph = FranchiseGraph {
        nodes: [&main, &specials]
            .map(|row| GraphNode {
                title_english: row.title_english.clone(),
                ..node(
                    row.anilist_id,
                    &row.title_romaji,
                    "ONA",
                    row.episodes.unwrap(),
                    2025,
                )
            })
            .to_vec(),
        edges: vec![GraphEdge {
            from: 137667,
            to: 199448,
            relation: "SIDE_STORY".to_string(),
        }],
        tvdb: vec![placed(137667, 1, 0), placed(199448, 0, 17)],
        ..FranchiseGraph::default()
    };
    let release = item(
        "Lord of Mysteries S00E01 Lord of Mysteries Special City of Silver 1427p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Guimi Zhi Zhu Specials, Dual-Audio, Multi-Subs)",
    );

    let alone = vec![meta(&main, &graph)];
    assert!(alone[0].is_another_entrys_special(&release_title::parse(&release.title)));
    assert!(
        identified_series_match(&release, &alone)
            .found()
            .is_none_or(|m| m.resolved_eps.is_empty())
    );
    // The series' own episode still is.
    let own = item("Lord of Mysteries S01E01 1080p CR WEB-DL AAC2.0 H.264-VARYG");
    let found = identified_series_match(&own, &alone).found().unwrap();
    assert_eq!(found.resolved_eps, HashSet::from([1]));

    // With the specials' entry tracked too, the series still names the
    // release best, and has no episode for it.
    let both = vec![meta(&main, &graph), meta(&specials, &graph)];
    assert!(
        identified_series_match(&release, &both)
            .found()
            .is_none_or(|m| m.series.id == 2 || m.resolved_eps.is_empty())
    );
}

#[test]
fn a_final_seasons_special_leaves_the_other_specials_release() {
    let graph: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/franchises/shingeki-no-kyojin.json"
    ))
    .unwrap();
    let node = graph.nodes.iter().find(|n| n.id == 162314).unwrap();
    let mut second = series(1, node.id, &node.title_romaji, 1, 2023);
    second.title_english = node.title_english.clone();
    second.title_native = node.title_native.clone();
    second.format = "SPECIAL".to_string();
    second.alternate_titles = "Shingeki no Kyojin".to_string();
    let franchise = graph.build(node.id, &["Shingeki no Kyojin".to_string()]);
    let all = vec![SeriesMeta::from_series(&second).with_franchise(franchise.map(Arc::new))];
    let release = item(
        "[DameDesuYo] Shingeki no Kyojin (The Final Season – The Final Part) - Part 1 (1920x1080 10bit EAC3) [3D8DC3D4].mkv",
    );
    let taken = identified_series_match(&release, &all)
        .found()
        .is_some_and(|m| m.resolved_eps.contains(&1));
    assert!(!taken, "the first special's file as the second's episode");
}

/// Season 2's two parts, 12 episodes each, which SubsPlease numbered on as
/// one season.
#[test]
fn a_season_numbered_on_through_its_parts_reaches_the_later_one() {
    let graph: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/franchises/mushoku-tensei.json"
    ))
    .unwrap();
    let row = |id, anilist_id, before| {
        let node = graph.nodes.iter().find(|n| n.id == anilist_id).unwrap();
        let mut row = series(
            id,
            anilist_id,
            &node.title_romaji,
            node.episodes.unwrap(),
            node.season_year.unwrap(),
        );
        row.title_english = node.title_english.clone();
        row.cumulative_prior_episodes = before;
        row
    };
    let first = row(1, 146065, 23);
    let mut second = row(2, 166873, 12);
    second.cumulative_offset_season = Some(2);
    second.cumulative_offset_season_prior = Some(12);
    let taken = |title: &str, all: &[SeriesMeta]| {
        identified_series_match(&item(title), all).found().map(|m| {
            let mut episodes: Vec<i32> = m.resolved_eps.iter().copied().collect();
            episodes.sort_unstable();
            (m.series.id, episodes)
        })
    };
    let both = [meta(&first, &graph), meta(&second, &graph)];
    let alone = [meta(&second, &graph)];
    // Before its first metadata sweep a row has no franchise to ask.
    let unread = [SeriesMeta::from_series(&second)];
    for (title, episodes) in [
        (
            "[SubsPlease] Mushoku Tensei S2 - 13 (1080p) [28A5B6A4].mkv",
            vec![1],
        ),
        ("[SubsPlease] Mushoku Tensei S2 - 14 (1080p).mkv", vec![2]),
        ("[SubsPlease] Mushoku Tensei S2 - 24 (1080p).mkv", vec![12]),
        (
            "[SubsPlease] Mushoku Tensei S2 (13-24) (1080p) [Batch]",
            (1..=12).collect(),
        ),
    ] {
        for all in [&both[..], &alone, &unread] {
            assert_eq!(taken(title, all), Some((2, episodes.clone())), "{title}");
        }
    }
    let own = "[SubsPlease] Mushoku Tensei S2 - 05 (1080p) [E691CDB3].mkv";
    assert_eq!(taken(own, &both), Some((1, vec![5])));
    for title in [
        own,
        // Both parts, a number past the season's end, and another season.
        "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]",
        "[SubsPlease] Mushoku Tensei S2 - 25 (1080p).mkv",
        "[SubsPlease] Mushoku Tensei S3 - 13 (1080p).mkv",
    ] {
        assert_eq!(taken(title, &alone), None, "{title}");
        assert_eq!(taken(title, &unread), None, "{title}");
    }
}

/// The pack of both parts is the first one's, also when the second is the
/// older row, and nobody's while the first is not in the library.
#[test]
fn a_pack_of_both_parts_is_handed_to_the_first() {
    let mushoku = include_str!("../../../../tests/fixtures/franchises/mushoku-tensei.json");
    let titan = include_str!("../../../../tests/fixtures/franchises/shingeki-no-kyojin.json");
    let of_mushoku = (
        mushoku,
        "Mushoku Tensei Season 2",
        "[SubsPlease] Mushoku Tensei S2 (01-24) (1080p) [Batch]",
    );
    // Two seasons before its own, so the second part starts at 50 in the show
    // and at 13 in the season.
    let of_titan = (
        titan,
        "",
        "[Group] Shingeki no Kyojin S3 (01-22) (1080p) [Batch]",
    );
    // The rows in the order they were added, each with the episodes before it
    // in the show and in its TVDB season.
    type Row = (i64, i32, Option<(i32, i32)>);
    let cases: [(_, &[Row], Option<i64>); 5] = [
        (
            of_mushoku,
            &[(146065, 23, None), (166873, 12, None)],
            Some(146065),
        ),
        (
            of_mushoku,
            &[(166873, 12, None), (146065, 23, None)],
            Some(146065),
        ),
        (
            of_mushoku,
            &[(166873, 12, None), (108465, 0, None), (127720, 11, None)],
            None,
        ),
        (
            of_titan,
            &[(99147, 37, None), (104578, 49, Some((3, 12)))],
            Some(99147),
        ),
        (
            of_titan,
            &[(104578, 49, Some((3, 12))), (99147, 37, None)],
            Some(99147),
        ),
    ];
    for ((franchise, alternate, release), rows, want) in cases {
        let graph: FranchiseGraph = serde_json::from_str(franchise).unwrap();
        let library: Vec<SeriesMeta> = rows
            .iter()
            .zip(1..)
            .map(|(&(anilist_id, before, in_season), id)| {
                let node = graph.nodes.iter().find(|n| n.id == anilist_id).unwrap();
                let mut row = series(
                    id,
                    anilist_id,
                    &node.title_romaji,
                    node.episodes.unwrap(),
                    node.season_year.unwrap(),
                );
                row.title_english = node.title_english.clone();
                row.alternate_titles = alternate.to_string();
                row.cumulative_prior_episodes = before;
                row.cumulative_offset_season = in_season.map(|(season, _)| season);
                row.cumulative_offset_season_prior = in_season.map(|(_, prior)| prior);
                meta(&row, &graph)
            })
            .collect();
        // Matched, and not refused as a later part's (`Gates::judge`).
        let taken = identified_series_match(&item(release), &library)
            .found()
            .filter(|m| {
                let row = library.iter().find(|r| r.series.id == m.series.id);
                !row.unwrap().joins_a_pack_late(&m.parsed.title)
            })
            .map(|m| m.series.anilist_id);
        assert_eq!(taken, want, "{release}: {rows:?}");
    }
}

/// A first season AniList has as two entries, the first with nothing before it
/// to count on from: `01-23` is its eleven episodes and the second's twelve.
#[test]
fn a_pack_of_both_parts_of_a_first_season_is_the_first_parts() {
    let two_parts = |first: (i64, &str, i32), second: (i64, &str, &str, i32), tvdb_id: i64| {
        let mut graph = FranchiseGraph {
            nodes: vec![
                node(first.0, first.1, "TV", first.2, 2021),
                node(second.0, second.1, "TV", second.3, 2021),
            ],
            edges: vec![
                GraphEdge {
                    from: first.0,
                    to: second.0,
                    relation: "SEQUEL".to_string(),
                },
                GraphEdge {
                    from: second.0,
                    to: first.0,
                    relation: "PREQUEL".to_string(),
                },
            ],
            tvdb: [(first.0, 0), (second.0, first.2)]
                .map(|(id, before)| TvdbRow {
                    id,
                    tvdb_id,
                    season: 1,
                    episode_offset: Some(before),
                })
                .to_vec(),
            offsets: vec![OffsetRow {
                id: second.0,
                episodes: first.2,
            }],
        };
        graph.nodes[1].title_english = second.2.to_string();
        graph
    };
    let eighty_six = two_parts(
        (116589, "86: Eighty Six", 11),
        (131586, "86: Eighty Six Part 2", "86 EIGHTY-SIX Part 2", 12),
        378609,
    );
    let nier = two_parts(
        (145665, "NieR:Automata Ver1.1a", 12),
        (
            167420,
            "NieR:Automata Ver1.1a 2nd Season",
            "NieR:Automata Ver1.1a Cour 2",
            12,
        ),
        416998,
    );
    for (graph, first, second, title) in [
        (
            &eighty_six,
            116589,
            131586,
            "[SubsPlease] 86 - Eighty Six (01-23) (1080p) [Batch]",
        ),
        (
            &nier,
            145665,
            167420,
            "[SavI0r] NieR:Automata Ver1.1a 01-24 [BD][1080p][AV1][OPUS][Multi Dual Audio]",
        ),
    ] {
        for ids in [&[first][..], &[first, second], &[second, first]] {
            let library = library_of(graph, ids);
            let taken = identified_series_match(&item(title), &library)
                .found()
                .filter(|m| {
                    let row = library.iter().find(|r| r.series.id == m.series.id);
                    !row.unwrap().joins_a_pack_late(&m.parsed.title)
                });
            let taken = taken.map(|m| (m.series.anilist_id, m.alias_score, m.resolution_mode));
            assert_eq!(
                taken.map(|t| t.0),
                Some(first),
                "{title}: {ids:?} {taken:?}"
            );
        }
    }
}

/// The third series can't take the pack, and the 2012 one is refused by
/// nothing. It is still not what the pack begins with.
#[test]
fn a_pack_a_later_season_cant_take_is_not_handed_to_another_show() {
    let mut third = node(1426, "Lupin III: Part III", "TV", 50, 1984);
    third.title_english = "Lupin the Third Part 3".to_string();
    let mut fujiko = node(
        13203,
        "LUPIN the Third: Mine Fujiko to Iu Onna",
        "TV",
        13,
        2012,
    );
    fujiko.title_english = "Lupin the Third: The Woman Called Fujiko Mine".to_string();
    let edge = |from, to, relation: &str| GraphEdge {
        from,
        to,
        relation: relation.to_string(),
    };
    let graph = FranchiseGraph {
        nodes: vec![
            node(1412, "Lupin III", "TV", 23, 1971),
            node(1425, "Lupin III: Part II", "TV", 155, 1977),
            third,
            fujiko,
        ],
        edges: vec![
            edge(1425, 1412, "PREQUEL"),
            edge(1426, 1425, "PREQUEL"),
            edge(13203, 1412, "ALTERNATIVE"),
        ],
        ..FranchiseGraph::default()
    };
    let library: Vec<SeriesMeta> = [(1, 1426, 178), (2, 13203, 0)]
        .into_iter()
        .map(|(id, anilist_id, before)| {
            let node = graph.nodes.iter().find(|n| n.id == anilist_id).unwrap();
            let mut row = series(
                id,
                anilist_id,
                &node.title_romaji,
                node.episodes.unwrap(),
                node.season_year.unwrap(),
            );
            row.title_english = node.title_english.clone();
            row.alternate_titles = "Lupin the Third".to_string();
            row.cumulative_prior_episodes = before;
            meta(&row, &graph)
        })
        .collect();
    let release = item(
        "[Judas] Lupin the Third (Seasons 1-3) [BD 1080p][HEVC x265 10bit][Multi-Subs] (Batch)",
    );
    let title = release_title::parse(&release.title);
    let given = best_series_match_among(&release, &library, |m| m.joins_a_pack_late(&title))
        .expect("the third series");
    assert_eq!(given.series.anilist_id, 1426);
    let not_refused = best_series_match_among(&release, &library, |m| !m.joins_a_pack_late(&title));
    assert_eq!(not_refused.map(|m| m.series.anilist_id), Some(13203));
    assert!(first_part_of_pack(&release, &library, &given).is_none());
}

/// `Show 2 - 05` is the sequel's, whatever AniList calls it, and never the
/// first season's.
#[test]
fn a_release_numbered_after_the_name_is_not_the_first_seasons() {
    let graph = FranchiseGraph {
        nodes: vec![
            node(154587, "Sousou no Frieren", "TV", 28, 2023),
            node(182255, "Sousou no Frieren 2nd Season", "TV", 10, 2026),
        ],
        edges: vec![GraphEdge {
            from: 182255,
            to: 154587,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let first = series(1, 154587, "Sousou no Frieren", 28, 2023);
    let second = series(2, 182255, "Sousou no Frieren 2nd Season", 10, 2026);
    let release = item("[Group] Sousou no Frieren 2 - 05 [1080p].mkv");

    let both = vec![meta(&first, &graph), meta(&second, &graph)];
    match identified_series_match(&release, &both[..1]) {
        SeriesMatch::LooksLike { rival, .. } => assert_eq!(rival.entry, Some(182255)),
        _ => panic!("expected the second season to be named"),
    }
    assert_eq!(
        named_exactly(&both, &release.title, 2026),
        Some((182255, vec![5]))
    );

    // The first season's own releases are still its own.
    let own = item("[Group] Sousou no Frieren - 05 [1080p].mkv");
    assert!(
        identified_series_match(&own, &both)
            .found()
            .is_some_and(|m| m.series.id == 1)
    );
}

/// The entry a release posted in `year` goes to and its episodes there, when
/// an automatic path may take it: the title names the series exactly.
fn named_exactly(library: &[SeriesMeta], title: &str, year: i32) -> Option<(i64, Vec<i32>)> {
    let release = RssItem {
        posted: crate::services::datetime::parse_date(&format!("{year}-12-01")),
        ..item(title)
    };
    let found = identified_series_match(&release, library)
        .found()
        .filter(|m| m.alias_score >= 1.0)?;
    let mut episodes: Vec<i32> = found.resolved_eps.into_iter().collect();
    episodes.sort_unstable();
    Some((found.series.anilist_id, episodes))
}

/// The entries `ids` of the franchise as library rows, each with the
/// episodes before it.
fn library_of(graph: &FranchiseGraph, ids: &[i64]) -> Vec<SeriesMeta> {
    (1..)
        .zip(ids)
        .map(|(row, id)| {
            let n = graph.nodes.iter().find(|n| n.id == *id).unwrap();
            let mut s = series(
                row,
                n.id,
                &n.title_romaji,
                n.episodes.unwrap(),
                n.season_year.unwrap(),
            );
            s.title_english = n.title_english.clone();
            s.title_native = n.title_native.clone();
            s.format = n.format.clone();
            if let Some(before) = graph.offsets.iter().find(|o| o.id == n.id) {
                s.cumulative_prior_episodes = before.episodes;
                s.cumulative_offset_source = "walk".to_string();
            }
            meta(&s, graph)
        })
        .collect()
}

/// `Show 3 - 01` for the row that is the show's third season, and for no
/// other.
#[test]
fn a_bare_number_after_the_name_is_the_season_in_the_library() {
    let graph: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/franchises/spy-x-family.json"
    ))
    .unwrap();
    let (first, second_cour, second, third) = (140960, 142838, 158927, 177937);
    let all = library_of(&graph, &[first, second_cour, second, third]);
    let alone = library_of(&graph, &[third]);
    for (title, episode) in [
        ("[Naruto-Kun.Hu] Spy X Family 3 - 01 [BD][1080p].mkv", 1),
        ("[Naruto-Kun.Hu] Spy X Family 3 - 04 [BD][1080p].mkv", 4),
    ] {
        for library in [&all, &alone] {
            let taken = named_exactly(library, title, 2025);
            assert_eq!(taken, Some((third, vec![episode])), "{title}");
        }
        assert_eq!(named_exactly(&all[..3], title, 2025), None, "{title}");
    }

    let pack = "[Group] Spy X Family 3 (01-13) [BD][1080p]";
    for library in [&all, &alone] {
        let taken = named_exactly(library, pack, 2025);
        assert_eq!(taken, Some((third, (1..=13).collect())));
    }
    assert_eq!(named_exactly(&all[..3], pack, 2025), None);

    // The second cour is the show's second entry and `2` as well.
    let either = "[Naruto-Kun.Hu] Spy x Family 2 - 05 [1080p].mkv";
    for library in [&all, &library_of(&graph, &[second])] {
        assert_eq!(named_exactly(library, either, 2023), None);
    }

    // With no franchise cached, nothing says the number is the season.
    let mut unknown = alone;
    unknown[0].franchise = None;
    let title = "[Naruto-Kun.Hu] Spy X Family 3 - 01 [BD][1080p].mkv";
    assert_eq!(named_exactly(&unknown, title, 2025), None);
}

/// AniList calls the first season's second cour "SPY×FAMILY Part 2". Read as a
/// season, `Part 2` is the second one's as well.
#[test]
fn a_second_cour_is_not_the_second_seasons() {
    let graph: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/franchises/spy-x-family.json"
    ))
    .unwrap();
    let (first, second_cour, second) = (140960, 142838, 158927);
    let all = library_of(&graph, &[second, first, second_cour]);
    for (title, episodes) in [
        (
            "[Erai-raws] Spy x Family Part 2 - 01 [1080p][Multiple Subtitle]",
            1..=1,
        ),
        (
            "[CameEsp] Spy x Family Part 2 - 05 [1080p][ESP-ENG].mkv",
            5..=5,
        ),
        ("[Group] Spy x Family Part 2 (01-12) [1080p]", 1..=12),
    ] {
        let taken = named_exactly(&all, title, 2022);
        assert_eq!(taken, Some((second_cour, episodes.collect())), "{title}");
        for without_it in [&all[..1], &all[..2]] {
            assert_eq!(named_exactly(without_it, title, 2022), None, "{title}");
        }
    }
    let own = "[SubsPlease] Spy x Family S2 - 05 (1080p).mkv";
    let taken = named_exactly(&all[..1], own, 2023);
    assert_eq!(taken, Some((second, vec![5])));
}

/// "Kakegurui ××" is the second season, and all that tells it from the first.
#[test]
fn a_name_without_its_times_signs_is_the_first_seasons() {
    let (first, second) = (98314, 100876);
    let graph = FranchiseGraph {
        nodes: vec![
            node(first, "Kakegurui", "TV", 12, 2017),
            GraphNode {
                title_english: "Kakegurui xx".to_string(),
                ..node(second, "Kakegurui ××", "TV", 12, 2019)
            },
        ],
        edges: vec![GraphEdge {
            from: second,
            to: first,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let both = library_of(&graph, &[second, first]);
    let title = "[CCM] Kakegurui - Episode 03 - English Subs";
    assert_eq!(named_exactly(&both, title, 2017), Some((first, vec![3])));
    assert_eq!(named_exactly(&both[..1], title, 2017), None);
    let title = "[Group] Kakegurui xx - 03 [1080p].mkv";
    assert_eq!(named_exactly(&both, title, 2019), Some((second, vec![3])));
}

/// "White Album 2" is a show of its own, and AniList doesn't link it to the
/// second season of "White Album".
#[test]
fn a_number_in_a_newer_shows_name_is_no_season_of_the_older_one() {
    let (first, second, newer) = (4720, 6165, 18245);
    let graph = FranchiseGraph {
        nodes: vec![
            node(first, "WHITE ALBUM", "TV", 13, 2009),
            node(second, "WHITE ALBUM 2nd Season", "TV", 13, 2009),
        ],
        edges: vec![GraphEdge {
            from: second,
            to: first,
            relation: "PREQUEL".to_string(),
        }],
        offsets: vec![OffsetRow {
            id: second,
            episodes: 13,
        }],
        ..FranchiseGraph::default()
    };
    let unlinked = FranchiseGraph {
        nodes: vec![node(newer, "WHITE ALBUM 2", "TV", 13, 2013)],
        ..FranchiseGraph::default()
    };
    let seasons = library_of(&graph, &[first, second]);
    let title = "[UTW]_White_Album_2_-_07_[h264-480p][BB9F127B].mp4";
    assert_eq!(named_exactly(&seasons, title, 2013), None);
    let mut both = library_of(&unlinked, &[newer]);
    both.push(seasons[1].clone());
    let taken = named_exactly(&both, title, 2013);
    assert_eq!(taken, Some((newer, vec![7])), "the show of that name");
    // Nor is one posted years before the season.
    assert_eq!(named_exactly(&seasons, title, 2007), None);
    // While the season is on the air, or its discs come out, it is the season.
    for year in [2009, 2010] {
        let taken = named_exactly(&seasons, title, year);
        assert_eq!(taken, Some((second, vec![7])), "{year}");
    }
}

/// `Show Part 2 - 05` for the row AniList calls "Show 2" in one language and
/// "Show Cour 2" in another.
#[test]
fn a_part_after_the_name_is_the_entry_numbered_so_in_the_library() {
    let (first, second) = (175019, 185801);
    let graph = FranchiseGraph {
        nodes: vec![
            GraphNode {
                title_english: "Let This Grieving Soul Retire".to_string(),
                ..node(first, "Nageki no Bourei wa Intai Shitai", "TV", 13, 2024)
            },
            GraphNode {
                title_english: "Let This Grieving Soul Retire Cour 2".to_string(),
                ..node(
                    second,
                    "Nageki no Bourei wa Intai Shitai 2",
                    "ONA",
                    11,
                    2025,
                )
            },
        ],
        edges: vec![GraphEdge {
            from: second,
            to: first,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let both = library_of(&graph, &[first, second]);
    let part = "[Erai-raws] Nageki no Bourei wa Intai shitai Part 2 - 05 [1080p CR WEBRip HEVC AAC][MultiSub][F527691F]";
    for library in [&both[..], &both[1..]] {
        assert_eq!(named_exactly(library, part, 2025), Some((second, vec![5])));
    }
    assert_eq!(named_exactly(&both[..1], part, 2025), None);
    let other = "[Group] Nageki no Bourei wa Intai Shitai Part 3 - 05 [1080p].mkv";
    assert_eq!(named_exactly(&both, other, 2025), None);
}

/// A name that ends in a padded number is read to its episode, not as a
/// range from the number up.
#[test]
fn a_name_with_a_padded_number_matches_its_one_episode() {
    let graph = FranchiseGraph {
        nodes: vec![
            node(552, "Digimon Adventure", "TV", 54, 1999),
            node(1313, "Digimon Adventure 02", "TV", 50, 2000),
        ],
        edges: vec![GraphEdge {
            from: 1313,
            to: 552,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let first = series(1, 552, "Digimon Adventure", 54, 1999);
    let second = series(2, 1313, "Digimon Adventure 02", 50, 2000);
    let release = item("[Rodododgy] Digimon Adventure 02 - 28 (BD 720p) [Dual Audio] FIX");
    let both = vec![meta(&first, &graph), meta(&second, &graph)];
    let found = identified_series_match(&release, &both)
        .found()
        .expect("its own series");
    assert_eq!(found.series.id, 2);
    assert_eq!(found.resolved_eps.iter().copied().collect::<Vec<_>>(), [28]);
    let alone = vec![meta(&first, &graph)];
    assert!(identified_series_match(&release, &alone).found().is_none());
}

/// The group's spelling of the name, known from a relative's synonym.
#[test]
fn a_release_spelled_apart_matches_the_series_written_as_one_word() {
    let graph = FranchiseGraph {
        nodes: vec![
            GraphNode {
                synonyms: vec!["Ao Ashi - Playmaker".to_string()],
                ..node(134732, "Aoashi", "TV", 24, 2022)
            },
            node(191788, "Aoashi 2nd Season", "TV", 24, 2026),
        ],
        edges: vec![GraphEdge {
            from: 191788,
            to: 134732,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    };
    let second = series(2, 191788, "Aoashi 2nd Season", 24, 2026);
    let all = vec![meta(&second, &graph)];
    let found = identified_series_match(
        &item("[SubsPlease] Ao Ashi S2 - 12 (480p) [166B9FF3].mkv"),
        &all,
    )
    .found()
    .expect("the same name");
    assert_eq!(found.resolved_eps.iter().copied().collect::<Vec<_>>(), [12]);
    assert!(
        identified_series_match(&item("[Group] Ao Ashi - 12 [1080p].mkv"), &all)
            .found()
            .is_none()
    );
}

/// An indexer's `S01` behind a film's name does not make the film the
/// series', whose alternate title is a part of that name.
#[test]
fn a_film_told_by_its_number_or_subtitle_is_not_the_series_for_an_added_season() {
    let film = |id, romaji: &str, english: &str, year| GraphNode {
        title_english: english.to_string(),
        ..node(id, romaji, "MOVIE", 1, year)
    };
    let graph = FranchiseGraph {
        nodes: vec![
            GraphNode {
                title_english: "Neon Genesis Evangelion".to_string(),
                ..node(30, "Shin Seiki Evangelion", "TV", 26, 1995)
            },
            film(
                2759,
                "Evangelion Shin Movie: Jo",
                "Evangelion: 1.0 You Are (Not) Alone",
                2007,
            ),
            film(
                3784,
                "Evangelion Shin Movie: Ha",
                "Evangelion: 2.0 You Can (Not) Advance",
                2009,
            ),
            film(
                32,
                "Shin Seiki Evangelion Movie: Air / Magokoro wo, Kimi ni",
                "Neon Genesis Evangelion: The End of Evangelion",
                1997,
            ),
        ],
        edges: [
            (2759, 30, "ALTERNATIVE"),
            (3784, 2759, "PREQUEL"),
            (32, 30, "ALTERNATIVE"),
        ]
        .map(|(from, to, relation)| GraphEdge {
            from,
            to,
            relation: relation.to_string(),
        })
        .to_vec(),
        ..FranchiseGraph::default()
    };
    let taken = |library: &[i64], title: &str| {
        let rows: Vec<SeriesMeta> = (1..)
            .zip(library)
            .map(|(row, id)| {
                let n = graph.nodes.iter().find(|n| n.id == *id).unwrap();
                let mut s = series(
                    row,
                    n.id,
                    &n.title_romaji,
                    n.episodes.unwrap(),
                    n.season_year.unwrap(),
                );
                s.title_english = n.title_english.clone();
                s.format = n.format.clone();
                let mut alternates = Vec::new();
                if n.id == 30 {
                    s.alternate_titles = "Evangelion".to_string();
                    alternates.push(s.alternate_titles.clone());
                }
                let franchise = graph.build(n.id, &alternates).map(Arc::new);
                SeriesMeta::from_series(&s).with_franchise(franchise)
            })
            .collect();
        identified_series_match(&item(title), &rows)
            .found()
            .map(|m| m.series.anilist_id)
    };
    for (film, plain, tagged) in [
        (
            2759,
            "[Beatrice-Raws] Evangelion 1.0 (1.11) You Are (Not) Alone [BDRip 3840x2160 HEVC TrueHD]",
            "[Beatrice-Raws] Evangelion 1.0 S01 (1.11) You Are (Not) Alone [BDRip 3840x2160 HEVC TrueHD]",
        ),
        (
            3784,
            "[Beatrice-Raws] Evangelion 2.0 (2.22) You Can (Not) Advance [BDRip 3840x2160 HEVC TrueHD]",
            "[Beatrice-Raws] Evangelion 2.0 S01 (2.22) You Can (Not) Advance [BDRip 3840x2160 HEVC TrueHD]",
        ),
    ] {
        for title in [plain, tagged] {
            assert_eq!(taken(&[30], title), None, "{title}");
            assert_eq!(taken(&[30, film], title), Some(film), "{title}");
        }
    }
    for title in [
        "[Group] The End of Evangelion [BD 1080p]",
        "[Group] The End of Evangelion S01 [BD 1080p]",
    ] {
        assert_eq!(taken(&[30], title), None, "{title}");
    }
    // The series' own release keeps it.
    let own = "[Group] Evangelion S01 [BD 1080p]";
    assert_eq!(taken(&[30], own), Some(30));
    assert_eq!(taken(&[30, 2759, 3784, 32], own), Some(30));
}

/// Bungou Stray Dogs Wan! (120150) and "Bungou Stray Dogs Wan! 2" (201667).
/// Groups write the second one's season, which only its franchise knows its
/// number is.
#[test]
fn a_season_a_title_only_numbers_takes_the_releases_of_that_season() {
    let mapped: FranchiseGraph = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/franchises/bungou-stray-dogs.json"
    ))
    .unwrap();
    let mut unmapped = mapped.clone();
    unmapped.tvdb.clear();
    let row = |id: i64, anilist_id: i64, english: &str, romaji: &str| series::Series {
        title_english: english.to_string(),
        format: "TV_SHORT".to_string(),
        ..series(id, anilist_id, romaji, 12, 2021)
    };
    let first = row(1, 120150, "Bungo Stray Dogs WAN!", "Bungou Stray Dogs Wan!");
    let second = row(
        2,
        201667,
        "Bungo Stray Dogs WAN! 2",
        "Bungou Stray Dogs Wan! 2",
    );
    let taken = |title: &str, metas: &[SeriesMeta]| {
        identified_series_match(&item(title), metas)
            .found()
            .filter(|m| m.alias_score >= 1.0)
            .map(|m| {
                let mut episodes: Vec<i32> = m.resolved_eps.iter().copied().collect();
                episodes.sort_unstable();
                (m.series.id, episodes)
            })
    };
    let whole: Vec<i32> = (1..=12).collect();
    for graph in [&mapped, &unmapped] {
        let both = [meta(&first, graph), meta(&second, graph)];
        let alone = [meta(&second, graph)];
        for (title, episodes) in [
            (
                "[ASW] Bungou Stray Dogs Wan! S2 - 03 [1080p HEVC x265 10Bit][AAC]",
                &[3][..],
            ),
            (
                "[AnoZu] Bungo Stray Dogs Wan! S02E12 1080p CR WEB-DL Dual-Audio AAC 2.0 H.264",
                &[12],
            ),
            (
                "[ToonsHub] Bungo Stray Dogs WAN S02E12 1080p CR WEB-DL DUAL AAC2.0 H.264 (Dual-Audio, Multi-Subs)",
                &[12],
            ),
            (
                "[DKB] Bungo Stray Dogs WAN! - S02E12 [1080p][END][HEVC x265 10bit][Multi-Subs][weekly]",
                &[12],
            ),
            (
                "[SubsPlease] Bungou Stray Dogs Wan! S2 (01-12) (1080p) [Batch]",
                &whole,
            ),
            (
                "[Erai-raws] Bungou Stray Dogs Wan 2 - 03 [720p CR WEB-DL AVC AAC][MultiSub][3043DBDD]",
                &[3],
            ),
        ] {
            let expected = Some((2, episodes.to_vec()));
            assert_eq!(taken(title, &both), expected, "{title}");
            assert_eq!(taken(title, &alone), expected, "{title}");
        }
        let of_the_first = "[Erai-raws] Bungou Stray Dogs Wan! - 02 [1080p][Multiple Subtitle].mkv";
        assert_eq!(taken(of_the_first, &both), Some((1, vec![2])));
        // Another season, and the show it is a spin-off of.
        for title in [
            of_the_first,
            "[Group] Bungou Stray Dogs Wan! S1 - 03 (1080p).mkv",
            "[Group] Bungou Stray Dogs Wan! S3 - 03 (1080p).mkv",
            "[Group] Bungou Stray Dogs S2 - 03 (1080p).mkv",
            "[Group] Bungo Stray Dogs S02E03 (1080p).mkv",
        ] {
            assert_eq!(taken(title, &alone), None, "{title}");
        }
        assert_eq!(
            taken("[Group] Bungou Stray Dogs S2 - 03 (1080p).mkv", &both),
            None
        );
    }
    // With nothing cached the number can be the name's own.
    let unread = [SeriesMeta::from_series(&second)];
    let title = "[ASW] Bungou Stray Dogs Wan! S2 - 03 [1080p HEVC x265 10Bit][AAC]";
    assert_eq!(taken(title, &unread), None);
}
