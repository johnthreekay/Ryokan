use super::*;
use crate::services::anilist::AnimeDetail;

fn detail_with_titles(english: &str, romaji: &str) -> AnimeDetail {
    AnimeDetail {
        is_adult: false,
        id: 1,
        id_mal: None,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "MOVIE".to_string(),
        status: String::new(),
        status_display: String::new(),
        episodes: Some(1),
        duration: None,
        season: String::new(),
        season_year: None,
        end_year: None,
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

fn related(
    id: i64,
    english: &str,
    romaji: &str,
    relation_type: &str,
    episodes: Option<i32>,
) -> RelatedEntry {
    RelatedEntry {
        id,
        id_mal: None,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes,
        relation_type: relation_type.to_string(),
        season_year: None,
        media_type: "ANIME".to_string(),
    }
}

#[test]
fn detect_siblings_finds_named_seasons_in_jojo_pack() {
    // A JoJo pack with S1, Stardust Crusaders and Diamond is Unbreakable:
    // two siblings with their own files, S1's left unclaimed.
    let mut parent = detail_with_titles("JoJo's Bizarre Adventure", "JoJo no Kimyou na Bouken");
    parent.id = 14719; // AL id
    parent.episodes = Some(26);
    parent.relations = vec![
        related(
            20800,
            "JoJo's Bizarre Adventure: Stardust Crusaders",
            "JoJo no Kimyou na Bouken: Stardust Crusaders",
            "SEQUEL",
            Some(24),
        ),
        related(
            31292,
            "JoJo's Bizarre Adventure: Diamond is Unbreakable",
            "JoJo no Kimyou na Bouken: Diamond wa Kudakenai",
            "SEQUEL",
            Some(39),
        ),
    ];

    let files: Vec<String> = vec![
        // S1 files (unclaimed)
        "[Group] JoJo no Kimyou na Bouken - 01.mkv".to_string(),
        "[Group] JoJo no Kimyou na Bouken - 02.mkv".to_string(),
        // Stardust Crusaders (3 of its 24 episodes)
        "[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - 01.mkv".to_string(),
        "[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - 02.mkv".to_string(),
        "[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - 03.mkv".to_string(),
        // Diamond is Unbreakable
        "[Group] JoJo no Kimyou na Bouken - Diamond is Unbreakable - 01.mkv".to_string(),
        "[Group] JoJo no Kimyou na Bouken - Diamond is Unbreakable - 02.mkv".to_string(),
    ];

    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 2, "expected Stardust + Diamond matches");

    let stardust = siblings
        .iter()
        .find(|s| s.anilist_id == 20800)
        .expect("stardust sibling present");
    assert_eq!(stardust.file_indices, vec![2, 3, 4]);
    assert!(
        stardust
            .matched_subtitle
            .to_lowercase()
            .contains("stardust"),
        "matched_subtitle should reference Stardust, got {:?}",
        stardust.matched_subtitle
    );

    let diamond = siblings
        .iter()
        .find(|s| s.anilist_id == 31292)
        .expect("diamond sibling present");
    assert_eq!(diamond.file_indices, vec![5, 6]);
}

#[test]
fn detect_siblings_returns_empty_for_jikan_sourced_detail() {
    // A MAL-fallback detail (id < 0) gets no detection: MAL splits sagas
    // AniList merges, which would duplicate library rows.
    let mut parent = detail_with_titles("JoJo's Bizarre Adventure", "JoJo no Kimyou na Bouken");
    parent.id = -1; // Jikan sentinel
    parent.relations = vec![related(
        -20800,
        "JoJo's Bizarre Adventure: Stardust Crusaders",
        "",
        "SEQUEL",
        Some(24),
    )];
    let files: Vec<String> =
        vec!["[Group] JoJo no Kimyou na Bouken - Stardust Crusaders - 01.mkv".to_string()];
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
}

#[test]
fn detect_siblings_resolves_overlap_by_longest_subtitle() {
    // A file matching two nested subtitles goes to the longer one only.
    let mut parent = detail_with_titles("Franchise", "Franchise");
    parent.id = 100;
    parent.relations = vec![
        related(201, "Franchise: Alpha", "", "SEQUEL", Some(12)),
        related(202, "Franchise: Alpha Prime", "", "SEQUEL", Some(12)),
    ];
    let files: Vec<String> = vec![
        "[Group] Franchise - Alpha Prime - 01.mkv".to_string(),
        "[Group] Franchise - Alpha Prime - 02.mkv".to_string(),
    ];
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 202);
    assert_eq!(siblings[0].file_indices, vec![0, 1]);
}

/// "Attack on Titan: Lost Girls" is `S00E20`, `E22` and `E23` on TVDB: the
/// number a pack gives its file is no episode of the three.
#[test]
fn a_number_among_the_shows_specials_is_no_episode_of_the_entry_named() {
    let mut parent = detail_with_titles("Attack on Titan", "Shingeki no Kyojin");
    parent.id = 16498;
    parent.format = "TV".to_string();
    parent.episodes = Some(25);
    parent.relations = vec![RelatedEntry {
        format: "OVA".to_string(),
        ..related(
            99634,
            "Attack on Titan: Lost Girls",
            "Shingeki no Kyojin: LOST GIRLS",
            "SIDE_STORY",
            Some(3),
        )
    }];
    let files = [
        "[Trix] Shingeki no Kyojin - AV1/OVAs/[Trix] Shingeki no Kyojin S00E20 - Lost Girls (Part 1) (BD 1080p AV1) [BD2FC806].mkv",
        "[Trix] Shingeki no Kyojin - AV1/Season 1/[Trix] Shingeki no Kyojin S01E08 (08) (BD 1080p AV1) [C84F27F1].mkv",
    ]
    .map(String::from);

    let siblings = detect_sibling_entries_in_pack(&files, &parent);

    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 99634);
    assert_eq!(siblings[0].file_indices, Vec::<usize>::new());
    assert_eq!(siblings[0].specials, [0]);
}

/// A season 0 number is the entry's own only when the files are its whole
/// run. A TV entry has specials of its own, which the import files.
#[test]
fn a_season_zero_number_is_the_entrys_own_for_its_whole_run_alone() {
    let mut parent = detail_with_titles("Show Title", "Show Title");
    parent.id = 100;
    parent.format = "TV".to_string();
    parent.episodes = Some(12);
    let special = |n: i32| format!("[Group] Show Title - S00E{n:02} - Lost Harbor.mkv");
    let own = |n: i32| format!("[Group] Show Title - Lost Harbor - {n:02}.mkv");
    for (format, episodes, files, expected, offset) in [
        ("OVA", Some(2), vec![special(1), special(2)], (2, 0), 0),
        ("MOVIE", Some(1), vec![special(1)], (1, 0), 0),
        ("MOVIE", Some(1), vec![special(19)], (1, 0), 18),
        ("OVA", Some(2), vec![special(13), special(14)], (2, 0), 12),
        // A gap, or a run that is not the whole entry.
        ("OVA", Some(2), vec![special(15), special(17)], (0, 2), 0),
        ("MOVIE", Some(1), vec![special(8), special(9)], (0, 2), 0),
        // One within the count can be any of the entry's episodes.
        ("OVA", Some(3), vec![special(2), special(3)], (0, 2), 0),
        ("OVA", None, vec![special(1)], (0, 1), 0),
        ("OVA", Some(2), vec![own(1), own(2), special(7)], (2, 1), 0),
        ("TV", Some(12), vec![own(1), special(5)], (2, 0), 0),
    ] {
        parent.relations = vec![RelatedEntry {
            format: format.to_string(),
            ..related(201, "Show Title: Lost Harbor", "", "SIDE_STORY", episodes)
        }];
        let siblings = detect_sibling_entries_in_pack(&files, &parent);
        assert_eq!(siblings.len(), 1, "{format} {files:?}");
        let found = (siblings[0].file_indices.len(), siblings[0].specials.len());
        assert_eq!(found, expected, "{format} {episodes:?} {files:?}");
        assert_eq!(siblings[0].episode_offset, offset, "{format} {files:?}");
    }
}

/// Twelve more specials than the season has episodes are not the sequel's
/// twelve episodes.
#[test]
fn specials_numbered_past_the_season_are_no_run_of_the_sequel() {
    let mut parent = detail_with_titles("Show Title", "Show Title");
    parent.id = 100;
    parent.format = "TV".to_string();
    parent.episodes = Some(12);
    parent.relations = vec![related(201, "Show Title II", "", "SEQUEL", Some(12))];
    let pack = |season: i32| -> Vec<String> {
        let first = (1..=12).map(|n| format!("[Group] Show Title - S01E{n:02}.mkv"));
        first
            .chain((13..=24).map(|n| format!("[Group] Show Title - S{season:02}E{n:02}.mkv")))
            .collect()
    };
    assert_eq!(detect_sibling_entries_in_pack(&pack(1), &parent).len(), 1);
    assert!(detect_sibling_entries_in_pack(&pack(0), &parent).is_empty());
}

