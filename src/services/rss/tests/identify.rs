//! The matcher's winner goes through `identify`: another entry of its
//! franchise that fits the release better takes it when it is a tracked
//! series the release also matches, and nothing does otherwise.

use super::super::*;
use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};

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
        episode_numbering: String::new(),
        monitor_mode_manual_override: false,
        user_score: None,
        added_at: String::new(),
    }
}

fn item(title: &str) -> RssItem {
    let fields = release_title::release_fields(title);
    RssItem {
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
        SeriesMatch::Shared { other, .. } => assert!(other.starts_with("Kaguya-sama"), "{other}"),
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
    // With no year in the title the 1997 series keeps its own.
    let own = item("[Group] Pocket Monsters - 161 [480p]");
    assert!(
        identified_series_match(&own, &all)
            .found()
            .is_some_and(|m| m.series.id == 14)
    );
}
