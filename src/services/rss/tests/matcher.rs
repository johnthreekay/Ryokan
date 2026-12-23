//! `best_series_match` reads episodes through `release_title`: a number
//! inside a series' name is never an episode, a bare number right after
//! it is, an absolute number past `cumulative_prior_episodes` maps to the
//! series' own numbering, and an exact tie never goes to list order.

use super::super::*;
use crate::services::anilist::{AnimeDetail, RelatedEntry};
use crate::services::identify::{FranchiseGraph, GraphNode, OffsetRow};

pub(super) fn series(
    id: i64,
    title: &str,
    episodes: i32,
    cumulative_prior_episodes: i32,
) -> series::Series {
    series::Series {
        is_adult: false,
        id,
        anilist_id: 100 + id,
        mal_id: None,
        title: title.to_string(),
        title_romaji: title.to_string(),
        title_english: String::new(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "RELEASING".to_string(),
        episodes: Some(episodes),
        season_year: None,
        end_year: None,
        folder_name: title.to_string(),
        monitor_mode: "all".to_string(),
        allow_upgrades: true,
        allow_pt_upgrades: false,
        custom_query_tokens: String::new(),
        restrict_to_uploader: String::new(),
        alternate_titles: String::new(),
        only_groups: String::new(),
        cumulative_prior_episodes,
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
    RssItem {
        usenet: None,
        title: title.to_string(),
        link: String::new(),
        guid: String::new(),
        torrent: String::new(),
        magnet: String::new(),
        info_hash: String::new(),
        group: "Group".to_string(),
        resolution: "1080".to_string(),
        is_batch: false,
        categories: Vec::new(),
        posted: None,
        size_bytes: 0,
        source: RssSource::Nyaa,
    }
}

fn resolved(found: &MatchResult) -> Vec<i32> {
    let mut eps: Vec<i32> = found.resolved_eps.iter().copied().collect();
    eps.sort_unstable();
    eps
}

#[test]
fn a_number_in_the_series_name_is_not_tagged() {
    let meta = vec![SeriesMeta::from_series(&series(1, "Kaiju No. 8", 12, 0))];
    let found = best_series_match(
        &item("[Group] Kaiju No. 8 - 10 (1080p) [ABCD1234].mkv"),
        &meta,
    )
    .expect("Kaiju No. 8 matches");
    assert_eq!(resolved(&found), vec![10]);
}

#[test]
fn an_absolute_number_maps_through_the_series_offset() {
    // Jujutsu Kaisen's third season (47 episodes before it) ships as
    // `- 56`: its episode 9.
    let meta = vec![SeriesMeta::from_series(&series(
        1,
        "Jujutsu Kaisen",
        12,
        47,
    ))];
    let found = best_series_match(
        &item("[SubsPlease] Jujutsu Kaisen - 56 (1080p) [0F106B43].mkv"),
        &meta,
    )
    .expect("Jujutsu Kaisen matches");
    assert_eq!(resolved(&found), vec![9]);
    assert_eq!(found.resolution_mode, "absolute_mapped");
}

/// Naruto: Shippuden has 220 episodes before it and 500 of its own, so its
/// releases' numbers past 220 are its own. A sequel released under the
/// earlier entry's name is counted on.
#[test]
fn a_number_past_the_offset_the_series_has_is_its_own_under_its_own_name() {
    let shippuden = vec![
        SeriesMeta::from_series(&series(1, "NARUTO: Shippuuden", 500, 220))
            .with_earlier_names(&["NARUTO".to_string()]),
    ];
    for (title, wanted) in [
        (
            "[HorribleSubs] Naruto Shippuuden - 311 [1080p].mkv",
            311..=311,
        ),
        ("[Taka]_Naruto_Shippuuden_311-352_[720p][BATCH]", 311..=352),
    ] {
        let found = best_series_match(&item(title), &shippuden).expect(title);
        assert_eq!(resolved(&found), wanted.collect::<Vec<i32>>(), "{title}");
        assert_eq!(found.resolution_mode, "own_numbers", "{title}");
    }
    let hero = vec![
        SeriesMeta::from_series(&series(1, "Boku no Hero Academia 2", 25, 13))
            .with_franchise_names(&["Boku no Hero Academia".to_string()])
            .with_earlier_names(&["Boku no Hero Academia".to_string()]),
    ];
    let title = "[Group] Boku no Hero Academia - 20 (1080p) [ABCD1234].mkv";
    let found = best_series_match(&item(title), &hero).expect(title);
    assert_eq!(resolved(&found), vec![7]);
    assert_eq!(found.resolution_mode, "absolute_mapped");
}

/// A pack of a second part goes on from the first part's twelve, `Part.2`
/// and all, and K-ON!! is its own show by its punctuation.
#[test]
fn a_pack_is_numbered_as_the_grab_and_the_import_read_it() {
    let sequel = |title: &str, episodes: i32, offset: i32, earlier: &str| {
        vec![
            SeriesMeta::from_series(&series(1, title, episodes, offset))
                .with_franchise_names(&[earlier.to_string()])
                .with_earlier_names(&[earlier.to_string()]),
        ]
    };
    let stone = sequel(
        "JoJo's Bizarre Adventure: STONE OCEAN Part 2",
        26,
        12,
        "JoJo's Bizarre Adventure: STONE OCEAN",
    );
    let title = "[DBD-Raws][JOJO的奇妙冒险 石之海/JoJo's Bizarre Adventure Stone Ocean/ジョジョの奇妙な冒険 ストーンオーシャン][Part.2/第2クール][13-24TV][1080P][BDRip][HEVC-10bit][FLAC][MKV]";
    let found = best_series_match(&item(title), &stone).expect(title);
    assert_eq!(resolved(&found), (1..=12).collect::<Vec<i32>>());
    assert_eq!(found.resolution_mode, "absolute_mapped");

    let k_on = sequel("K-ON!!", 26, 13, "K-ON!");
    let title = "K-ON!!_Ep16-18_[1080p,BluRay,x264]_-_THORA";
    let found = best_series_match(&item(title), &k_on).expect(title);
    assert_eq!(resolved(&found), vec![16, 17, 18]);
    assert_eq!(found.resolution_mode, "own_numbers");
}

#[test]
fn a_bare_number_after_the_series_name_is_its_episode() {
    // EternalAnimes' dashless weekly.
    let meta = vec![SeriesMeta::from_series(&series(1, "Dark Gathering", 25, 0))];
    let found = best_series_match(
        &item("[EA]Dark_Gathering_24_[1920x1080][HEVC][831E9094].mkv"),
        &meta,
    )
    .expect("Dark Gathering matches");
    assert_eq!(resolved(&found), vec![24]);
    assert_eq!(found.parsed.parse_mode, "after_name");
}

#[test]
fn an_exact_tie_goes_to_the_oldest_row_not_list_order() {
    // Two rows with the same name (a re-add) score the same; the older
    // row wins whichever comes first in the list.
    let newer = SeriesMeta::from_series(&series(9, "Show Title", 12, 0));
    let older = SeriesMeta::from_series(&series(3, "Show Title", 12, 0));
    let found = best_series_match(
        &item("[Group] Show Title - 05 (1080p)"),
        &[newer.clone(), older.clone()],
    )
    .expect("matches");
    assert_eq!(found.series.id, 3);
    let found = best_series_match(&item("[Group] Show Title - 05 (1080p)"), &[older, newer])
        .expect("matches");
    assert_eq!(found.series.id, 3);
}

#[test]
fn a_later_season_pack_never_matches_a_series_named_by_no_season() {
    // Nothing on disk for a finished series makes the blind-batch path
    // grab whatever matches: another season's pack must not.
    let mut mob = series(1, "Mob Psycho 100", 12, 0);
    mob.status = "FINISHED".to_string();
    let mut kaiju = series(2, "Kaiju No. 8", 12, 0);
    kaiju.status = "FINISHED".to_string();
    let meta = vec![
        SeriesMeta::from_series(&mob),
        SeriesMeta::from_series(&kaiju),
    ];
    for title in [
        "[DIY] Mob Psycho 100 III (BD 1080p HEVC FLAC) [Dual-Audio]",
        "[Group] Kaiju No. 8 S2 (BD 1080p)",
    ] {
        let mut pack = item(title);
        pack.is_batch = true;
        assert!(best_series_match(&pack, &meta).is_none(), "{title}");
    }
    // Its own first season still matches.
    assert!(best_series_match(&item("[Group] Kaiju No. 8 S1 (BD 1080p)"), &meta).is_some());
}

#[test]
fn a_later_seasons_tag_never_matches_a_show_kept_as_one_entry() {
    // Crunchyroll's season 14 is not TVDB's, and a feed item says no more
    // than its name. The show's own numbers match.
    let meta = vec![SeriesMeta::from_series(&series(1, "ONE PIECE", 1200, 0))];
    for title in [
        "One Piece S14E16 Unwavering Justice The Navys Proud Log 1080p CR WEB-DL.AAC2.0 H 264-VARYG (Multi-Subs)",
        "[Yameii] ONE PIECE - S23E01 [English Dub] [CR WEB-DL 720p H264 AAC] [ACF8D8C0]",
    ] {
        assert!(best_series_match(&item(title), &meta).is_none(), "{title}");
    }
    let found = best_series_match(&item("[Group] One Piece - 497 (1080p)"), &meta);
    assert_eq!(resolved(&found.expect("its own number")), [497]);
}

#[test]
fn a_part_dash_episode_scores_as_a_season_dash_episode() {
    let item = item("[Group] Show Part 2 - 05 (1080p)");
    assert_eq!(parse_release(&item).parse_mode, "season_dash_episode");
}

#[test]
fn a_bracket_only_item_matches_no_series_by_its_empty_name() {
    // `[Group][Show][01][1080p]` normalizes to nothing, and an empty
    // title is contained in every alias: it must not score 1.0 against
    // every row.
    let mut oshi = series(1, "Oshi no Ko", 11, 0);
    oshi.title_english = "[Oshi No Ko]".to_string();
    let meta = vec![
        SeriesMeta::from_series(&series(2, "Kaiju No. 8", 12, 0)),
        SeriesMeta::from_series(&oshi),
    ];
    assert!(best_series_match(&item("[Group][Show][01][1080p]"), &meta).is_none());
    // Where the parser reads a series title, the item matches by it.
    let found = best_series_match(&item("[Group][Oshi no Ko][01][1080p]"), &meta)
        .expect("the series title names Oshi no Ko");
    assert_eq!(found.series.id, 1);
    assert_eq!(resolved(&found), vec![1]);
    // The bracketed English title matches Oshi no Ko's releases only.
    let found = best_series_match(&item("[Group] Oshi no Ko - 05 (1080p)"), &meta)
        .expect("Oshi no Ko matches");
    assert_eq!(found.series.id, 1);
    assert!(
        best_series_match(&item("[Group] Kaiju No. 8 - 05 (1080p)"), &meta)
            .is_some_and(|found| found.series.id == 2)
    );
}

/// A later cour with a rule's offset that TVDB keeps in the earlier
/// cour's season (12 before it, TVDB season 1): a feed item tagged with
/// that season counts on, so `S01E14` is its episode 2, never episode 14,
/// and the earlier cour's `S01E05` is none of its episodes.
#[test]
fn a_later_cour_reads_its_tvdb_season_tags_counting_on() {
    let mut cour = series(2, "Show Title Part 2", 13, 12);
    cour.cumulative_offset_source = "rule".to_string();
    cour.cumulative_offset_season = Some(1);
    let alone = [SeriesMeta::from_series(&cour)];
    let title = |tag: &str| format!("[Group] Show Title Part 2 - {tag} [1080p]");

    let found = best_series_match(&item(&title("S01E14")), &alone).expect("S01E14 matches");
    assert_eq!(resolved(&found), vec![2]);
    let found = best_series_match(&item(&title("S01E13")), &alone).expect("S01E13 matches");
    assert_eq!(resolved(&found), vec![1]);
    let earlier = best_series_match(&item(&title("S01E05")), &alone);
    assert!(
        earlier.as_ref().is_none_or(|m| m.resolved_eps.is_empty()),
        "{:?}",
        earlier.as_ref().map(|m| (m.resolution_mode, resolved(m)))
    );
}

/// A tag counts from the start of TVDB's season and a bare number from the
/// start of the show, where the two differ: 38 episodes before the cour, 13
/// of them in TVDB's season 2. The same with no TV season on record before
/// it (offset 0).
#[test]
fn a_tag_counts_on_from_its_own_season_not_from_the_show() {
    let mut cour = series(2, "Show Title Season 2 Part 2", 12, 38);
    cour.cumulative_offset_source = "rule".to_string();
    cour.cumulative_offset_season = Some(2);
    cour.cumulative_offset_season_prior = Some(13);
    let read = |series: &crate::models::series::Series, number: &str| {
        let alone = [SeriesMeta::from_series(series)];
        let title = format!("[Group] Show Title - {number} [1080p]");
        best_series_match(&item(&title), &alone).map(|found| resolved(&found))
    };

    assert_eq!(read(&cour, "S02E15"), Some(vec![2]));
    assert_eq!(read(&cour, "40"), Some(vec![2]));
    assert!(read(&cour, "S02E02").is_none_or(|eps| eps.is_empty()));

    cour.cumulative_prior_episodes = 0;
    cour.cumulative_offset_source = "walk".to_string();
    assert_eq!(read(&cour, "S02E15"), Some(vec![2]));
    assert!(read(&cour, "S02E02").is_none_or(|eps| eps.is_empty()));

    cour.episode_numbering = "anilist".to_string();
    assert_eq!(read(&cour, "S02E02"), Some(vec![2]));
}

/// Steel Ball Run 2nd - 3rd STAGE (offset 1 from its split) reads
/// every bare number absolute only, and 1st STAGE takes its own `- 01`.
#[test]
fn a_split_part_reads_feed_numbers_absolute_only() {
    let mut second = series(2, "Steel Ball Run", 11, 1);
    second.cumulative_offset_source = "split".to_string();
    second.cumulative_offset_season = Some(6);
    // The MAL entry's title, which `series_metas` gives both parts: a
    // release under it names no more than the series.
    second.alternate_titles = "Steel Ball Run: JoJo no Kimyou na Bouken".to_string();
    let first = series(1, "Steel Ball Run", 1, 0);
    let title = |n: &str| format!("[Group] Steel Ball Run - {n} [1080p NF WEB-DL AVC AAC]");

    let found = best_series_match(&item(&title("07")), &[SeriesMeta::from_series(&second)])
        .expect("- 07 matches 2nd - 3rd STAGE");
    assert_eq!(resolved(&found), vec![6]);
    assert_eq!(found.resolution_mode, "absolute_mapped");

    // `- 01` is no episode of the split part.
    let alone = best_series_match(&item(&title("01")), &[SeriesMeta::from_series(&second)]);
    assert!(
        alone.as_ref().is_none_or(|m| m.resolved_eps.is_empty()),
        "{:?}",
        alone.as_ref().map(|m| m.resolution_mode)
    );
    // With 1st STAGE tracked too, it is 1st STAGE's episode 1.
    let both = [
        SeriesMeta::from_series(&second),
        SeriesMeta::from_series(&first),
    ];
    let found = best_series_match(&item(&title("01")), &both).expect("1st STAGE takes - 01");
    assert_eq!(found.series.id, 1);
    assert_eq!(resolved(&found), vec![1]);
    // Its logical key is 1st STAGE's episode 1; 2nd - 3rd STAGE's `- 02`
    // (its episode 1) is another item, not a second copy of it.
    let first_key = logical_episode_key(&found);
    let found = best_series_match(&item(&title("02")), &both).expect("- 02 matches");
    assert_eq!(found.series.id, 2);
    assert_eq!(resolved(&found), vec![1]);
    assert_ne!(first_key, logical_episode_key(&found));

    // TVDB's season 6 tags count on from 1st STAGE; a season marker
    // before a bare number is a bare number; another season's tag counts
    // within it.
    let alone = [SeriesMeta::from_series(&second)];
    for (title, eps) in [
        (
            "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E06 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]",
            vec![5],
        ),
        ("[Group] Steel Ball Run S1 - 07 [1080p]", vec![6]),
        ("[Group] Steel Ball Run S01E06 [1080p]", vec![6]),
    ] {
        let found = best_series_match(&item(title), &alone).expect(title);
        assert_eq!(resolved(&found), eps, "{title}");
    }

    // With 1st STAGE tracked under the same alias, a season-1-shaped
    // title still goes to the part that holds the episode: 1st STAGE has
    // one episode, so its explicit `S01E06` places nothing.
    for (title, eps) in [
        ("[Group] Steel Ball Run S1 - 07 [1080p]", vec![6]),
        ("[Group] Steel Ball Run S01E06 [1080p]", vec![6]),
    ] {
        let found = best_series_match(&item(title), &both).expect(title);
        assert_eq!(found.series.id, 2, "{title}");
        assert_eq!(resolved(&found), eps, "{title}");
    }

    // AniList numbering chosen on the series page: the offset is never
    // applied.
    let mut anilist = second.clone();
    anilist.episode_numbering = "anilist".to_string();
    let found = best_series_match(&item(&title("07")), &[SeriesMeta::from_series(&anilist)])
        .expect("- 07 matches");
    assert_eq!(resolved(&found), vec![7]);
}

// ── Steel Ball Run under its real titles ──────────────────────────────────

/// A vendored franchise graph (`tests/fixtures/franchises/<name>.json`).
fn franchise_graph(name: &str) -> FranchiseGraph {
    #[derive(serde::Deserialize)]
    struct Fixture {
        #[serde(flatten)]
        graph: FranchiseGraph,
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/fixtures/franchises/{name}.json"));
    let text = std::fs::read_to_string(path).expect("franchise fixture");
    serde_json::from_str::<Fixture>(&text)
        .expect("franchise fixture parses")
        .graph
}

/// The vendored JoJo franchise graph.
fn jojo_graph() -> FranchiseGraph {
    franchise_graph("jojo")
}

fn graph_node(graph: &FranchiseGraph, id: i64) -> &GraphNode {
    graph.nodes.iter().find(|n| n.id == id).expect("node")
}

/// The AniList detail the metadata cache holds for entry `id`: its
/// titles, synonyms and its relations as the graph's edges list them.
fn cached_detail(graph: &FranchiseGraph, id: i64) -> AnimeDetail {
    let node = graph_node(graph, id);
    let relations = graph
        .edges
        .iter()
        .filter(|e| e.from == id)
        .map(|e| {
            let to = graph_node(graph, e.to);
            RelatedEntry {
                id: to.id,
                id_mal: to.mal_id,
                title_romaji: to.title_romaji.clone(),
                title_english: to.title_english.clone(),
                title_native: to.title_native.clone(),
                cover_url: String::new(),
                format: to.format.clone(),
                status: "FINISHED".to_string(),
                status_display: String::new(),
                episodes: to.episodes,
                relation_type: e.relation.clone(),
                season_year: to.season_year,
                media_type: "ANIME".to_string(),
            }
        })
        .collect();
    AnimeDetail {
        id,
        id_mal: node.mal_id,
        title_romaji: node.title_romaji.clone(),
        title_english: node.title_english.clone(),
        title_native: node.title_native.clone(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: node.format.clone(),
        status: "RELEASING".to_string(),
        status_display: String::new(),
        episodes: node.episodes,
        duration: None,
        season: String::new(),
        season_year: node.season_year,
        end_year: node.end_year,
        is_adult: false,
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: node.synonyms.clone(),
        streaming_episodes: Vec::new(),
        relations,
    }
}

const SBR_1ST: i64 = 190327;
const SBR_2ND: i64 = 210482;

/// MAL 61469's titles, which `mal_entry_titles` stores for both parts.
fn sbr_mal_titles() -> Vec<String> {
    vec![
        "Steel Ball Run: JoJo no Kimyou na Bouken".to_string(),
        "STEEL BALL RUN JoJo's Bizarre Adventure".to_string(),
    ]
}

/// The library rows for 1st STAGE (id 1) and 2nd - 3rd STAGE (id 2) as
/// `series_metas` builds them: the MAL entry's titles as aliases when
/// `with_mal_titles`, the entry names and franchise words from the
/// cached detail, and the franchise.
fn sbr_metas(graph: &FranchiseGraph, with_mal_titles: bool) -> Vec<SeriesMeta> {
    let row = |id: i64, anilist_id: i64| {
        let node = graph_node(graph, anilist_id);
        let mut row = series(id, &node.title_romaji, node.episodes.unwrap_or(0), 0);
        row.anilist_id = anilist_id;
        row.mal_id = node.mal_id;
        row.title_english = node.title_english.clone();
        row.title_native = node.title_native.clone();
        row.format = node.format.clone();
        row
    };
    let first = row(1, SBR_1ST);
    let mut second = row(2, SBR_2ND);
    second.cumulative_prior_episodes = 1;
    second.cumulative_offset_source = "split".to_string();
    second.cumulative_offset_season = Some(6);
    let extra = if with_mal_titles {
        sbr_mal_titles()
    } else {
        Vec::new()
    };
    [first, second]
        .iter()
        .map(|row| {
            // The library row's stored offset stands in for the target's,
            // as `identify::load_graph` has it.
            let mut graph = graph.clone();
            if row.cumulative_prior_episodes > 0 {
                graph.offsets.push(OffsetRow {
                    id: row.anilist_id,
                    episodes: row.cumulative_prior_episodes,
                });
            }
            SeriesMeta::from_series_with(row, &extra)
                .with_detail(Some(&cached_detail(&graph, row.anilist_id)))
                .with_franchise(graph.build(row.anilist_id, &[]).map(Arc::new))
        })
        .collect()
}

/// The series id and episodes the sweep takes a title for, or `None`
/// when no row takes it, `identify` hands it to no row, or the winner's
/// name is not exact (the sweep's "Title does not name the series
/// exactly").
fn sweep_takes(title: &str, metas: &[SeriesMeta]) -> Option<(i64, Vec<i32>)> {
    let best = best_series_match(&item(title), metas);
    let identified = identified_series_match(&item(title), metas).found();
    assert_eq!(
        best.as_ref().map(|m| (m.series.id, resolved(m))),
        identified.as_ref().map(|m| (m.series.id, resolved(m))),
        "identify moved {title}"
    );
    identified
        .filter(|m| m.alias_score >= 1.0)
        .map(|m| (m.series.id, resolved(&m)))
}

#[test]
fn steel_ball_run_feed_titles_go_to_the_part_that_holds_them() {
    let graph = jojo_graph();
    let metas = sbr_metas(&graph, true);
    for (title, wanted) in [
        // The franchise first, the entry name after it: no alias holds
        // it whole, the entry name does.
        (
            "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 05 [1080p NF WEB-DL AVC AAC][MultiSub][9867D87D]",
            Some((2, vec![4])),
        ),
        (
            "[Group] JoJo no Kimyou na Bouken: Steel Ball Run - 01 [1080p NF WEB-DL AVC AAC][MultiSub]",
            Some((1, vec![1])),
        ),
        // MAL's romaji, TVDB's season 6 numbering.
        (
            "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E06 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]",
            Some((2, vec![5])),
        ),
        // MAL's English.
        (
            "[Group] Steel Ball Run - JoJo's Bizarre Adventure - 11 (1080p)",
            Some((2, vec![10])),
        ),
        // Both rows' entry name; an explicit tag is taken as written and
        // only 2nd - 3rd STAGE holds an episode 9.
        (
            "[Group] JoJo no Kimyou na Bouken - Steel Ball Run - S01E09 [1080p]",
            Some((2, vec![9])),
        ),
        // The franchise name with TVDB's season 6 tag is the split part
        // that counts in that season.
        (
            "[Group] JoJos Bizarre Adventure S06E08 [NF WebRip 1080p H265]",
            Some((2, vec![7])),
        ),
        (
            "[Group] JoJo's Bizarre Adventure (JoJo no Kimyou na Bouken) - S06E04 [1080p]",
            Some((2, vec![3])),
        ),
        // Without the season it names no entry of the franchise, and
        // another season's tag is another part's.
        ("[Group] JoJo's Bizarre Adventure - 08 [1080p]", None),
        ("[Group] JoJo's Bizarre Adventure - S05E08 [1080p]", None),
    ] {
        assert_eq!(sweep_takes(title, &metas), wanted, "{title}");
    }

    // MAL's own titles are aliases of both parts: these name them by an
    // alias, not just by the entry name.
    for title in [
        "[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E06 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]",
        "[Group] Steel Ball Run - JoJo's Bizarre Adventure - 11 (1080p)",
    ] {
        for meta in &metas {
            assert!(alias_score(title, meta) >= 1.0, "{title}");
        }
        for meta in &sbr_metas(&graph, false) {
            assert!(alias_score(title, meta) < 1.0, "{title}");
        }
    }
}

/// `series_metas` reads a split part's MAL entry titles
/// (`mal_entry_titles`) and every row's cached detail from the database:
/// both parts take the MAL titles, a MAL-fallback row of the same MAL id
/// does not (its titles are MAL's already), and the cached details give
/// the entry names.
#[tokio::test]
async fn series_metas_reads_the_mal_entry_titles_and_the_cached_details() {
    use crate::models::{mal_entry_titles, metadata_cache};
    let db = crate::test_support::in_memory_pool().await;
    let graph = jojo_graph();
    let insert = |anilist_id: i64, title: String, episodes: i32, offset: i32| {
        let db = db.clone();
        async move {
            sqlx::query(
                "INSERT INTO series (anilist_id, mal_id, title, title_romaji, folder_name, format, \
                 episodes, cumulative_prior_episodes, cumulative_offset_source, cumulative_offset_season) \
                 VALUES (?, 61469, ?, ?, ?, 'ONA', ?, ?, ?, ?)",
            )
            .bind(anilist_id)
            .bind(&title)
            .bind(&title)
            .bind(&title)
            .bind(episodes)
            .bind(offset)
            .bind(if offset > 0 { "split" } else { "" })
            .bind((offset > 0).then_some(6))
            .execute(&db)
            .await
            .expect("insert series");
            sqlx::query_scalar::<_, i64>("SELECT id FROM series WHERE anilist_id = ?")
                .bind(anilist_id)
                .fetch_one(&db)
                .await
                .expect("series id")
        }
    };
    let title = |id: i64| graph_node(&graph, id).title_romaji.clone();
    let first = insert(SBR_1ST, title(SBR_1ST), 1, 0).await;
    let second = insert(SBR_2ND, title(SBR_2ND), 11, 1).await;
    let fallback = insert(-61469, "Some MAL Fallback Row".to_string(), 12, 0).await;
    for (series_id, anilist_id) in [(first, SBR_1ST), (second, SBR_2ND)] {
        metadata_cache::upsert(
            &db,
            series_id,
            anilist_id,
            Some(61469),
            &cached_detail(&graph, anilist_id),
        )
        .await
        .expect("cache detail");
    }
    mal_entry_titles::set(&db, 61469, &sbr_mal_titles())
        .await
        .expect("store MAL titles");

    let rows = series::get_all(&db).await.expect("rows");
    let metas = series_metas(&db, &rows).await;
    let meta = |id: i64| metas.iter().find(|m| m.series.id == id).expect("meta");
    let has_form = |m: &SeriesMeta, form: &str| m.alias_forms.iter().any(|f| f.normalized == form);
    for id in [first, second] {
        assert!(has_form(
            meta(id),
            "steel ball run jojo no kimyou na bouken"
        ));
        assert!(has_form(
            meta(id),
            "steel ball run jojo s bizarre adventure"
        ));
        assert!(
            meta(id)
                .entry_names
                .iter()
                .any(|n| n.normalized == "steel ball run")
        );
        assert!(meta(id).franchise_words.contains("bouken"));
    }
    assert!(!has_form(
        meta(fallback),
        "steel ball run jojo no kimyou na bouken"
    ));
    assert!(meta(fallback).entry_names.is_empty());

    let found = identified_series_match(
        &item("[DKB] Steel Ball Run: JoJo no Kimyou na Bouken - S06E06 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]"),
        &metas,
    )
    .found()
    .expect("matches");
    assert_eq!((found.series.id, resolved(&found)), (second, vec![5]));
    assert!(found.alias_score >= 1.0);
}

#[test]
fn an_entry_name_beside_franchise_words_names_the_entry() {
    // No MAL titles here: the entry name alone has to carry these.
    let graph = jojo_graph();
    let metas = sbr_metas(&graph, false);
    for meta in &metas {
        assert!(
            meta.entry_names
                .iter()
                .any(|n| n.normalized == "steel ball run"),
            "{:?}",
            meta.entry_names
        );
        assert!(
            !meta
                .entry_names
                .iter()
                .any(|n| n.normalized == "2nd 3rd stage"),
            "a stage marker is no entry name: {:?}",
            meta.entry_names
        );
    }
    for (title, wanted) in [
        (
            "[Erai-raws] JoJo no Kimyou na Bouken: Steel Ball Run - 05 [1080p NF WEB-DL AVC AAC][MultiSub][9867D87D]",
            Some((2, vec![4])),
        ),
        (
            "[Group] JoJo no Kimyou na Bouken - Steel Ball Run - S01E09 [1080p]",
            Some((2, vec![9])),
        ),
        // The entry's words among others name another show.
        ("[Fan] Steel Ball Run Abridged - 09 [1080p]", None),
        (
            "[Fan] Some Other Show: Steel Ball Run Fan Cut - 09 [1080p]",
            None,
        ),
    ] {
        assert_eq!(sweep_takes(title, &metas), wanted, "{title}");
    }

    // The franchise name after the entry name. The franchise and entry
    // names are anchors too, so the number right after the franchise name
    // is the (absolute) episode: 2nd - 3rd STAGE's first.
    let title = "[Some-Stuffs] Steel Ball Run - JoJo's Bizarre Adventure 02 (1080p) [34ED0FF1]";
    let found = best_series_match(&item(title), &metas).expect(title);
    assert_eq!((found.series.id, resolved(&found)), (2, vec![1]), "{title}");
    assert!(found.alias_score >= 1.0, "{}", found.alias_score);
    // `identify` reads no episode claim in a bare trailing number, and
    // both parts carry the synonym that names it: a tie with 1st STAGE,
    // which the library tracks, so the sweep takes it for neither.
    assert!(
        matches!(
            identified_series_match(&item(title), &metas),
            SeriesMatch::Tied { .. }
        ),
        "{title}"
    );
}

/// "Franchise Name: Entry Words Here", whose prequel is "Franchise Name:
/// Earlier Entry".
fn entry_and_prequel() -> FranchiseGraph {
    let node = |id: i64, romaji: &str| GraphNode {
        id,
        title_romaji: romaji.to_string(),
        format: "TV".to_string(),
        episodes: Some(12),
        ..GraphNode::default()
    };
    FranchiseGraph {
        nodes: vec![
            node(10, "Franchise Name: Earlier Entry"),
            node(11, "Franchise Name: Entry Words Here"),
        ],
        edges: vec![crate::services::identify::GraphEdge {
            from: 11,
            to: 10,
            relation: "PREQUEL".to_string(),
        }],
        ..FranchiseGraph::default()
    }
}

#[test]
fn a_real_alias_wins_a_tie_over_an_entry_name() {
    let graph = entry_and_prequel();
    let mut by_entry_name = series(1, "Franchise Name: Entry Words Here", 12, 0);
    by_entry_name.anilist_id = 11;
    let by_entry_name =
        SeriesMeta::from_series(&by_entry_name).with_detail(Some(&cached_detail(&graph, 11)));
    let by_alias = SeriesMeta::from_series(&series(2, "Entry Words Here", 12, 0));
    let title = "[Group] Entry Words Here - Franchise Name - 05 (1080p)";

    // Alone, the entry name names the series exactly.
    let found = best_series_match(&item(title), std::slice::from_ref(&by_entry_name))
        .expect("the entry name matches");
    assert!(found.alias_score >= 1.0, "{}", found.alias_score);
    assert_eq!(resolved(&found), vec![5]);
    // Without the detail there is no entry name, and the words alone
    // fall short of exact.
    let bare = SeriesMeta::from_series(&by_entry_name.series);
    assert!(
        best_series_match(&item(title), &[bare]).is_none_or(|m| m.alias_score < 1.0),
        "{title}"
    );

    // Beside a row whose own title is in the release, that row wins the
    // tie although it is the newer row.
    for metas in [
        [by_entry_name.clone(), by_alias.clone()],
        [by_alias.clone(), by_entry_name.clone()],
    ] {
        let found = best_series_match(&item(title), &metas).expect("matches");
        assert_eq!(found.series.id, 2, "{title}");
    }
}

// ── The item's title inside an alias ───────────────────────────────────────

/// `score_alias_overlap` for one title against one row.
fn alias_score(title: &str, meta: &SeriesMeta) -> f32 {
    let parsed = parse_release(&item(title));
    let tokens = auto_search::token_set(&parsed.normalized_title);
    let core_tokens = auto_search::token_set(&parsed.core_title);
    let view = ItemView {
        normalized: &parsed.normalized_title,
        words: &parsed.normalized_words,
        tokens: &tokens,
        core: &parsed.core_title,
        core_tokens: &core_tokens,
        collapsed: &parsed.collapsed_title,
        collapsed_core: &parsed.collapsed_core_title,
    };
    score_alias_overlap(
        &view,
        &AliasSet {
            alias_forms: &meta.alias_forms,
            core_aliases: &meta.core_aliases,
            core_tokens: &meta.core_tokens,
            collapsed_aliases: &meta.collapsed_aliases,
            collapsed_core_aliases: &meta.collapsed_core_aliases,
            franchise_words: &meta.franchise_words,
            own_season_words: meta.own_season_words_for(parsed.season_hint),
        },
    )
}

#[test]
fn a_title_inside_an_alias_counts_only_on_word_boundaries_with_nothing_more_left() {
    // Season and part markers and generic words are all an alias may hold
    // beyond the title (the core forms already drop `2nd Season` and the
    // like; `II` and `the Movie` stay in them).
    let second = SeriesMeta::from_series(&series(1, "Mob Psycho 100 II", 13, 12));
    assert!(alias_score("[Group] Mob Psycho 100 (BD 1080p)", &second) >= 1.0);
    let movie = SeriesMeta::from_series(&series(1, "Kimetsu no Yaiba the Movie", 1, 0));
    assert!(alias_score("[Group] Kimetsu no Yaiba [01]", &movie) >= 1.0);
    // Any other word left over is the alias naming more than the title.
    let gekijouban = SeriesMeta::from_series(&series(1, "Gekijouban Kimetsu no Yaiba", 1, 0));
    assert!(alias_score("[Group] Kimetsu no Yaiba [01]", &gekijouban) < 1.0);

    // A number the alias holds is part of its name: "Mob Psycho" is not
    // "Mob Psycho 100 II", "Kaiju" is not "Kaiju No. 8", and "Ju No 8" is
    // no run of its words at all.
    assert!(alias_score("[Group] Mob Psycho (BD 1080p)", &second) < 1.0);
    let kaiju = SeriesMeta::from_series(&series(1, "Kaiju No. 8", 12, 0));
    assert!(alias_score("[Group] Kaiju [01][1080p]", &kaiju) < 0.82);
    assert!(alias_score("[Group] Ju No 8 [01][1080p]", &kaiju) < 0.82);

    // Spacing and punctuation aside: "ReZero" is the alias's "Re:Zero".
    let rezero = SeriesMeta::from_series(&series(
        1,
        "Re:Zero kara Hajimeru Isekai Seikatsu the Movie",
        1,
        0,
    ));
    assert!(alias_score("[Group] ReZero kara Hajimeru Isekai Seikatsu [01]", &rezero) >= 1.0);
}

#[test]
fn a_franchise_name_alone_is_not_inside_an_entry_alias() {
    // The collapsed franchise name sits inside the collapsed MAL English
    // title, but not on word boundaries.
    let graph = jojo_graph();
    let metas = sbr_metas(&graph, true);
    for meta in &metas {
        assert!(
            alias_score(
                "[Group] JoJos Bizarre Adventure S05E08 [NF WebRip 1080p H265]",
                meta
            ) < 0.82,
            "{}",
            meta.series.id
        );
        assert!(
            alias_score("[Group] JoJo's Bizarre Adventure [08][1080p]", meta) < 0.82,
            "{}",
            meta.series.id
        );
    }
}

#[test]
fn an_alias_may_hold_its_franchise_words_beyond_the_title() {
    // "Steel Ball Run" inside MAL's "Steel Ball Run: JoJo no Kimyou na
    // Bouken": the rest is the franchise's name, known from the detail.
    let graph = jojo_graph();
    let with_detail = &sbr_metas(&graph, true)[1];
    let title = "[Group] Steel Ball Run [05][1080p]";
    assert!(alias_score(title, with_detail) >= 1.0);
    // Without the detail the franchise's words are unknown.
    let no_detail = SeriesMeta::from_series_with(&with_detail.series, &sbr_mal_titles());
    assert!(alias_score(title, &no_detail) < 1.0);
}

// ── A season the series' own names give ─────────────────────────────────────

/// Library rows for entries of a vendored franchise graph, as
/// `series_metas` builds them from their cached details: `(library id,
/// AniList id)` pairs.
fn fixture_metas(graph: &FranchiseGraph, rows: &[(i64, i64)]) -> Vec<SeriesMeta> {
    titled_metas(graph, rows, |node| &node.title_romaji)
}

/// [`fixture_metas`] with the series' own title picked by `title`.
fn titled_metas(
    graph: &FranchiseGraph,
    rows: &[(i64, i64)],
    title: fn(&GraphNode) -> &str,
) -> Vec<SeriesMeta> {
    rows.iter()
        .map(|&(id, anilist_id)| {
            let node = graph_node(graph, anilist_id);
            let mut row = series(id, title(node), node.episodes.unwrap_or(0), 0);
            row.title_romaji = node.title_romaji.clone();
            row.anilist_id = anilist_id;
            row.mal_id = node.mal_id;
            row.title_english = node.title_english.clone();
            row.title_native = node.title_native.clone();
            row.format = node.format.clone();
            row.episodes = node.episodes;
            SeriesMeta::from_series(&row)
                .with_detail(Some(&cached_detail(graph, anilist_id)))
                .with_franchise(graph.build(anilist_id, &[]).map(Arc::new))
        })
        .collect()
}

/// A sequel's weekly release often names only the franchise and the
/// season (`JUJUTSU KAISEN S03E08`). No alias of the third season holds
/// that name with nothing more left over, but its own names say season
/// 3 ("JUJUTSU KAISEN Season 3: The Culling Game Part 1"), so the rest
/// of an alias may be its entry name.
#[test]
fn a_season_the_series_names_lets_an_alias_hold_its_entry_name() {
    let graph = franchise_graph("jujutsu-kaisen");
    let metas = fixture_metas(&graph, &[(1, 113415), (2, 145064), (3, 172463)]);
    assert_eq!(metas[2].named_season, Some(3));
    for (title, wanted) in [
        (
            "[Breeze] JUJUTSU KAISEN S03E08 [1080p AV1] (weekly)",
            Some((3, vec![8])),
        ),
        (
            "[Anime Time] Jujutsu Kaisen - S03E01 [1080p][HEVC 10bit x265][AAC][Dual-Audio] [Multi Sub] [Weekly]",
            Some((3, vec![1])),
        ),
        (
            "[Breeze] JUJUTSU KAISEN S03 [1080p AV1][Dual Audio]",
            Some((3, vec![])),
        ),
        // Each season still takes its own.
        ("[Group] Jujutsu Kaisen S02E08 [1080p]", Some((2, vec![8]))),
    ] {
        assert_eq!(sweep_takes(title, &metas), wanted, "{title}");
    }
    // Without the season, or with another one, the entry name is the
    // alias naming more than the release.
    for title in [
        "[Group] Jujutsu Kaisen - 08 [1080p]",
        "[Group] Jujutsu Kaisen S02E08 [1080p]",
        "[Group] Jujutsu Kaisen S04E08 [1080p]",
    ] {
        assert!(alias_score(title, &metas[2]) < 1.0, "{title}");
    }

    let graph = franchise_graph("mushoku-tensei");
    let metas = fixture_metas(&graph, &[(1, 108465), (2, 146065), (3, 178789)]);
    let title = "[Judas] Mushoku Tensei (Jobless Reincarnation) - S03E11 [1080p][HEVC x265 10bit][Multi-Subs] (Weekly)";
    assert_eq!(sweep_takes(title, &metas), Some((3, vec![11])), "{title}");
}

/// The season's own number may be left over too: "Mairimashita!
/// Iruma-kun 4" is the fourth season by its English title.
#[test]
fn a_season_the_series_names_lets_an_alias_hold_its_number() {
    let mut first = series(1, "Mairimashita! Iruma-kun", 23, 0);
    first.title_english = "Welcome to Demon School! Iruma-kun".to_string();
    let mut fourth = series(4, "Mairimashita! Iruma-kun 4", 24, 0);
    fourth.title_english = "Welcome to Demon School! Iruma-kun Season 4".to_string();
    let metas = [
        SeriesMeta::from_series(&first),
        SeriesMeta::from_series(&fourth),
    ];
    let title = "[DKB] Mairimashita! Iruma-kun - S04E23 [1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs][weekly]";
    assert_eq!(sweep_takes(title, &metas), Some((4, vec![23])), "{title}");
    // Another season's tag: the 4 is the alias naming more.
    let title = "[Group] Mairimashita! Iruma-kun - S03E05 [1080p]";
    assert!(alias_score(title, &metas[1]) < 1.0, "{title}");
}

/// A season read only from `Part N` / `Cour N` is no season the series
/// names (a movie's second part, a split cour) and lets an alias hold no
/// more. A split part's TVDB season is not in its names either, but a
/// release tagged with it is the part's.
#[test]
fn a_part_is_no_season_the_series_names_and_a_split_season_tag_is() {
    assert_eq!(
        release_title::named_season("Made in Abyss: Mezameru Shinpi Part 2"),
        None
    );
    assert_eq!(
        release_title::season_marker("Made in Abyss: Mezameru Shinpi Part 2"),
        Some(2)
    );
    assert_eq!(
        release_title::named_season("JUJUTSU KAISEN Season 3: The Culling Game Part 1"),
        Some(3)
    );
    assert_eq!(
        release_title::named_season(
            "Dungeon ni Deai wo Motomeru no wa Machigatteiru Darou ka V: Houjou no Megami-hen"
        ),
        Some(5)
    );

    let movie = SeriesMeta::from_series(&series(1, "Made in Abyss: Mezameru Shinpi Part 2", 1, 0));
    assert_eq!((movie.season_num, movie.named_season), (Some(2), None));
    assert!(
        alias_score(
            "[Vodes] Made in Abyss - S02E01 (v0) [WEB 1080p HEVC]",
            &movie
        ) < 1.0
    );

    // Steel Ball Run 2nd - 3rd STAGE counts in TVDB's season 6, which
    // its names never say. The tag opens the rule for that part alone.
    let metas = sbr_metas(&jojo_graph(), true);
    assert!(metas[1].series.numbering().tag_counts_on(6));
    assert_eq!(metas[1].named_season, None);
    let tagged = "[Group] JoJos Bizarre Adventure S06E08 [NF WebRip 1080p H265]";
    assert!(alias_score(tagged, &metas[1]) >= 1.0);
    assert!(alias_score(tagged, &metas[0]) < 0.82);
    // The AniList titles alone hold it too, before the MAL titles are stored.
    let anilist_only = sbr_metas(&jojo_graph(), false);
    assert!(alias_score(tagged, &anilist_only[1]) >= 1.0);
}

/// "Part 1 & 2" in a series' own title is cut from its core whole, not
/// leaving the "2", so the season 4 weekly doesn't go to "4th Season
/// Part 3".
#[test]
fn a_list_of_parts_in_a_title_leaves_its_core_whole() {
    let mut both = series(
        1,
        "Tensei Shitara Slime Datta Ken 4th Season Part 1 & 2",
        24,
        0,
    );
    both.title_english = "That Time I Got Reincarnated as a Slime Season 4".to_string();
    let mut third = series(2, "Tensei Shitara Slime Datta Ken 4th Season Part 3", 0, 0);
    third.episodes = None;
    let metas = [
        SeriesMeta::from_series(&both),
        SeriesMeta::from_series(&third),
    ];
    assert!(
        metas[0]
            .core_aliases
            .iter()
            .any(|c| c == "tensei shitara slime datta ken"),
        "{:?}",
        metas[0].core_aliases
    );
    let title = "[DKB] Tensei shitara Slime Datta Ken - S04E23 [1080p][HEVC x265 10bit][Multi-Subs][weekly]";
    for meta in &metas {
        assert!(alias_score(title, meta) >= 1.0, "{}", meta.series.title);
    }
    // Both rows hold it exactly; it names no part, so it is not the third.
    assert_eq!(sweep_takes(title, &metas), Some((1, vec![23])), "{title}");
    // A release title's part number is still its own.
    assert_eq!(normalize_core_title("show part 2 05"), "show 05");
}

/// Beside an entry name a release may write the franchise's words, glued
/// or spaced, and generic words; never a sequence marker, which names
/// another entry of it.
#[test]
fn only_franchise_and_generic_words_stand_beside_an_entry_name() {
    let graph = jojo_graph();
    let metas = sbr_metas(&graph, false);
    // "JoJos" is "JoJo s" glued.
    let title = "[Group] JoJos Bizarre Adventure Steel Ball Run - 05 [NF WebRip 1080p H265]";
    assert!(
        metas[1].named_by_entry_name(&parse_release(&item(title))),
        "{title}"
    );
    assert_eq!(sweep_takes(title, &metas), Some((2, vec![4])), "{title}");

    let graph = entry_and_prequel();
    let mut row = series(1, "Franchise Name: Entry Words Here", 12, 0);
    row.anilist_id = 11;
    let meta = SeriesMeta::from_series(&row).with_detail(Some(&cached_detail(&graph, 11)));
    let named = |title: &str| meta.named_by_entry_name(&parse_release(&item(title)));
    assert!(named(
        "[Group] Franchise Name - Entry Words Here - 05 [1080p]"
    ));
    assert!(named(
        "[Group] Franchise Name the Movie - Entry Words Here [1080p]"
    ));
    // "Princess Principal - Crown Handler Chapter 2" is not Chapter 1,
    // though its series title drops the 2; "Final" is the last season.
    assert!(!named(
        "[Group] Franchise Name - Entry Words Here Chapter 2 [BDMV]"
    ));
    assert!(!named(
        "[Group] Franchise Name Final - Entry Words Here - 05 [1080p]"
    ));
    assert!(!named(
        "[Group] Franchise Name II - Entry Words Here - 05 [1080p]"
    ));
    assert!(!named(
        "[Group] Franchise Name 2nd - Entry Words Here - 05 [1080p]"
    ));
}

// ── An alias inside a longer name ──────────────────────────────────────────

/// With NANA tracked, `Banana Fish - 01` is not NANA's episode 1: the
/// alias sits inside another word.
#[test]
fn an_alias_inside_another_word_is_no_match() {
    let metas = [SeriesMeta::from_series(&series(1, "NANA", 47, 0))];
    let banana = "[Commie] Banana Fish - 01 [BD 720p AAC] [93B6C854].mkv";
    assert_eq!(sweep_takes(banana, &metas), None, "{banana}");
    assert!(
        best_series_match(&item(banana), &metas).is_none(),
        "not even as an inexact match: autobrr takes those"
    );
    let nana = "[Group] NANA - 02 (720p).mkv";
    assert_eq!(sweep_takes(nana, &metas), Some((1, vec![2])), "{nana}");

    // Spacing and punctuation aside still counts: whole words of the
    // title, joined, are the alias.
    let rezero = [SeriesMeta::from_series(&series(
        1,
        "Re:Zero kara Hajimeru Isekai Seikatsu",
        25,
        0,
    ))];
    let glued = "[Group] ReZero kara Hajimeru Isekai Seikatsu - 05 [1080p]";
    assert_eq!(sweep_takes(glued, &rezero), Some((1, vec![5])), "{glued}");
    let inside = "[Group] PreZero kara Hajimeru Isekai Seikatsuki - 05 [1080p]";
    assert_eq!(sweep_takes(inside, &rezero), None, "{inside}");
}

/// `Death Note The Musical - 30` and `Toaru Majutsu no Index II - S01E05`
/// hold the first series' alias on word boundaries, but the title names
/// more. The search gate's rule (`names_more_than_the_series`).
#[test]
fn a_release_naming_more_than_the_series_is_no_match() {
    let metas = [
        SeriesMeta::from_series(&series(1, "DEATH NOTE", 37, 0)),
        SeriesMeta::from_series(&series(2, "Toaru Majutsu no Index", 24, 0)),
        SeriesMeta::from_series(&series(3, "NARUTO", 220, 0)),
    ];
    for title in [
        "[Group] Death Note The Musical - 30 (1080p).mkv",
        "[Group] DEATH NOTE Another Story - 05 (1080p).mkv",
        "[Group] Toaru Majutsu no Index II - S01E05 [1080p][HEVC x265 10bit]",
        "[NARUTO-BASE.RU] Naruto SD - 01 [720p][ENG].mkv",
        "[HorribleSubs] Naruto SD - Rock Lee no Seishun Full-Power Ninden - 01 [720p].mkv",
    ] {
        assert_eq!(sweep_takes(title, &metas), None, "{title}");
    }
    for (title, wanted) in [
        ("[Group] DEATH NOTE - 30 (1080p).mkv", (1, vec![30])),
        (
            "[Group] Toaru Majutsu no Index - S01E05 [1080p][HEVC x265 10bit]",
            (2, vec![5]),
        ),
        // An episode title after the name is not another show's name.
        (
            "[Group] Death Note - Confrontation - 02 (1080p).mkv",
            (1, vec![2]),
        ),
        // Nor is what a scene name writes after the tag.
        (
            "DEATH NOTE S01E07 Overcast 1080p NF WEB-DL AAC2.0 H 264-VARYG (Multi-Subs)",
            (1, vec![7]),
        ),
    ] {
        assert_eq!(sweep_takes(title, &metas), Some(wanted), "{title}");
    }
}

// ── A sequel's usual names ─────────────────────────────────────────────────

fn mob_psycho() -> [SeriesMeta; 3] {
    [
        SeriesMeta::from_series(&series(23, "Mob Psycho 100", 12, 0)),
        SeriesMeta::from_series(&series(25, "Mob Psycho 100 II", 13, 12)),
        SeriesMeta::from_series(&series(24, "Mob Psycho 100 III", 12, 25)),
    ]
}

/// Jujutsu Kaisen's first season (library id 1) and its third (id 3,
/// offset 47 from the anime-relations rule), under their real titles,
/// with cached details and franchises unless `bare`.
fn jjk_first_and_third(bare: bool) -> Vec<SeriesMeta> {
    let graph = franchise_graph("jujutsu-kaisen");
    let mut metas = fixture_metas(&graph, &[(1, 113415), (3, 172463)]);
    if bare {
        metas = metas
            .iter()
            .map(|m| SeriesMeta::from_series(&m.series))
            .collect();
    }
    metas[1].series.cumulative_prior_episodes = 47;
    metas[1].series.cumulative_offset_source = "rule".to_string();
    metas
}

/// `Show S3 - 07`, `Show Season 3 - 07` and the scene's `Show S03E07 ...`
/// for a sequel whose own titles carry a subtitle or a Roman numeral.
#[test]
fn a_sequel_titled_with_a_subtitle_or_a_roman_numeral_matches_its_season_names() {
    let mob = mob_psycho();
    for (title, wanted) in [
        (
            "[SubsPlease] Mob Psycho 100 S3 - 07 (1080p) [34EEB900].mkv",
            (24, vec![7]),
        ),
        ("[Group] Mob Psycho 100 Season 3 - 09", (24, vec![9])),
        (
            "[Group] Mob Psycho 100 S03E07 1080p CR WEB-DL AAC2.0 H.264 (Multi-Subs)",
            (24, vec![7]),
        ),
        (
            "Mob Psycho 100 S03E07 Some Episode Name 1080p CR WEB-DL AAC2.0 H 264-VARYG (Mob Psycho 100 III, Multi-Subs)",
            (24, vec![7]),
        ),
        // Each season its own.
        (
            "[MTBB] Mob Psycho 100 S2 - 08 (BD 1080p) [114428B1].mkv",
            (25, vec![8]),
        ),
        (
            "[Group] Mob Psycho 100 S02E07 1080p CR WEB-DL AAC2.0 H.264 (Multi-Subs)",
            (25, vec![7]),
        ),
        (
            "[MiniMTBB] Mob Psycho 100 - 07 (BD 1080p) [6930FF9F].mkv",
            (23, vec![7]),
        ),
    ] {
        assert_eq!(sweep_takes(title, &mob), Some(wanted), "{title}");
    }
    // A season no row is: nothing takes it.
    let fourth = "[Group] Mob Psycho 100 S4 - 07 (1080p)";
    assert_eq!(sweep_takes(fourth, &mob), None, "{fourth}");

    // No cached detail is needed: the names alone give the season.
    for bare in [true, false] {
        let jjk = jjk_first_and_third(bare);
        for (title, wanted) in [
            (
                "[Almighty] Jujutsu Kaisen S3 - 08 [BD 1920x1080 x264 FLAC].mkv",
                Some((3, vec![8])),
            ),
            (
                "[Group] Jujutsu Kaisen Season 3 - 08 [1080p]",
                Some((3, vec![8])),
            ),
            (
                "JUJUTSU KAISEN S03E06 Cog 1080p CR WEB-DL MULTi AAC2.0 H 264-VARYG (Multi-Audio, Multi-Subs)",
                Some((3, vec![6])),
            ),
            (
                "[Earendur] Jujutsu Kaisen - S03E06 - Cog (2160p Upscaled HEVC Dual-Audio) [Multi-Subs].mkv",
                Some((3, vec![6])),
            ),
            // The second season is not in the library.
            ("[Group] Jujutsu Kaisen S2 - 08 [1080p]", None),
            ("[Group] Jujutsu Kaisen S02E08 [1080p]", None),
        ] {
            assert_eq!(sweep_takes(title, &jjk), wanted, "{title} (bare={bare})");
        }
    }
}

/// A pack of several seasons under the show's name is for a season it
/// holds, and for the first of them whichever row is older: the import
/// places that season's files and leaves the others'.
#[test]
fn a_pack_of_seasons_goes_to_the_first_it_holds() {
    let rows = |order: &[i32]| -> Vec<SeriesMeta> {
        (1..)
            .zip(order)
            .map(|(id, season)| {
                let title = match season {
                    1 => "Mob Psycho 100",
                    2 => "Mob Psycho 100 II",
                    _ => "Mob Psycho 100 III",
                };
                SeriesMeta::from_series(&series(id, title, 12, 0))
            })
            .collect()
    };
    let first_two = [
        "[Judas] Mob Psycho 100 (Seasons 1-2 + OVA + Specials) [BD 1080p][HEVC x265 10bit][Dual-Audio][Multi-Subs] (Batch)",
        "Mob Psycho 100 - S1 + S2 (Batch, HEVC, Dual Audio, 1080p)",
    ];
    let all_three = "[Group] Mob Psycho 100 (Seasons 1-3) [BD 1080p] (Batch)";
    let last_two = "[Group] Mob Psycho 100 (Seasons 2-3) [BD 1080p] (Batch)";
    let taken = |title: &str, order: &[i32]| {
        best_series_match(&item(title), &rows(order))
            .map(|m| order[usize::try_from(m.series.id).unwrap() - 1])
    };
    for title in first_two {
        for (order, wanted) in [
            (&[3, 2, 1][..], Some(1)),
            (&[1, 2, 3], Some(1)),
            (&[3, 2], Some(2)),
            (&[3], None),
        ] {
            assert_eq!(taken(title, order), wanted, "{title} {order:?}");
        }
    }
    assert_eq!(taken(all_three, &[3, 2, 1]), Some(1));
    assert_eq!(taken(all_three, &[3]), Some(3));
    assert_eq!(taken(last_two, &[1, 3, 2]), Some(2));
    assert_eq!(taken(last_two, &[1]), None);
    // A fourth season named by no pack of the first three.
    let shield = [SeriesMeta::from_series(&series(
        1,
        "Tate no Yuusha no Nariagari Season 4",
        12,
        0,
    ))];
    let title = "[IceBlue] Tate no Yuusha no Nariagari (Season 1, 2, 3) [BD 1080p] (Batch)";
    assert!(best_series_match(&item(title), &shield).is_none());
}

/// SubsPlease numbers the third season on from the first (`- 55`): the
/// franchise name plus a number past the row's offset.
#[test]
fn a_franchise_name_with_an_absolute_number_maps_into_the_sequel() {
    for bare in [true, false] {
        let jjk = jjk_first_and_third(bare);
        for (title, wanted) in [
            (
                "[SubsPlease] Jujutsu Kaisen - 55 (1080p) [95E735A7].mkv",
                Some((3, vec![8])),
            ),
            (
                "[SubsPlease] Jujutsu Kaisen - 57 (1080p) [7B487F1E].mkv",
                Some((3, vec![10])),
            ),
            // The first season's own number.
            ("[Group] Jujutsu Kaisen - 05 (1080p)", Some((1, vec![5]))),
            // The second season's (25 to 47), which is not in the library,
            // and a number past the third season's twelve episodes.
            (
                "[Kaizoku] Jujutsu Kaisen - 30 (BD 1080p) [E63436C7].mkv",
                None,
            ),
            ("[Group] Jujutsu Kaisen - 60 (1080p)", None),
        ] {
            assert_eq!(sweep_takes(title, &jjk), wanted, "{title} (bare={bare})");
        }
    }

    // Under AniList numbering a number is never mapped.
    let mut jjk = jjk_first_and_third(false);
    jjk[1].series.episode_numbering = "anilist".to_string();
    let title = "[SubsPlease] Jujutsu Kaisen - 55 (1080p) [95E735A7].mkv";
    assert_eq!(sweep_takes(title, &jjk), None, "{title}");

    // The name cut at its season marker is the franchise's too.
    let mut first = series(1, "Ore dake Level Up na Ken", 12, 0);
    first.title_english = "Solo Leveling".to_string();
    let mut second = series(
        2,
        "Ore dake Level Up na Ken: Season 2 - Arise from the Shadow",
        13,
        12,
    );
    second.title_english = "Solo Leveling Season 2 -Arise from the Shadow-".to_string();
    let solo = [
        SeriesMeta::from_series(&first),
        SeriesMeta::from_series(&second),
    ];
    for (title, wanted) in [
        (
            "[Group] Ore dake Level Up na Ken - 17 [1080p HEVC]",
            Some((2, vec![5])),
        ),
        ("[Group] Solo Leveling S2 - 10 (1080p)", Some((2, vec![10]))),
        ("[Group] Solo Leveling Season 2 - 11", Some((2, vec![11]))),
        (
            "[Group] Ore dake Level Up na Ken S2 - 09 (1080p)",
            Some((2, vec![9])),
        ),
        (
            "[Group] Solo Leveling S02E05 1080p CR WEB-DL AAC2.0 H.264 (Multi-Subs)",
            Some((2, vec![5])),
        ),
        (
            "[Group] Ore dake Level Up na Ken - 07 [1080p HEVC]",
            Some((1, vec![7])),
        ),
        ("[Group] Solo Leveling S3 - 02 (1080p)", None),
    ] {
        assert_eq!(sweep_takes(title, &solo), wanted, "{title}");
    }
}

/// Erai-raws names the third season by its romaji title and numbers it
/// from 1. The row has an offset and a season word in its English title,
/// and `- 08` under its own title is still its episode 8.
#[test]
fn a_sequel_named_by_its_own_title_keeps_a_number_under_its_offset() {
    let jjk = jjk_first_and_third(false);
    for (title, wanted) in [
        (
            "[Erai-raws] Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen - 08 [1080p CR WEB-DL AVC AAC][MultiSub][96DFDC37]",
            Some((3, vec![8])),
        ),
        // The franchise name is not the entry's own title.
        ("[Group] Jujutsu Kaisen - 08 [1080p]", Some((1, vec![8]))),
    ] {
        assert_eq!(sweep_takes(title, &jjk), wanted, "{title}");
    }

    // In brackets the Roman numeral is no season, so the name alone has
    // to say which entry the number is.
    let title = "[Group][Mob Psycho 100 III][07][1080p][JPSC].mp4";
    assert_eq!(
        sweep_takes(title, &mob_psycho()),
        Some((24, vec![7])),
        "{title}"
    );
    // The franchise's name in brackets is the first season's.
    let title = "[Group][Jujutsu Kaisen][08][1080p][JPSC].mp4";
    assert_eq!(sweep_takes(title, &jjk), Some((1, vec![8])), "{title}");
}

/// The search gate's franchise aliases (the titles of the entries before
/// this one) reach the sweep through `series_metas`: a sequel whose own
/// names give no name to cut still takes the franchise's absolute number.
#[tokio::test]
async fn series_metas_gives_a_sequel_its_franchise_names_for_absolute_numbers() {
    let db = crate::test_support::in_memory_pool().await;
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, title_english, folder_name, format, \
         episodes, cumulative_prior_episodes, cumulative_offset_source) \
         VALUES (163139, 'Boku no Hero Academia 7', 'Boku no Hero Academia 7', \
                 'My Hero Academia Season 7', 'Boku no Hero Academia 7', 'TV', 21, 138, 'walk')",
    )
    .execute(&db)
    .await
    .expect("insert series");
    sqlx::query(
        "INSERT INTO provider_relations_cache \
         (provider_id, related_provider_id, relation_type, format, episodes, title_romaji) \
         VALUES (163139, 139630, 'PREQUEL', 'TV', 25, 'Boku no Hero Academia 6')",
    )
    .execute(&db)
    .await
    .expect("insert relation");
    sqlx::query(
        "INSERT INTO provider_relations_cache \
         (provider_id, related_provider_id, relation_type, format, episodes, title_romaji) \
         VALUES (139630, 21459, 'PREQUEL', 'TV', 13, 'Boku no Hero Academia')",
    )
    .execute(&db)
    .await
    .expect("insert relation");
    for (id, romaji, english) in [
        (
            139630,
            "Boku no Hero Academia 6",
            "My Hero Academia Season 6",
        ),
        (21459, "Boku no Hero Academia", "My Hero Academia"),
    ] {
        sqlx::query(
            "INSERT INTO provider_metadata_cache (provider_id, mal_id, detail_json) VALUES (?, NULL, ?)",
        )
        .bind(id)
        .bind(
            serde_json::json!({"title_romaji": romaji, "title_english": english, "title_native": ""})
                .to_string(),
        )
        .execute(&db)
        .await
        .expect("insert provider detail");
    }

    let rows = series::get_all(&db).await.expect("rows");
    let metas = series_metas(&db, &rows).await;
    let id = rows[0].id;
    for (title, wanted) in [
        (
            "[Group] Boku no Hero Academia - 150 (1080p) [ABCD1234].mkv",
            Some((id, vec![12])),
        ),
        // At or under the offset it is an earlier season's.
        ("[Group] Boku no Hero Academia - 100 (1080p)", None),
        // Another show that starts the same.
        (
            "[Group] Boku no Hero Academia Vigilantes - 150 (1080p)",
            None,
        ),
    ] {
        assert_eq!(
            identified_series_match(&item(title), &metas)
                .found()
                .filter(|m| m.alias_score >= 1.0)
                .map(|m| (m.series.id, resolved(&m))),
            wanted,
            "{title}"
        );
    }
}

// ── One-episode entries ────────────────────────────────────────────────────

/// A film's or a one-episode ONA's release names no episode: it is
/// episode 1.
#[test]
fn a_one_episode_series_takes_a_release_that_names_no_episode() {
    let entry = |id: i64, title: &str, format: &str, episodes: Option<i32>| {
        let mut row = series(id, title, 1, 0);
        row.format = format.to_string();
        row.episodes = episodes;
        row
    };
    let mut wind = entry(31, "Kaze Tachinu", "MOVIE", Some(1));
    wind.title_english = "The Wind Rises".to_string();
    let mut abyss = entry(
        32,
        "Made in Abyss: Fukaki Tamashii no Reimei",
        "MOVIE",
        Some(1),
    );
    abyss.title_english = "Made in Abyss: Dawn of the Deep Soul".to_string();
    let metas = [
        SeriesMeta::from_series(&entry(47, "Jujutsu Kaisen 0", "MOVIE", Some(1))),
        SeriesMeta::from_series(&wind),
        SeriesMeta::from_series(&abyss),
        SeriesMeta::from_series(&entry(43, "Chou Kaguya-hime!", "ONA", Some(1))),
        // A film whose count AniList has not given yet.
        SeriesMeta::from_series(&entry(40, "Suzume no Tojimari", "MOVIE", None)),
        // And the series beside the film.
        SeriesMeta::from_series(&series(27, "Jujutsu Kaisen", 24, 0)),
    ];
    for (title, wanted) in [
        (
            "[Group] Jujutsu Kaisen 0 (1080p) [ABCD1234].mkv",
            (47, vec![1]),
        ),
        (
            "[Vodes] Made in Abyss - Dawn of the Deep Soul [BD 1080p HEVC Opus]",
            (32, vec![1]),
        ),
        (
            "[Group] Kaze Tachinu (BD 1080p) | The Wind Rises",
            (31, vec![1]),
        ),
        (
            "[Group] Chou Kaguya-hime! (1080p) [ABCD1234].mkv",
            (43, vec![1]),
        ),
        ("[Group] Suzume no Tojimari (BD 1080p)", (40, vec![1])),
        // The series keeps its own episodes, and a pack of it that names
        // no range is still no episode.
        ("[Group] Jujutsu Kaisen - 05 (1080p)", (27, vec![5])),
        (
            "[Group] Jujutsu Kaisen [BD 1080p][HEVC x265 10bit]",
            (27, vec![]),
        ),
    ] {
        assert_eq!(sweep_takes(title, &metas), Some(wanted), "{title}");
    }
    // A trailer or a creditless ending names the film and is not it.
    for title in [
        "[9volt] Jujutsu Kaisen 0 - PV3.mkv",
        "[Group] Jujutsu Kaisen 0 - NCED [BD 1080p].mkv",
        "[Asenshi-MTBB] Made in Abyss - Dawn of the Deep Soul - PV",
    ] {
        assert_eq!(
            sweep_takes(title, &metas).map(|(_, eps)| eps),
            Some(vec![]),
            "{title}"
        );
    }
}

// ── A title another entry of the franchise can claim ───────────────────────

/// A hand-built franchise: `(AniList id, romaji, English, format,
/// episodes, year)` nodes and `(from, to, relation)` edges.
fn small_graph(
    nodes: &[(i64, &str, &str, &str, i32, i32)],
    edges: &[(i64, i64, &str)],
) -> FranchiseGraph {
    FranchiseGraph {
        nodes: nodes
            .iter()
            .map(|&(id, romaji, english, format, episodes, year)| GraphNode {
                id,
                title_romaji: romaji.to_string(),
                title_english: english.to_string(),
                format: format.to_string(),
                episodes: Some(episodes),
                season_year: Some(year),
                end_year: Some(year),
                ..GraphNode::default()
            })
            .collect(),
        edges: edges
            .iter()
            .map(
                |&(from, to, relation)| crate::services::identify::GraphEdge {
                    from,
                    to,
                    relation: relation.to_string(),
                },
            )
            .collect(),
        ..FranchiseGraph::default()
    }
}

/// The 2013 film and the 2017 series, as AniList titles them.
fn little_witch_academia() -> FranchiseGraph {
    small_graph(
        &[
            (
                14349,
                "Little Witch Academia",
                "Little Witch Academia",
                "MOVIE",
                1,
                2013,
            ),
            (
                21858,
                "Little Witch Academia (TV)",
                "Little Witch Academia (TV)",
                "TV",
                25,
                2017,
            ),
        ],
        &[(14349, 21858, "ALTERNATIVE"), (21858, 14349, "ALTERNATIVE")],
    )
}

/// The episodes the sweep takes a title for, whichever row: none when no
/// row takes it or the row that does resolves no episode ("Resolved
/// episode is not monitored").
fn episodes_taken(title: &str, metas: &[SeriesMeta]) -> Vec<i32> {
    identified_series_match(&item(title), metas)
        .found()
        .filter(|m| m.alias_score >= 1.0)
        .map(|m| resolved(&m))
        .unwrap_or_default()
}

/// A series' disc release names no episode, like a film's one release:
/// the 25-episode series' BD is not the film of the same name's, nor a
/// one-episode OVA's whose series is not in the library.
#[test]
fn a_series_disc_release_is_not_its_one_episode_namesake() {
    // Both in the library, in either order.
    let lwa = little_witch_academia();
    for rows in [[(1, 14349), (2, 21858)], [(1, 21858), (2, 14349)]] {
        let metas = fixture_metas(&lwa, &rows);
        for title in [
            "[Asenshi] Little Witch Academia [BD 810p AAC]",
            "[Cleo] Little Witch Academia [Dual Audio 10bit BD1080p][HEVC-x265]",
        ] {
            assert_eq!(episodes_taken(title, &metas), Vec::<i32>::new(), "{title}");
        }
        // No cached detail: the library's own rows say as much.
        let bare: Vec<SeriesMeta> = metas
            .iter()
            .map(|m| SeriesMeta::from_series(&m.series))
            .collect();
        let title = "[Asenshi] Little Witch Academia [BD 810p AAC]";
        assert_eq!(episodes_taken(title, &bare), Vec::<i32>::new(), "{title}");
    }

    // Only the one-episode entry in the library.
    let cases: [(FranchiseGraph, i64, &str); 4] = [
        (
            lwa.clone(),
            14349,
            "[Asenshi] Little Witch Academia [BD 810p AAC]",
        ),
        (
            small_graph(
                &[
                    (102090, "Yuru Yuri,", "Yuru Yuri,", "OVA", 1, 2019),
                    (10495, "Yuru Yuri", "YuruYuri", "TV", 12, 2011),
                ],
                &[(10495, 102090, "SIDE_STORY")],
            ),
            102090,
            "[Yousei-raws] Yuru Yuri [BDrip 1920x1080 x264 FLAC]",
        ),
        (
            small_graph(
                &[
                    (3234, "009-1 Special", "009-1 Special", "SPECIAL", 1, 2007),
                    (1583, "009-1", "009-1", "TV", 12, 2006),
                ],
                &[(1583, 3234, "SIDE_STORY")],
            ),
            3234,
            "[Exiled-Destiny] 009-1",
        ),
        (
            small_graph(
                &[
                    (
                        17269,
                        "Uchuu Kaizoku Captain Harlock",
                        "Harlock: Space Pirate",
                        "MOVIE",
                        1,
                        2013,
                    ),
                    (
                        1000,
                        "Uchuu Kaizoku Captain Harlock",
                        "Captain Harlock Space Pirate",
                        "TV",
                        42,
                        1978,
                    ),
                ],
                &[(1000, 17269, "ALTERNATIVE")],
            ),
            17269,
            "Uchuu Kaizoku Captain Harlock (BD 1080p x265 HEVC FLAC 2.0)[sxales]",
        ),
    ];
    for (graph, single, title) in &cases {
        let metas = fixture_metas(graph, &[(1, *single)]);
        assert_eq!(episodes_taken(title, &metas), Vec::<i32>::new(), "{title}");
    }

    // What says which of the two it is still goes to the film: its year,
    // the word, or a name only the film has.
    let film = fixture_metas(&lwa, &[(1, 14349)]);
    for title in [
        "[Group] Little Witch Academia (2013) [BD 1080p]",
        "[Group] Little Witch Academia Movie [BD 1080p]",
    ] {
        assert_eq!(episodes_taken(title, &film), vec![1], "{title}");
    }
    let jjk = franchise_graph("jujutsu-kaisen");
    for rows in [&[(1, 131573)][..], &[(1, 131573), (2, 113415)]] {
        let metas = fixture_metas(&jjk, rows);
        let title = "[Group] Jujutsu Kaisen 0 (1080p) [ABCD1234].mkv";
        assert_eq!(sweep_takes(title, &metas), Some((1, vec![1])), "{title}");
    }
}

/// AniList relates the film to the OVA and the season beside it and not to
/// the first season, whose name an alternate title gives it.
#[test]
fn a_release_that_only_names_the_show_is_no_film_of_it() {
    let black_butler = small_graph(
        &[
            (
                21425,
                "Kuroshitsuji: Book of the Atlantic",
                "Black Butler: Book of the Atlantic",
                "MOVIE",
                1,
                2017,
            ),
            (
                20670,
                "Kuroshitsuji: Book of Murder",
                "Black Butler: Book of Murder",
                "OVA",
                2,
                2014,
            ),
        ],
        &[(21425, 20670, "PREQUEL")],
    );
    let mut film = fixture_metas(&black_butler, &[(1, 21425)]).remove(0).series;
    film.season_year = Some(2017);
    film.alternate_titles = "Black Butler".to_string();
    let alternate = [film.alternate_titles.clone()];
    let metas = [SeriesMeta::from_series(&film)
        .with_detail(Some(&cached_detail(&black_butler, 21425)))
        .with_franchise(black_butler.build(21425, &alternate).map(Arc::new))];
    let first_season = "[Holomux] Black Butler [BD 1080p x264 10bit FLAC Dual] | Kuroshitsuji";
    assert_eq!(episodes_taken(first_season, &metas), Vec::<i32>::new());
    for title in [
        "[Group] Black Butler - Book of the Atlantic [BD 1080p]",
        "[Group] Black Butler [BD 1080p] | Kuroshitsuji Book of the Atlantic",
        "[Group] Black Butler Movie [BD 1080p]",
        "[Group] Black Butler (2017) [BD 1080p]",
    ] {
        assert_eq!(episodes_taken(title, &metas), vec![1], "{title}");
    }
}

/// Prowlarr's Nyaa and AnimeBytes write `S01` after a sequel's name too:
/// the pack is not the first season's, whether or not the sequel is in the
/// library.
#[test]
fn a_sequels_pack_tagged_as_a_first_season_is_not_the_first_seasons() {
    let railgun = small_graph(
        &[
            (
                6213,
                "Toaru Kagaku no Railgun",
                "A Certain Scientific Railgun",
                "TV",
                24,
                2009,
            ),
            (
                104462,
                "Toaru Kagaku no Railgun T",
                "A Certain Scientific Railgun T",
                "TV",
                25,
                2020,
            ),
        ],
        &[(6213, 104462, "SEQUEL"), (104462, 6213, "PREQUEL")],
    );
    let first = fixture_metas(&railgun, &[(1, 6213)]);
    let both = fixture_metas(&railgun, &[(1, 6213), (2, 104462)]);
    let taken_by = |title: &str, metas: &[SeriesMeta]| {
        identified_series_match(&item(title), metas)
            .found()
            .filter(|m| m.alias_score >= 1.0)
            .map(|m| m.series.id)
    };
    for title in [
        "[GJM] To Aru Kagaku no Railgun T S01 (A Certain Scientific Railgun T) (inofficial batch)",
        "[UQW] Toaru Kagaku no Railgun T S01 [BDRip 1080p AVC-YUV420P10 FLAC]",
        "[Erai-raws] Toaru Kagaku no Railgun T S01  - 01 ~ 25 [1080p][BATCH][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
        "[EA]Toaru_Kagaku_no_Railgun_T_24_ S01 [1920x1080][Hi10p][373BAEBF].mkv",
    ] {
        assert_eq!(taken_by(title, &first), None, "{title}");
        assert_eq!(taken_by(title, &both), Some(2), "{title}");
    }
    let own = "[Exiled-Destiny] A Certain Scientific Railgun S01 [Dual Audio]";
    assert_eq!(taken_by(own, &first), Some(1));
    assert_eq!(taken_by(own, &both), Some(1));
}

/// The same with a later season as the oldest row, which wins the name's
/// tie: no season takes a pack its own franchise says is another's by its
/// name, whichever of them was added first.
#[test]
fn a_sequels_pack_tagged_as_a_first_season_is_not_passed_on_to_the_first() {
    // Each entry's TVDB show and season.
    let placed = |mut graph: FranchiseGraph, seasons: &[(i64, i64, i32)]| {
        graph.tvdb = seasons
            .iter()
            .map(
                |&(id, tvdb_id, season)| crate::services::identify::TvdbRow {
                    id,
                    tvdb_id,
                    season,
                    episode_offset: Some(0),
                },
            )
            .collect();
        graph
    };
    let railgun = placed(
        small_graph(
            &[
                (
                    6213,
                    "Toaru Kagaku no Railgun",
                    "A Certain Scientific Railgun",
                    "TV",
                    24,
                    2009,
                ),
                (
                    16049,
                    "Toaru Kagaku no Railgun S",
                    "A Certain Scientific Railgun S",
                    "TV",
                    24,
                    2013,
                ),
                (
                    104462,
                    "Toaru Kagaku no Railgun T",
                    "A Certain Scientific Railgun T",
                    "TV",
                    25,
                    2020,
                ),
            ],
            &[
                (6213, 16049, "SEQUEL"),
                (16049, 6213, "PREQUEL"),
                (16049, 104462, "SEQUEL"),
                (104462, 16049, "PREQUEL"),
            ],
        ),
        &[(6213, 114921, 1), (16049, 114921, 2), (104462, 114921, 3)],
    );
    let new_game = placed(
        small_graph(
            &[
                (21455, "NEW GAME!", "NEW GAME!", "TV", 12, 2016),
                (98292, "NEW GAME!!", "NEW GAME!!", "TV", 12, 2017),
            ],
            &[(21455, 98292, "SEQUEL"), (98292, 21455, "PREQUEL")],
        ),
        &[(21455, 311900, 1), (98292, 311900, 2)],
    );
    let villainess = placed(
        small_graph(
            &[
                (
                    104647,
                    "Otome Game no Hametsu Flag shika Nai Akuyaku Reijou ni Tensei shiteshimatta…",
                    "My Next Life as a Villainess: All Routes Lead to Doom!",
                    "TV",
                    12,
                    2020,
                ),
                (
                    120209,
                    "Otome Game no Hametsu Flag shika Nai Akuyaku Reijou ni Tensei shiteshimatta… X",
                    "My Next Life as a Villainess: All Routes Lead to Doom! X",
                    "TV",
                    12,
                    2021,
                ),
            ],
            &[(104647, 120209, "SEQUEL"), (120209, 104647, "PREQUEL")],
        ),
        &[(104647, 371437, 1), (120209, 371437, 2)],
    );
    let my_hero = placed(
        small_graph(
            &[
                (
                    21459,
                    "Boku no Hero Academia",
                    "My Hero Academia",
                    "TV",
                    13,
                    2016,
                ),
                (
                    182896,
                    "Boku no Hero Academia FINAL SEASON",
                    "My Hero Academia FINAL SEASON",
                    "TV",
                    11,
                    2025,
                ),
                (
                    185736,
                    "Vigilante: Boku no Hero Academia ILLEGALS",
                    "My Hero Academia: Vigilantes",
                    "TV",
                    13,
                    2025,
                ),
            ],
            &[
                (21459, 182896, "SEQUEL"),
                (182896, 21459, "PREQUEL"),
                (21459, 185736, "SPIN_OFF"),
                (185736, 21459, "PARENT"),
            ],
        ),
        &[(21459, 305074, 1), (182896, 305074, 8), (185736, 458058, 1)],
    );
    let t = "[UQW] Toaru Kagaku no Railgun T S01 [BDRip 1080p AVC-YUV420P10 FLAC]";
    let s = "[MK] A Certain Scientific Railgun S S01 [BD 1080p][Hi10][Dual Audio]";
    let s_romaji = "[UQW] Toaru Kagaku no Railgun S S01 [BDRip 1080p AVC-YUV420P10 FLAC]";
    let digimon = small_graph(
        &[
            (552, "Digimon Adventure", "", "TV", 54, 1999),
            (1313, "Digimon Adventure 02", "", "TV", 50, 2000),
        ],
        &[(552, 1313, "SEQUEL"), (1313, 552, "PREQUEL")],
    );
    let two = "[HorribleSubs] New Game!! S01 [Unoffical Batch] [480p]";
    // An episode before the tag: padded, and not.
    let [two_09, two_10, two_12] =
        ["09", "10", "12"].map(|n| format!("[Nii-sama] New Game!! {n} S01 [720p]"));
    let one_12 = "[Group] New Game! 12 S01 [720p]";
    // A number of the show's own name there.
    let o2 = "[Group] Digimon Adventure 02 S01 [BD 1080p]";
    let x = "[Golumpa] My Next Life as a Villainess S01  - All Routes Lead to Doom! X - 12 END (Otome Game no Hametsu Flag shika Nai Akuyaku Reijou ni Tensei shiteshimatta... X) [English Dub] [CR-Dub 1080p x264 AAC] [MKV] [9359AE33]";
    // To the final season the tag says its spin-off, whose name this isn't.
    let last = "[ToonsHub] My Hero Academia FINAL SEASON S01E12 1080p BILI WEB-DL AAC2.0 H.265 (Boku no Hero Academia FINAL SEASON, Multi-Subs)";
    let mut wrong = Vec::new();
    // The library in the order it was added, oldest first.
    for (graph, title, library, expected) in [
        (&railgun, t, &[16049i64, 6213][..], None),
        (&railgun, t, &[6213, 16049], None),
        (&railgun, t, &[16049, 6213, 104462], Some(104462)),
        (&railgun, s, &[104462, 6213], None),
        (&railgun, s, &[104462, 16049, 6213], Some(16049)),
        (&railgun, s_romaji, &[104462, 16049, 6213], Some(16049)),
        (&new_game, two, &[98292, 21455], Some(98292)),
        (&new_game, two, &[21455, 98292], Some(98292)),
        (&new_game, &two_09, &[21455], None),
        (&new_game, &two_10, &[21455], None),
        (&new_game, &two_12, &[21455], None),
        (&new_game, &two_09, &[98292, 21455], Some(98292)),
        (&new_game, &two_10, &[98292, 21455], Some(98292)),
        (&new_game, &two_12, &[98292, 21455], Some(98292)),
        (&new_game, &two_12, &[21455, 98292], Some(98292)),
        (&new_game, one_12, &[98292, 21455], Some(21455)),
        (&new_game, one_12, &[21455, 98292], Some(21455)),
        (&digimon, o2, &[552], None),
        (&digimon, o2, &[552, 1313], Some(1313)),
        (&digimon, o2, &[1313, 552], Some(1313)),
        (&villainess, x, &[104647], None),
        (&villainess, x, &[104647, 120209], Some(120209)),
        (&my_hero, last, &[21459, 182896], Some(182896)),
        (&my_hero, last, &[21459, 182896, 185736], Some(182896)),
    ] {
        let rows: Vec<(i64, i64)> = (1..).zip(library.iter().copied()).collect();
        let taken_by = identified_series_match(&item(title), &fixture_metas(graph, &rows))
            .found()
            .map(|m| m.series.anilist_id);
        if taken_by != expected {
            wrong.push(format!(
                "{taken_by:?}, not {expected:?}, of {library:?} | {title}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // A row added from MAL is the entry the other season names by AniList id.
    const NEW_GAME_2_MAL: i64 = 34914;
    let mut graph = new_game;
    graph.nodes[1].mal_id = Some(NEW_GAME_2_MAL);
    let mut metas = fixture_metas(&graph, &[(1, 98292), (2, 21455)]);
    metas[0].series.anilist_id = -NEW_GAME_2_MAL;
    let found = identified_series_match(&item(two), &metas).found();
    assert_eq!(found.map(|m| m.series.id), Some(1));
}

/// A film with the show's name takes no season, run or episode of the show,
/// also when AniList relates no show to it, and no run of the OVAs beside it.
/// `Gates::judge` refuses these before a finished entry's pack path can take
/// them.
#[test]
fn a_one_episode_entry_takes_no_season_or_run() {
    let mut graph = small_graph(
        &[
            (
                459,
                "ONE PIECE (Movie)",
                "ONE PIECE: The Movie",
                "MOVIE",
                1,
                2000,
            ),
            (21, "ONE PIECE", "ONE PIECE", "TV", 1100, 1999),
            (2594, "Piano no Mori", "", "MOVIE", 1, 2007),
            (
                198188,
                "Fujimoto Tatsuki 17-26",
                "Tatsuki Fujimoto 17-26",
                "MOVIE",
                8,
                2025,
            ),
            (
                21425,
                "Kuroshitsuji: Book of the Atlantic",
                "Black Butler: Book of the Atlantic",
                "MOVIE",
                1,
                2017,
            ),
            (
                20670,
                "Kuroshitsuji: Book of Murder",
                "Black Butler: Book of Murder",
                "OVA",
                2,
                2014,
            ),
        ],
        &[(459, 21, "PARENT"), (21425, 20670, "PREQUEL")],
    );
    // AniList lists the show's names among the film's synonyms.
    let atlantic = graph.nodes.iter_mut().find(|n| n.id == 21425).unwrap();
    atlantic.synonyms = vec!["Kuroshitsuji".to_string(), "Black Butler".to_string()];
    for (id, title, refused) in [
        (
            459,
            "[ToonsHub] One Piece S01E01-16 1080p NF WEB-DL MULTi AAC2.0 H.264 (REMASTERED, Multi-Audio, Multi-Subs) [BATCH]",
            true,
        ),
        (459, "[Group] One Piece - S01E01 [1080p]", true),
        (459, "[Group] One Piece S01 [BD 1080p]", true),
        (
            2594,
            "[neoHEVC] Forest of Piano - Piano no Mori [Season 1] [BD 1080p x265 HEVC AAC] [Dual Audio]",
            true,
        ),
        (2594, "[Group] Piano no Mori (01-12) [1080p]", true),
        (2594, "[Group] Piano no Mori (2007) [BD 1080p]", false),
        // The two OVAs before the film.
        (
            21425,
            "[Holomux] Black Butler S00E09-E10 (BD 1080p x264 Hi10P FLAC) [Dual Audio] | Black Butler: Book of Murder | Kuroshitsuji: Book of Murder",
            true,
        ),
        (
            198188,
            "[Erai-raws] Tatsuki Fujimoto 17-26 - 01 ~ 08 [1080p AMZN WEB-DL AVC EAC3][MultiSub] [BATCH]",
            false,
        ),
        (
            198188,
            "[Mira] Tatsuki Fujimoto 17-26 - Season 1 - (BD 1080p DD+ x265)",
            false,
        ),
    ] {
        let metas = fixture_metas(&graph, &[(1, id)]);
        let found = best_series_match(&item(title), &metas).filter(|m| m.alias_score >= 1.0);
        let mode = found.map(|m| m.resolution_mode);
        if refused {
            assert!(
                mode.is_none_or(|m| m == CLAIMED_BY_ANOTHER),
                "{title}: {mode:?}"
            );
        } else {
            assert!(
                mode.is_some_and(|m| m != CLAIMED_BY_ANOTHER),
                "{title}: {mode:?}"
            );
        }
    }
}

/// A film whose titles are the show's name and `Movie` is the show's first,
/// or the one its synonyms number after that name.
#[test]
fn a_film_with_the_shows_name_takes_no_later_film() {
    let film_z = small_graph(
        &[
            (
                12859,
                "ONE PIECE FILM: Z",
                "ONE PIECE FILM: Z",
                "MOVIE",
                1,
                2012,
            ),
            (21, "ONE PIECE", "ONE PIECE", "TV", 1100, 1999),
        ],
        &[(12859, 21, "PARENT")],
    );
    let mut first = small_graph(
        &[
            (
                459,
                "ONE PIECE (Movie)",
                "ONE PIECE: The Movie",
                "MOVIE",
                1,
                2000,
            ),
            (21, "ONE PIECE", "ONE PIECE", "TV", 1100, 1999),
            (
                2472,
                "NARUTO: Shippuuden Movie",
                "Naruto Shippuden the Movie",
                "MOVIE",
                1,
                2007,
            ),
            (
                1735,
                "NARUTO: Shippuuden",
                "Naruto: Shippuden",
                "TV",
                500,
                2007,
            ),
        ],
        &[(459, 21, "PARENT"), (2472, 1735, "PARENT")],
    );
    first.nodes[2].synonyms = vec![
        "Naruto Movie 4".to_string(),
        "Naruto Shippuden Movie 01: L'esercito fantasma".to_string(),
    ];
    for (id, title, taken) in [
        (
            459,
            "[A&C] One Piece - Movie 9 - (BD 1080p HEVC) [Multi-Subs]",
            false,
        ),
        (
            459,
            "[A&C] One Piece - S00E04 - Movie 02 (BD 1080p HEVC) [Multi-Subs] [v2]",
            false,
        ),
        (
            459,
            "[Erai-raws] One Piece - Stampede (Movie 14) [1080p].mkv",
            false,
        ),
        (
            459,
            "[A&C] One Piece - Movie 01 (BD 1080p HEVC) [Multi-Subs] [v2]",
            true,
        ),
        (
            2472,
            "Naruto Shippuden the Movie 4 - The Lost Tower [BD 720p][Kametsu]",
            false,
        ),
        (
            2472,
            "[youshikibi] Naruto Shippuden - The Movie 1 (BD 1280x688 H.264 AC3).mp4",
            true,
        ),
        // Its own title says which film it is.
        (
            12859,
            "[CC-Anime.com & Daisei Group] One Piece Film Z Movie 12 (BD 1280x720 x264 AAC).mp4",
            true,
        ),
    ] {
        let graph = if id == 12859 { &film_z } else { &first };
        let metas = fixture_metas(graph, &[(1, id)]);
        let found = best_series_match(&item(title), &metas)
            .filter(|m| m.alias_score >= 1.0 && m.resolution_mode != CLAIMED_BY_ANOTHER);
        assert_eq!(found.is_some(), taken, "{id} {title}");
    }
}

/// The same by a title that ends with `Movie`, when the related show has
/// another name, and by the film's other titles.
#[test]
fn a_film_named_the_movie_takes_no_later_film_of_a_show_named_otherwise() {
    let mut graph = small_graph(
        &[
            (
                1095,
                "Kidou Keisatsu Patlabor: The Movie",
                "Patlabor: The Movie",
                "MOVIE",
                1,
                1989,
            ),
            (
                1288,
                "Kidou Keisatsu Patlabor",
                "Mobile Police Patlabor",
                "OVA",
                7,
                1988,
            ),
            (
                711,
                "Uchuu Senkan Yamato (Movie)",
                "Space Battleship Yamato",
                "MOVIE",
                1,
                1977,
            ),
            (
                1650,
                "Uchuu Senkan Yamato",
                "Star Blazers: The Quest for Iscandar",
                "TV",
                26,
                1974,
            ),
            (
                9021,
                "Kidou Blue Summer Movie",
                "Blue Summer the Movie",
                "MOVIE",
                1,
                2014,
            ),
            (
                9020,
                "Kidou Blue Summer",
                "Mobile Blue Summer",
                "TV",
                12,
                2012,
            ),
        ],
        &[
            (1095, 1288, "PREQUEL"),
            (711, 1650, "PARENT"),
            (9021, 9020, "PARENT"),
        ],
    );
    graph.nodes[4].synonyms = vec!["Blue Summer Movie 02".to_string()];
    for (id, title, taken) in [
        (1095, "[Group] Patlabor the Movie 2 [BD 1080p]", false),
        (
            1095,
            "Patlabor The Movie (1989) (DVDRip 720x480p x265 HEVC AC3x2 2.0+5.1)[sxales]",
            true,
        ),
        (
            711,
            "[Group] Space Battleship Yamato Movie 2 [BD 1080p]",
            false,
        ),
        (
            711,
            "[Group] Space Battleship Yamato Movie [BD 1080p]",
            true,
        ),
        (9021, "[Group] Blue Summer the Movie 2 [BD 1080p]", true),
        (9021, "[Group] Blue Summer the Movie 3 [BD 1080p]", false),
    ] {
        let metas = fixture_metas(&graph, &[(1, id)]);
        let found = best_series_match(&item(title), &metas)
            .filter(|m| m.alias_score >= 1.0 && m.resolution_mode != CLAIMED_BY_ANOTHER);
        assert_eq!(found.is_some(), taken, "{id} {title}");
    }
}

/// A film with a name of its own keeps the number a group puts behind it, also
/// when another of its titles ends with `Movie`.
#[test]
fn a_later_film_is_taken_by_its_own_name_and_number() {
    let graph = small_graph(
        &[
            (
                192809,
                "Jujutsu Kaisen: Kaigyoku・Gyokusetsu",
                "JUJUTSU KAISEN: Hidden Inventory / Premature Death – The Movie",
                "MOVIE",
                1,
                2025,
            ),
            (
                145064,
                "Jujutsu Kaisen 2nd Season",
                "JUJUTSU KAISEN Season 2",
                "TV",
                23,
                2023,
            ),
            (
                16870,
                "THE LAST: NARUTO THE MOVIE",
                "The Last: Naruto the Movie",
                "MOVIE",
                1,
                2014,
            ),
            (
                1735,
                "NARUTO: Shippuuden",
                "Naruto: Shippuden",
                "TV",
                500,
                2007,
            ),
            (
                204949,
                "Ginga Tokkyuu Milky☆Subway: Kakueki Teisha Gekijou Yuki",
                "Milky☆Subway: The Galactic Limited Express – the Movie",
                "MOVIE",
                1,
                2026,
            ),
            (
                189069,
                "Ginga Tokkyuu Milky☆Subway",
                "Milky☆Subway: The Galactic Limited Express",
                "TV_SHORT",
                12,
                2025,
            ),
            // AniList's title goes on with "- Akaza Sairai".
            (
                178788,
                "Kimetsu no Yaiba: Mugenjou-hen Movie 1",
                "Demon Slayer: Kimetsu no Yaiba Infinity Castle",
                "MOVIE",
                1,
                2025,
            ),
            (
                900_001,
                "Kimetsu no Yaiba: Mugenjou-hen Movie 2",
                "",
                "MOVIE",
                1,
                2027,
            ),
        ],
        &[
            (192809, 145064, "ALTERNATIVE"),
            (16870, 1735, "PARENT"),
            (204949, 189069, "ALTERNATIVE"),
            (178788, 900_001, "SEQUEL"),
        ],
    );
    for (id, title, taken) in [
        (
            192809,
            "[Group] Jujutsu Kaisen - Kaigyoku Gyokusetsu (Movie 2) [BD 1080p]",
            true,
        ),
        (
            192809,
            "[Group] Jujutsu Kaisen - Hidden Inventory Premature Death (Movie 2) [BD 1080p]",
            true,
        ),
        (
            16870,
            "[Group] Naruto Movie 10 - The Last - Naruto the Movie [10bit BD 1080p]",
            true,
        ),
        (
            204949,
            "[Group] Milky Subway - The Galactic Limited Express (Movie 2) [BD 1080p]",
            false,
        ),
        // One of its titles says that it is the first.
        (
            178788,
            "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 2 [BD 1080p]",
            false,
        ),
        (
            178788,
            "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle (Movie 2) [BD 1080p]",
            false,
        ),
        (
            178788,
            "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle [BD 1080p]",
            true,
        ),
    ] {
        let metas = fixture_metas(&graph, &[(1, id)]);
        let found = best_series_match(&item(title), &metas)
            .filter(|m| m.alias_score >= 1.0 && m.resolution_mode != CLAIMED_BY_ANOTHER);
        assert_eq!(found.is_some(), taken, "{id} {title}");
    }
}

/// AniList numbers the first Infinity Castle film in the middle of one title
/// (`Mugenjou-hen Movie 1 - Akaza Sairai`), and its other title is the later
/// films' name as well. A release that says another number is none of its own,
/// whether or not the later films are known.
#[test]
fn a_film_called_movie_1_takes_no_later_film() {
    let known = franchise_graph("kimetsu-no-yaiba");
    let mut unknown = franchise_graph("kimetsu-no-yaiba");
    let later = [195200, 195201];
    unknown.nodes.retain(|n| !later.contains(&n.id));
    unknown
        .edges
        .retain(|e| !later.contains(&e.from) && !later.contains(&e.to));
    let taken_by = |title: &str, metas: &[SeriesMeta]| {
        let mut release = item(title);
        release.is_batch = release_title::release_fields(title).is_batch;
        identified_series_match(&release, metas)
            .found()
            .filter(|m| m.alias_score >= 1.0 && m.resolution_mode != CLAIMED_BY_ANOTHER)
            .map(|m| m.series.id)
    };
    let first = [
        fixture_metas(&known, &[(1, 178788)]),
        fixture_metas(&unknown, &[(1, 178788)]),
    ];
    let both = fixture_metas(&known, &[(1, 178788), (2, 195200)]);
    for title in [
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 2 [BD 1080p]",
        "[Group] Demon Slayer: Kimetsu no Yaiba Infinity Castle - Movie 2 [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle (Movie 2) [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle The Movie 2 [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle 2nd Movie [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 3 [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle 2 [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle - 2 [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Part 2 [BD 1080p]",
        "Demon Slayer Kimetsu no Yaiba Infinity Castle 1080p WEB-DL AAC2.0 H.264-Group (Kimetsu no Yaiba: Mugenjou-hen Movie 2, Multi-Subs)",
    ] {
        for metas in &first {
            assert_eq!(taken_by(title, metas), None, "{title}");
        }
        assert_ne!(taken_by(title, &both), Some(1), "{title}");
    }
    assert_eq!(
        taken_by(
            "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 2 [BD 1080p]",
            &both
        ),
        Some(2)
    );
    for title in [
        "Demon Slayer Kimetsu No Yaiba Infinity Castle 2025 1080p WEB-DL H 264-Cassu",
        "[Doomdos] - Demon Slayer: Kimetsu no Yaiba Infinity Castle - Movie [1080p IQ WEB-DL]",
        "[Sneedzan] Demon Slayer Kimetsu no Yaiba Infinity Castle (2025) (WEB 1080p TrueHD AC-3) [Dual] [9B0D3255] | Kimetsu no Yaiba: Mugenjou-hen Movie 1 - Akaza Sairai",
        "[ToonsHub] Demon Slayer Kimetsu no Yaiba Infinity Castle (2025) 1080p BILI WEB-DL AAC2.0 H.264 (Kimetsu no Yaiba: Mugenjou-hen Movie 1 - Akaza Sairai, Multi-Subs)",
        // A group's own count, beside the film's name.
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle (Movie 2) - Akaza Sairai [BD 1080p]",
        "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle (Movie 2) (Kimetsu no Yaiba: Mugenjou-hen Movie 1) [BD 1080p]",
    ] {
        for metas in first.iter().chain([&both]) {
            assert_eq!(taken_by(title, metas), Some(1), "{title}");
        }
    }
    // An alternate title can give it the number, in its own count alone: the
    // show's second film is none of Infinity Castle's second.
    let mut row = first[0][0].series.clone();
    row.alternate_titles = "Demon Slayer Movie 2".to_string();
    let meta_of = |row: &series::Series| {
        SeriesMeta::from_series(row)
            .with_detail(Some(&cached_detail(&known, 178788)))
            .with_franchise(
                known
                    .build(178788, &row.alternate_title_list())
                    .map(Arc::new),
            )
    };
    let named = [meta_of(&row)];
    for (title, taken) in [
        ("[Group] Demon Slayer Movie 2 [BD 1080p]", Some(1)),
        ("[Group] Demon Slayer Movie 3 [BD 1080p]", None),
        (
            "[Group] Demon Slayer Kimetsu no Yaiba Infinity Castle Movie 2 [BD 1080p]",
            None,
        ),
    ] {
        assert_eq!(taken_by(title, &named), taken, "{title}");
    }
    row.alternate_titles = "Demon Slayer Infinity Castle Movie 2".to_string();
    let title = "[Group] Demon Slayer Infinity Castle Movie 2 [BD 1080p]";
    assert_eq!(taken_by(title, &[meta_of(&row)]), Some(1));
}

/// What a title says behind `Movie 1`. The `I` of a sentence is no number.
#[test]
fn a_title_numbers_its_film_as_the_first() {
    for (title, behind) in [
        (
            "Kimetsu no Yaiba: Mugenjou-hen Movie 1 - Akaza Sairai",
            Some("akazasairai"),
        ),
        ("Hakuouki Movie 1: Kyoto Ranbu", Some("kyotoranbu")),
        (
            "PERSONA 3 THE MOVIE: #1 Spring of Birth",
            Some("springofbirth"),
        ),
        (
            "Higashi no Eden Movie I: The King of Eden",
            Some("thekingofeden"),
        ),
        ("Keroro Gunsou Movie 1", Some("")),
        ("Magical Girl Lyrical Nanoha: The Movie 1st", Some("")),
        ("Pokémon the Movie: I Choose You!", None),
        ("Kimetsu no Yaiba: Mugenjou-hen Movie 2", None),
        ("Demon Slayer: Kimetsu no Yaiba Infinity Castle", None),
        ("Patlabor: The Movie", None),
        ("", None),
    ] {
        assert_eq!(behind_the_first(title).as_deref(), behind, "{title}");
    }
}

/// A film's number is written as groups write one, and a tag is none.
#[test]
fn a_tag_behind_a_films_title_is_no_number() {
    for (word, number) in [
        ("2", Some(2)),
        ("02v2", Some(2)),
        ("2nd", Some(2)),
        ("ii", Some(2)),
        ("10bit", None),
        ("8bits", None),
        ("4k", None),
        ("25fps", None),
        ("1080p", None),
    ] {
        assert_eq!(number_written(word), number, "{word}");
    }
    let goes_on = |title: &str| {
        let words: Vec<&str> = title.split_whitespace().collect();
        counts_on_to(&words, "show", 10)
    };
    assert!(goes_on("show the movie 10 bd"));
    assert!(!goes_on("show the movie 10 bit bd"));
    assert!(!goes_on("show the movie 10 fps"));
}

/// A film or special takes no release by a part of its title that the show or
/// another film has too, and still takes one by a name only it has, or by the
/// name of the set it is the first of.
#[test]
fn a_one_episode_entry_is_not_named_by_a_part_others_share() {
    let graph = small_graph(
        &[
            (
                177442,
                "Dragon Ball Z: The Real 4-D at Super Tenkaichi Budokai",
                "",
                "SPECIAL",
                1,
                2017,
            ),
            (
                9786,
                "Meitantei Conan: Conan vs. Kid - Shikkoku no Sniper",
                "",
                "MOVIE",
                1,
                2006,
            ),
            (
                132232,
                "RE:cycle of the PENGUINDRUM: Zenpen - Kimi no Ressha wa Seizon Senryaku",
                "RE:cycle of the PENGUINDRUM Part 1: Your Train Is the Survival Tactic",
                "MOVIE",
                1,
                2022,
            ),
            (
                148179,
                "RE:cycle of the PENGUINDRUM: Kouhen - Boku wa Kimi wo Aishiteru",
                "RE:cycle of the PENGUINDRUM Part 2 I Love You",
                "MOVIE",
                1,
                2022,
            ),
            (10721, "Mawaru Penguindrum", "Penguindrum", "TV", 24, 2011),
            (
                1,
                "Tensei shitara Slime Datta Ken 3rd Season: Kanwa - Diablo Nikki",
                "",
                "SPECIAL",
                1,
                2024,
            ),
            (
                2449,
                "Koukaku Kidoutai: Stand Alone Complex - The Laughing Man",
                "Ghost in the Shell: Stand Alone Complex - The Laughing Man",
                "OVA",
                1,
                2005,
            ),
            (
                10947,
                "Koukaku Kidoutai: Stand Alone Complex - The Laughing Man - Tachikoma no Hibi",
                "Ghost in the Shell: Stand Alone Complex - The Laughing Man - Tachikomatic Days",
                "SPECIAL",
                1,
                2005,
            ),
        ],
        &[
            (2449, 10947, "SIDE_STORY"),
            (132232, 10721, "ALTERNATIVE"),
            (132232, 148179, "SEQUEL"),
            (148179, 132232, "PREQUEL"),
        ],
    );
    for (id, title, taken) in [
        (177442, "[Group] Dragon Ball Z 001 Remaster [1080p]", false),
        (
            177442,
            "[Cryon] Dragon Ball Z - SP1&2 (TV Specials) - 1080p SoM CC AV1 Opus Dual Audio",
            false,
        ),
        (
            177442,
            "[Group] Dragon Ball Z - The Real 4-D at Super Tenkaichi Budokai [1080p]",
            true,
        ),
        (9786, "[Group] Conan vs. Kid [BD 1080p]", false),
        (
            9786,
            "[Group] Detective Conan - Conan vs. Kid - 01 [BD 1080p]",
            false,
        ),
        (
            9786,
            "[Group] Meitantei Conan - Conan vs. Kid - Shikkoku no Sniper [DVD 480p]",
            true,
        ),
        (
            132232,
            "[SubsPlease] Re-cycle of the Penguindrum - 01 (1080p) [298D89E7].mkv",
            true,
        ),
        (
            148179,
            "[SubsPlease] Re-cycle of the Penguindrum - 01 (1080p) [298D89E7].mkv",
            false,
        ),
        (148179, "[Group] Boku wa Kimi wo Aishiteru [BD 1080p]", true),
        (
            2449,
            "[Commie] The Ghost in the Shell - 01 [2AD765A3].mkv",
            false,
        ),
        (
            1,
            "[Beatrice-Raws] Tensei Shitara Slime Datta Ken 3rd Season [BDRip 1920x1080 HEVC FLAC]",
            false,
        ),
    ] {
        let metas = fixture_metas(&graph, &[(1, id)]);
        let found = best_series_match(&item(title), &metas)
            .filter(|m| m.alias_score >= 1.0 && m.resolution_mode != CLAIMED_BY_ANOTHER);
        assert_eq!(found.is_some(), taken, "{id} {title}");
    }
}

/// Groups number the films of a set by their place, so `- 01` is the first
/// one and no episode 1 of a later film. A film is matched by the set's name
/// when its own titles end in the place, or when the user added the short
/// name. AniList's titles, with every film known and as right after an add,
/// when only the film's own relations are.
#[test]
fn a_film_takes_no_other_film_of_its_set() {
    let graph = small_graph(
        &[
            (
                99938,
                "Girls und Panzer: Saishuushou 1",
                "Girls und Panzer das Finale - Part 1",
                "MOVIE",
                1,
                2017,
            ),
            (
                107208,
                "Girls und Panzer: Saishuushou 2",
                "Girls und Panzer das Finale - Part 2",
                "MOVIE",
                1,
                2019,
            ),
            (98505, "Princess Principal", "", "TV", 12, 2017),
            (
                101595,
                "Princess Principal: Crown Handler - Chapter 1",
                "Princess Principal: ~Crown Handler~ 1",
                "MOVIE",
                1,
                2021,
            ),
            (
                129759,
                "Princess Principal: Crown Handler - Chapter 2",
                "Princess Principal: ~Crown Handler~ 2",
                "MOVIE",
                1,
                2021,
            ),
            (
                112308,
                "Soukyuu no Fafner: Dead Aggressor - THE BEYOND Part 2",
                "Fafner THE BEYOND Part 2",
                "MOVIE",
                3,
                2019,
            ),
            (
                117758,
                "Soukyuu no Fafner: Dead Aggressor - THE BEYOND Part 3",
                "Fafner THE BEYOND Part 3",
                "MOVIE",
                3,
                2020,
            ),
        ],
        &[
            (99938, 107208, "SEQUEL"),
            (107208, 99938, "PREQUEL"),
            (98505, 101595, "SEQUEL"),
            (101595, 98505, "PREQUEL"),
            (101595, 129759, "SEQUEL"),
            (129759, 101595, "PREQUEL"),
            (112308, 117758, "SEQUEL"),
            (117758, 112308, "PREQUEL"),
        ],
    );
    let finale = "[SubsPlease] Girls und Panzer das Finale - 01 (1080p) [7B9F3A3C].mkv";
    let crown = "[Erai-raws] Princess Principal - Crown Handler - 01 [1080p][7D25ADF1].mkv";
    let short = "Princess Principal: Crown Handler";
    for (id, alternate, title, taken) in [
        (99938, "", finale, true),
        (107208, "", finale, false),
        (
            107208,
            "",
            "[ak-Submarines] Girls und Panzer - das Finale 2 [BD 1080p][F0D1DC71].mkv",
            true,
        ),
        (101595, "", crown, true),
        (101595, short, crown, true),
        (129759, "", crown, false),
        (129759, short, crown, false),
        (
            129759,
            short,
            "[Yarashii] Princess Principal - Crown Handler 01 VOSTFR (BDRip 1920x1080 x264 AAC 10 bits)",
            false,
        ),
        (129759, short, "Princess Principal-Crown Handler 2", true),
        (
            129759,
            short,
            "[Group] Princess Principal - Crown Handler Chapter 2 - 01 [1080p]",
            true,
        ),
        // Three episodes, the seventh to the ninth of the set.
        (
            117758,
            "",
            "[Group] Soukyuu no Fafner - Dead Aggressor - The Beyond - 07 [1080p]",
            true,
        ),
    ] {
        let detail = cached_detail(&graph, id);
        let mut row = unlisted_row(&detail);
        row.alternate_titles = alternate.to_string();
        if row.episodes == Some(3) {
            row.cumulative_prior_episodes = 6;
        }
        let names = row.alternate_title_list();
        for (known, franchise) in [
            ("every film", graph.build(id, &names).unwrap()),
            (
                "its relations",
                identify::Franchise::from_detail(&detail, &names),
            ),
        ] {
            let meta = SeriesMeta::from_series(&row)
                .with_detail(Some(&detail))
                .with_franchise(Some(Arc::new(franchise)));
            let found = best_series_match(&item(title), &[meta])
                .filter(|m| m.alias_score >= 1.0 && !m.resolved_eps.is_empty());
            assert_eq!(
                found.is_some(),
                taken,
                "{id} {alternate:?} {title}: {known}"
            );
        }
    }
}

/// With the show's name as an alternate title, a release that says which film
/// it is goes to that one: by the film's own number, else by the numbers of
/// the films around it. AniList numbers one of these two Shin-chan films, and
/// with no other film known the number decides nothing.
#[test]
fn a_film_named_by_its_show_takes_no_other_number() {
    let graph = small_graph(
        &[
            (
                1288,
                "Kidou Keisatsu Patlabor",
                "Mobile Police Patlabor",
                "OVA",
                7,
                1988,
            ),
            (
                1095,
                "Kidou Keisatsu Patlabor: The Movie",
                "Patlabor: The Movie",
                "MOVIE",
                1,
                1989,
            ),
            (
                1096,
                "Kidou Keisatsu Patlabor 2: the Movie",
                "Mobile Police Patlabor 2: The Movie",
                "MOVIE",
                1,
                1993,
            ),
            (
                1290,
                "WXIII Kidou Keisatsu Patlabor",
                "Mobile Police Patlabor: WXIII",
                "MOVIE",
                1,
                2002,
            ),
            (
                80,
                "Kidou Senshi Gundam",
                "Mobile Suit Gundam",
                "TV",
                43,
                1979,
            ),
            (
                1090,
                "Kidou Senshi Gundam I",
                "Mobile Suit Gundam I",
                "MOVIE",
                1,
                1981,
            ),
            (
                1091,
                "Kidou Senshi Gundam II: Ai Senshi-hen",
                "Mobile Suit Gundam II: Soldiers of Sorrow",
                "MOVIE",
                1,
                1981,
            ),
            (966, "Crayon Shin-chan", "Shin Chan", "TV", 0, 1992),
            (
                8365,
                "Crayon Shin-chan: Densetsu wo Yobu Buriburi 3 Pun Dai Shingeki",
                "Crayon Shin-chan the Movie: The Legend Called Buri Buri 3 Minutes Charge",
                "MOVIE",
                1,
                2005,
            ),
            (
                100289,
                "Crayon Shin-chan: Bakusui! Yumemi World Dai Totsugeki",
                "Crayon Shin-chan Movie 24: Bakusui! Yumemi World Dai Totsugeki",
                "MOVIE",
                1,
                2016,
            ),
        ],
        &[
            (1288, 1095, "SEQUEL"),
            (1095, 1288, "PREQUEL"),
            (1095, 1290, "SEQUEL"),
            (1290, 1095, "PREQUEL"),
            (1290, 1096, "SEQUEL"),
            (1096, 1290, "PREQUEL"),
            (80, 1090, "SIDE_STORY"),
            (1090, 80, "PARENT"),
            (1090, 1091, "SEQUEL"),
            (1091, 1090, "PREQUEL"),
            (966, 8365, "SIDE_STORY"),
            (8365, 966, "PARENT"),
            (966, 100289, "SIDE_STORY"),
            (100289, 966, "PARENT"),
        ],
    );
    let shin_chan_13 =
        "Crayon Shin-chan - Movie 13 - The Legend Called Buri Buri 3 Minutes Charge [1080p]";
    for (id, alternate, title, with_every_film, with_its_relations) in [
        (
            1095,
            "Patlabor",
            "[Group] Patlabor 2: The Movie [BD 1080p]",
            false,
            false,
        ),
        (
            1095,
            "Patlabor",
            "[Group] Patlabor: The Movie [BD 1080p]",
            true,
            true,
        ),
        (
            1090,
            "Mobile Suit Gundam Movie",
            "[Group] Mobile Suit Gundam Movie 2 [BD 1080p]",
            false,
            false,
        ),
        (
            1090,
            "Mobile Suit Gundam Movie",
            "[Group] Mobile Suit Gundam Movie I [BD 1080p]",
            true,
            true,
        ),
        (8365, "Crayon Shin-chan", shin_chan_13, true, true),
        (
            8365,
            "Crayon Shin-chan",
            "[BuriBuri-Raws] Crayon Shin-chan - Movie 26 [1080p]",
            false,
            true,
        ),
    ] {
        let detail = cached_detail(&graph, id);
        let mut row = unlisted_row(&detail);
        row.alternate_titles = alternate.to_string();
        let names = row.alternate_title_list();
        for (franchise, taken) in [
            (graph.build(id, &names).unwrap(), with_every_film),
            (
                identify::Franchise::from_detail(&detail, &names),
                with_its_relations,
            ),
        ] {
            let meta = SeriesMeta::from_series(&row)
                .with_detail(Some(&detail))
                .with_franchise(Some(Arc::new(franchise)));
            let found = best_series_match(&item(title), &[meta])
                .filter(|m| m.alias_score >= 1.0 && !m.resolved_eps.is_empty());
            assert_eq!(found.is_some(), taken, "{id} {title}");
        }
    }
}

/// The special's MAL name holds its season, and what follows is the name of
/// one episode: neither the season's pack nor its first episode is it.
#[test]
fn a_special_named_after_its_season_takes_nothing_of_the_season() {
    let slime = small_graph(
        &[
            (
                1,
                "Tensei shitara Slime Datta Ken 3rd Season: Kanwa - Diablo Nikki",
                "That Time I Got Reincarnated as a Slime Season 3: Digression - Diablo's Journal",
                "TV_SPECIAL",
                1,
                2024,
            ),
            (
                2,
                "Tensei shitara Slime Datta Ken 2nd Season Part 2",
                "That Time I Got Reincarnated as a Slime Season 2 Part 2",
                "TV",
                12,
                2021,
            ),
        ],
        &[(1, 2, "FULL_STORY")],
    );
    let special = fixture_metas(&slime, &[(1, 1)]);
    for title in [
        "[TRC] That Time I Got Reincarnated as a Slime - S03E01 [English Dub] [CR WEB-RIP 1080p HEVC-10 AAC] [58E4B7CC].mkv",
        "[TRC] That Time I Got Reincarnated as a Slime - S03 [English Dub] [CR WEB-RIP 1080p HEVC-10 AAC]",
        "[Asakura] Tensei Shitara Slime Datta Ken S3 [BDRip 1920x1080 x265 10bit FLAC] | That Time I Got Reincarnated as a Slime Season 3",
    ] {
        assert_eq!(sweep_takes(title, &special), None, "{title}");
    }
    // Its own name is still its, though it reads as a pack by the season.
    let title = "[Group] Tensei shitara Slime Datta Ken 3rd Season: Kanwa - Diablo Nikki [1080p]";
    assert_eq!(
        sweep_takes(title, &special).map(|(id, _)| id),
        Some(1),
        "{title}"
    );
}

/// "Golden Kamuy 2nd Season OVA" cuts to "Golden Kamuy" and season 2 like
/// the season's own name, but an `S2` weekly does not name the OVA.
#[test]
fn a_seasons_ova_is_not_named_by_its_season() {
    let mut ova = series(1, "Golden Kamuy 2nd Season OVA", 3, 0);
    ova.format = "OVA".to_string();
    let mut season = series(2, "Golden Kamuy 2nd Season", 12, 12);
    season.title_english = "Golden Kamuy Season 2".to_string();
    let both = [
        SeriesMeta::from_series(&ova),
        SeriesMeta::from_series(&season),
    ];
    for title in [
        "[Group] Golden Kamuy S2 - 01 (1080p) [ABCD1234].mkv",
        "[Group] Golden Kamuy S2 - 03 (1080p) [ABCD1234].mkv",
        "Golden Kamuy S02E02 1080p CR WEB-DL AAC2.0 H 264-VARYG",
    ] {
        assert_eq!(
            sweep_takes(title, &both).map(|(id, _)| id),
            Some(2),
            "{title}"
        );
    }
    // With only the OVA in the library the weekly is nobody's.
    let alone = [SeriesMeta::from_series(&ova)];
    let title = "[Group] Golden Kamuy S2 - 01 (1080p) [ABCD1234].mkv";
    assert_eq!(sweep_takes(title, &alone), None, "{title}");
    // The OVA's own release is still its, and so is one that names the
    // season and says it is a special.
    for title in [
        "[Group] Golden Kamuy 2nd Season OVA - 02 [BD 1080p]",
        "[Group] Golden Kamuy S2 - OVA2 (BD 1080p) [ABCD1234].mkv",
    ] {
        assert_eq!(sweep_takes(title, &both), Some((1, vec![2])), "{title}");
    }

    // A release that names a later part of the season than the row's
    // names give is that part's.
    let whole = series(1, "Diamond no Ace act II: Second Season", 12, 0);
    let part = series(2, "Diamond no Ace act II: Second Season Part 2", 12, 0);
    let title = "[Onalrie] Diamond no Ace Act II S02 Part 2 - E01 [1080p WEBRip AV1]";
    assert_eq!(
        sweep_takes(title, &[SeriesMeta::from_series(&whole)]),
        None,
        "{title}"
    );
    assert_eq!(
        sweep_takes(title, &[SeriesMeta::from_series(&part)]),
        Some((2, vec![1])),
        "{title}"
    );
    let title = "[Group] Diamond no Ace Act II S02 - E05 [1080p WEBRip AV1]";
    assert_eq!(
        sweep_takes(title, &[SeriesMeta::from_series(&whole)]),
        Some((1, vec![5])),
        "{title}"
    );
}

/// The second season's second cour holds a rule offset of 12, which
/// counts within its season. SubsPlease numbered the first season 01 to
/// 23, so `Mushoku Tensei - 18` is the first season's, not the later
/// cour's episode 6.
#[test]
fn a_franchise_name_with_a_number_an_earlier_entry_holds_is_not_the_sequels() {
    let graph = franchise_graph("mushoku-tensei");
    // The first cour and the second season's second cour.
    let mut metas = fixture_metas(&graph, &[(1, 108465), (2, 166873)]);
    metas[1].series.cumulative_prior_episodes = 12;
    metas[1].series.cumulative_offset_source = "rule".to_string();
    for n in [13, 18, 22, 23] {
        let title = format!("[Group] Mushoku Tensei - {n} (1080p) [ABCD1234].mkv");
        assert_eq!(episodes_taken(&title, &metas), Vec::<i32>::new(), "{title}");
    }
    // The first cour's own numbers stay its.
    let title = "[Group] Mushoku Tensei - 05 (1080p) [ABCD1234].mkv";
    assert_eq!(sweep_takes(title, &metas), Some((1, vec![5])), "{title}");
}

/// Season 2 and its Part 2 both read as season 2 and both count from 1:
/// what is downloading for the one is not queued for the other, whichever
/// came first.
#[test]
fn two_parts_of_a_season_queue_the_same_number_apart() {
    let graph = franchise_graph("mushoku-tensei");
    let mut metas = fixture_metas(&graph, &[(1, 146065), (2, 166873)]);
    metas[0].series.cumulative_prior_episodes = 23;
    let part = &mut metas[1].series;
    part.cumulative_prior_episodes = 12;
    part.cumulative_offset_source = "rule".to_string();
    part.cumulative_offset_season = Some(2);
    part.cumulative_offset_season_prior = Some(12);
    let found = |title: &str| {
        identified_series_match(&item(title), &metas)
            .found()
            .unwrap_or_else(|| panic!("{title}"))
    };

    // The same episode of each, and another release of it.
    for (episode, season, part) in [
        (
            7,
            [
                "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu - 07 [1080p][Multiple Subtitle]",
                "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu - 07 [1080p][HEVC][Multiple Subtitle]",
            ],
            [
                "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu Part 2 - 07 [1080p][Multiple Subtitle]",
                "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu Part 2 - 07 [1080p][HEVC][Multiple Subtitle]",
            ],
        ),
        (
            8,
            [
                "Mushoku Tensei Jobless Reincarnation S02E08 The Fiance of Despair 1080p AMZN WEB-DL DDP2.0 H 264-VARYG",
                "Mushoku Tensei Jobless Reincarnation S02E08 The Fiance of Despair 1080p NF WEB-DL AAC2.0 H 264-VARYG",
            ],
            [
                "Mushoku Tensei Jobless Reincarnation S02E20 Into the Labyrinth 1080p CR WEB-DL AAC2.0 H 264-VARYG",
                "Mushoku Tensei Jobless Reincarnation S02E20 Entering the Labyrinth 1080p AMZN WEB-DL DDP2.0 H 264-VARYG",
            ],
        ),
    ] {
        for ((id, [queued, again]), (other_id, [other, _])) in
            [((1, season), (2, part)), ((2, part), (1, season))]
        {
            let (held, same, other) = (found(queued), found(again), found(other));
            assert_eq!(
                (held.series.id, resolved(&held)),
                (id, vec![episode]),
                "{queued}"
            );
            assert_eq!(
                (same.series.id, resolved(&same)),
                (id, vec![episode]),
                "{again}"
            );
            assert_eq!(
                (other.series.id, resolved(&other)),
                (other_id, vec![episode])
            );
            let mut history = CanonicalHistory::default();
            history.insert(&held, queued);
            assert!(history.contains(&same, 1), "{again}");
            assert!(!history.contains(&other, 1), "{queued}");
            assert!(!history.overlaps(&other), "{queued}");
            assert_ne!(logical_episode_key(&held), logical_episode_key(&other));
        }
    }

    // A pack of the first part holds that part's episodes only.
    let pack = "[Group] Mushoku Tensei II: Isekai Ittara Honki Dasu - 01-12 (1080p) [Batch]";
    let mut history = CanonicalHistory::default();
    history.insert(&found(pack), pack);
    let single = |part: &str| {
        found(&format!(
            "[Erai-raws] Mushoku Tensei II - Isekai Ittara Honki Dasu{part} - 07 [1080p][Multiple Subtitle]"
        ))
    };
    assert!(history.overlaps(&single("")));
    assert!(!history.overlaps(&single(" Part 2")));
}

// ── A release titled in two languages ──────────────────────────────────────

/// Chinese groups write the Chinese title before the romaji one: the
/// Chinese words are not "more than the series".
#[test]
fn a_title_in_two_languages_is_named_by_the_side_that_names_the_series() {
    let cases = [
        (
            "Sousou no Frieren",
            "[Group] 葬送的芙莉蓮 / Sousou no Frieren - 05 [Baha][WEB-DL][1080p][AVC AAC][CHT][MP4]",
            5,
        ),
        (
            "Koori no Jouheki",
            "[SweetSub&LoliHouse] 冰之城墙 / Koori no Jouheki - 18 [WebRip 1080p HEVC-10bit AAC][简繁日内封字幕]",
            18,
        ),
        (
            "Chitose-kun wa Ramune Bin no Naka",
            "[澄空学园&动漫国字幕组&LoliHouse] 弹珠汽水瓶里的千岁同学 / Chitose-kun wa Ramune Bin no Naka - 14 [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]",
            14,
        ),
        (
            "DARK MACHINE THE ANIMATION",
            "[LoliHouse] 暗机 DARK MACHINE / DARK MACHINE THE ANIMATION - 03 [WebRip 1080p HEVC-10bit AAC][简繁内封字幕]",
            3,
        ),
    ];
    for (name, title, episode) in cases {
        let metas = [SeriesMeta::from_series(&series(1, name, 24, 0))];
        assert_eq!(
            sweep_takes(title, &metas),
            Some((1, vec![episode])),
            "{title}"
        );
    }

    // A side that leaves a word in Latin letters over still names more:
    // another show beside this one, another entry of it, a pack of two.
    let metas = [SeriesMeta::from_series(&series(
        1,
        "Sousou no Frieren",
        28,
        0,
    ))];
    for title in [
        "[Group] Dungeon Meshi / Sousou no Frieren - 05 [1080p]",
        "[Group] 葬送的芙莉蓮 / Sousou no Frieren Mini Anime - 05 [1080p]",
        "[Group] 葬送的芙莉蓮 Mini / Sousou no Frieren - 05 [1080p]",
        "[Group] 葬送的芙莉蓮 / Sousou no Frieren + Dungeon Meshi [BD 1080p]",
    ] {
        assert_eq!(sweep_takes(title, &metas), None, "{title}");
    }
    // And a season the other side states is still read.
    let title = "[Group] 葬送的芙莉蓮 第二季 / Sousou no Frieren 2nd Season - 05 [1080p]";
    assert_eq!(sweep_takes(title, &metas), None, "{title}");
}

/// AniList names After-school Hanako-kun's second season by its number
/// alone, and one group names it only by a note, "sequel".
#[test]
fn a_release_noted_as_a_sequel_is_not_the_first_seasons() {
    let graph = small_graph(
        &[
            (
                159074,
                "Houkago Shounen Hanako-kun",
                "After-school Hanako-kun",
                "TV_SHORT",
                4,
                2023,
            ),
            (
                170893,
                "Houkago Shounen Hanako-kun 2",
                "After-school Hanako-kun Season 2",
                "TV_SHORT",
                4,
                2024,
            ),
        ],
        &[(159074, 170893, "SEQUEL"), (170893, 159074, "PREQUEL")],
    );
    let first = fixture_metas(&graph, &[(1, 159074)]);
    let bare = vec![SeriesMeta::from_series(&first[0].series)];
    let mut both = fixture_metas(&graph, &[(1, 159074), (2, 170893)]);
    both[1].series.cumulative_prior_episodes = 4;
    for metas in [&first, &bare, &both] {
        for title in [
            "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 02 [1080p][HEVC][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
            "[Erai-raws] Houkago Shounen Hanako-kun (Zoku-hen) - 04 [1080p][Multiple Subtitle] [ENG][POR-BR][SPA-LA][SPA][ARA][FRE][GER][ITA][RUS]",
        ] {
            assert_eq!(sweep_takes(title, metas), None, "{title}");
        }
        assert_eq!(
            sweep_takes(
                "[SubsPlease] Houkago Shounen Hanako-kun - 02 (1080p) [2CA9D193].mkv",
                metas
            ),
            Some((1, vec![2]))
        );
    }
}

/// `Dual` is a word of the second film's name, not the audio's, and all that
/// tells it from the first: neither that film nor the OVAs take its releases.
#[test]
fn a_release_with_dual_in_its_name_is_the_film_named_so() {
    type Node = (i64, &'static str, &'static str, &'static str, i32, i32);
    const OVAS: Node = (1079, "Armitage III", "Armitage III", "OVA", 4, 1995);
    const POLY: Node = (493, "Armitage III: POLY-MATRIX", "", "MOVIE", 1, 1996);
    const DUAL: Node = (
        492,
        "Armitage III: DUAL-MATRIX",
        "Armitage III: Dual Matrix",
        "MOVIE",
        1,
        2002,
    );
    let whole = small_graph(
        &[OVAS, POLY, DUAL],
        &[
            (492, 1079, "PREQUEL"),
            (493, 1079, "PARENT"),
            (1079, 492, "SEQUEL"),
            (1079, 493, "SUMMARY"),
        ],
    );
    // Right after adding, a film knows only the OVAs it is related to.
    let poly_alone = small_graph(&[OVAS, POLY], &[(493, 1079, "PARENT")]);
    let dual_alone = small_graph(&[OVAS, DUAL], &[(492, 1079, "PREQUEL")]);
    for title in [
        "Armitage III Dual Matrix (DVD x264 Dual-Audio Opus) [eva]",
        "[Exiled-Destiny] Armitage III Dual Matrix (Movie) [Dual Audio]",
        "[Exiled-Destiny] Armitage III: Dual Matrix [640x480 AC3 5.1 Dual Audio]",
        "Armitage III Dual-Matrix (Dual Audio and SRT File)",
    ] {
        for (graph, id, taken) in [
            (&whole, 492, true),
            (&dual_alone, 492, true),
            (&whole, 493, false),
            (&poly_alone, 493, false),
            (&whole, 1079, false),
        ] {
            let found = identified_series_match(&item(title), &fixture_metas(graph, &[(1, id)]))
                .found()
                .filter(|m| m.alias_score >= 1.0 && m.resolution_mode != CLAIMED_BY_ANOTHER);
            assert_eq!(found.is_some(), taken, "{id}: {title}");
        }
    }
}

/// AniList titles an announced sequel with the word itself, so the note is
/// that entry's name.
#[test]
fn a_sequel_named_by_the_word_takes_its_own_releases() {
    let graph = small_graph(
        &[
            (
                166617,
                "Fate/strange Fake",
                "Fate/strange Fake",
                "TV",
                13,
                2026,
            ),
            (209984, "Fate/strange Fake (Zoku-hen)", "", "TV", 12, 2027),
        ],
        &[(166617, 209984, "SEQUEL"), (209984, 166617, "PREQUEL")],
    );
    let noted = "[Group] Fate/strange Fake (Zoku-hen) - 01 [1080p]";
    let first = "[Group] Fate/strange Fake - 01 [1080p]";
    let both = fixture_metas(&graph, &[(1, 166617), (2, 209984)]);
    assert_eq!(sweep_takes(noted, &both), Some((2, vec![1])));
    assert_eq!(sweep_takes(first, &both), Some((1, vec![1])));
    let alone = fixture_metas(&graph, &[(2, 209984)]);
    assert_eq!(sweep_takes(noted, &alone), Some((2, vec![1])));
    // Its name without the note is the first season's.
    assert!(
        identified_series_match(&item(first), &alone)
            .found()
            .is_none()
    );
    let only_first = fixture_metas(&graph, &[(1, 166617)]);
    assert_eq!(sweep_takes(noted, &only_first), None);
}

/// Future Seasons adds the next cour while the season before it is still
/// followed. Its name holds every one of that season's weeklies, and none
/// of them is refused for it.
#[test]
fn an_announced_cour_takes_no_weekly_from_the_season_before_it() {
    const TITLES: [&str; 3] = [
        "[ToonsHub] The Apothecary Diaries S03E09 1080p CR WEB-DL MULTi AAC2.0 H.264 (Kusuriya no Hitorigoto, Multi-Audio, Multi-Subs)",
        "[DKB] Kusuriya no Hitorigoto - S03E12 [1080p][END][HEVC x265 10bit][Multi-Subs][weekly]",
        "[Yameii] The Apothecary Diaries - S03E10 [English Dub] [CR WEB-DL 1080p H264 AAC] [FEFAD6E8] (Kusuriya no Hitorigoto Season 3 | S3)",
    ];
    let mut graph = franchise_graph("kusuriya-no-hitorigoto");
    let taken = |graph: &FranchiseGraph, rows: [(i64, i64); 2], out: Option<i64>| {
        let mut metas = fixture_metas(graph, &rows);
        for meta in metas.iter_mut().filter(|m| m.series.anilist_id == 200927) {
            meta.out_before_start = out;
        }
        TITLES.map(|title| {
            identified_series_match(&item(title), &metas)
                .found()
                .map(|m| (m.series.anilist_id, resolved(&m)))
        })
    };
    let first_cour = [9, 12, 10].map(|ep| Some((195516, vec![ep])));
    // TVDB files the cours as seasons 3 and 4, which tells them apart
    // before the premiere and after it.
    for out in [Some(0), None] {
        for rows in [[(1, 195516), (2, 200927)], [(1, 200927), (2, 195516)]] {
            assert_eq!(taken(&graph, rows, out), first_cour, "{rows:?} {out:?}");
        }
    }
    // Often TVDB doesn't list an announced cour yet.
    graph.tvdb.retain(|row| row.id != 200927);
    // Whichever of the two was added first.
    for rows in [[(1, 195516), (2, 200927)], [(1, 200927), (2, 195516)]] {
        assert_eq!(taken(&graph, rows, Some(0)), first_cour, "{rows:?}");
        assert_eq!(taken(&graph, rows, None), [None, None, None], "{rows:?}");
    }
}

/// A pack that brings an episode 0 is the season's, as the same pack without
/// it is. AniList has no count for an announced part, so the 0 is outside the
/// season's episodes and not the part's.
/// https://nyaa.si/view/2084806
#[test]
fn a_pack_with_an_episode_zero_is_the_seasons_not_the_next_parts() {
    const SEASON: i64 = 153800;
    const PART_TWO: i64 = 204747;
    let graph = franchise_graph("one-punch-man");
    let taken = |title: &str, rows: &[(i64, i64)], out: Option<i64>| {
        let mut metas = titled_metas(&graph, rows, |node| &node.title_english);
        for meta in metas.iter_mut().filter(|m| m.series.anilist_id == PART_TWO) {
            meta.out_before_start = out;
        }
        identified_series_match(&item(title), &metas)
            .found()
            .map(|m| (m.series.anilist_id, resolved(&m)))
    };
    let season_first = [(1, SEASON), (2, PART_TWO)];
    let part_first = [(1, PART_TWO), (2, SEASON)];
    let mut wrong = Vec::new();
    for title in [
        "[SubsPlease] One-Punch Man S3 (00-12) (1080p) [Batch]",
        "[Group] One-Punch Man S3 (01-12) (1080p) [Batch]",
    ] {
        let season = Some((SEASON, (1..=12).collect::<Vec<i32>>()));
        for (rows, out, expected) in [
            (season_first, Some(0), &season),
            (part_first, Some(0), &season),
            // Once the part is out and still has no count, a pack of its
            // first twelve would name the part.
            (season_first, None, &season),
            (part_first, None, &season),
        ] {
            let got = taken(title, &rows, out);
            if got != *expected {
                wrong.push(format!("{title} {rows:?} {out:?}: {got:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A pack that names no season has its numbers alone to fit the series, and
/// the episode 0 it brings is outside every count.
#[test]
fn a_pack_with_an_episode_zero_needs_no_season_in_its_title() {
    const GATE: i64 = 9253;
    const GATE_0: i64 = 21127;
    const FATE: i64 = 356;
    const FILM: i64 = 6922;
    const WORKS: i64 = 19603;
    const NIKKO: i64 = 204650;
    const TERRA: i64 = 1;
    let gates = small_graph(
        &[
            (GATE, "Steins;Gate", "Steins;Gate", "TV", 24, 2011),
            (GATE_0, "Steins;Gate 0", "Steins;Gate 0", "TV", 23, 2018),
        ],
        &[],
    );
    let anki = small_graph(
        &[(
            NIKKO,
            "Tougen Anki: Nikko\u{30fb}Kegon no Taki-hen",
            "TOUGEN ANKI: Nikko Kegon Falls Arc",
            "TV",
            12,
            2026,
        )],
        &[],
    );
    let terra = small_graph(
        &[(TERRA, "Terra Formars", "Terra Formars", "TV", 13, 2014)],
        &[],
    );
    let fate = franchise_graph("fate-zero");
    let deadfish = "[DeadFish]Steins;Gate 0 - 00-23 [720p][AAC][MP4]";
    let utw = "[UTW]_Fate_stay_night_Unlimited_Blade_Works_-_00-12_[BD][h264-1080p][FLAC]";
    let mut wrong = Vec::new();
    for (graph, title, rows, expected) in [
        (&gates, deadfish, &[GATE_0][..], Some((GATE_0, 23))),
        (&gates, deadfish, &[GATE, GATE_0], Some((GATE_0, 23))),
        (&gates, deadfish, &[GATE_0, GATE], Some((GATE_0, 23))),
        (&gates, deadfish, &[GATE], None),
        (&fate, utw, &[WORKS], Some((WORKS, 12))),
        (&fate, utw, &[FATE, FILM, WORKS], Some((WORKS, 12))),
        (&fate, utw, &[FATE], None),
        (&fate, utw, &[FILM], None),
        // An episode more than the series has, and the 0 alone.
        (&gates, "[Group] Steins;Gate (00-25) [1080p]", &[GATE], None),
        (&gates, "[Group] Steins;Gate - 00 [1080p]", &[GATE], None),
        // The 0 is the other show's name.
        (&gates, "[Group] Steins;Gate 0 - 05 [1080p]", &[GATE], None),
        // One file each: parts 1 and 2 of an episode 0, and an OVA's first.
        (
            &anki,
            "[Doomdos] - TOUGEN ANKI: Nikko Kegon Falls Arc - 第0-1话 - [1080p BILIBILI COM WEB-DL]",
            &[NIKKO],
            None,
        ),
        (
            &anki,
            "[Doomdos] - TOUGEN ANKI: Nikko Kegon Falls Arc - 第0-2话 - [1080p BILIBILI COM WEB-DL]",
            &[NIKKO],
            None,
        ),
        (
            &terra,
            "[RKnF]Terra Formars - 00-01 [CFEB1131].mkv",
            &[TERRA],
            None,
        ),
        (&gates, "[Group] Steins;Gate (00-02) [1080p]", &[GATE], None),
        (
            &gates,
            "[Group] Steins;Gate (00-03) [1080p]",
            &[GATE],
            Some((GATE, 3)),
        ),
    ] {
        let rows: Vec<(i64, i64)> = (1..).zip(rows.iter().copied()).collect();
        let got = identified_series_match(&item(title), &fixture_metas(graph, &rows))
            .found()
            .filter(|m| m.alias_score >= 1.0 && m.resolution_mode != CLAIMED_BY_ANOTHER)
            .map(|m| (m.series.anilist_id, resolved(&m)));
        if got != expected.map(|(id, last)| (id, (1..=last).collect())) {
            wrong.push(format!("{title} {rows:?}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `(Season 01 Part 2)` is the second cour's, which TVDB files in the first
/// season. https://nyaa.si/view/2104757
#[test]
fn a_cour_noted_behind_its_season_is_not_the_first_cours() {
    const FIRST: i64 = 180516;
    const SECOND: i64 = 195240;
    let mut graph = small_graph(
        &[
            (
                FIRST,
                "Uma Musume: Cinderella Gray",
                "Umamusume: Cinderella Gray",
                "TV",
                13,
                2025,
            ),
            (
                SECOND,
                "Uma Musume: Cinderella Gray Part 2",
                "Umamusume: Cinderella Gray 2nd Cour",
                "TV",
                10,
                2025,
            ),
        ],
        &[(FIRST, SECOND, "SEQUEL"), (SECOND, FIRST, "PREQUEL")],
    );
    graph.tvdb = [(FIRST, 0), (SECOND, 13)]
        .map(|(id, before)| crate::services::identify::TvdbRow {
            id,
            tvdb_id: 453673,
            season: 1,
            episode_offset: Some(before),
        })
        .to_vec();
    let title = "[torta] Umamusume Cinderella Gray (Season 01 Part 2) [1080p][HEVC x265 10bit]";
    for (rows, expected) in [
        (&[(1, FIRST), (2, SECOND)][..], Some(SECOND)),
        (&[(1, SECOND), (2, FIRST)], Some(SECOND)),
        (&[(1, SECOND)], Some(SECOND)),
        (&[(1, FIRST)], None),
    ] {
        let mut metas = fixture_metas(&graph, rows);
        for meta in metas.iter_mut().filter(|m| m.series.anilist_id == SECOND) {
            meta.series.cumulative_prior_episodes = 13;
            meta.series.cumulative_offset_source = "rule".to_string();
            meta.series.cumulative_offset_season = Some(1);
        }
        let taken = identified_series_match(&item(title), &metas)
            .found()
            .map(|m| m.series.anilist_id);
        assert_eq!(taken, expected, "{rows:?}");
    }
}

/// Groups number a season's second cour on under the season's own tag, and
/// name the show as they did in the first. AniList has the cour as an entry
/// of its own, `Part 2`.
#[test]
fn a_second_cours_weekly_under_the_shows_name_is_the_cours() {
    let graph = franchise_graph("chitose");
    let metas = |rows: &[(i64, i64)]| {
        let mut metas = fixture_metas(&graph, rows);
        for meta in metas.iter_mut().filter(|m| m.series.anilist_id == 198727) {
            meta.series.cumulative_prior_episodes = 13;
            meta.series.cumulative_offset_source = "walk".to_string();
            meta.series.cumulative_offset_season = Some(1);
        }
        metas
    };
    let titles = [
        "Chitose Is in the Ramune Bottle S01E16 1080p CR WEB-DL AAC2.0 H.264-VARYG (Chitose-kun wa Ramune Bin no Naka, Multi-Subs)",
        "[DKB] Chitose-kun wa Ramune Bin no Naka - S01E16 [1080p][HEVC x265 10bit][Multi-Subs][weekly]",
        "[Judas] Chitose-kun wa Ramune Bin no Naka (Chitose Is in the Ramune Bottle) - S01E16 [1080p][HEVC x265 10bit][Multi-Subs] (Weekly)",
        "[Unfucked] Chitose Is in the Ramune Bottle - S01E16 (1080p CR WEB-DL AVC AAC 2.0) [Multi-Subs] | Chitose-kun wa Ramune Bin no Naka Part 2",
        "[SubsPlease] Chitose-kun wa Ramune Bin no Naka - 16 (1080p) [419838FC].mkv",
        "[Erai-raws] Chitose-kun wa Ramune Bin no Naka Part 2 - 03 [1080p CR WEB-DL AVC AAC][MultiSub][53F7EE37]",
    ];
    let mut wrong = Vec::new();
    for rows in [
        &[(1, 180082), (2, 198727)][..],
        &[(1, 198727), (2, 180082)],
        &[(1, 198727)],
    ] {
        let metas = metas(rows);
        for title in titles {
            let best = best_series_match(&item(title), &metas).map(|m| {
                (
                    m.series.anilist_id,
                    resolved(&m),
                    m.alias_score,
                    m.resolution_mode,
                )
            });
            let got = identified_series_match(&item(title), &metas)
                .found()
                .filter(|m| m.alias_score >= 1.0)
                .map(|m| (m.series.anilist_id, resolved(&m)));
            if got != Some((198727, vec![3])) {
                wrong.push(format!("{rows:?} {title}: {got:?} best {best:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// ── A recap numbered after the finale ──────────────────────────────────────

/// `13.5` with its dot written as a space is no release of the finale
/// (https://nyaa.si/view/2170618).
#[test]
fn a_recap_whose_title_lost_its_dot_is_not_the_finale() {
    let mut row = series(1, "Chitose-kun wa Ramune Bin no Naka", 13, 0);
    row.title_english = "Chitose Is in the Ramune Bottle".to_string();
    let metas = [SeriesMeta::from_series(&row)];
    for title in [
        "Chitose Is in the Ramune Bottle S01E13 5 Recap 1080p CR WEB-DL AAC2.0 H.264-VARYG (Chitose-kun wa Ramune Bin no Naka, Multi-Subs)",
        "Chitose.Is.in.the.Ramune.Bottle.S01E13.5.Recap.1080p.CR.WEB-DL.AAC2.0.H.264-VARYG.mkv",
        "[ASW] Chitose-kun wa Ramune Bin no Naka - 13.5 [1080p HEVC x265 10Bit][AAC]",
    ] {
        assert_eq!(episodes_taken(title, &metas), Vec::<i32>::new(), "{title}");
    }
    let finale = "[SubsPlease] Chitose-kun wa Ramune Bin no Naka - 13 (1080p) [8BA43FA4].mkv";
    assert_eq!(episodes_taken(finale, &metas), vec![13]);
}

#[test]
fn a_first_season_tag_does_not_choose_between_a_series_and_its_remake() {
    let g = small_graph(
        &[
            (120, "Fruits Basket", "Fruits Basket", "TV", 26, 2001),
            (
                105334,
                "Fruits Basket: 1st Season",
                "Fruits Basket (2019)",
                "TV",
                25,
                2019,
            ),
            (136, "Hunter x Hunter", "Hunter x Hunter", "TV", 62, 1999),
            (
                11061,
                "Hunter x Hunter (2011)",
                "Hunter x Hunter (2011)",
                "TV",
                148,
                2011,
            ),
            (
                45,
                "Rurouni Kenshin: Meiji Kenkaku Romantan",
                "Rurouni Kenshin",
                "TV",
                94,
                1996,
            ),
            (
                142877,
                "Rurouni Kenshin: Meiji Kenkaku Romantan (2023)",
                "Rurouni Kenshin (2023)",
                "TV",
                24,
                2023,
            ),
        ],
        &[
            (120, 105334, "ALTERNATIVE"),
            (105334, 120, "ALTERNATIVE"),
            (136, 11061, "ALTERNATIVE"),
            (11061, 136, "ALTERNATIVE"),
            (45, 142877, "ALTERNATIVE"),
            (142877, 45, "ALTERNATIVE"),
        ],
    );
    let new = fixture_metas(&g, &[(2, 105334), (4, 11061), (6, 142877)]);
    let all = fixture_metas(
        &g,
        &[
            (1, 120),
            (2, 105334),
            (3, 136),
            (4, 11061),
            (5, 45),
            (6, 142877),
        ],
    );
    let takes = |t: &str, m: &[SeriesMeta]| {
        identified_series_match(&item(t), m)
            .found()
            .map(|m| m.series.id)
    };
    for t in [
        "Fruits.Basket.S01.v2.1080p.Blu-Ray.10-Bit.Dual-Audio.TrueHD.x265-iAHD",
        "Hunter.X.Hunter.S01.1080p.Blu-Ray.10-Bit.Dual-Audio.DTS-HD.x265-iAHD",
        "Rurouni Kenshin S01 1080p CR WEB-DL AAC2.0 H 264-VARYG",
        "Rurouni Kenshin S01 1080p CR WEB-DL AAC2.0 H 264-VARYG (Rurouni Kenshin: Meiji Kenkaku Romantan, Dual-Audio, Multi-Subs)",
        "[Group] Fruits Basket S01 [BD 1080p][Dual Audio]",
        "[Group] Hunter x Hunter S01 [BD 1080p][Dual Audio]",
        "[Group] Rurouni Kenshin S01 [WEB 1080p]",
    ] {
        assert_eq!(takes(t, &all), None, "both tracked: {t}");
        assert!(takes(t, &new).is_some(), "the remake alone: {t}");
    }
}

/// Extras a pack lists beside its season say nothing against the series, nor
/// for the entry they are named after, tracked or not.
#[test]
fn a_season_pack_that_lists_extras_is_the_series() {
    let g = small_graph(
        &[
            (8676, "Amagami SS", "Amagami SS", "TV", 25, 2010),
            (9117, "Amagami SS OVA", "", "OVA", 6, 2011),
            (
                166617,
                "Fate/strange Fake",
                "Fate/strange Fake",
                "TV",
                13,
                2026,
            ),
            (
                154966,
                "Fate/strange Fake: Whispers of Dawn",
                "Fate/strange Fake -Whispers of Dawn-",
                "SPECIAL",
                1,
                2023,
            ),
            (1852, "Hidamari Sketch", "Hidamari Sketch", "TV", 12, 2007),
            (
                11237,
                "Hidamari Sketch × SP",
                "Hidamari Sketch x SP",
                "SPECIAL",
                2,
                2011,
            ),
            (1, "Show Title", "", "TV", 12, 2015),
            (2, "Show Title OVA", "", "OVA", 2, 2015),
            (3, "Show Title Movie", "", "MOVIE", 1, 2016),
        ],
        &[
            (8676, 9117, "SIDE_STORY"),
            (9117, 8676, "PARENT"),
            (166617, 154966, "PREQUEL"),
            (154966, 166617, "SEQUEL"),
            (1852, 11237, "SIDE_STORY"),
            (11237, 1852, "PARENT"),
            (1, 2, "SIDE_STORY"),
            (2, 1, "PARENT"),
            (1, 3, "SIDE_STORY"),
            (3, 1, "PARENT"),
        ],
    );
    let mut wrong = Vec::new();
    for (title, series, extra) in [
        (
            "[FLAV1N] Amagami SS - S01-S02+OVA (BD 1080p AV1 Opus) [Dual-Subs]",
            8676,
            9117,
        ),
        (
            "[Ironclad] Fate strange Fake - S01+Movie [BD.1080p.AV1] | Fate/Strange Fake (Dual-Audio, Multi-Subs)",
            166617,
            154966,
        ),
        ("[Group] Hidamari Sketch S01+SP [BD 1080p]", 1852, 11237),
        ("[Group] Hidamari Sketch - S01+SP [BD 1080p]", 1852, 11237),
        ("[Group] Hidamari Sketch + SP S01 [BD 1080p]", 1852, 11237),
        ("[Group] Show Title - S01+OVA [BD 1080p]", 1, 2),
        ("[Group] Show Title - S01 + OVA [BD 1080p]", 1, 2),
        ("[Group] Show Title - S01-S02+OVA [BD 1080p]", 1, 2),
        ("[Group] Show Title - S01-S02 + OVA [BD 1080p]", 1, 2),
        ("[Group] Show Title S01+OVA [BD 1080p]", 1, 2),
        ("[Group] Show Title + OVA S01 [BD 1080p]", 1, 2),
        ("[Group] Show Title Season 1+OVA [BD 1080p]", 1, 2),
        ("[Group] Show Title S01 + Extras [BD 1080p]", 1, 2),
        ("[Group] Show Title - TV+OVA [BD 1080p]", 1, 2),
        ("[Group] Show Title - S01+Movie [BD 1080p]", 1, 3),
        ("[Group] Show Title - S01 [BD 1080p]", 1, 2),
    ] {
        for tracked in [&[(10, series)][..], &[(10, series), (20, extra)]] {
            let metas = fixture_metas(&g, tracked);
            let taken_by = identified_series_match(&item(title), &metas)
                .found()
                .filter(|m| m.alias_score >= 1.0)
                .map(|m| m.series.id);
            if taken_by != Some(10) {
                wrong.push(format!("{taken_by:?} of {} | {title}", tracked.len()));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A range that runs past the last episode of the season it names counts on
/// from the season before, or is nothing the series can place.
#[test]
fn a_range_past_the_seasons_end_is_not_the_seasons_own_numbers() {
    let sequel = |offset: i32| {
        vec![SeriesMeta::from_series(&series(
            1,
            "Oshi no Ko 2nd Season",
            13,
            offset,
        ))]
    };
    let whole = "[New-raws] Oshi No Ko S2 - 12~24 [1080p] [AMZN].mkv";
    let hinted = "[Group] Oshi no Ko 2nd Season (12-24) (BD 1080p)";
    for title in [whole, hinted] {
        let found = best_series_match(&item(title), &sequel(11)).expect(title);
        assert_eq!(resolved(&found), (1..=13).collect::<Vec<i32>>(), "{title}");
        assert_eq!(found.resolution_mode, "absolute_mapped", "{title}");
        for offset in [0, 12] {
            let found = best_series_match(&item(title), &sequel(offset)).expect(title);
            assert!(resolved(&found).is_empty(), "{title} after {offset}");
            assert_eq!(found.resolution_mode, PAST_THE_END, "{title}");
        }
    }
    // The season's own numbers, and a tag, stay as written.
    for (title, episodes) in [
        ("[Group] Oshi no Ko S2 - 11~13 [1080p]", 11..=13),
        ("[Group] Oshi no Ko - S02E12-S02E24 [1080p]", 12..=24),
    ] {
        let found = best_series_match(&item(title), &sequel(11)).expect(title);
        assert_eq!(resolved(&found), episodes.collect::<Vec<i32>>(), "{title}");
        assert_eq!(found.resolution_mode, "explicit_season", "{title}");
    }
}

/// A range as long as the season, from a number neither the season nor its
/// offset gives, was filed one episode off (`2..=14` after twelve).
#[test]
fn a_whole_season_counted_from_another_number_is_no_episode_of_it() {
    let sequel = |offset: i32| {
        vec![SeriesMeta::from_series(&series(
            1,
            "Oshi no Ko 2nd Season",
            13,
            offset,
        ))]
    };
    let title = "[Group] Oshi no Ko 2nd Season (14-26) (BD 1080p)";
    let found = best_series_match(&item(title), &sequel(13)).expect(title);
    assert_ne!(found.resolution_mode, PAST_THE_END, "it fits the offset");
    for offset in [0, 12] {
        let found = best_series_match(&item(title), &sequel(offset)).expect(title);
        assert!(resolved(&found).is_empty(), "after {offset}");
        assert_eq!(found.resolution_mode, PAST_THE_END, "after {offset}");
    }
}

/// The offset is not stored yet, and the season before it is in the
/// library with its twelve episodes.
#[test]
fn a_range_after_the_tracked_first_season_maps_without_a_stored_offset() {
    let metas = [
        SeriesMeta::from_series(&series(1, "Show", 12, 0)),
        SeriesMeta::from_series(&series(2, "Show 2nd Season", 12, 0))
            .with_franchise_names(&["Show".to_string()]),
    ];
    for (title, episodes) in [
        (
            "[Group] Show (13-24) (BD 1080p)",
            (1..=12).collect::<Vec<i32>>(),
        ),
        ("[Group] Show (14-25) (BD 1080p)", Vec::new()),
    ] {
        let parsed = parse_release(&item(title));
        let numbers = parsed.title.for_series(&metas[1].anchors).episodes;
        let family = related_family(&metas[1], &metas);
        let (found, mode) =
            resolve_episode_numbers(&parsed, &numbers, &metas[1], &family, false, &|| true);
        let mut found: Vec<i32> = found.into_iter().collect();
        found.sort_unstable();
        assert_eq!(found, episodes, "{title}: {mode}");
    }
}

/// The specials after The Final Season Part 2 are TVDB's `S04E29` on, and
/// the part ends at `S04E28`. Neither special holds a range of them, so
/// `identify` has nobody else to name.
#[test]
fn a_range_past_a_later_parts_end_is_none_of_its_episodes() {
    const PART_2: (i64, i64) = (1, 131681);
    let graph = franchise_graph("shingeki-no-kyojin");
    let part_2 = |rows: &[(i64, i64)]| {
        let mut metas = fixture_metas(&graph, rows);
        let row = &mut metas[0].series;
        row.cumulative_prior_episodes = 75;
        row.cumulative_offset_source = "rule".to_string();
        row.cumulative_offset_season = Some(4);
        row.cumulative_offset_season_prior = Some(16);
        metas
    };
    // Alone, and beside the part before it and the two specials.
    for rows in [
        &[PART_2][..],
        &[PART_2, (2, 110277), (3, 146984), (4, 162314)],
    ] {
        let metas = part_2(rows);
        for title in [
            // https://nyaa.si/view/2070855
            "Attack on Titan S04E29-35 1080p WEB H.264 AAC -Tsundere-Raws (DSNP) (Shingeki no Kyojin: The Final Season - Kanketsu-hen, Attack on Titan: Final Season - The Final Chapters)",
            "[Judas] Shingeki no Kyojin (Attack on Titan) - S04E29-31v2 [1080p][HEVC x265 10bit][Multi-Subs] (Weekly)",
            "[Group] Attack on Titan S04E27-S04E35 [1080p]",
            "[Group] Attack on Titan S4 - 29~35 [1080p] [Batch]",
            "[Group] Attack on Titan Season 4 (29-35) [1080p] [Batch]",
        ] {
            let found = identified_series_match(&item(title), &metas).found();
            assert!(
                found.as_ref().is_none_or(|m| {
                    m.resolution_mode == PAST_THE_END || m.resolution_mode == CLAIMED_BY_ANOTHER
                }),
                "{title}: {:?}",
                found.map(|m| (m.series.id, m.resolution_mode, resolved(&m)))
            );
        }
        // Its own, by the same tag.
        for (tag, episodes) in [("S04E17-28", 1..=12), ("S04E20-S04E25", 4..=9)] {
            let title = format!("[Group] Attack on Titan {tag} [1080p]");
            let found = identified_series_match(&item(&title), &metas)
                .found()
                .expect(&title);
            assert_eq!(found.series.id, 1, "{title}");
            assert_eq!(resolved(&found), episodes.collect::<Vec<i32>>(), "{title}");
        }
    }
}

// ── Specials numbered across a spaced dash ─────────────────────────────────

/// `OVA 01 - 02` holds two OVAs, not the season's first two episodes: a TV
/// series takes no release that reads as a special.
#[test]
fn an_ova_range_across_a_spaced_dash_is_not_the_seasons() {
    for (show, title) in [
        (
            "Kami-sama Hajimemashita",
            "[Anime-Koi] Kami-sama Hajimemashita OVA 01 - 02 [h264-480p][0F53BE83].mkv",
        ),
        (
            "Fullmetal Alchemist Brotherhood",
            "[DarkLegends] Fullmetal Alchemist Brotherhood OVA 01 - 04 [720p]",
        ),
    ] {
        let metas = [SeriesMeta::from_series(&series(1, show, 13, 0))];
        assert!(
            identified_series_match(&item(title), &metas)
                .found()
                .is_none_or(
                    |m| resolved(&m).is_empty() && m.parsed.title.is_special_for(&metas[0].anchors)
                ),
            "{title}"
        );
    }
}

// ── A part written beside the season ───────────────────────────────────────

/// `P2` beside the season is the part, whatever stands between them. TVDB
/// files the number under the first part, which it is not.
/// https://nyaa.si/view/1146765, Part 2's fifth episode.
#[test]
fn a_part_marker_beside_the_season_is_not_the_first_part() {
    let graph = franchise_graph("shingeki-no-kyojin");
    let title = "[OtakuSubs] Shingeki no Kyojin S3 - P2 E05";
    let taken = |rows: &[(i64, i64)]| {
        identified_series_match(&item(title), &fixture_metas(&graph, rows))
            .found()
            .map(|m| (m.series.anilist_id, resolved(&m)))
    };
    let part_two = Some((104578, vec![5]));
    assert_eq!(taken(&[(1, 104578)]), part_two);
    for rows in [[(1, 99147), (2, 104578)], [(1, 104578), (2, 99147)]] {
        let got = taken(&rows);
        assert!(got.is_none() || got == part_two, "{rows:?}: {got:?}");
    }
}

/// Rows whose names match a release alike: the one the release is about
/// takes it, or none does, and never the one that was added first.
#[test]
fn a_release_rows_match_alike_is_not_the_oldest_rows() {
    let ranma = small_graph(
        &[
            (210, "Ranma 1/2", "Ranma ½", "TV", 18, 1989),
            (
                178533,
                "Ranma 1/2 (2024)",
                "Ranma1/2 (2024)",
                "TV",
                12,
                2024,
            ),
        ],
        &[(210, 178533, "ALTERNATIVE"), (178533, 210, "ALTERNATIVE")],
    );
    let k_on = small_graph(
        &[
            (5680, "K-ON!", "K-ON!", "TV", 13, 2009),
            (9617, "K-ON! Movie", "K-ON!: The Movie", "MOVIE", 1, 2011),
        ],
        &[(5680, 9617, "SEQUEL"), (9617, 5680, "PREQUEL")],
    );
    let zombie = small_graph(
        &[
            (
                8841,
                "Kore wa Zombie desu ka?",
                "Is this a Zombie?",
                "TV",
                12,
                2011,
            ),
            (
                10209,
                "Kore wa Zombie desu ka? OVA",
                "Is this a Zombie? OVA",
                "OVA",
                2,
                2011,
            ),
        ],
        &[(8841, 10209, "SEQUEL"), (10209, 8841, "PREQUEL")],
    );
    let working = small_graph(
        &[
            (6956, "WORKING!!", "Wagnaria!!", "TV", 13, 2010),
            (10521, "WORKING'!!", "Wagnaria!!2", "TV", 13, 2011),
            (20819, "WORKING!!!", "Wagnaria!!3", "TV", 13, 2015),
        ],
        &[(10521, 6956, "PREQUEL"), (20819, 10521, "PREQUEL")],
    );
    let lwa = little_witch_academia();
    let mut wrong = Vec::new();
    for (graph, title, want) in [
        // One franchise entry says the title is its own.
        (
            &lwa,
            "[Okay-Subs] Little Witch Academia S1 (BD 1080p)",
            Some(21858),
        ),
        // The others say it is this one, which can't tell.
        (
            &working,
            "[BlurayDesuYo] Working!!! - Vol. 1 (BD 1920x1080 10bit FLAC)",
            Some(20819),
        ),
        // Nothing recognizes the name: the year, or a series before its film
        // and its OVA.
        (
            &ranma,
            "Ranma1-2.2024.S01.1080p.NF.WEB-DL.AAC2.0.H.264-VARYG",
            Some(178533),
        ),
        (&k_on, "[MTBB] K-ON! S1 (BD 1080p)", Some(5680)),
        (
            &zombie,
            "[Judas] Kore wa Zombie Desuka (Is this a Zombie) (Complete Series) [BD 1080p][HEVC x265 10bit][Dual-Audio][Eng-Subs] (Batch)",
            Some(8841),
        ),
        // Nothing says which.
        (
            &ranma,
            "Ranma1-2.S01.1080p.NF.WEB-DL.AAC2.0.H.264.MULTi-VARYG",
            None,
        ),
    ] {
        let ids: Vec<i64> = graph.nodes.iter().map(|n| n.id).collect();
        let newest_first: Vec<i64> = ids.iter().rev().copied().collect();
        for added in [ids, newest_first] {
            let rows: Vec<(i64, i64)> = (1..).zip(added.iter().copied()).collect();
            let mut metas = fixture_metas(graph, &rows);
            for meta in &mut metas {
                meta.series.season_year = graph_node(graph, meta.series.anilist_id).season_year;
            }
            let taken = identified_series_match(&item(title), &metas)
                .found()
                .map(|m| m.series.anilist_id);
            if taken != want {
                wrong.push(format!("{title} {added:?}: {taken:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Rows a release fits alike, where the one that says less about it is no
/// better a match for that.
#[test]
fn a_release_rows_match_alike_is_not_the_row_that_cannot_tell() {
    let ika = small_graph(
        &[
            (8557, "Shinryaku! Ika Musume", "Squid Girl", "TV", 12, 2010),
            (
                9888,
                "Shinryaku! Ika Musume Specials",
                "Squid Girl Specials",
                "SPECIAL",
                2,
                2011,
            ),
            (
                10378,
                "Shinryaku!? Ika Musume",
                "Squid Girl 2",
                "TV",
                12,
                2011,
            ),
        ],
        &[
            (8557, 9888, "SIDE_STORY"),
            (9888, 8557, "PARENT"),
            (8557, 10378, "SEQUEL"),
            (10378, 8557, "PREQUEL"),
        ],
    );
    let kokkuri = small_graph(
        &[
            (
                20656,
                "Gugure! Kokkuri-san",
                "Gugure! Kokkuri-san",
                "TV",
                12,
                2014,
            ),
            (
                20904,
                "Gugure! Kokkuri-san Specials",
                "Gugure! Kokkuri-san Specials",
                "SPECIAL",
                11,
                2015,
            ),
        ],
        &[(20656, 20904, "SIDE_STORY"), (20904, 20656, "PARENT")],
    );
    let titan = franchise_graph("shingeki-no-kyojin");
    let rezero = small_graph(
        &[
            (
                21355,
                "Re:Zero kara Hajimeru Isekai Seikatsu",
                "Re:ZERO -Starting Life in Another World-",
                "TV",
                25,
                2016,
            ),
            (
                21891,
                "Re:Petit kara Hajimeru Isekai Seikatsu",
                "",
                "ONA",
                14,
                2016,
            ),
            (
                108632,
                "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season",
                "Re:ZERO -Starting Life in Another World- Season 2",
                "TV",
                13,
                2020,
            ),
        ],
        &[
            (21355, 21891, "SIDE_STORY"),
            (21891, 21355, "PARENT"),
            (21355, 108632, "SEQUEL"),
            (108632, 21355, "PREQUEL"),
        ],
    );
    let mut wrong = Vec::new();
    for (graph, ids, title, want) in [
        // An entry the second season's franchise prefers for want of a
        // season in the title is no such name.
        (
            &rezero,
            [21355, 108632],
            "[BlurayDesuYo] ReZero kara Hajimeru Isekai Seikatsu - Vol. 1 (BD 1280x720 10bit AAC)",
            Some(21355),
        ),
        // The first season's, which the library doesn't have: the specials'
        // franchise says so, and the second season's can't tell.
        (
            &ika,
            [9888, 10378],
            "Shinryaku! Ika Musume (Complete Batch) [10bit BD 720p]",
            None,
        ),
        // The series with its specials, not the entry called `Specials`.
        (
            &kokkuri,
            [20656, 20904],
            "[CyC] Gugure! Kokkuri-san + Specials (BD 1080p Hi10 x264 FLAC)",
            Some(20656),
        ),
        // Both parts, so the first's.
        (
            &titan,
            [99147, 104578],
            "[Group] Shingeki no Kyojin S3 Part 1+2 (01-22) [BD 1080p] [Batch]",
            Some(99147),
        ),
    ] {
        for added in [ids, [ids[1], ids[0]]] {
            let metas = fixture_metas(graph, &[(1, added[0]), (2, added[1])]);
            let taken = identified_series_match(&item(title), &metas)
                .found()
                .map(|m| m.series.anilist_id);
            if taken != want {
                wrong.push(format!("{title} {added:?}: {taken:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A release with one film's place in the set is that film's, whichever is
/// the first or was added first, and nobody's without it.
#[test]
fn a_numbered_film_is_not_the_first_of_two_in_the_library() {
    const FIRST: i64 = 99938;
    const SECOND: i64 = 107208;
    const THIRD: i64 = 3;
    let part = |id, romaji, english, year| (id, romaji, english, "MOVIE", 1, year);
    let graph = small_graph(
        &[
            part(
                FIRST,
                "Girls und Panzer: Saishuushou 1",
                "Girls und Panzer das Finale - Part 1",
                2017,
            ),
            part(
                SECOND,
                "Girls und Panzer: Saishuushou 2",
                "Girls und Panzer das Finale - Part 2",
                2019,
            ),
            part(
                THIRD,
                "Girls und Panzer: Saishuushou 3",
                "Girls und Panzer das Finale - Part 3",
                2021,
            ),
        ],
        &[
            (FIRST, SECOND, "SEQUEL"),
            (SECOND, FIRST, "PREQUEL"),
            (SECOND, THIRD, "SEQUEL"),
            (THIRD, SECOND, "PREQUEL"),
        ],
    );
    let first = "[SubsPlease] Girls und Panzer das Finale - 01 (1080p) [7B9F3A3C].mkv";
    let second = "[ak-Submarines] Girls und Panzer - das Finale 2 [BD 1080p][F0D1DC71].mkv";
    for (ids, title, want) in [
        ([FIRST, SECOND], first, Some(FIRST)),
        ([FIRST, SECOND], second, Some(SECOND)),
        ([SECOND, THIRD], first, None),
        ([SECOND, THIRD], second, Some(SECOND)),
    ] {
        for added in [ids, [ids[1], ids[0]]] {
            let metas = fixture_metas(&graph, &[(1, added[0]), (2, added[1])]);
            let taken = identified_series_match(&item(title), &metas)
                .found()
                .map(|m| m.series.anilist_id);
            assert_eq!(taken, want, "{title} {added:?}");
        }
    }
}