#[test]
fn detect_siblings_skips_relations_without_own_subtitle() {
    // "Naruto Shippuden" has no trailing subtitle, so it can't narrow a
    // file list and is skipped.
    let mut parent = detail_with_titles("Naruto", "Naruto");
    parent.id = 20;
    parent.relations = vec![related(1735, "Naruto Shippuden", "", "SEQUEL", Some(500))];
    let files: Vec<String> = vec!["[Group] Naruto Shippuden - 01.mkv".to_string()];
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
}

#[test]
fn detect_siblings_rejects_episode_count_overshoot() {
    // A 12-episode sibling matching 50 files is past its cap (20) and
    // dropped.
    let mut parent = detail_with_titles("Franchise", "Franchise");
    parent.id = 100;
    parent.relations = vec![related(
        201,
        "Franchise: Alpha Beta",
        "",
        "SEQUEL",
        Some(12),
    )];
    let files: Vec<String> = (1..=50)
        .map(|i| format!("[Group] Franchise - Alpha Beta - {:02}.mkv", i))
        .collect();
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
}

#[test]
fn detect_siblings_filters_out_source_material_relations() {
    // Source-material relations are dropped even when a file name holds
    // their subtitle.
    let mut parent = detail_with_titles("JoJo's Bizarre Adventure", "");
    parent.id = 14719;
    parent.relations = vec![related(
        2,
        "JoJo's Bizarre Adventure: Stardust Crusaders",
        "",
        "SOURCE",
        Some(1),
    )];
    let files: Vec<String> = vec!["[Group] JoJo - Stardust Crusaders - 01.mkv".to_string()];
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
}

#[test]
fn detect_siblings_ignores_non_anime_media_types() {
    // A MANGA relation is never a candidate.
    let mut parent = detail_with_titles("Show", "");
    parent.id = 10;
    let mut manga_rel = related(5, "Show: Spinoff Arc", "", "SIDE_STORY", Some(10));
    manga_rel.media_type = "MANGA".to_string();
    parent.relations = vec![manga_rel];
    let files: Vec<String> = vec!["[Group] Show - Spinoff Arc - 01.mkv".to_string()];
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
}

#[test]
fn detect_siblings_passes_through_spin_off_and_summary_relations() {
    let mut parent = detail_with_titles("Show", "");
    parent.id = 10;
    parent.relations = vec![
        related(11, "Show: Recap Arc", "", "SUMMARY", Some(4)),
        related(12, "Show: Extra Chapter", "", "SPIN_OFF", Some(6)),
    ];
    let files: Vec<String> = vec![
        "[Group] Show - Recap Arc - 01.mkv".to_string(),
        "[Group] Show - Recap Arc - 02.mkv".to_string(),
        "[Group] Show - Extra Chapter - 01.mkv".to_string(),
    ];
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 2);
    let recap = siblings
        .iter()
        .find(|s| s.anilist_id == 11)
        .expect("recap sibling present");
    assert_eq!(recap.file_indices, vec![0, 1]);
    let extra = siblings
        .iter()
        .find(|s| s.anilist_id == 12)
        .expect("extra sibling present");
    assert_eq!(extra.file_indices, vec![2]);
}

#[test]
fn detect_siblings_ignores_non_media_files_in_match_set() {
    // Subtitles, NFOs and the like are never routed or counted toward
    // the cap.
    let mut parent = detail_with_titles("Show", "");
    parent.id = 10;
    parent.relations = vec![related(11, "Show: Alpha Beta", "", "SEQUEL", Some(12))];
    let files: Vec<String> = vec![
        "[Group] Show - Alpha Beta - 01.mkv".to_string(),
        "[Group] Show - Alpha Beta - 01.srt".to_string(),
        "[Group] Show - Alpha Beta - readme.nfo".to_string(),
    ];
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].file_indices, vec![0]);
}

// ── Layer 2: episode-range fallback ────────────────────────────

#[test]
fn detect_siblings_fallback_catches_bare_number_pack_single_word_arc() {
    // A 48-file pack with bare numbers before a quality bracket, and a
    // one-word sibling subtitle the subtitle path rejects: files 25-48
    // reach the sibling through the episode-range fallback, offset by the
    // parent's count. Synthetic names: only the bare-number shape
    // matters.
    let mut parent = detail_with_titles("Parent Show", "Parent Show Romaji");
    parent.id = 20474;
    parent.episodes = Some(24);
    parent.relations = vec![related(
        20799,
        "Parent Show - Coda",
        "Parent Show - Coda",
        "SEQUEL",
        Some(24),
    )];

    let mut files: Vec<String> = Vec::new();
    for n in 1..=48 {
        files.push(format!(
            "fixture-parent-show {:02} (bd-1080p) [hash].mkv",
            n
        ));
    }

    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1, "fallback should find one sibling");
    let s = &siblings[0];
    assert_eq!(s.anilist_id, 20799);
    // Sibling claims files 24..48 (indices 24..=47 → eps 25..=48).
    assert_eq!(s.file_indices.len(), 24);
    assert_eq!(*s.file_indices.first().unwrap(), 24);
    assert_eq!(*s.file_indices.last().unwrap(), 47);
    assert!(s.matched_subtitle.starts_with("episode-range fallback"));
    // Absolute numbering → offset = parent cap (24).
    assert_eq!(s.episode_offset, 24);
}

/// Mob Psycho 100 II, whose releases number it on from the first
/// season's twelve episodes, with the third season and an OVA.
fn mob_psycho_2() -> AnimeDetail {
    let mut parent = detail_with_titles("Mob Psycho 100 II", "Mob Psycho 100 II");
    parent.id = 101338;
    parent.episodes = Some(13);
    parent.relations = vec![
        related(
            21507,
            "Mob Psycho 100",
            "Mob Psycho 100",
            "PREQUEL",
            Some(12),
        ),
        related(
            140439,
            "Mob Psycho 100 III",
            "Mob Psycho 100 III",
            "SEQUEL",
            Some(12),
        ),
        related(
            108726,
            "Mob Psycho 100 II: The First Spirits and Such Company Trip",
            "Mob Psycho 100 II: Dai Ikkai Rei toka Soudansho Ian Ryokou",
            "SIDE_STORY",
            Some(1),
        ),
    ];
    parent
}

fn mob_psycho_files(numbers: impl Iterator<Item = i32>) -> Vec<String> {
    numbers
        .map(|n| format!("[Group] Mob Psycho 100 - {n:02} [1080p].mkv"))
        .collect()
}

/// A II + III pack numbered through: `13` to `25` are the second
/// season's, `26` to `37` the third's. Counted from 1, the third would
/// be filed under the second.
#[test]
fn a_pack_numbered_on_from_the_first_season_gives_the_next_its_own_files() {
    let files = mob_psycho_files(13..=37);
    let siblings =
        detect_siblings_numbered_from(&files, &mob_psycho_2(), 12, &PackFacts::default());
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 140439);
    assert_eq!(siblings[0].file_indices, (13..=24).collect::<Vec<_>>());
    assert_eq!(siblings[0].episode_offset, 25);
}

/// The second season alone, numbered on: all of it is the second's, and
/// none of its `14` to `25` goes to the third.
#[test]
fn a_pack_of_one_season_numbered_on_is_not_the_next_seasons() {
    let files = mob_psycho_files(13..=25);
    assert_eq!(
        detect_sibling_entries_in_pack(&files, &mob_psycho_2())[0].anilist_id,
        140439,
        "what a count from 1 makes of it"
    );
    assert!(
        detect_siblings_numbered_from(&files, &mob_psycho_2(), 12, &PackFacts::default())
            .is_empty()
    );
}

/// The third season's first episode is missing from the pack. The rest
/// keep their own numbers (counted from the lowest file present, each
/// would be one episode too low).
#[test]
fn a_sibling_without_its_first_file_keeps_its_numbers() {
    let files = mob_psycho_files((13..=25).chain(27..=37));
    let siblings =
        detect_siblings_numbered_from(&files, &mob_psycho_2(), 12, &PackFacts::default());
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].file_indices.len(), 11);
    assert_eq!(siblings[0].episode_offset, 25);
}

#[test]
fn detect_siblings_fallback_rejects_ambiguous_two_sequels() {
    // Two SEQUELs that fit the overflow equally, neither title-prefixed:
    // the fallback returns nothing rather than guess.
    let mut parent = detail_with_titles("Parent Show", "");
    parent.id = 1;
    parent.episodes = Some(12);
    parent.relations = vec![
        related(2, "Unrelated Sequel One", "", "SEQUEL", Some(12)),
        related(3, "Unrelated Sequel Two", "", "SEQUEL", Some(12)),
    ];
    let mut files: Vec<String> = Vec::new();
    for n in 1..=24 {
        files.push(format!("[Group] Parent Show - {:02}.mkv", n));
    }
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert!(siblings.is_empty(), "ambiguous sequels must bail");
}

