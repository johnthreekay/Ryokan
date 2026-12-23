use std::collections::HashSet;

use crate::services::download_client::DownloadFile;
use crate::services::post_processing::{
    PackSeries, planned_sources, ready_wanted_video_indices, requires_episode_map_preflight,
    span_from_grab_episodes, validate_batch_episode_map, validate_batch_episode_map_with_anchors,
};
use crate::services::release_title::SeriesAnchors;

#[test]
fn accepts_unique_dot_delimited_complete_series_batch() {
    let files = vec![
        (
            0,
            42,
            None,
            0,
            "[Group] Dragon.Ball.001.V2.DVD.480p.mkv".to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "[Group] Dragon.Ball.002.V2.DVD.480p.mkv".to_string(),
        ),
        (
            2,
            42,
            None,
            0,
            "[Group] Dragon.Ball.153.DVD.480p.mkv".to_string(),
        ),
    ];
    assert!(validate_batch_episode_map(&files, &HashSet::new()).is_ok());
}

#[test]
fn unparseable_extras_are_skipped_without_failing_the_batch() {
    // NCOP/NCED/PV/CM/menu videos parse to `None`: absent from the plan,
    // without stranding the episodes beside them.
    let files = vec![
        (0, 42, None, 0, "Dragon.Ball.001.mkv".to_string()),
        (1, 42, None, 0, "Dragon.Ball.movie.mkv".to_string()),
        (
            2,
            42,
            None,
            0,
            "[Moozzi2] Anne of Green Gables [SP01] NCOP (BD 1440x1080 x.265 Flac).mkv".to_string(),
        ),
        (3, 42, None, 0, "Dragon.Ball.002.mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(plan.slots.contains_key(&0));
    assert!(plan.slots.contains_key(&3));
    assert!(!plan.slots.contains_key(&1));
    assert!(!plan.slots.contains_key(&2));
}

#[test]
fn files_under_an_extras_folder_take_no_slot() {
    // `Extras/Previews/Preview 01.mkv` must not tie with the real `- 01`.
    let files = vec![
        (
            0,
            42,
            None,
            0,
            "Show/[G] Show - 01 [BD 1080p].mkv".to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "Show/Extras/Previews/Preview 01.mkv".to_string(),
        ),
        (2, 42, None, 0, "Show/Extra/Preview/Ep. 1.mkv".to_string()),
        (
            3,
            42,
            None,
            0,
            "Show/[G] Show - 02 [BD 1080p].mkv".to_string(),
        ),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(plan.slots.contains_key(&0));
    assert!(plan.slots.contains_key(&3));
    assert!(!plan.slots.contains_key(&1));
    assert!(!plan.slots.contains_key(&2));
}

#[test]
fn a_special_under_an_extras_folder_is_still_a_special() {
    // OVAs beside the menus are specials, not dropped by the extras-folder
    // rule.
    let files = vec![
        (0, 42, None, 0, "Show/[G] Show - 01 [BD].mkv".to_string()),
        (
            1,
            42,
            None,
            0,
            "Show/Extras/[G] Show - OVA 01 [BD].mkv".to_string(),
        ),
        (2, 42, None, 0, "Show/Extras/Preview 01.mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::from([42])).unwrap();
    assert!(plan.slots.contains_key(&0));
    assert!(plan.specials.contains(&1));
    assert!(!plan.slots.contains_key(&2) && !plan.specials.contains(&2));
}

#[test]
fn non_positive_resolved_episode_is_skipped_without_failing_the_batch() {
    // E00, and a file on a sibling whose offset exceeds its number,
    // resolve non-positive: skipped, the rest kept.
    let files = vec![
        (0, 42, None, 0, "Show - 00 - Special.mkv".to_string()),
        (1, 42, None, 0, "Show - 01.mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(!plan.slots.contains_key(&0));
    assert!(plan.slots.contains_key(&1));
}

#[test]
fn rejects_duplicate_destination_within_batch() {
    let files = vec![
        (0, 42, None, 0, "Show.S01E01.first.mkv".to_string()),
        (1, 42, None, 0, "Show.S01E01.second.mkv".to_string()),
    ];
    let err = validate_batch_episode_map(&files, &HashSet::new()).unwrap_err();
    assert!(err.contains("mapped both"));
    assert!(err.contains("series 42 episode 1"));
    assert!(err.contains("no files were changed"));
}

#[test]
fn misclassified_multi_video_grab_still_rejects_duplicate_destination() {
    let is_batch = false;
    let files = vec![
        (0, 42, None, 0, "Show.S01E01.first.mkv".to_string()),
        (1, 42, None, 0, "Show.S01E01.second.mkv".to_string()),
    ];

    assert!(!is_batch);
    assert!(requires_episode_map_preflight(is_batch, files.len()));
    let err = validate_batch_episode_map(&files, &HashSet::new()).unwrap_err();
    assert!(err.contains("mapped both"));
    assert!(err.contains("series 42 episode 1"));
}

#[test]
fn same_episode_is_valid_when_routed_to_different_series() {
    let files = vec![
        (0, 42, None, 0, "Parent.S01E01.mkv".to_string()),
        (1, 43, None, 0, "Sibling.S01E01.mkv".to_string()),
    ];
    assert!(validate_batch_episode_map(&files, &HashSet::new()).is_ok());
}

#[test]
fn route_offsets_are_checked_against_final_episode_slot() {
    let files = vec![
        (0, 43, Some(12), 0, "Arc.S01E13.first.mkv".to_string()),
        (1, 43, Some(13), 0, "Arc.S01E14.second.mkv".to_string()),
    ];
    let err = validate_batch_episode_map(&files, &HashSet::new()).unwrap_err();
    assert!(err.contains("series 43 episode 1"));
}

#[test]
fn cumulative_offset_collision_is_rejected_before_import() {
    let files = vec![
        (0, 42, None, 12, "Show.S01E01.mkv".to_string()),
        (1, 42, None, 12, "Show.013.mkv".to_string()),
    ];
    let err = validate_batch_episode_map(&files, &HashSet::new()).unwrap_err();
    assert!(err.contains("series 42 episode 1"));
}

#[test]
fn incomplete_wanted_video_blocks_the_entire_batch() {
    let files = vec![
        DownloadFile {
            name: "Show.001.mkv".to_string(),
            size: 100,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "Show.002.mkv".to_string(),
            size: 100,
            progress: 0.5,
            wanted: true,
        },
    ];
    let err = ready_wanted_video_indices(&files).unwrap_err();
    assert!(err.contains("1 of 2 wanted video files are incomplete"));
}

#[test]
fn complete_unwanted_video_is_excluded_from_import_plan() {
    let files = vec![
        DownloadFile {
            name: "Show.001.mkv".to_string(),
            size: 100,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "Show.002.mkv".to_string(),
            size: 100,
            progress: 1.0,
            wanted: false,
        },
    ];
    assert_eq!(ready_wanted_video_indices(&files).unwrap(), vec![0]);
}

// ── Release-version preference ──────────────────────────────────────

#[test]
fn higher_release_version_wins_the_slot_and_supersedes_the_rest() {
    let files = vec![
        (0, 42, None, 0, "Show - 05 (720p).mkv".to_string()),
        (1, 42, None, 0, "Show - 05v2 (1080p).mkv".to_string()),
        (2, 42, None, 0, "Show - 06 (1080p).mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert_eq!(plan.slots.get(&1).map(|r| r.episode), Some(5));
    assert!(!plan.slots.contains_key(&0));
    assert_eq!(plan.superseded.get(&0), Some(&1));
    assert!(plan.slots.contains_key(&2));
    assert_eq!(plan.superseded.len(), 1);
}

#[test]
fn version_order_does_not_depend_on_file_order() {
    let files = vec![
        (0, 42, None, 0, "Show - 05v3 (1080p).mkv".to_string()),
        (1, 42, None, 0, "Show - 05 (1080p).mkv".to_string()),
        (2, 42, None, 0, "Show - 05v2 (1080p).mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(plan.slots.contains_key(&0));
    assert_eq!(plan.superseded.get(&1), Some(&0));
    assert_eq!(plan.superseded.get(&2), Some(&0));
}

#[test]
fn equal_versions_in_one_slot_still_fail_closed() {
    // Two v2s tie; the v1 underneath doesn't rescue the slot.
    let files = vec![
        (0, 42, None, 0, "Show - 05v2 (720p).mkv".to_string()),
        (1, 42, None, 0, "Show - 05v2 (1080p).mkv".to_string()),
        (2, 42, None, 0, "Show - 05 (480p).mkv".to_string()),
    ];
    let err = validate_batch_episode_map(&files, &HashSet::new()).unwrap_err();
    assert!(err.contains("mapped both"));
    assert!(err.contains("Show - 05v2 (720p).mkv"));
    assert!(err.contains("Show - 05v2 (1080p).mkv"));
    assert!(err.contains("no files were changed"));
}

#[test]
fn unversioned_duplicates_still_fail_closed() {
    let files = vec![
        (0, 42, None, 0, "Show - 05 (720p).mkv".to_string()),
        (1, 42, None, 0, "Show - 05 (1080p).mkv".to_string()),
    ];
    let err = validate_batch_episode_map(&files, &HashSet::new()).unwrap_err();
    assert!(err.contains("series 42 episode 5"));
}

#[test]
fn sxxexx_version_suffix_is_read_as_a_version() {
    let files = vec![
        (0, 42, None, 0, "Show.S01E10.1080p.mkv".to_string()),
        (1, 42, None, 0, "Show.S01E10v2.1080p.mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(plan.slots.contains_key(&1));
    assert_eq!(plan.superseded.get(&0), Some(&1));
}

// ── Non-episodic extras ─────────────────────────────────────────────

#[test]
fn corpus_pack_extras_are_skipped_without_failing_the_batch() {
    // Corpus packs: Erai-raws' `SP` / `07_5` recap and Moozzi2's `PV`
    // files must not take the E02 / E07 / E01 slots.
    let files = vec![
        (
            0,
            42,
            None,
            0,
            "[Erai-raws] 86 Eighty-Six Part 2 - 02 [480p][Multiple Subtitle][2E7DEB0E].mkv"
                .to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "[Erai-raws] 86 Eighty-Six Part 2 - 07 [480p][Multiple Subtitle][E9DFD7E8].mkv"
                .to_string(),
        ),
        (
            2,
            42,
            None,
            0,
            "[Erai-raws] 86 Eighty-Six Part 2 - 07_5 [480p][Multiple Subtitle][3CC7C577].mkv"
                .to_string(),
        ),
        (
            3,
            42,
            None,
            0,
            "[Erai-raws] 86 Eighty-Six Part 2 - SP [480p][Multiple Subtitle][FDBE49E5].mkv"
                .to_string(),
        ),
        (
            4,
            43,
            None,
            0,
            "[npz-Moozzi2] Runway De Waratte - 01 (US BD, sub-only, 1080p) [C30B6E41].mkv"
                .to_string(),
        ),
        (
            5,
            43,
            None,
            0,
            "[npz-Moozzi2] Runway De Waratte - Character PV 1 (US BD, 1080p) [E392C1D3].mkv"
                .to_string(),
        ),
        (
            6,
            43,
            None,
            0,
            "[npz-Moozzi2] Runway De Waratte - PV 1 (US BD, 1080p) [746B23B1].mkv".to_string(),
        ),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    let mut kept: Vec<usize> = plan.slots.keys().copied().collect();
    kept.sort_unstable();
    assert_eq!(kept, vec![0, 1, 4]);
    assert!(plan.superseded.is_empty());
}

// ── Multi-episode files ─────────────────────────────────────────────

#[test]
fn multi_episode_file_takes_every_slot_in_its_span() {
    let files = vec![
        (0, 42, None, 0, "Show - 01 (1080p).mkv".to_string()),
        (1, 42, None, 0, "Show - 02-03 (1080p).mkv".to_string()),
        (2, 42, None, 0, "Show - S01E04-E05.mkv".to_string()),
        (3, 42, None, 0, "Show - 06 (1080p).mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    let span = plan.slots.get(&1).expect("dash range planned");
    assert_eq!((span.episode, span.episode_last), (2, 3));
    let span = plan.slots.get(&2).expect("SxxExx range planned");
    assert_eq!((span.episode, span.episode_last), (4, 5));
    assert_eq!(plan.slots.len(), 4);
    assert!(plan.superseded.is_empty());
}

#[test]
fn single_beats_multi_on_a_shared_slot_at_equal_version() {
    // `02-03` and a lone `03` at the same version: the single wins, the
    // range file is skipped, and the pack does not fail.
    let files = vec![
        (0, 42, None, 0, "Show - 02-03 (1080p).mkv".to_string()),
        (1, 42, None, 0, "Show - 03 (1080p).mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(plan.slots.contains_key(&1));
    assert!(!plan.slots.contains_key(&0));
    assert_eq!(plan.superseded.get(&0), Some(&1));
}

#[test]
fn range_named_extra_beside_singles_does_not_fail_the_pack() {
    // `01`, `02` and `OVA 01-02`: the singles import, the OVA is skipped.
    let files = vec![
        (
            0,
            42,
            None,
            0,
            "[Group] Show - 01 (BD 1080p).mkv".to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "[Group] Show - 02 (BD 1080p).mkv".to_string(),
        ),
        (
            2,
            42,
            None,
            0,
            "[Group] Show - OVA 01-02 (BD 1080p).mkv".to_string(),
        ),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    let mut kept: Vec<usize> = plan.slots.keys().copied().collect();
    kept.sort_unstable();
    assert_eq!(kept, vec![0, 1]);
    assert_eq!(plan.superseded.get(&2), Some(&0));
}

#[test]
fn special_of_a_tv_series_is_set_aside_instead_of_colliding() {
    // `01` and `OVA 01`: for a TV entry the OVA is a special and takes no
    // slot. For an OVA entry the marker is part of its name, so the two
    // collide.
    let files = vec![
        (
            0,
            42,
            None,
            0,
            "[Group] Show - 01 (BD 1080p).mkv".to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "[Group] Show - OVA 01 (BD 1080p).mkv".to_string(),
        ),
        (
            2,
            42,
            None,
            0,
            "[Group] Show - OVA 02-03 (BD 1080p).mkv".to_string(),
        ),
    ];
    let tv: HashSet<i64> = [42].into_iter().collect();
    let plan = validate_batch_episode_map(&files, &tv).unwrap();
    let mut kept: Vec<usize> = plan.slots.keys().copied().collect();
    kept.sort_unstable();
    assert_eq!(kept, vec![0]);
    let mut specials: Vec<usize> = plan.specials.iter().copied().collect();
    specials.sort_unstable();
    assert_eq!(specials, vec![1, 2]);
    assert!(plan.superseded.is_empty());

    // A bare marker with no number is a special, and so is anything in a
    // pack's `Specials/` subfolder, even an unmarked `01`.
    let files2 = vec![
        (
            0,
            42,
            None,
            0,
            "pack/[Group] Show - 01 (BD 1080p).mkv".to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "pack/[Group] Show - OVA (BD 1080p).mkv".to_string(),
        ),
        (
            2,
            42,
            None,
            0,
            "pack/Specials/[Group] Show - 01 (BD 1080p).mkv".to_string(),
        ),
        (3, 42, None, 0, "pack/[Group] Show - S01OVA.mkv".to_string()),
        (
            4,
            42,
            None,
            0,
            "pack/[Group] Show - S01SP01.mkv".to_string(),
        ),
    ];
    let plan = validate_batch_episode_map(&files2, &tv).unwrap();
    let mut specials: Vec<usize> = plan.specials.iter().copied().collect();
    specials.sort_unstable();
    assert_eq!(specials, vec![1, 2, 3, 4]);
    assert_eq!(plan.slots.len(), 1);

    let err = validate_batch_episode_map(&files[..2], &HashSet::new()).unwrap_err();
    assert!(err.contains("no files were changed"), "{err}");
}

#[test]
fn two_ranges_on_one_slot_at_equal_version_fail_closed() {
    let files = vec![
        (0, 42, None, 0, "Show - 01-02 (1080p).mkv".to_string()),
        (1, 42, None, 0, "Show - 02-03 (1080p).mkv".to_string()),
    ];
    let err = validate_batch_episode_map(&files, &HashSet::new()).unwrap_err();
    assert!(err.contains("episode 2"), "{err}");
}

#[test]
fn a_superseded_range_frees_its_other_slots() {
    // `05-06v2` beats `05` on slot 5 but loses slot 6 to `06v3`, so it is
    // out as a whole; episode 5 must then come from `05`, not be lost.
    let files = vec![
        (0, 42, None, 0, "Show - 05-06v2 (1080p).mkv".to_string()),
        (1, 42, None, 0, "Show - 05 (1080p).mkv".to_string()),
        (2, 42, None, 0, "Show - 06v3 (1080p).mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(
        plan.slots.contains_key(&1),
        "episode 5 comes from the v1 single"
    );
    assert!(plan.slots.contains_key(&2));
    assert!(!plan.slots.contains_key(&0));
    assert_eq!(plan.superseded.get(&0), Some(&2));
    assert_eq!(plan.superseded.len(), 1);
}

#[test]
fn multi_episode_file_that_loses_one_slot_is_superseded_whole() {
    // A v2 single beats the range on slot 3, and the range is then not
    // imported for episode 2 either: a partial file import has no safe
    // shape.
    let files = vec![
        (0, 42, None, 0, "Show - 02-03 (1080p).mkv".to_string()),
        (1, 42, None, 0, "Show - 03v2 (1080p).mkv".to_string()),
    ];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(plan.slots.contains_key(&1));
    assert!(!plan.slots.contains_key(&0));
    assert_eq!(plan.superseded.get(&0), Some(&1));
}

#[test]
fn route_offset_shifts_the_whole_span() {
    // A sibling route with offset 12: the pack's `13-14` lands as the
    // sibling's E01-E02.
    let files = vec![(0, 43, Some(12), 0, "Show - 13-14 (1080p).mkv".to_string())];
    let plan = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    let span = plan.slots.get(&0).unwrap();
    assert_eq!((span.episode, span.episode_last), (1, 2));
}

#[test]
fn grab_episode_list_becomes_a_span_only_when_contiguous_and_short() {
    let span = span_from_grab_episodes(&[5, 6]).unwrap();
    assert_eq!((span.first, span.last), (5, 6));
    let span = span_from_grab_episodes(&[6, 5]).unwrap();
    assert_eq!((span.first, span.last), (5, 6));
    // A gap, or a run longer than one file holds, is a pack's list: it
    // says nothing about which episode one file is.
    assert!(span_from_grab_episodes(&[5, 7]).is_none());
    assert!(span_from_grab_episodes(&(1..=13).collect::<Vec<_>>()).is_none());
    assert!(span_from_grab_episodes(&(1..=7).collect::<Vec<_>>()).is_none());
    let span = span_from_grab_episodes(&(1..=6).collect::<Vec<_>>()).unwrap();
    assert_eq!((span.first, span.last), (1, 6));
    assert_eq!(
        span_from_grab_episodes(&[9]).map(|s| (s.first, s.last)),
        Some((9, 9))
    );
    assert!(span_from_grab_episodes(&[]).is_none());
}

#[test]
fn a_number_in_the_series_name_takes_no_slot() {
    // Without the series' names `Mob Psycho 100 (BD 1080p).mkv` reads as
    // episode 100; with them it is the name's own number and the file is
    // warn-skipped like any other unnumbered video.
    let files = vec![
        (
            0,
            42,
            None,
            0,
            "[G] Mob Psycho 100 - 01 (BD 1080p).mkv".to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "[G] Mob Psycho 100 - 02 (BD 1080p).mkv".to_string(),
        ),
        (
            2,
            42,
            None,
            0,
            "[G] Mob Psycho 100 (BD 1080p).mkv".to_string(),
        ),
    ];
    let without = validate_batch_episode_map(&files, &HashSet::new()).unwrap();
    assert!(without.slots.contains_key(&2));
    let anchors = [(42, SeriesAnchors::new(&["Mob Psycho 100"]))]
        .into_iter()
        .collect();
    let with = validate_batch_episode_map_with_anchors(
        &files,
        &HashSet::new(),
        &anchors,
        &Default::default(),
    )
    .unwrap();
    assert!(with.slots.contains_key(&0));
    assert!(with.slots.contains_key(&1));
    assert!(!with.slots.contains_key(&2));
}

/// A Steel Ball Run pack numbered from 1st STAGE (`01`-`12`) for 2nd - 3rd
/// STAGE (split offset 1). Read absolute, `02`-`12` are its episodes 1-11
/// and `01` is skipped as 1st STAGE's. With the either-reading `01` and
/// `02` would both be episode 1 and the pack would fail.
#[test]
fn a_split_part_pack_skips_the_earlier_part_and_imports_the_rest() {
    use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource};
    let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic);
    let files: Vec<(usize, i64, Option<i32>, Numbering, String)> = (1..=12)
        .map(|n| {
            (
                n as usize,
                7,
                None,
                sbr,
                format!("[Group] JoJo no Kimyou na Bouken - Steel Ball Run - {n:02} [1080p].mkv"),
            )
        })
        .collect();
    let plan = validate_batch_episode_map(&files, &HashSet::new()).expect("pack plans");
    assert!(!plan.slots.contains_key(&1), "1st STAGE's 01 takes no slot");
    for n in 2..=12usize {
        assert_eq!(
            plan.slots.get(&n).map(|r| r.episode),
            Some(n as i32 - 1),
            "file {n}"
        );
    }
    let either: Vec<(usize, i64, Option<i32>, i32, String)> = files
        .iter()
        .map(|(i, s, r, _, name)| (*i, *s, *r, 1, name.clone()))
        .collect();
    assert!(validate_batch_episode_map(&either, &HashSet::new()).is_err());
}

/// The same pack tagged as TVDB numbers it (season 6, 1st STAGE as
/// `S06E01`), for a split confirmed in TVDB season 6: those tags count on
/// from 1st STAGE. A tag of another season counts within it.
#[test]
fn a_split_part_reads_its_tvdb_season_tags_absolute() {
    use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource, TagSeason};
    let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
        .with_tag_season(Some(TagSeason {
            season: 6,
            prior: 1,
        }));
    let files: Vec<(usize, i64, Option<i32>, Numbering, String)> = (1..=12)
        .map(|n| {
            (
                n as usize,
                7,
                None,
                sbr,
                format!("[Group] JoJos Bizarre Adventure (2012) S06E{n:02} 1080p NF WEB-DL.mkv"),
            )
        })
        .chain(std::iter::once((
            13,
            7,
            None,
            sbr,
            "[Other] Steel Ball Run S01E11 [1080p].mkv".to_string(),
        )))
        .collect();
    let plan = validate_batch_episode_map(&files[..12], &HashSet::new()).expect("pack plans");
    assert!(!plan.slots.contains_key(&1), "S06E01 is 1st STAGE's");
    assert_eq!(plan.slots.get(&7).map(|r| r.episode), Some(6));
    assert_eq!(plan.slots.get(&12).map(|r| r.episode), Some(11));
    let other = validate_batch_episode_map(&files[12..], &HashSet::new()).expect("plans");
    assert_eq!(other.slots.get(&13).map(|r| r.episode), Some(11));
}

/// Auto-expand's parent route for a split part carries its offset, but the
/// import reads the part's routed files with its numbering: `S01E05` within
/// season 1, `S06E07` on from 1st STAGE, a bare `- 09` absolute. A
/// sibling's route keeps its fixed offset, as does an either-reading
/// parent's.
#[test]
fn a_split_parts_own_route_reads_tags_like_its_coverage() {
    use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource, TagSeason};
    use crate::services::post_processing::route_offset_for;
    let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
        .with_tag_season(Some(TagSeason {
            season: 6,
            prior: 1,
        }));
    assert_eq!(route_offset_for(Some((7, 1)), 7, sbr), None);
    assert_eq!(route_offset_for(Some((8, 3)), 7, sbr), Some(3));
    assert_eq!(route_offset_for(None, 7, sbr), None);
    assert_eq!(
        route_offset_for(Some((7, 0)), 7, Numbering::either(47)),
        Some(0)
    );
    let offset = route_offset_for(Some((7, 1)), 7, sbr);
    let files: Vec<(usize, i64, Option<i32>, Numbering, String)> = [
        "[Group] Steel Ball Run S01E05 [1080p].mkv",
        "[Group] Steel Ball Run S06E07 [1080p].mkv",
        "[Group] Steel Ball Run - 09 [1080p].mkv",
    ]
    .iter()
    .enumerate()
    .map(|(i, name)| (i, 7, offset, sbr, name.to_string()))
    .collect();
    let plan = validate_batch_episode_map(&files, &HashSet::new()).expect("plans");
    let slot = |i: usize| plan.slots.get(&i).map(|r| r.episode);
    assert_eq!(slot(0), Some(5));
    assert_eq!(slot(1), Some(6));
    assert_eq!(slot(2), Some(8));
}

/// The parent's route has one offset for a pack of several TVDB seasons of
/// one entry, and each season its own. A season that can't be read has none,
/// routed or not.
#[test]
fn a_later_seasons_tag_is_read_by_its_season_and_not_the_route() {
    use crate::services::numbering::{Numbering, SeasonReading};
    let read = Numbering::relative()
        .with_release_season(2, SeasonReading::From(-32))
        .and_then(|n| n.with_release_season(3, SeasonReading::From(-53)))
        .and_then(|n| n.with_release_season(4, SeasonReading::Unknown))
        .unwrap();
    for route in [Some(0), None] {
        let files: Vec<(usize, i64, Option<i32>, Numbering, String)> =
            ["S01E32", "S02E01", "S03E02", "S04E05", "- 09"]
                .iter()
                .enumerate()
                .map(|(i, tag)| (i, 7, route, read, format!("[Group] Show Title {tag}.mkv")))
                .collect();
        let plan = validate_batch_episode_map(&files, &HashSet::new()).expect("plans");
        let slots: Vec<_> = (0..5)
            .map(|i| plan.slots.get(&i).map(|r| r.episode))
            .collect();
        assert_eq!(slots, [Some(32), Some(33), Some(55), None, Some(9)]);
        assert_eq!(plan.skipped.keys().collect::<Vec<_>>(), [&3]);
    }
}

/// Leaving out a season that can't be read takes nothing that its files would
/// have failed: two seasons with an episode 1 each are refused as before,
/// whatever route the parent has. Without a number in common the rest lands.
#[test]
fn a_season_left_out_does_not_let_the_rest_of_a_refused_pack_in() {
    use crate::services::numbering::{Numbering, SeasonReading};
    let read = Numbering::relative()
        .with_release_season(2, SeasonReading::From(-32))
        .and_then(|n| n.with_release_season(3, SeasonReading::Unknown))
        .unwrap();
    for (tags, lands) in [
        (&["S01E01", "S02E02", "S03E01"][..], false),
        (&["S01E01", "S02E01", "S03E05"], false),
        (&["- 01", "S02E02", "S03E01"], false),
        (&["S01E01", "S02E02", "S03E05"], true),
        (&["S01E01", "S02E01"], true),
    ] {
        for route in [None, Some(-32), Some(0)] {
            let files: Vec<(usize, i64, Option<i32>, Numbering, String)> = tags
                .iter()
                .enumerate()
                .map(|(i, tag)| {
                    let route = route.filter(|route| *route == 0 || tag.starts_with("S02"));
                    (i, 7, route, read, format!("[Group] Show Title {tag}.mkv"))
                })
                .collect();
            let plan = validate_batch_episode_map(&files, &HashSet::new());
            assert_eq!(plan.is_ok(), lands, "{tags:?} {route:?}");
        }
    }
}

/// A season of another entry takes no slot in either reading of the pack, so
/// its `S01E01` is no second file for the series' `S02E14`. Nor is it one that
/// can't be read, whatever was made of its tags.
#[test]
fn another_entrys_season_never_refuses_a_pack() {
    use crate::services::numbering::{Numbering, OtherSeasons, SeasonReading, TagSeason};
    let a_later_part = Numbering::relative().with_tag_season(Some(TagSeason {
        season: 2,
        prior: 13,
    }));
    let one_entry = Numbering::relative().with_release_season(2, SeasonReading::From(-32));
    for (read, others, tags, slots) in [
        (
            a_later_part,
            1,
            ["S01E01", "S02E14", "S03E05"],
            [None, Some(1), None],
        ),
        (
            one_entry.unwrap(),
            3,
            ["S01E01", "S02E01", "S03E05"],
            [Some(1), Some(33), None],
        ),
    ] {
        let mut read = read.with_release_season(3, SeasonReading::Unknown).unwrap();
        read.other_seasons = OtherSeasons::all([others]);
        let files: Vec<(usize, i64, Option<i32>, Numbering, String)> = tags
            .iter()
            .enumerate()
            .map(|(i, tag)| (i, 7, None, read, format!("[Group] Show Title {tag}.mkv")))
            .collect();
        let plan = validate_batch_episode_map(&files, &HashSet::new()).expect("plans");
        assert_eq!(
            [0, 1, 2].map(|i| plan.slots.get(&i).map(|r| r.episode)),
            slots,
            "{tags:?}"
        );
    }
}

/// Only the videos the loop will import are probed ahead of it: not a
/// superseded version, a special, an unparsed extra or an unclaimed file.
#[test]
fn only_planned_claimed_files_are_probed_ahead() {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    let names = [
        "Show - 01.mkv",
        "Show - 02.mkv",
        "Show - 02v2.mkv",
        "Show - OVA 01.mkv",
        "Show - NCOP.mkv",
        "Show - 03.mkv",
    ];
    let files: Vec<DownloadFile> = names
        .iter()
        .map(|n| DownloadFile {
            name: format!("Pack/{n}"),
            size: 1,
            progress: 1.0,
            wanted: true,
        })
        .collect();
    let video_files: Vec<(usize, &DownloadFile)> = files.iter().enumerate().collect();
    let plan_input: Vec<(usize, i64, Option<i32>, i32, String)> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (i, 42, None, 0, n.to_string()))
        .collect();
    let plan = validate_batch_episode_map(&plan_input, &HashSet::from([42])).unwrap();
    let mut grab = crate::models::grabbed_torrents::GrabbedTorrent {
        id: 1,
        hash: "abc".to_string(),
        torrent_name: "Show - 01-02".to_string(),
        series_id: 42,
        episode_numbers: vec![1, 2],
        state: "pending".to_string(),
        grabbed_at: String::new(),
        is_batch: false,
        download_client_id: None,
        verification: None,
        misgrab_action: None,
        source_url: String::new(),
        indexer_id: None,
        respect_seed_rules: false,
    };
    let base = Path::new("/downloads");
    let picked = |grab: &crate::models::grabbed_torrents::GrabbedTorrent,
                  routes: &HashMap<usize, (i64, i32)>| {
        planned_sources(base, &video_files, &plan, grab, routes)
    };
    let at = |idx: usize| {
        (
            idx,
            PathBuf::from(format!("/downloads/Pack/{}", names[idx])),
        )
    };

    // Episodes 1 and 2 claimed: `- 01` and the v2 of `- 02`; `- 03` is a
    // stranger to this grab.
    assert_eq!(picked(&grab, &HashMap::new()), vec![at(0), at(2)]);
    // A routed file is claimed whatever the list says.
    assert_eq!(
        picked(&grab, &HashMap::from([(5, (43, 0))])),
        vec![at(0), at(2), at(5)]
    );
    // A batch claims every planned file, and still never the special,
    // the superseded `- 02` or the unparsed NCOP.
    grab.is_batch = true;
    assert_eq!(picked(&grab, &HashMap::new()), vec![at(0), at(2), at(5)]);
}

// ── A pack read as a whole ──────────────────────────────────────────

use crate::services::numbering::Numbering;

const MOB: i64 = 25;

fn bare_pack(title: &str, numbers: std::ops::RangeInclusive<i32>, offset: i32) -> Vec<PackFile> {
    numbers
        .map(|n| {
            (
                n as usize,
                MOB,
                None,
                Numbering::either(offset),
                format!("[Group] {title} - {n:02} [1080p][Multiple Subtitle].mkv"),
            )
        })
        .collect()
}

type PackFile = (usize, i64, Option<i32>, Numbering, String);

fn plan_with(
    files: &[PackFile],
    facts: PackSeries,
) -> Result<crate::services::post_processing::BatchPlan, String> {
    validate_batch_episode_map_with_anchors(
        files,
        &HashSet::from([MOB]),
        &Default::default(),
        &[(MOB, facts)].into_iter().collect(),
    )
}

fn count(episode_count: i32) -> PackSeries {
    PackSeries {
        episode_count,
        ..PackSeries::default()
    }
}

fn episode_of(plan: &crate::services::post_processing::BatchPlan, file: usize) -> Option<i32> {
    plan.slots
        .get(&file)
        .map(|slot| slot.episodes().next().unwrap())
}

/// Mob Psycho 100 II: 13 episodes after a 12-episode first season. In its
/// own `01` to `13` pack, `13` is its episode 13, not absolute 13 (its
/// episode 1, where `01` already is).
#[test]
fn a_sequels_own_pack_longer_than_its_offset_reads_relative() {
    let files = bare_pack("Mob Psycho 100 II", 1..=13, 12);
    let plan = plan_with(&files, count(13)).unwrap();
    for n in 1..=13 {
        assert_eq!(episode_of(&plan, n as usize), Some(n), "file {n:02}");
    }
    // Part of it, too: `13` beside `05` is no episode 1.
    let files = bare_pack("Mob Psycho 100 II", 5..=13, 12);
    let plan = plan_with(&files, count(13)).unwrap();
    assert_eq!(episode_of(&plan, 13), Some(13));
    assert_eq!(episode_of(&plan, 5), Some(5));
}

/// The same sequel numbered on from the first season still reads
/// absolute.
#[test]
fn a_sequels_pack_numbered_on_from_the_first_season_still_reads_absolute() {
    let files = bare_pack("Mob Psycho 100", 13..=25, 12);
    let plan = plan_with(&files, count(13)).unwrap();
    assert_eq!(episode_of(&plan, 13), Some(1));
    assert_eq!(episode_of(&plan, 25), Some(13));
}

/// Both seasons numbered through, grabbed for the second: the numbers
/// don't fit the series as its own, so the pack fails closed.
#[test]
fn a_pack_numbered_through_two_seasons_is_not_read_as_one_series() {
    let files = bare_pack("Mob Psycho 100", 1..=25, 12);
    assert!(plan_with(&files, count(13)).is_err());
    // And with no count to go by, the same.
    let files = bare_pack("Mob Psycho 100 II", 1..=13, 12);
    assert!(plan_with(&files, count(0)).is_err());
}

/// A pack of the sequel and the season after it, numbered through from
/// the first season: `13` to `25` are this series', `26` to `37` the next
/// one's and are left alone.
#[test]
fn a_run_past_the_series_last_episode_is_another_entrys() {
    let files = bare_pack("Mob Psycho 100", 13..=37, 12);
    let plan = plan_with(&files, count(13)).unwrap();
    assert_eq!(episode_of(&plan, 13), Some(1));
    assert_eq!(episode_of(&plan, 25), Some(13));
    for n in 26..=37 {
        assert_eq!(episode_of(&plan, n as usize), None, "file {n}");
        assert!(plan.skipped.contains_key(&(n as usize)), "file {n}");
    }
}

/// A file or two past the end is the disc's own: a split episode, an
/// OVA numbered on.
#[test]
fn a_few_files_past_the_end_still_land() {
    let files = bare_pack("Show", 1..=14, 0);
    let plan = plan_with(&files, count(12)).unwrap();
    assert_eq!(episode_of(&plan, 13), Some(13));
    assert_eq!(episode_of(&plan, 14), Some(14));
    assert!(plan.skipped.is_empty());
}

fn tagged(idx: usize, name: &str) -> PackFile {
    (idx, MOB, None, Numbering::relative(), name.to_string())
}

/// A season 2 pack grabbed for a series that can only be a first season:
/// `S02E01` is not its episode 1.
#[test]
fn a_later_seasons_tag_is_no_episode_of_a_first_season() {
    let first_season = PackSeries {
        episode_count: 24,
        first_season_only: true,
        ..PackSeries::default()
    };
    let files = vec![
        tagged(0, "[Judas] Kaiji - S02E01.mkv"),
        tagged(1, "[Judas] Kaiji - S02E02.mkv"),
    ];
    let plan = plan_with(&files, first_season.clone()).unwrap();
    assert!(plan.slots.is_empty(), "{:?}", plan.slots);
    assert_eq!(plan.skipped.len(), 2);

    // Both seasons in one pack: the first lands, the second is left.
    let files = vec![
        tagged(0, "[Judas] Kaiji - S01E01.mkv"),
        tagged(1, "[Judas] Kaiji - S02E01.mkv"),
    ];
    let plan = plan_with(&files, first_season).unwrap();
    assert_eq!(episode_of(&plan, 0), Some(1));
    assert_eq!(episode_of(&plan, 1), None);

    // A series that may be a later season keeps reading a tag within
    // its season.
    let plan = plan_with(&files[1..], count(24)).unwrap();
    assert_eq!(episode_of(&plan, 1), Some(1));
}

/// Creditless openings and endings in a pack's `Specials/` folder are
/// extras, not specials taking the real OVA's `S00E01`.
#[test]
fn an_extra_in_a_packs_specials_folder_is_no_special() {
    let files = vec![
        tagged(0, "Specials/[Group] Sousou no Frieren - NCED.mkv"),
        tagged(1, "Specials/[Group] Sousou no Frieren - NCOP1.mkv"),
        tagged(2, "Specials/[Group] Sousou no Frieren - PV.mkv"),
        tagged(3, "Specials/[Group] Sousou no Frieren - OVA.mkv"),
        tagged(4, "Specials/[Group] Sousou no Frieren - S00E02.mkv"),
        tagged(5, "[Group] Sousou no Frieren - S01E07.mkv"),
    ];
    let plan = plan_with(&files, count(28)).unwrap();
    assert_eq!(plan.specials, HashSet::from([3, 4]));
    assert_eq!(plan.slots.keys().copied().collect::<Vec<_>>(), vec![5]);
}

/// The number glued onto the label, the label alone with no show's name
/// beside it, and a version after the number: still extras.
#[test]
fn an_extra_with_a_glued_number_is_no_special_either() {
    let extras = [
        "Specials/[Group] Sousou no Frieren - PV2.mkv",
        "Specials/PV2.mkv",
        "Specials/[Group] PV2 [1080p].mkv",
        "Specials/PV.mkv",
        "Specials/OP1.mkv",
        "Specials/CM01v2 (1080p).mkv",
        "Specials/Sousou no Frieren - PV2v2.mkv",
        "Specials/Sousou no Frieren - Trailer2.mkv",
        "Specials/Sousou no Frieren - TV-CM2.mkv",
    ];
    let files: Vec<_> = extras
        .iter()
        .enumerate()
        .map(|(i, name)| tagged(i, name))
        .collect();
    let plan = plan_with(&files, count(28)).unwrap();
    assert_eq!(
        plan.specials.iter().map(|i| extras[*i]).collect::<Vec<_>>(),
        Vec::<&str>::new()
    );
    assert!(plan.slots.is_empty(), "{:?}", plan.slots);

    // A special is still one, whatever its title is.
    let specials = [
        "Specials/OVA.mkv",
        "Specials/Sousou no Frieren - OVA2.mkv",
        "Specials/Sousou no Frieren - S00E05 - PV2.mkv",
        "Specials/Mini Anime 02.mkv",
    ];
    let files: Vec<_> = specials
        .iter()
        .enumerate()
        .map(|(i, name)| tagged(i, name))
        .collect();
    let plan = plan_with(&files, count(28)).unwrap();
    assert_eq!(plan.specials, HashSet::from([0, 1, 2, 3]));
}

fn in_folder(idx: usize, folder: &str, n: i32) -> PackFile {
    let name = format!("[Group][Show Title][{n:02}][1080P].mkv");
    let path = if folder.is_empty() {
        format!("Pack/{name}")
    } else {
        format!("Pack/{folder}/{name}")
    };
    (idx, MOB, None, Numbering::relative(), path)
}

fn volume(lo: i32, hi: i32) -> PackSeries {
    PackSeries {
        episode_count: 28,
        release_span: Some((lo, hi)),
        ..PackSeries::default()
    }
}

/// A volume pack titled `21-24` with the disc's mini-anime `09` and `10`
/// in a folder of their own: the shorts take no slot of the series.
#[test]
fn a_volume_packs_other_work_in_its_own_folder_takes_no_slot() {
    let files = vec![
        in_folder(0, "Mini", 9),
        in_folder(1, "Mini", 10),
        in_folder(2, "", 21),
        in_folder(3, "", 22),
        in_folder(4, "", 23),
        in_folder(5, "", 24),
    ];
    let plan = plan_with(&files, volume(21, 24)).unwrap();
    for (file, ep) in [(2, 21), (3, 22), (4, 23), (5, 24)] {
        assert_eq!(episode_of(&plan, file), Some(ep), "file {file}");
    }
    for file in [0, 1] {
        assert_eq!(episode_of(&plan, file), None, "file {file}");
        assert!(plan.skipped.contains_key(&file), "file {file}");
    }

    // The same pack's episodes split over disc folders: still apart.
    let files = vec![
        in_folder(0, "Mini", 9),
        in_folder(1, "Disc 1", 21),
        in_folder(2, "Disc 2", 23),
    ];
    let plan = plan_with(&files, volume(21, 24)).unwrap();
    assert_eq!(episode_of(&plan, 0), None);
    assert_eq!(episode_of(&plan, 1), Some(21));
    assert_eq!(episode_of(&plan, 2), Some(23));
}

/// A file numbered past the title's run beside its episodes (a disc's
/// unaired `13` after `01-12`) is the pack's own and still lands, as does
/// every file of a pack whose title names no episode.
#[test]
fn a_file_outside_the_titles_run_beside_its_episodes_still_lands() {
    let files = vec![
        in_folder(0, "", 11),
        in_folder(1, "", 12),
        in_folder(2, "", 13),
    ];
    let plan = plan_with(&files, volume(1, 12)).unwrap();
    assert_eq!(episode_of(&plan, 2), Some(13));
    assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);

    let files = vec![in_folder(0, "Mini", 9), in_folder(1, "", 21)];
    let mut untitled = volume(0, 0);
    untitled.release_span = None;
    let plan = plan_with(&files, untitled).unwrap();
    assert_eq!(episode_of(&plan, 0), Some(9));
    assert_eq!(episode_of(&plan, 1), Some(21));

    // No file inside the run at all: nothing to set the others apart from.
    let files = vec![in_folder(0, "Season 2", 1), in_folder(1, "Season 2", 2)];
    let plan = plan_with(&files, volume(13, 24)).unwrap();
    assert_eq!(episode_of(&plan, 0), Some(1));
    assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
}

/// The first season's names, episode count and place, as the import knows
/// them.
fn plan_for_a_first_season(
    paths: &[&str],
    names: &[&str],
    episode_count: i32,
) -> Result<crate::services::post_processing::BatchPlan, String> {
    let files: Vec<PackFile> = paths
        .iter()
        .enumerate()
        .map(|(idx, path)| tagged(idx, path))
        .collect();
    validate_batch_episode_map_with_anchors(
        &files,
        &HashSet::from([MOB]),
        &[(MOB, SeriesAnchors::new(names))].into_iter().collect(),
        &[(
            MOB,
            PackSeries {
                episode_count,
                first_season_only: true,
                ..PackSeries::default()
            },
        )]
        .into_iter()
        .collect(),
    )
}

/// `[ShafinKun] Mob Psycho 100 Complete [S01-S03 + OVA]` as it lies on disk,
/// grabbed for the first season: each season counts from 1, and the shorts
/// are tagged as a first season's.
#[test]
fn a_complete_packs_other_seasons_and_shorts_take_no_slot_of_the_first() {
    let mut paths: Vec<String> = Vec::new();
    for n in 1..=12 {
        paths.push(format!(
            "Mob Psycho 100 (Season 1) [2016]/[ShafinKun] Mob Psycho 100 - {n:02} 720p BD Dual Audio HEVC.mkv"
        ));
    }
    for n in 1..=13 {
        paths.push(format!(
            "Mob Psycho 100 (Season 2) [2019]/[ShafinKun] Mob Psycho 100 S2 - {n:02} 720p Dual Audio x265.mkv"
        ));
    }
    for n in 1..=12 {
        paths.push(format!(
            "Mob Psycho 100 (Season 3) [2022]/[ShafinKun] Mob Psycho 100 III - {n} 720p Dual Audio.mkv"
        ));
    }
    for n in [1, 2, 4, 5, 6] {
        paths.push(format!(
            "Mob Psycho Mini (2016)/[Judas] Mob Psycho Mini - S01E{n:02}.mkv"
        ));
    }
    paths.push("OVA (2019)/[Judas] Mob Psycho 100 - OVA.mkv".to_string());
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();

    let plan = plan_for_a_first_season(&paths, &["Mob Psycho 100"], 12).unwrap();
    for n in 1..=12 {
        assert_eq!(episode_of(&plan, n - 1), Some(n as i32), "{}", paths[n - 1]);
    }
    assert_eq!(plan.slots.len(), 12);
    assert_eq!(plan.skipped.len(), 13 + 12 + 5);
    assert_eq!(plan.specials, HashSet::from([42]));
}

/// `Overlord S1-S3 (UnOfficial Batch) - [HorribleSubs]`: the season stands
/// in the name as a numeral.
#[test]
fn seasons_told_by_a_numeral_take_no_slot_of_the_first() {
    let paths = [
        "Season 01/[HorribleSubs] OverLord - 01 [1080p].mkv",
        "Season 01/[HorribleSubs] OverLord - 02 [1080p].mkv",
        "Season 02/[HorribleSubs] Overlord II - 01 [1080p].mkv",
        "Season 02/[HorribleSubs] Overlord II - 02 [1080p].mkv",
        "Season 03/[HorribleSubs] Overlord III - 01 [1080p].mkv",
        "Season 03/[HorribleSubs] Overlord III - 14 [1080p].mkv",
    ];
    let plan = plan_for_a_first_season(&paths, &["Overlord"], 13).unwrap();
    assert_eq!(episode_of(&plan, 0), Some(1));
    assert_eq!(episode_of(&plan, 1), Some(2));
    assert_eq!(plan.slots.len(), 2);
    assert_eq!(plan.skipped.len(), 4);
}

/// What the two rules must not reach: a pack that cannot be told apart
/// still fails before anything is changed, and an entry of two seasons
/// keeps both.
#[test]
fn a_pack_whose_files_cannot_be_told_apart_still_fails_whole() {
    // Two files of one name and number, in two folders.
    let paths = [
        "A/[Group] Show Title - 01 [1080p].mkv",
        "B/[Group] Show Title - 01 [1080p].mkv",
    ];
    assert!(plan_for_a_first_season(&paths, &["Show Title"], 12).is_err());
    // Another name in the same folder.
    let paths = [
        "[Group] Show Title - 01 [1080p].mkv",
        "[Group] Show Title - 02 [1080p].mkv",
        "[Group] Show Title Mini - 01 [1080p].mkv",
    ];
    assert!(plan_for_a_first_season(&paths, &["Show Title"], 12).is_err());
    // The series under a name its titles don't list: the few files that say
    // the listed one are not taken for it.
    let paths = [
        "[Group] Sho Taitoru - 01 [1080p].mkv",
        "[Group] Sho Taitoru - 02 [1080p].mkv",
        "TV/[Group] Show Title - 01 [1080p].mkv",
    ];
    assert!(plan_for_a_first_season(&paths, &["Show Title"], 12).is_err());
    // Two later seasons, with nothing of the first.
    let paths = [
        "Season 2/[Group] Show Title - 01 [1080p].mkv",
        "Season 3/[Group] Show Title - 01 [1080p].mkv",
    ];
    assert!(plan_for_a_first_season(&paths, &["Show Title"], 12).is_err());

    let paths = [
        "Season 1/[Group] Show Title - 12 [1080p].mkv",
        "Season 2/[Group] Show Title - 13 [1080p].mkv",
        "Season 2/[Group] Show Title - 24 [1080p].mkv",
    ];
    let plan = plan_for_a_first_season(&paths, &["Show Title"], 24).unwrap();
    assert_eq!(episode_of(&plan, 1), Some(13));
    assert_eq!(episode_of(&plan, 2), Some(24));
}

/// A series that may be a later season keeps failing on such a pack: the
/// files that say no season can be the first season's.
#[test]
fn a_complete_pack_for_a_later_season_still_fails_whole() {
    let files = vec![
        tagged(0, "[Group] Show Title - 01 [1080p].mkv"),
        tagged(1, "[Group] Show Title S2 - 01 [1080p].mkv"),
    ];
    assert!(plan_with(&files, count(13)).is_err());
}

/// The plan for a pack of `names` grabbed for the TV series `show`.
fn plan_for_show(
    show: &str,
    names: &[&str],
) -> Result<crate::services::post_processing::BatchPlan, String> {
    let files: Vec<PackFile> = names
        .iter()
        .enumerate()
        .map(|(idx, name)| (idx, MOB, None, 0.into(), name.to_string()))
        .collect();
    validate_batch_episode_map_with_anchors(
        &files,
        &HashSet::from([MOB]),
        &[(MOB, SeriesAnchors::new(&[show]))].into_iter().collect(),
        &Default::default(),
    )
}

/// Real disc packs whose extras are numbered from 1 beside the episodes. An
/// extra read as an episode ties with the real one, which fails the whole
/// pack and blocklists the release.
#[test]
fn a_disc_packs_numbered_extras_take_no_episode() {
    // The show, its episodes, and what the pack holds beside them.
    let packs: &[(&str, &[&str], &[&str])] = &[
        (
            "2.5 Dimensional Seduction",
            &[
                "[RUBaDUB][1080p] 2.5 Dimensional Seduction - 01 [BD x265 10bit Dual Audio AC3][CF1401CD].mkv",
                "[RUBaDUB][1080p] 2.5 Dimensional Seduction - 02 [BD x265 10bit Dual Audio AC3][E1179BCC].mkv",
            ],
            &[
                "[RUBaDUB][1080p] 2.5 Dimensional Seduction - Clean Closing 1 [BD x265 10bit AC3][3E7BA672].mkv",
                "[RUBaDUB][1080p] 2.5 Dimensional Seduction - Clean Closing 2 [BD x265 10bit AC3][0FBD989E].mkv",
                "[RUBaDUB][1080p] 2.5 Dimensional Seduction - Clean Opening 1 [BD x265 10bit AC3][AED2BA09].mkv",
                "[RUBaDUB][1080p] 2.5 Dimensional Seduction - Menu 1 [BD x265 10bit AC3][60205F89].mkv",
            ],
        ),
        (
            "City Hunter 2",
            &[
                "[RUBaDUB][1080p] City Hunter 2 - 17 [BD x265 10bit SUB AC3][0B986E9D].mkv",
                "[RUBaDUB][1080p] City Hunter 2 - 18 [BD x265 10bit SUB AC3][61BA425B].mkv",
            ],
            &[
                "[RUBaDUB][1080p] City Hunter 2 - 18 Storyboards [BD x265 10bit SUB AC3][36DD8911].mkv",
            ],
        ),
        (
            "SK8 the Infinity",
            &[
                "[Commie] SK8 the Infinity - 01 [BD 720p AAC] [A10DC668].mkv",
                "[Commie] SK8 the Infinity - 02 [BD 720p AAC] [E122E209].mkv",
            ],
            &[
                "[Commie] SK8 the Infinity - Episode 1 Preview [BD 720p AAC] [7ED71CEE].mkv",
                "[Commie] SK8 the Infinity - Eyecatch 1 [BD 720p AAC] [1B14C9F6].mkv",
                "[Commie] SK8 the Infinity - Eyecatch 2 [BD 720p AAC] [427500F6].mkv",
            ],
        ),
        (
            "Togainu no Chi",
            &["[izu & MiraiAnime] Togainu no Chi - 01 (DVD) [123C5597].mkv"],
            &[
                "[izu & MiraiAnime] Togainu no Chi - NCOP (DVD) [D2F50860].mkv",
                "[izu & MiraiAnime] Togainu no Chi - Promotion Video 1 (DVD) [7037EB45].mkv",
            ],
        ),
        (
            "Yandere Dark Elf",
            &[
                "[RUBaDUB][1080p] Yandere Dark Elf - 01 [BD x265 10bit Dual Audio AC3][A7ADA000].mkv",
            ],
            &[
                "[RUBaDUB][1080p] Yandere Dark Elf - Actor Interview 01 [BD x265 10bit Sub AC3][0E37E910].mkv",
                "[RUBaDUB][1080p] Yandere Dark Elf - Omake Short 01 [BD x265 10bit Sub AC3][0B398985].mkv",
            ],
        ),
        (
            "RWBY Hyousetsu Teikoku",
            &["[IrizaRaws] RWBY Hyousetsu Teikoku - 03 (BDRip 1920x1080 x264 10bit FLAC).mkv"],
            &[
                "NC Ver/[IrizaRaws] RWBY Hyousetsu Teikoku - 03 NC Ver (BDRip 1920x1080 x264 10bit FLAC).mkv",
            ],
        ),
    ];
    for (show, episodes, extras) in packs {
        // The extras first: the order in the torrent must not matter.
        let names: Vec<&str> = extras.iter().chain(*episodes).copied().collect();
        let plan = plan_for_show(show, &names).unwrap_or_else(|e| panic!("{show}: {e}"));
        let landed: HashSet<&str> = plan.slots.keys().map(|idx| names[*idx]).collect();
        assert_eq!(landed, episodes.iter().copied().collect(), "{show}");
        assert!(
            plan.superseded.is_empty() && plan.specials.is_empty(),
            "{show}"
        );
    }
}

/// The shorts in a real pack's `SP/` or `Special/` count on their own: `07`
/// there is not the show's 7, nor is `01` its missing episode 1.
#[test]
fn a_packs_folder_of_shorts_takes_no_episode() {
    let packs: &[(&str, &str, &[&str])] = &[
        (
            "Kusuriya no Hitorigoto",
            "[Beatrice-Raws] Kusuriya no Hitorigoto 07 [BDRip 1920x1080 HEVC TrueHD].mkv",
            &[
                "SP/[Beatrice-Raws] Maomao no Hitorigoto 01 [BDRip 1920x1080 HEVC TrueHD].mkv",
                "SP/[Beatrice-Raws] Maomao no Hitorigoto 07 [BDRip 1920x1080 HEVC TrueHD].mkv",
            ],
        ),
        (
            "Toaru Majutsu no Index",
            "(Hi10)_To_Aru_Majutsu_no_Index_-_01_(BD_720p).mkv",
            &["Special/(Hi10)_To_Aru_Majutsu_no_Index-tan_-_01_(480p)_(Eclipse).mkv"],
        ),
        (
            "Fate/Zero",
            "(Hi10)_Fate_Zero_-_01_(BD_720p)_(Baal).mkv",
            &[
                "Special/(Hi10)_Fate_Zero_Einzbern_Consultation_Room_Special_-_01_(BD_720p)_(UTW)_(FB5081A4).mkv",
            ],
        ),
    ];
    for (show, episode, shorts) in packs {
        let names: Vec<&str> = shorts.iter().chain([episode]).copied().collect();
        let plan = plan_for_show(show, &names).unwrap_or_else(|e| panic!("{show}: {e}"));
        let landed: Vec<usize> = plan.slots.keys().copied().collect();
        assert_eq!(landed, [shorts.len()], "{show}");
        // Left behind and named in the log, not deleted with a finished pack.
        assert_eq!(plan.skipped.len(), shorts.len(), "{show}");
    }
    // One whose name says it is a special is filed as one.
    let plan = plan_for_show(
        "Show Name",
        &[
            "[Group] Show Name - 01 [BD 1080p].mkv",
            "SP/[Group] Show Name - OVA 01 [BD 1080p].mkv",
        ],
    )
    .unwrap();
    assert_eq!(plan.slots.keys().collect::<Vec<_>>(), [&0]);
    assert_eq!(plan.specials, HashSet::from([1]));
}

/// A volume's extras have no episode of the same number beside them, so no
/// tie keeps them from being filed as the season's first episodes.
#[test]
fn a_volumes_numbered_extras_are_not_the_first_episodes() {
    let plan = plan_for_show(
        "Yandere Dark Elf",
        &[
            "[RUBaDUB][1080p] Yandere Dark Elf - 11 [BD x265 10bit Dual Audio AC3].mkv",
            "[RUBaDUB][1080p] Yandere Dark Elf - 12 [BD x265 10bit Dual Audio AC3].mkv",
            "[RUBaDUB][1080p] Yandere Dark Elf - Omake Short 01 [BD x265 10bit Sub AC3][0B398985].mkv",
            "[RUBaDUB][1080p] Yandere Dark Elf - Clean Closing 1 [BD x265 10bit AC3].mkv",
        ],
    )
    .unwrap();
    assert_eq!(
        plan.slots.keys().copied().collect::<HashSet<_>>(),
        HashSet::from([0, 1])
    );
}

/// `Movie 01` in a season's pack is no episode 1 and no extra either. It is
/// `skipped`, which keeps the download.
#[test]
fn a_numbered_film_packed_with_its_season_is_left_and_not_dropped() {
    let packs: &[(&str, &[&str], &[&str])] = &[
        (
            "Steins;Gate",
            &[
                "[Judas] Steins;Gate - S01E01.mkv",
                "[Judas] Steins;Gate - S01E02.mkv",
            ],
            &["[Judas] Steins;Gate - Movie 01 - Load Region of Deja Vu.mkv"],
        ),
        (
            "Natsume's Book of Friends",
            &[
                "S01/S01E01 - The Cat and the Book of Friends.mkv",
                "S01/S01E02 - The Dew God's Small Shrine.mkv",
            ],
            &[
                "Movie 1 - Ephemeral Bond.mkv",
                "Movie 2 - The Waking Rock and the Strange Visitor.mkv",
            ],
        ),
        (
            "Show Name",
            &["[Group] Show Name - 01.mkv"],
            &["[Group] Show Name Movies 01.mkv"],
        ),
    ];
    for (show, episodes, films) in packs {
        let names: Vec<&str> = films.iter().chain(*episodes).copied().collect();
        let plan = plan_for_show(show, &names).unwrap_or_else(|e| panic!("{show}: {e}"));
        let landed: HashSet<&str> = plan.slots.keys().map(|idx| names[*idx]).collect();
        assert_eq!(landed, episodes.iter().copied().collect(), "{show}");
        let left: HashSet<&str> = plan.skipped.keys().map(|idx| names[*idx]).collect();
        assert_eq!(left, films.iter().copied().collect(), "{show}");
    }

    // A film's own extras are extras, and an episode about one is an episode.
    let plan = plan_for_show(
        "Show Name",
        &[
            "[Group] Show Name - Movie 01 PV.mkv",
            "[Group] Show Name The Movie - Trailer 1.mkv",
            "[Group] Show Name - NCOP (Movie Version).mkv",
            "Extras/[Group] Show Name Movie Greeting.mkv",
            "[Group] Show Name - 07 - Movie Night.mkv",
        ],
    )
    .unwrap();
    assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);
    assert_eq!(episode_of(&plan, 4), Some(7));
}

/// A label in an episode's own title, or in the show's name, is none.
#[test]
fn an_episode_titled_like_an_extra_still_lands() {
    let names = [
        "[Group] Show Name - 04 Storyboards [BD 1080p].mkv",
        "[Group] Show Name - 05 - The Interview [BD 1080p].mkv",
        "[Group] Show Name - 06 - Closing Time [BD 1080p].mkv",
        "Show Name - S01E07 - Omake 1.mkv",
    ];
    let plan = plan_for_show("Show Name", &names).unwrap();
    let landed: Vec<Option<i32>> = (0..names.len()).map(|i| episode_of(&plan, i)).collect();
    assert_eq!(landed, [Some(4), Some(5), Some(6), Some(7)]);

    let plan = plan_for_show("Love Live!", &["[Group] Love Live! 05 [BD 1080p].mkv"]).unwrap();
    assert_eq!(episode_of(&plan, 0), Some(5));
}