/// The second cour, the season after it and its second cour all have twelve
/// episodes. Which comes first is what each lists as its sequel, not the
/// order of the relations.
#[test]
fn seasons_of_one_length_are_numbered_in_the_order_of_their_sequels() {
    let mut parent = detail_with_titles("Parent Show", "");
    parent.id = 1;
    parent.format = "TV".to_string();
    parent.episodes = Some(11);
    parent.relations = vec![
        related(4, "Parent Show Season 2 Part 2", "", "SEQUEL", Some(12)),
        related(3, "Parent Show Season 2", "", "SEQUEL", Some(12)),
        related(2, "Parent Show Cour 2", "", "SEQUEL", Some(12)),
        related(5, "Parent Show Shorts", "", "SEQUEL", Some(6)),
    ];
    let split = |numbers: std::ops::RangeInclusive<i32>, sequels: &[(i64, &[i64])]| {
        let files: Vec<String> = numbers
            .map(|n| format!("[Group] Parent Show - {n:02}.mkv"))
            .collect();
        let facts = PackFacts {
            sequels: sequels
                .iter()
                .map(|(id, next)| (*id, next.to_vec()))
                .collect(),
            ..PackFacts::default()
        };
        detect_siblings_numbered_from(&files, &parent, 0, &facts)
            .into_iter()
            .map(|s| (s.anilist_id, s.episode_offset, s.file_indices.len()))
            .collect::<Vec<_>>()
    };

    let known: &[(i64, &[i64])] = &[(1, &[2]), (2, &[3]), (3, &[4])];
    assert_eq!(split(1..=23, known), [(2, 11, 12)]);
    assert_eq!(
        split(1..=47, known),
        [(2, 11, 12), (3, 23, 12), (4, 35, 12)]
    );
    // Two sequels of one entry are still a guess, and so is the season after
    // an entry whose own sequels are not at hand.
    assert_eq!(split(1..=23, &[(1, &[2, 3])]), []);
    assert_eq!(split(1..=47, &[(1, &[2])]), [(2, 11, 12)]);
    // The first six of the third season fill the shorts, which no link leads
    // to.
    assert_eq!(split(1..=29, known), [(2, 11, 12)]);
    // A pack with nothing of the parent in it does not start from it.
    assert_eq!(split(12..=23, known), []);
}

#[test]
fn detect_siblings_fallback_title_prefix_beats_strict_sequel() {
    // Owarimonogatari's listed SEQUEL is Tsukimonogatari; its same-title
    // continuation is Second Season, which another season's relations say.
    // More of the files fit it than Tsuki, which gets none of them either way.
    let mut parent = detail_with_titles("Owarimonogatari", "Owarimonogatari");
    parent.id = 21320;
    parent.episodes = Some(13);
    parent.relations = vec![
        // The listed SEQUEL: 4 episodes can't fit a 7-file overflow.
        related(
            20787,
            "Tsukimonogatari",
            "Tsukimonogatari",
            "SEQUEL",
            Some(4),
        ),
        // Typed SIDE_STORY, admitted by title prefix.
        related(
            21860,
            "Owarimonogatari Second Season",
            "Owarimonogatari Second Season",
            "SIDE_STORY",
            Some(7),
        ),
    ];
    let mut files: Vec<String> = Vec::new();
    for n in 1..=20 {
        files.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari.mkv",
            n
        ));
    }

    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
    let facts = PackFacts {
        continuations: Some(HashSet::from([20787, 21860])),
        ..PackFacts::default()
    };
    let siblings = detect_siblings_numbered_from(&files, &parent, 0, &facts);
    assert_eq!(siblings.len(), 1);
    let s = &siblings[0];
    assert_eq!(
        s.anilist_id, 21860,
        "must pick Owari S2, not Tsukimonogatari"
    );
    assert_eq!(s.file_indices.len(), 7);
    assert_eq!(
        s.episode_offset, 13,
        "absolute numbering → offset = parent cap"
    );
}

#[test]
fn detect_siblings_fallback_skips_when_no_overflow() {
    // Nothing past the parent's count: no siblings.
    let mut parent = detail_with_titles("Parent Show", "");
    parent.id = 1;
    parent.episodes = Some(12);
    parent.relations = vec![related(
        2,
        "Parent Show Second Season",
        "",
        "SEQUEL",
        Some(12),
    )];
    let mut files: Vec<String> = Vec::new();
    for n in 1..=12 {
        files.push(format!("[Group] Parent Show - {:02}.mkv", n));
    }
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert!(siblings.is_empty());
}

#[test]
fn detect_siblings_fallback_skipped_when_parent_episodes_unknown() {
    // A parent of unknown length has no overflow to attribute.
    let mut parent = detail_with_titles("Parent Show", "");
    parent.id = 1;
    parent.episodes = None;
    parent.relations = vec![related(
        2,
        "Parent Show Second Season",
        "",
        "SEQUEL",
        Some(12),
    )];
    let files: Vec<String> = (1..=12)
        .map(|n| format!("[Group] Parent Show - {:02}.mkv", n))
        .collect();
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert!(siblings.is_empty());
}

#[test]
fn detect_siblings_fallback_skipped_when_subtitle_path_found_something() {
    // A subtitle match suppresses the fallback, even with overflow files
    // left (a known limitation).
    let mut parent = detail_with_titles("Parent Show", "");
    parent.id = 1;
    parent.episodes = Some(12);
    parent.relations = vec![
        related(2, "Parent Show: Alpha Beta", "", "SEQUEL", Some(12)),
        related(3, "Parent Show Third Season", "", "SEQUEL", Some(12)),
    ];
    let files: Vec<String> = vec![
        "[Group] Parent Show - Alpha Beta - 01.mkv".to_string(),
        "[Group] Parent Show - Alpha Beta - 02.mkv".to_string(),
        // Overflow for a 12-episode parent, left to nobody.
        "[Group] Parent Show - 25.mkv".to_string(),
        "[Group] Parent Show - 26.mkv".to_string(),
    ];
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 2);
}

#[test]
fn detect_siblings_fallback_handles_absolute_numbered_smol_owari() {
    // [smol]'s Monogatari batch numbers continuously (E13 Owarimonogatari,
    // E14 Owarimonogatari Second Season). "Owarimonogatari Second Season"
    // has no subtitle delimiter, so only the episode-range fallback finds
    // it, with offset 13: E14-E20 are its E01-E07.
    let mut parent = detail_with_titles("Owarimonogatari", "Owarimonogatari");
    parent.id = 21320;
    parent.episodes = Some(13);
    parent.relations = vec![related(
        21860,
        "Owarimonogatari Second Season",
        "Owarimonogatari Second Season",
        "SIDE_STORY",
        Some(7),
    )];
    let mut files: Vec<String> = Vec::new();
    for n in 1..=13 {
        files.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p).mkv",
            n
        ));
    }
    for n in 14..=20 {
        files.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p).mkv",
            n
        ));
    }

    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1, "fallback should find Owari S2");
    let s = &siblings[0];
    assert_eq!(s.anilist_id, 21860);
    // Overflow = files with E14..E20 (indices 13..=19).
    assert_eq!(s.file_indices.len(), 7);
    assert_eq!(*s.file_indices.first().unwrap(), 13);
    assert_eq!(*s.file_indices.last().unwrap(), 19);
    assert!(s.matched_subtitle.starts_with("episode-range fallback"));
    assert_eq!(
        s.episode_offset, 13,
        "absolute numbering → offset = parent cap"
    );
}

#[test]
fn detect_siblings_fallback_partial_fit_multi_sibling_owari_with_zoku() {
    // 20 files, parent count 12: eps 13-20 overflow. Owari S2 (7 eps)
    // takes 7 of the 8 as a partial fit (threshold 6); ep 20 (Zoku
    // Owarimonogatari, not in the graph) stays unattributed. One
    // partial-fit sibling beats bailing.
    let mut parent = detail_with_titles("Owarimonogatari", "Owarimonogatari");
    parent.id = 21320;
    parent.episodes = Some(12);
    parent.relations = vec![
        // The listed SEQUEL: fits 4 overflow eps, not title-prefixed.
        related(
            20787,
            "Tsukimonogatari",
            "Tsukimonogatari",
            "SEQUEL",
            Some(4),
        ),
        // Grafted as SIDE_STORY. Wins round 1: title-prefixed and more
        // files in range.
        related(
            21860,
            "Owarimonogatari Second Season",
            "Owarimonogatari Second Season",
            "SIDE_STORY",
            Some(7),
        ),
    ];
    let mut files: Vec<String> = Vec::new();
    for n in 1..=12 {
        files.push(format!(
            "fixture-monogatari-s07e{:02}-owarimonogatari-bd-1080p.mkv",
            n
        ));
    }
    for n in 13..=19 {
        files.push(format!(
            "fixture-monogatari-s07e{:02}-owarimonogatari-second-season-bd-1080p.mkv",
            n
        ));
    }
    files.push("fixture-monogatari-s07e20-zoku-owarimonogatari-bd-1080p.mkv".to_string());

    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1, "must emit Owari S2 as partial fit");
    let s = &siblings[0];
    assert_eq!(s.anilist_id, 21860);
    assert_eq!(
        s.file_indices.len(),
        7,
        "seven files in [13..=19] must be claimed"
    );
    assert_eq!(*s.file_indices.first().unwrap(), 12);
    assert_eq!(*s.file_indices.last().unwrap(), 18);
    // Index 19 (ep 20, Zoku) stays unclaimed.
    assert!(
        !s.file_indices.contains(&19),
        "ep 20 Zoku file must remain unattributed"
    );
    assert_eq!(
        s.episode_offset, 12,
        "absolute numbering → offset = parent cap"
    );
}

#[test]
fn detect_siblings_fallback_filename_subtitle_corrects_bd_split_first_ep() {
    // The [smol] Owarimonogatari BD splits AniList's 48-minute episode 1
    // in two: 13 Owari files (S07E01-E13), then 7 Owari S2 files
    // (S07E14-E20), against an AniList count of 12. The filename pre-pass
    // keeps S07E13 with the parent and gives S07E14-E20 to S2 with
    // offset 13 (min_ep - 1). File names from a real grab.
    let mut parent = detail_with_titles("Owarimonogatari", "Owarimonogatari");
    parent.id = 21262;
    parent.episodes = Some(12); // AniList undercount: the BD has 13 files
    parent.relations = vec![
        related(
            20787,
            "Tsukimonogatari",
            "Tsukimonogatari",
            "SEQUEL",
            Some(4),
        ),
        related(
            21745,
            "Owarimonogatari Second Season",
            "Owarimonogatari Second Season",
            "SEQUEL",
            Some(7),
        ),
    ];
    let mut files: Vec<String> = Vec::new();
    for n in 1..=13 {
        files.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari (BD 1080p HEVC Opus) [DEADBEEF].mkv",
            n
        ));
    }
    for n in 14..=20 {
        files.push(format!(
            "[Group] Monogatari - S07E{:02} - Owarimonogatari Second Season (Ge) (BD 1080p HEVC Opus) [DEADBEEF].mkv",
            n
        ));
    }

    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(
        siblings.len(),
        1,
        "filename subtitle pre-pass should identify Owari S2"
    );
    let s = &siblings[0];
    assert_eq!(s.anilist_id, 21745);
    assert_eq!(
        s.file_indices.len(),
        7,
        "Owari S2 should claim exactly the 7 S07E14..=E20 files"
    );
    // Indices 13..=19 are S07E14-E20.
    assert_eq!(*s.file_indices.first().unwrap(), 13);
    assert_eq!(*s.file_indices.last().unwrap(), 19);
    // Index 12 (S07E13, the parent's last) stays with the parent.
    assert!(
        !s.file_indices.contains(&12),
        "S07E13 (Owari 1 ep 13) must stay with parent"
    );
    // min_ep 14, so offset 13, not parent_cap 12.
    assert_eq!(
        s.episode_offset, 13,
        "offset must be min_ep - 1 = 13 so Owari S2 starts at local ep 1"
    );
}

// ── transitive_relation_graft ────────────────────────────────────

/// An `AnimeDetail` with the given id, titles, count and relations.
fn detail_with_relations(
    id: i64,
    english: &str,
    romaji: &str,
    episodes: Option<i32>,
    relations: Vec<RelatedEntry>,
) -> AnimeDetail {
    let mut d = detail_with_titles(english, romaji);
    d.id = id;
    d.episodes = episodes;
    d.relations = relations;
    d.format = "TV".to_string();
    d
}

#[test]
fn transitive_graft_pulls_in_second_hop_when_direct_relations_are_missing_edge() {
    // The PREQUEL neighbor lists a sibling the parent doesn't: the graft
    // surfaces it.
    let parent_id = 100;
    let neighbor_id = 200;
    let missing_sibling_id = 300;

    let parent = detail_with_relations(
        parent_id,
        "Parent Show",
        "Parent Show",
        Some(12),
        vec![related(
            neighbor_id,
            "Neighbor",
            "Neighbor",
            "PREQUEL",
            Some(26),
        )],
    );
    let neighbor = detail_with_relations(
        neighbor_id,
        "Neighbor",
        "Neighbor",
        Some(26),
        vec![
            // Back-edge to the parent: deduped out.
            related(parent_id, "Parent Show", "Parent Show", "SEQUEL", Some(12)),
            // The sibling we want to surface.
            related(
                missing_sibling_id,
                "Parent Show Continuation",
                "Parent Show Continuation",
                "SEQUEL",
                Some(7),
            ),
        ],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(neighbor_id, neighbor);

    let graft = transitive_relation_graft(&parent, &neighbors);
    assert_eq!(graft.len(), 1, "back-edge to parent must be deduped");
    assert_eq!(graft[0].id, missing_sibling_id);
}

#[test]
fn transitive_graft_skips_non_walkable_relation_types() {
    // An ADAPTATION neighbor is no walk source, even when in the map.
    let parent = detail_with_relations(
        1,
        "Parent",
        "Parent",
        Some(12),
        vec![related(2, "Manga", "Manga", "ADAPTATION", None)],
    );
    let neighbor = detail_with_relations(
        2,
        "Manga",
        "Manga",
        None,
        vec![related(
            3,
            "Something Else",
            "Something Else",
            "SEQUEL",
            Some(13),
        )],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(2, neighbor);

    let graft = transitive_relation_graft(&parent, &neighbors);
    assert!(
        graft.is_empty(),
        "ADAPTATION direct relation must not be walked"
    );
}

#[test]
fn transitive_graft_dedupes_against_direct_relations() {
    // A neighbor's relation the parent already lists is not grafted
    // again.
    let parent = detail_with_relations(
        1,
        "Parent",
        "Parent",
        Some(12),
        vec![
            related(2, "Neighbor", "Neighbor", "PREQUEL", Some(26)),
            related(5, "Already Direct", "Already Direct", "SEQUEL", Some(7)),
        ],
    );
    let neighbor = detail_with_relations(
        2,
        "Neighbor",
        "Neighbor",
        Some(26),
        vec![
            related(5, "Already Direct", "Already Direct", "SEQUEL", Some(7)),
            // Also a truly new one.
            related(9, "Genuinely New", "Genuinely New", "SEQUEL", Some(12)),
        ],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(2, neighbor);

    let graft = transitive_relation_graft(&parent, &neighbors);
    assert_eq!(graft.len(), 1, "id=5 must be deduped against direct");
    assert_eq!(graft[0].id, 9);
}

#[test]
fn transitive_graft_filters_adaptation_hops() {
    // A neighbor's ADAPTATION relation is not grafted.
    let parent = detail_with_relations(
        1,
        "Parent",
        "Parent",
        Some(12),
        vec![related(2, "Neighbor", "Neighbor", "PREQUEL", Some(26))],
    );
    let neighbor = detail_with_relations(
        2,
        "Neighbor",
        "Neighbor",
        Some(26),
        vec![
            {
                let mut r = related(3, "Manga Source", "Manga Source", "ADAPTATION", None);
                r.media_type = "MANGA".to_string();
                r
            },
            related(4, "Anime Sequel", "Anime Sequel", "SEQUEL", Some(12)),
        ],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(2, neighbor);

    let graft = transitive_relation_graft(&parent, &neighbors);
    assert_eq!(graft.len(), 1);
    assert_eq!(graft[0].id, 4);
}

#[test]
fn transitive_graft_returns_empty_when_parent_id_is_non_positive() {
    // No graft for a MAL-fallback detail.
    let parent = detail_with_relations(
        -123,
        "Parent",
        "Parent",
        Some(12),
        vec![related(2, "Neighbor", "Neighbor", "PREQUEL", Some(26))],
    );
    let neighbor = detail_with_relations(
        2,
        "Neighbor",
        "Neighbor",
        Some(26),
        vec![related(3, "Sibling", "Sibling", "SEQUEL", Some(12))],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(2, neighbor);

    let graft = transitive_relation_graft(&parent, &neighbors);
    assert!(graft.is_empty());
}

#[test]
fn transitive_graft_ignores_missing_neighbors_in_map() {
    // Neighbors the caller didn't fetch (the fetch cap) are skipped.
    let parent = detail_with_relations(
        1,
        "Parent",
        "Parent",
        Some(12),
        vec![
            related(
                2,
                "Fetched Neighbor",
                "Fetched Neighbor",
                "PREQUEL",
                Some(26),
            ),
            related(
                7,
                "Unfetched Neighbor",
                "Unfetched Neighbor",
                "SEQUEL",
                Some(26),
            ),
        ],
    );
    let neighbor_2 = detail_with_relations(
        2,
        "Fetched Neighbor",
        "Fetched Neighbor",
        Some(26),
        vec![related(5, "New Sibling", "New Sibling", "SEQUEL", Some(12))],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(2, neighbor_2);
    // id=7 is deliberately not in the map.

    let graft = transitive_relation_graft(&parent, &neighbors);
    assert_eq!(graft.len(), 1);
    assert_eq!(graft[0].id, 5);
}

#[test]
fn expand_parent_with_transitive_relations_extends_relations_vec() {
    // The graft is appended; existing relations stay.
    let parent = detail_with_relations(
        1,
        "Parent",
        "Parent",
        Some(12),
        vec![related(2, "Neighbor", "Neighbor", "PREQUEL", Some(26))],
    );
    let neighbor = detail_with_relations(
        2,
        "Neighbor",
        "Neighbor",
        Some(26),
        vec![related(3, "Grafted", "Grafted", "SEQUEL", Some(13))],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(2, neighbor);

    let expanded = expand_parent_with_transitive_relations(&parent, &neighbors);
    assert_eq!(expanded.relations.len(), 2);
    let ids: Vec<i64> = expanded.relations.iter().map(|r| r.id).collect();
    assert!(ids.contains(&2), "direct relation must remain");
    assert!(ids.contains(&3), "grafted relation must be appended");
}

#[test]
fn expand_parent_with_empty_graft_still_returns_clone() {
    // No graft: an unchanged clone.
    let parent = detail_with_relations(1, "Parent", "Parent", Some(12), vec![]);
    let neighbors = std::collections::HashMap::new();
    let expanded = expand_parent_with_transitive_relations(&parent, &neighbors);
    assert_eq!(expanded.id, parent.id);
    assert!(expanded.relations.is_empty());
}

#[test]
fn detect_siblings_finds_grafted_relation_after_transitive_walk() {
    // The Monogatari missing edge: only a PREQUEL neighbor links the
    // sibling in the pack; after the graft, detection finds it.
    let parent_id = 21262;
    let neighbor_id = 20899;
    let grafted_id = 99423;

    let parent = detail_with_relations(
        parent_id,
        "Parent Show",
        "Parent Show",
        Some(12),
        vec![related(
            neighbor_id,
            "Parent Show Franchise",
            "Parent Show Franchise",
            "PREQUEL",
            Some(26),
        )],
    );
    let neighbor = detail_with_relations(
        neighbor_id,
        "Parent Show Franchise",
        "Parent Show Franchise",
        Some(26),
        vec![related(
            grafted_id,
            "Parent Show: Continuation Arc",
            "Parent Show: Continuation Arc",
            "SEQUEL",
            Some(7),
        )],
    );
    let mut neighbors = std::collections::HashMap::new();
    neighbors.insert(neighbor_id, neighbor);

    let expanded = expand_parent_with_transitive_relations(&parent, &neighbors);

    // File names carry the subtitle "Continuation Arc" (synthetic).
    let files: Vec<String> = (1..=7)
        .map(|n| {
            format!(
                "fixture-parent-show continuation arc - {:02} (bd 1080p) [hash].mkv",
                n
            )
        })
        .collect();

    let siblings = detect_sibling_entries_in_pack(&files, &expanded);
    assert_eq!(
        siblings.len(),
        1,
        "grafted sibling should be detected after transitive walk"
    );
    assert_eq!(siblings[0].anilist_id, grafted_id);
    assert_eq!(siblings[0].file_indices.len(), 7);
}

#[test]
fn detect_siblings_subtitle_path_keeps_offset_zero_for_arc_local_numbering() {
    // A subtitle-matched sibling numbered from its own E01 gets offset 0
    // (min_ep 1 is within the parent's count).
    let mut parent = detail_with_titles("Parent Show", "Parent Show");
    parent.id = 1;
    parent.episodes = Some(24);
    parent.relations = vec![related(
        2,
        "Parent Show: Alpha Beta",
        "Parent Show: Alpha Beta",
        "SEQUEL",
        Some(12),
    )];
    let files: Vec<String> = (1..=12)
        .map(|n| format!("[Group] Parent Show - Alpha Beta - {:02}.mkv", n))
        .collect();

    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 2);
    assert_eq!(siblings[0].file_indices.len(), 12);
    assert_eq!(siblings[0].episode_offset, 0);
    // And the match came from the subtitle path, not the fallback.
    assert!(
        !siblings[0]
            .matched_subtitle
            .starts_with("episode-range fallback")
    );
}

// Two films whose titles end in the show's name (nyaa.si 1361463): each has
// its own file, and the episode named after one stays the series'.
#[test]
fn a_film_named_before_its_show_takes_no_other_films_file() {
    let mut parent = detail_with_titles("Naruto: Shippuden", "NARUTO: Shippuuden");
    parent.id = 1735;
    parent.format = "TV".to_string();
    parent.episodes = Some(500);
    parent.relations = vec![
        related(
            13667,
            "Road to Ninja: Naruto the Movie",
            "ROAD TO NINJA: NARUTO THE MOVIE",
            "SIDE_STORY",
            Some(1),
        ),
        related(
            16870,
            "The Last: Naruto the Movie",
            "THE LAST: NARUTO THE MOVIE",
            "SIDE_STORY",
            Some(1),
        ),
    ];
    let mut files: Vec<String> = [
        "Season 14 (296-320)/Naruto Shippuden Episode 310 The Fallen Castle.mkv",
        "Season 14 (296-320)/Naruto Shippuden Episode 311 Prologue of Road to Ninja.mkv",
        "Movies/Boruto Naruto the Movie (2015) [1080p].mkv",
        "Movies/The Last Naruto the Movie (2014) [1080p].mkv",
        "Movies/Road to Ninja Naruto the Movie (2012) [1080p].mkv",
    ]
    .map(str::to_string)
    .to_vec();
    let own_file = |files: &[String], id: i64| {
        detect_sibling_entries_in_pack(files, &parent)
            .into_iter()
            .find(|s| s.anilist_id == id)
            .map(|s| s.file_indices)
    };
    assert_eq!(own_file(&files, 13667), Some(vec![4]));
    assert_eq!(own_file(&files, 16870), Some(vec![3]));
    files.pop();
    assert_eq!(own_file(&files, 13667), None);
    assert_eq!(own_file(&files, 16870), Some(vec![3]));
}

// A prequel whose English title is "<Franchise>: <name>" must not take the
// parent's own files because they carry that name too.
#[test]
fn a_siblings_subtitle_the_parents_name_holds_routes_no_file() {
    // Kimetsu no Yaiba: Mugen Ressha-hen (TV), AniList 129874, real relations.
    let mut parent = detail_with_titles(
        "Demon Slayer: Kimetsu no Yaiba Mugen Train Arc",
        "Kimetsu no Yaiba: Mugen Ressha-hen (TV)",
    );
    parent.id = 129874;
    parent.format = "TV".to_string();
    parent.episodes = Some(7);
    parent.relations = vec![
        related(
            101922,
            "Demon Slayer: Kimetsu no Yaiba",
            "Kimetsu no Yaiba",
            "PREQUEL",
            Some(26),
        ),
        related(
            142329,
            "Demon Slayer: Kimetsu no Yaiba Entertainment District Arc",
            "Kimetsu no Yaiba: Yuukaku-hen",
            "SEQUEL",
            Some(11),
        ),
    ];
    // The real file list of https://nyaa.si/view/1473803.
    let files: Vec<String> = [
        "01v2 (480p) [2E659361]",
        "02 (480p) [FF80D3F6]",
        "03 (480p) [64868BB2]",
        "04 (480p) [BB180C31]",
        "05 (480p) [8C621300]",
        "06 (480p) [7EAB48F5]",
        "07 (480p) [B07007A8]",
    ]
    .iter()
    .map(|tail| format!("[SubsPlease] Kimetsu no Yaiba - Mugen Ressha-hen - {tail}.mkv"))
    .collect();
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert!(
        siblings.iter().all(|s| s.anilist_id != 101922),
        "the parent's own episodes 1-7 were routed to season 1: {:?}",
        siblings
            .iter()
            .map(|s| (
                s.anilist_id,
                s.matched_subtitle.clone(),
                s.file_indices.clone()
            ))
            .collect::<Vec<_>>()
    );

    // Frieren 2nd Season (182255) and the neoDESU BD pack (https://nyaa.si/view/2142459).
    let mut s2 = detail_with_titles(
        "Frieren: Beyond Journey’s End Season 2",
        "Sousou no Frieren 2nd Season",
    );
    s2.id = 182255;
    s2.format = "TV".to_string();
    s2.episodes = Some(10);
    s2.relations = vec![related(
        154587,
        "Frieren: Beyond Journey’s End",
        "Sousou no Frieren",
        "PREQUEL",
        Some(28),
    )];
    // neoDESU's names, NH's folder (https://nyaa.si/view/2100466) and
    // Salieri's `S2 - 01`, which no season guard stops.
    let packs: [Vec<String>; 3] = [
        (1..=10)
            .map(|n| format!("Frieren - Beyond Journey's End - S02E{n:02}.mkv"))
            .collect(),
        (1..=10)
            .map(|n| {
                format!(
                    "[NH] Frieren Beyond Journey's End - Season 2 (WEB 1080p x265 10-bit) [Dual-Audio]/[NH] Episode {n:02} [1E7F9B71].mkv"
                )
            })
            .collect(),
        (1..=10)
            .map(|n| {
                format!(
                    "[Salieri] Frieren - Beyond Journey's End S2 - {n:02} BD (1080p) (HDR) [Dual Audio].mkv"
                )
            })
            .collect(),
    ];
    for files in packs {
        let siblings = detect_sibling_entries_in_pack(&files, &s2);
        assert!(
            siblings.iter().all(|s| s.anilist_id != 154587),
            "Season 2's own files were routed to season 1: {:?}",
            siblings
                .iter()
                .map(|s| (
                    s.anilist_id,
                    s.matched_subtitle.clone(),
                    s.file_indices.clone()
                ))
                .collect::<Vec<_>>()
        );
    }

    // A subtitle the parent's names don't hold still routes its files.
    let mut sc = detail_with_titles(
        "JoJo's Bizarre Adventure: Stardust Crusaders",
        "JoJo no Kimyou na Bouken: Stardust Crusaders",
    );
    sc.id = 20474;
    sc.format = "TV".to_string();
    sc.episodes = Some(24);
    sc.relations = vec![related(
        31292,
        "JoJo's Bizarre Adventure: Diamond is Unbreakable",
        "JoJo no Kimyou na Bouken: Diamond wa Kudakenai",
        "SEQUEL",
        Some(39),
    )];
    let files: Vec<String> = (1..=24)
        .map(|n| format!("[Group] JoJo - Stardust Crusaders - {n:02}.mkv"))
        .chain((1..=39).map(|n| format!("[Group] JoJo - Diamond is Unbreakable - {n:02}.mkv")))
        .collect();
    let siblings = detect_sibling_entries_in_pack(&files, &sc);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 31292);
    assert_eq!(siblings[0].file_indices, (24..63).collect::<Vec<_>>());
}

/// `[Breeze] Jujutsu Kaisen S1+0 Movie`, grabbed for the film: the season's
/// files start at their own `S01E01`, so none of them continues the film.
#[test]
fn a_season_beside_its_film_is_not_numbered_on_from_the_film() {
    let mut parent = detail_with_titles("JUJUTSU KAISEN 0", "Jujutsu Kaisen 0");
    parent.id = 131573;
    parent.relations = vec![related(
        113415,
        "JUJUTSU KAISEN",
        "Jujutsu Kaisen",
        "SEQUEL",
        Some(24),
    )];
    let root = "[Breeze] Jujutsu Kaisen - S1 Movie [1080p BD AV1][dual audio]/";
    let film = format!("{root}[Breeze] Jujutsu Kaisen 0 [1080p BD AV1][multi audio].mkv");
    let tagged = (1..=24).map(|n| {
        format!("{root}[Breeze] Jujutsu Kaisen - S01E{n:02} [1080p BD AV1][multi audio].mkv")
    });
    let bare = (1..=24).map(|n| format!("[Group] Jujutsu Kaisen - {n:02} [1080p].mkv"));
    for season in [tagged.collect::<Vec<_>>(), bare.collect::<Vec<_>>()] {
        let mut files = season;
        files.push(film.clone());
        let siblings = detect_sibling_entries_in_pack(&files, &parent);
        assert!(
            siblings.is_empty(),
            "{:?}",
            siblings
                .iter()
                .map(|s| (s.anilist_id, s.episode_offset, &s.file_indices))
                .collect::<Vec<_>>()
        );
    }
}

/// A disc pack's 13th file after a 12-episode show is the show's own (a
/// split episode, an unaired one), not the promotional video AniList lists
/// beside it. Real show, relation and file names (AniList 179207).
#[test]
fn a_bonus_episode_is_not_a_promotional_videos() {
    let mut parent = detail_with_titles(
        "Even the Student Council Has Its Holes!",
        "Seitokai ni mo Ana wa Aru!",
    );
    parent.format = "TV".to_string();
    parent.episodes = Some(12);
    let named = "Seitokai ni mo Ana wa Aru! PV";
    parent.relations = vec![RelatedEntry {
        format: "ONA".to_string(),
        ..related(179207, "", named, "ALTERNATIVE", Some(1))
    }];
    let mut files: Vec<String> = (1..=13)
        .map(|n| format!("Seitokai ni mo Ana wa Aru! - {n:02}.mkv"))
        .collect();
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());

    // Nor is it a film's or special's, whatever the relation.
    for relation in ["SEQUEL", "SIDE_STORY", "SUMMARY"] {
        parent.relations[0].relation_type = relation.to_string();
        assert!(
            detect_sibling_entries_in_pack(&files, &parent).is_empty(),
            "{relation}"
        );
    }

    // A file named as the relation is its file.
    parent.relations[0].title_romaji = "Seitokai ni mo Ana wa Aru! Reunion".to_string();
    files[12] = "Seitokai ni mo Ana wa Aru! Reunion - 13.mkv".to_string();
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].file_indices, vec![12]);
}

/// A few files past the last episode are the show's own extra episodes to
/// the import, even where a short relation has as many.
#[test]
fn a_few_numbers_past_the_end_are_not_a_short_relations() {
    let mut parent = detail_with_titles("Parent Show", "");
    parent.episodes = Some(12);
    parent.relations = vec![related(2, "Parent Show OVA", "", "SIDE_STORY", Some(2))];
    let files: Vec<String> = (1..=14)
        .map(|n| format!("[Group] Parent Show - {n:02}.mkv"))
        .collect();
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
}

/// The next season still takes its run, and what is left after it is not
/// given to a one-episode relation either.
#[test]
fn a_one_episode_relation_takes_no_file_of_a_longer_run() {
    let mut parent = detail_with_titles("Parent Show", "");
    parent.episodes = Some(12);
    let special = related(2, "Parent Show Special", "", "SIDE_STORY", Some(1));
    let files: Vec<String> = (1..=25)
        .map(|n| format!("[Group] Parent Show - {n:02}.mkv"))
        .collect();
    parent.relations = vec![
        special.clone(),
        related(3, "Parent Show Season 2", "", "SEQUEL", Some(12)),
    ];
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 3);
    assert_eq!(siblings[0].file_indices, (12..24).collect::<Vec<_>>());

    // A run too short for the next season is nobody's: its first file is
    // not the special.
    parent.relations = vec![
        special,
        related(3, "Parent Show Season 2", "", "SEQUEL", Some(24)),
    ];
    assert!(detect_sibling_entries_in_pack(&files, &parent).is_empty());
}

/// The few files left after the next season took its run are numbered on
/// from that season, not from the grabbed one: a short sequel gets them.
#[test]
fn a_few_files_after_the_next_season_are_the_short_relations() {
    let mut parent = detail_with_titles("Parent Show", "");
    parent.episodes = Some(12);
    for ova_episodes in [2, 3] {
        let ova = related(2, "Parent Show OVA", "", "SEQUEL", Some(ova_episodes));
        parent.relations = vec![
            ova,
            related(3, "Parent Show Season 2", "", "SEQUEL", Some(12)),
        ];
        let last = 24 + ova_episodes;
        let files: Vec<String> = (1..=last)
            .map(|n| format!("[Group] Parent Show - {n:02}.mkv"))
            .collect();
        let mut siblings = detect_sibling_entries_in_pack(&files, &parent);
        siblings.sort_by_key(|s| s.anilist_id);
        let taken: Vec<(i64, Vec<usize>)> = siblings
            .into_iter()
            .map(|s| (s.anilist_id, s.file_indices))
            .collect();
        assert_eq!(
            taken,
            [
                (2, (24..last as usize).collect()),
                (3, (12..24).collect::<Vec<_>>())
            ]
        );
    }
}

/// A side story named after the show has as many episodes as there are files
/// past the show's end, and is no more than a guess. So is a sequel beside one
/// that fits as well: AniList has Bananya's second season as a PREQUEL. A
/// sequel that fits best is taken, also one only another season lists.
#[test]
fn numbers_alone_run_on_into_a_sequel_only() {
    let mut parent = detail_with_titles("Parent Show", "");
    parent.episodes = Some(12);
    let files: Vec<String> = (1..=24)
        .map(|n| format!("[Group] Parent Show - {n:02}.mkv"))
        .collect();
    let taken = |parent: &AnimeDetail, continuations: Option<&[i64]>| -> Vec<i64> {
        let facts = PackFacts {
            continuations: continuations.map(|ids| ids.iter().copied().collect()),
            ..PackFacts::default()
        };
        let siblings = detect_siblings_numbered_from(&files, parent, 0, &facts);
        siblings.iter().map(|s| s.anilist_id).collect()
    };
    let none: [i64; 0] = [];
    for relation in ["SIDE_STORY", "SPIN_OFF", "ALTERNATIVE", "PARENT", "PREQUEL"] {
        let side = |episodes| related(2, "Parent Show Extra", "", relation, Some(episodes));
        let sequel = |title: &str| related(3, title, "", "SEQUEL", Some(12));
        parent.relations = vec![side(12)];
        assert_eq!(taken(&parent, None), none, "{relation}");
        assert_eq!(taken(&parent, Some(&[2])), [2], "{relation}");
        for title in ["Parent Show Second", "Another Name"] {
            parent.relations = vec![side(12), sequel(title)];
            assert_eq!(taken(&parent, None), none, "{relation} {title}");
        }
        parent.relations = vec![side(6), sequel("Another Name")];
        assert_eq!(taken(&parent, None), [3], "{relation}");
        assert_eq!(taken(&parent, Some(&[])), none, "{relation}");
    }
}

/// Films numbered through a pack are told apart, each an entry of one
/// episode. The series among their relations takes none of them.
#[test]
fn a_run_of_films_is_split_between_them() {
    let mut parent = detail_with_titles("", "Tank Club Finale Part 1");
    let film = |id, title: &str| RelatedEntry {
        format: "MOVIE".to_string(),
        ..related(id, "", title, "SEQUEL", Some(1))
    };
    parent.relations = vec![
        related(9, "", "Tank Club", "SEQUEL", Some(12)),
        film(2, "Tank Club Finale Part 2"),
    ];
    let files: Vec<String> = (1..=2)
        .map(|n| format!("[Group] Tank Club Finale - {n:02} [1080p].mkv"))
        .collect();
    let siblings = detect_sibling_entries_in_pack(&files, &parent);
    assert_eq!(siblings.len(), 1);
    assert_eq!(siblings[0].anilist_id, 2);
    assert_eq!(siblings[0].file_indices, vec![1]);
    assert_eq!(siblings[0].episode_offset, 1);
}

/// `Movie - 02` picked on the third Made in Abyss film's page is the second
/// film, not the one that comes after the third.
#[test]
fn films_are_counted_from_the_first_of_their_run() {
    let mut parent = detail_with_titles(
        "Made in Abyss: Dawn of the Deep Soul",
        "Made in Abyss: Fukaki Tamashii no Reimei",
    );
    let film = |id, english: &str, title: &str, relation: &str| RelatedEntry {
        format: "MOVIE".to_string(),
        ..related(id, english, title, relation, Some(1))
    };
    parent.relations = vec![
        film(
            101344,
            "Made in Abyss: Wandering Twilight",
            "Made in Abyss: Hourou Suru Tasogare",
            "PREQUEL",
        ),
        film(160275, "", "Made in Abyss: Mezameru Shinpi", "SEQUEL"),
    ];
    let files = [
        "[DB]Made in Abyss Movie - 02 - Hourou Suru Tasogare_-_(Dual Audio_10bit_BD1080p_x265).mkv"
            .to_string(),
    ];
    let found = detect_sibling_entries_in_pack(&files, &parent);
    let ids: Vec<i64> = found.iter().map(|sibling| sibling.anilist_id).collect();
    assert_eq!(ids, Vec::<i64>::new());
}

/// The second cour of Thousand-Year Blood War: the season's name in its
/// files is also the first cour's subtitle.
#[test]
fn a_seasons_name_routes_no_file_to_the_first_cour() {
    let mut parent = detail_with_titles(
        "BLEACH: Thousand-Year Blood War - The Separation",
        "BLEACH: Sennen Kessen-hen - Ketsubetsu-tan",
    );
    parent.id = 159322;
    parent.format = "TV".to_string();
    parent.episodes = Some(13);
    parent.relations = vec![
        related(
            116674,
            "BLEACH: Thousand-Year Blood War",
            "BLEACH: Sennen Kessen-hen",
            "PREQUEL",
            Some(13),
        ),
        related(
            169755,
            "BLEACH: Thousand-Year Blood War - The Conflict",
            "BLEACH: Sennen Kessen-hen - Soukoku-tan",
            "SEQUEL",
            Some(14),
        ),
    ];
    let found = |numbers: std::ops::RangeInclusive<i32>, offset: i32| {
        let files: Vec<String> = numbers
            .map(|n| format!("[Group] BLEACH Thousand-Year Blood War - S17E{n:02}.mkv"))
            .collect();
        detect_siblings_numbered_from(&files, &parent, offset, &PackFacts::default())
            .into_iter()
            .map(|m| (m.anilist_id, m.file_indices.len(), m.episode_offset))
            .collect::<Vec<_>>()
    };
    // The cour's own run, alone and with the next cour's behind it.
    assert_eq!(found(14..=26, 13), []);
    assert_eq!(found(14..=40, 13), [(169755, 14, 26)]);
    assert_eq!(found(1..=40, 13), [(169755, 14, 26)]);
    // Nor do low numbers make the name the first cour's: the parent's own
    // names hold it, so it routes no file.
    assert_eq!(found(1..=13, 13), []);
    assert_eq!(found(1..=13, 0), []);
}

/// Hajime no Ippo (AniList 263) and its one-episode entries, whose English
/// names carry the series' name on.
fn ippo_series(relation: &str) -> RelatedEntry {
    related(
        263,
        "Hajime no Ippo: The Fighting!",
        "Hajime no Ippo: THE FIGHTING!",
        relation,
        Some(75),
    )
}

/// The season each entry begins, as the mappings give it.
fn in_seasons(seasons: &[(i64, i32)]) -> PackFacts {
    PackFacts {
        seasons: seasons.iter().copied().collect(),
        ..Default::default()
    }
}

fn detect_with(files: &[String], parent: &AnimeDetail, facts: &PackFacts) -> Vec<SiblingMatch> {
    detect_siblings_numbered_from(files, parent, 0, facts)
}

fn champion_road(relation: &str) -> RelatedEntry {
    RelatedEntry {
        format: "SPECIAL".to_string(),
        ..related(
            264,
            "Hajime no Ippo: The Fighting! - Champion Road",
            "Hajime no Ippo: Champion Road",
            relation,
            Some(1),
        )
    }
}

fn one_episode_entry(of: &RelatedEntry, relations: Vec<RelatedEntry>) -> AnimeDetail {
    let mut parent = detail_with_titles(&of.title_english, &of.title_romaji);
    parent.id = of.id;
    parent.format = of.format.clone();
    parent.relations = relations;
    parent
}

fn files_of(siblings: &[SiblingMatch], id: i64) -> Option<(usize, i32)> {
    siblings
        .iter()
        .find(|s| s.anilist_id == id)
        .map(|s| (s.file_indices.len(), s.episode_offset))
}

/// `[WIP] Hajime no Ippo - S1 + OVA and Specials` (nyaa 2178831), grabbed
/// for each of its specials: the series' files are its own, `61v2` among
/// them, and no special's file is.
#[test]
fn a_series_packed_with_its_special_takes_its_own_files() {
    let files: Vec<String> =
        include_str!("../../../../tests/fixtures/pack-file-lists/nyaa-2178831-hajime-no-ippo.txt")
            .lines()
            .map(str::to_string)
            .collect();
    let mashiba_vs_kimura = related(
        265,
        "Hajime no Ippo: The Fighting! - Mashiba vs Kimura",
        "Hajime no Ippo: Mashiba vs Kimura - Shikei Shikkou",
        "SEQUEL",
        Some(1),
    );
    let boxers_fist = related(
        12069,
        "Hajime no Ippo: The Fighting! - Boxer's Fist",
        "Hajime no Ippo: THE FIGHTING! Boxer no Kobushi",
        "SIDE_STORY",
        Some(1),
    );
    for (entry, relations) in [
        (
            champion_road(""),
            vec![ippo_series("PREQUEL"), mashiba_vs_kimura.clone()],
        ),
        (
            mashiba_vs_kimura,
            vec![champion_road("PREQUEL"), ippo_series("PREQUEL")],
        ),
        (boxers_fist, vec![ippo_series("PARENT")]),
    ] {
        let parent = one_episode_entry(&entry, relations);
        // Whether it is the first season is not known.
        assert_eq!(
            files_of(&detect_with(&files, &parent, &PackFacts::default()), 263),
            None
        );
        let siblings = detect_with(&files, &parent, &in_seasons(&[(263, 1)]));
        assert_eq!(files_of(&siblings, 263), Some((76, 0)), "{}", entry.id);
        let series = siblings.iter().find(|s| s.anilist_id == 263).unwrap();
        for &i in &series.file_indices {
            assert!(
                files[i].contains("/Hajime no Ippo The Fighting! - ")
                    && !files[i].contains("Boxer"),
                "{}: {}",
                entry.id,
                files[i]
            );
        }
    }
}

/// The special's own name says nothing about which files are the series':
/// only a run that is most of it, from its first episode, beside the
/// special is. Anything less could be another entry's.
#[test]
fn a_series_beside_its_special_is_routed_only_as_its_own_run() {
    let special = "[Group] Hajime no Ippo - Champion Road.mkv".to_string();
    let run = |name: &str, numbers: std::ops::RangeInclusive<i32>| -> Vec<String> {
        numbers
            .map(|n| format!("{name} - {n:02} [1080p].mkv"))
            .collect()
    };
    let named = "[Group] Hajime no Ippo - The Fighting!";
    let pack = |files: Vec<String>| [files, vec![special.clone()]].concat();
    let first_season = in_seasons(&[(263, 1)]);
    let parent = one_episode_entry(&champion_road(""), vec![ippo_series("PREQUEL")]);
    let routed = |files: &[String]| files_of(&detect_with(files, &parent, &first_season), 263);

    assert_eq!(routed(&pack(run(named, 1..=75))), Some((75, 0)));
    // Numbered on past its end: those are not the series'.
    assert_eq!(routed(&pack(run(named, 1..=76))), Some((75, 0)));
    assert_eq!(routed(&pack(run(named, 1..=60))), Some((60, 0)));

    for (why, files) in [
        ("no special in the pack", run(named, 1..=75)),
        (
            "nothing beside it but its own numbers past the count",
            run(named, 0..=78),
        ),
        (
            "nothing beside it but another season",
            [run(named, 1..=75), run(&format!("{named} S2"), 1..=25)].concat(),
        ),
        (
            "nothing but an extra beside it",
            [
                run(named, 1..=75),
                vec!["Extras/[Group] Hajime no Ippo - Champion Road.mkv".to_string()],
            ]
            .concat(),
        ),
        ("three files, films perhaps", pack(run(named, 1..=3))),
        ("not from the first on", pack(run(named, 14..=75))),
        (
            "a second season by its name",
            pack(run(&format!("{named} S2"), 1..=75)),
        ),
        (
            "a second season by its folder",
            pack(run(&format!("Season 2/{named}"), 1..=75)),
        ),
        (
            "two seasons under one name",
            pack(
                [
                    run(&format!("A/{named}"), 1..=60),
                    run(&format!("B/{named}"), 1..=15),
                ]
                .concat(),
            ),
        ),
        (
            "another entry's subtitle",
            pack(run(&format!("{named} - Rising"), 1..=75)),
        ),
    ] {
        assert_eq!(routed(&files), None, "{why}");
    }

    // A sequel's own files carry its prequel's name and numbers as well.
    let mut sequel = one_episode_entry(&champion_road(""), vec![ippo_series("PREQUEL")]);
    sequel.episodes = Some(75);
    let siblings = detect_with(&pack(run(named, 1..=75)), &sequel, &first_season);
    assert_eq!(files_of(&siblings, 263), None);

    // The files name no season, the release does.
    let mut release = in_seasons(&[(263, 1)]);
    for (title, expected) in [
        ("[Group] Hajime no Ippo S2 + Champion Road [1080p]", None),
        (
            "[Group] Hajime no Ippo S1 + Champion Road [1080p]",
            Some((75, 0)),
        ),
    ] {
        release.release = title.to_string();
        let siblings = detect_with(&pack(run(named, 1..=75)), &parent, &release);
        assert_eq!(files_of(&siblings, 263), expected, "{title}");
    }
}

/// The 1991 series' films carry its name on, and the 2020 series has the
/// name as well.
#[test]
fn a_remakes_files_are_not_the_originals() {
    let film = related(
        3300,
        "",
        "Dragon Quest: Dai no Daibouken Buchiyabure!!",
        "",
        Some(1),
    );
    let original = RelatedEntry {
        season_year: Some(1991),
        ..related(
            1520,
            "",
            "Dragon Quest: Dai no Daibouken",
            "PARENT",
            Some(46),
        )
    };
    let remake = RelatedEntry {
        season_year: Some(2020),
        ..related(
            116006,
            "Dragon Quest: The Adventure of Dai",
            "Dragon Quest: Dai no Daibouken (2020)",
            "ALTERNATIVE",
            Some(100),
        )
    };
    let parent = one_episode_entry(&film, vec![original]);
    let run = |name: &str| -> Vec<String> {
        (1..=46)
            .map(|n| format!("[Group] {name} - {n:02} [1080p].mkv"))
            .chain(["[Group] Dragon Quest - Dai no Daibouken Buchiyabure!!.mkv".to_string()])
            .collect()
    };
    let bare = "Dragon Quest - Dai no Daibouken";
    let mut facts = in_seasons(&[(1520, 1), (116006, 1)]);
    let routed = |facts: &PackFacts, name: &str| {
        files_of(&detect_with(&run(name), &parent, facts), 1520).map(|(files, _)| files)
    };

    assert_eq!(routed(&facts, bare), Some(46));
    assert_eq!(routed(&facts, &format!("{bare} (1991)")), Some(46));
    assert_eq!(routed(&facts, &format!("{bare} (2020)")), None);
    // Known to share the name, both of them a first season.
    facts.relations.insert(1520, vec![remake]);
    assert_eq!(routed(&facts, bare), None);
    assert_eq!(routed(&facts, &format!("{bare} S01")), None);
}

/// Sekirei's second season has a name of its own, which its bare numbers are
/// read by once the first one's is known to be another.
#[test]
fn a_later_season_is_told_by_a_name_only_it_has() {
    let special = related(
        10298,
        "",
        "Sekirei: Pure Engagement - Kusano, Hajimete no Otsukai",
        "",
        Some(1),
    );
    let second = related(8074, "", "Sekirei: Pure Engagement", "PARENT", Some(13));
    let first = related(3230, "", "Sekirei", "PREQUEL", Some(12));
    let parent = one_episode_entry(&special, vec![second]);
    let files: Vec<String> = (1..=13)
        .map(|n| format!("[Group] Sekirei - Pure Engagement - {n:02} [1080p].mkv"))
        .chain(["[Group] Sekirei - Kusano, Hajimete no Otsukai.mkv".to_string()])
        .collect();
    let mut facts = in_seasons(&[(8074, 2), (3230, 1)]);

    assert_eq!(files_of(&detect_with(&files, &parent, &facts), 8074), None);
    facts.relations.insert(8074, vec![first]);
    assert_eq!(
        files_of(&detect_with(&files, &parent, &facts), 8074),
        Some((13, 0))
    );
}

/// AniList's Kaguya-sama OVA (125368), whose parent is season 2 (112641),
/// "Love is War?": the first season's name but for the question mark. In
/// real packs of both seasons and the OVA each season takes the files with its
/// tag, and those with none stay.
#[test]
fn a_first_seasons_files_are_not_a_second_season_of_the_same_name() {
    let mut ova = detail_with_titles(
        "",
        "Kaguya-sama wa Kokurasetai: Tensaitachi no Renai Zunousen OVA",
    );
    ova.id = 125368;
    ova.format = "OVA".to_string();
    ova.synonyms = vec!["Kaguya-sama: Love is War OVA".to_string()];
    let season_2 = related(
        112641,
        "Kaguya-sama: Love is War?",
        "Kaguya-sama wa Kokurasetai?: Tensaitachi no Renai Zunousen",
        "PARENT",
        Some(12),
    );
    let season_1 = related(
        101921,
        "Kaguya-sama: Love is War",
        "Kaguya-sama wa Kokurasetai: Tensaitachi no Renai Zunousen",
        "PREQUEL",
        Some(12),
    );
    let tagged =
        include_str!("../../../../tests/fixtures/pack-file-lists/nyaa-1504895-kaguya-sama.txt");
    let bare =
        include_str!("../../../../tests/fixtures/pack-file-lists/nyaa-1507919-kaguya-sama.txt");
    let mapped = in_seasons(&[(101921, 1), (112641, 2)]);
    // AniList down, and up (season 1 grafted on from season 2's own).
    let down = vec![season_2.clone()];
    let up = vec![season_2, season_1];
    for (list, relations, facts, expected) in [
        (tagged, &down, &PackFacts::default(), [None, None]),
        (tagged, &up, &PackFacts::default(), [None, None]),
        (tagged, &down, &mapped, [None, Some("S02E")]),
        (tagged, &up, &mapped, [Some("S01E"), Some("S02E")]),
        (bare, &down, &PackFacts::default(), [None, None]),
        (bare, &up, &PackFacts::default(), [None, None]),
        (bare, &down, &mapped, [None, None]),
        (bare, &up, &mapped, [None, None]),
    ] {
        let files: Vec<String> = list.lines().map(str::to_string).collect();
        ova.relations = relations.clone();
        let siblings = detect_with(&files, &ova, facts);
        for (id, named) in [101921, 112641].into_iter().zip(expected) {
            let routed = files_of(&siblings, id);
            assert_eq!(routed, named.map(|_| (12, 0)), "{id}: {}", files[0]);
            let taken = siblings.iter().filter(|s| s.anilist_id == id);
            for &i in taken.flat_map(|s| &s.file_indices) {
                assert!(files[i].contains(named.unwrap()), "{id}: {}", files[i]);
            }
        }
    }
}

/// `Boku no Hero Academia - 40` begins like "Boku no Hero Academia 4".
#[test]
fn a_number_that_begins_like_a_later_seasons_name_is_the_files_own() {
    let season = |id: i64, n: i32| {
        let title = format!("Boku no Hero Academia {n}");
        related(id, &title, &title, "SEQUEL", Some(25))
    };
    let mut parent = detail_with_titles("Boku no Hero Academia", "Boku no Hero Academia");
    parent.format = "TV".to_string();
    parent.id = 21459;
    parent.episodes = Some(13);
    parent.relations = vec![season(21856, 2), season(100166, 3), season(104276, 4)];
    let facts = PackFacts {
        sequels: HashMap::from([
            (21459, vec![21856]),
            (21856, vec![100166]),
            (100166, vec![104276]),
        ]),
        ..PackFacts::default()
    };
    let files: Vec<String> = (1..=88)
        .map(|n| format!("[Group] Boku no Hero Academia - {n:02} [BD 1080p].mkv"))
        .collect();
    let siblings = detect_with(&files, &parent, &facts);
    for (id, first) in [(21856, 14), (100166, 39), (104276, 64)] {
        assert_eq!(files_of(&siblings, id), Some((25, first - 1)), "{id}");
    }
    assert_eq!(siblings.len(), 3);
}
