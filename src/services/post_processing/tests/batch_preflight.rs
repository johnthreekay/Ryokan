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
            "[SoM] Dragon.Ball.001.V2.DVD.480p.mkv".to_string(),
        ),
        (
            1,
            42,
            None,
            0,
            "[SoM] Dragon.Ball.002.V2.DVD.480p.mkv".to_string(),
        ),
        (
            2,
            42,
            None,
            0,
            "[SoM] Dragon.Ball.153.DVD.480p.mkv".to_string(),
        ),
    ];
    assert!(validate_batch_episode_map(&files, &HashSet::new()).is_ok());
}

#[test]
fn unparseable_extras_are_skipped_without_failing_the_batch() {
    // Real packs routinely ship NCOP/NCED/PV/CM/menu videos that parse to
    // `None` by design. They must be absent from the plan (the import loop
    // warn-skips them) without stranding the parseable siblings.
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
    // A BD pack's `Extras/Previews/Preview 01.mkv` read as episode 1 and
    // tied with the real `- 01`, failing the whole pack.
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
    // BD packs keep OVAs beside the menus; a TV series files them under
    // `Specials/`, so the extras-folder rule must not drop them.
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
    // E00 specials (and files landing on a sibling whose offset exceeds
    // their own number) resolve non-positive; skip them, keep the rest.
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

// ── Release-version preference (issue #204) ─────────────────────────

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

// ── Non-episodic extras (issue #203) ────────────────────────────────

#[test]
fn corpus_pack_extras_are_skipped_without_failing_the_batch() {
    // The two real packs from the pinned corpus that used to fail closed:
    // Erai-raws' `SP` / `07_5` recap and Moozzi2's `PV` files collided
    // with the E02 / E07 / E01 slots.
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

// ── Multi-episode files (issue #246) ────────────────────────────────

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
    // `02-03` and a lone `03` both claim episode 3 at the same version:
    // the single wins and the range file is skipped, which is what
    // happened before ranges parsed at all (the range name parsed to
    // nothing). The pack does not fail.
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
    // A BD pack with `01`, `02` and an `OVA 01-02` file used to import the
    // singles and skip the OVA (its name parsed to nothing). It still
    // does.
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
    // `01` and `OVA 01` in one pack: for a TV entry the OVA is a
    // special (Sonarr's Season 0) and takes no slot; for an entry that
    // is itself an OVA the marker is part of its name and the two
    // files really do collide.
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

    // A bare marker with no number, and a pack's own `Specials/`
    // subfolder with plain numbering, are specials too; the folder
    // wins even for an unmarked `01`.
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
    ];
    let plan = validate_batch_episode_map(&files2, &tv).unwrap();
    let mut specials: Vec<usize> = plan.specials.iter().copied().collect();
    specials.sort_unstable();
    assert_eq!(specials, vec![1, 2]);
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
    // A v2 single for episode 3 beats the range on that slot; the
    // range is then not imported for episode 2 either, since a partial
    // import of one file has no safe shape.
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
    // A gap is not a span: the first episode alone, as before #246.
    let span = span_from_grab_episodes(&[5, 7]).unwrap();
    assert_eq!((span.first, span.last), (5, 5));
    // Longer than one cour is a pack, not a file.
    let span = span_from_grab_episodes(&(1..=13).collect::<Vec<_>>()).unwrap();
    assert_eq!((span.first, span.last), (1, 1));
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

/// #303: a Steel Ball Run pack numbered from 1st STAGE (`01`-`12`) for
/// 2nd - 3rd STAGE (offset 1 from its split). Under the single absolute
/// reading `02`-`12` are its episodes 1-11 and `01` is skipped as 1st
/// STAGE's; with the bare offset `01` and `02` both read as episode 1
/// and the pack fails closed.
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
                format!(
                    "[Erai-raws] JoJo no Kimyou na Bouken - Steel Ball Run - {n:02} [1080p].mkv"
                ),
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

/// #303: the same pack tagged the way TVDB numbers the show (season 6,
/// 1st STAGE as `S06E01`), for a split confirmed in TVDB season 6: the
/// tags count on from 1st STAGE too. A tag of another season counts
/// within it.
#[test]
fn a_split_part_reads_its_tvdb_season_tags_absolute() {
    use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource};
    let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
        .with_tag_season(Some(6));
    let files: Vec<(usize, i64, Option<i32>, Numbering, String)> = (1..=12)
        .map(|n| {
            (
                n as usize,
                7,
                None,
                sbr,
                format!("[Trix] JoJos Bizarre Adventure (2012) S06E{n:02} 1080p NF WEB-DL.mkv"),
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

/// #303: auto-expand's parent route for a split part carries its offset,
/// but the import reads the part's own routed files with its numbering,
/// so a tag counts the way the coverage rows were read: `S01E05` within
/// season 1, `S06E07` on from 1st STAGE, a bare `- 09` absolute. A
/// sibling's route keeps its fixed offset, and so does an either-reading
/// parent's.
#[test]
fn a_split_parts_own_route_reads_tags_like_its_coverage() {
    use crate::services::numbering::{Numbering, NumberingSetting, OffsetSource};
    use crate::services::post_processing::route_offset_for;
    let sbr = Numbering::resolve(1, OffsetSource::Split, NumberingSetting::Automatic)
        .with_tag_season(Some(6));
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

/// A pack's videos are probed before the loop lands them, but only the
/// ones the loop will import: a superseded version, a special, an
/// unparsed extra and a file the grab does not claim are not.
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

// ── A pack read as a whole (bug hunt 2026-12-17) ─────────────────────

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
                format!("[Erai-raws] {title} - {n:02} [1080p][Multiple Subtitle].mkv"),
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
        first_season_only: false,
    }
}

fn episode_of(plan: &crate::services::post_processing::BatchPlan, file: usize) -> Option<i32> {
    plan.slots
        .get(&file)
        .map(|slot| slot.episodes().next().unwrap())
}

/// Mob Psycho 100 II: 13 episodes after a 12-episode first season. Its
/// own pack numbers `01` to `13`, and `13`, being past the offset, was
/// read as absolute 13: episode 1, where `01` already was. The whole
/// pack failed and was blocklisted.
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

/// Both seasons numbered through, grabbed for the second: its numbers
/// do not fit the series as its own, so nothing says `01` to `12` are
/// this series' episodes. The pack fails closed as it did.
#[test]
fn a_pack_numbered_through_two_seasons_is_not_read_as_one_series() {
    let files = bare_pack("Mob Psycho 100", 1..=25, 12);
    assert!(plan_with(&files, count(13)).is_err());
    // And with no count to go by, the same.
    let files = bare_pack("Mob Psycho 100 II", 1..=13, 12);
    assert!(plan_with(&files, count(0)).is_err());
}

/// A pack of the sequel and the season after it, numbered through from
/// the first season: `13` to `25` are this series', `26` to `37` the
/// next one's. They were filed here as episodes 14 to 25.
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

/// A season 2 pack grabbed for the first season: `S02E01` was read as
/// episode 1 of whatever series the grab named, and replaced the first
/// season's own episode 1.
#[test]
fn a_later_seasons_tag_is_no_episode_of_a_first_season() {
    let first_season = PackSeries {
        episode_count: 24,
        first_season_only: true,
    };
    let files = vec![
        tagged(0, "[Judas] Jujutsu Kaisen - S02E01.mkv"),
        tagged(1, "[Judas] Jujutsu Kaisen - S02E02.mkv"),
    ];
    let plan = plan_with(&files, first_season).unwrap();
    assert!(plan.slots.is_empty(), "{:?}", plan.slots);
    assert_eq!(plan.skipped.len(), 2);

    // Both seasons in one pack: the first lands, the second is left.
    let files = vec![
        tagged(0, "[Judas] Jujutsu Kaisen - S01E01.mkv"),
        tagged(1, "[Judas] Jujutsu Kaisen - S02E01.mkv"),
    ];
    let plan = plan_with(&files, first_season).unwrap();
    assert_eq!(episode_of(&plan, 0), Some(1));
    assert_eq!(episode_of(&plan, 1), None);

    // A series that may be a later season keeps reading a tag within
    // its season.
    let plan = plan_with(&files[1..], count(24)).unwrap();
    assert_eq!(episode_of(&plan, 1), Some(1));
}

/// Creditless openings and endings in a pack's `Specials/` folder were
/// filed as specials: each took `S00E01`, and the real OVA beside them
/// found its slot taken.
#[test]
fn an_extra_in_a_packs_specials_folder_is_no_special() {
    let files = vec![
        tagged(0, "Specials/[Judas] Sousou no Frieren - NCED.mkv"),
        tagged(1, "Specials/[Judas] Sousou no Frieren - NCOP1.mkv"),
        tagged(2, "Specials/[Judas] Sousou no Frieren - PV.mkv"),
        tagged(3, "Specials/[Judas] Sousou no Frieren - OVA.mkv"),
        tagged(4, "Specials/[Judas] Sousou no Frieren - S00E02.mkv"),
        tagged(5, "[Judas] Sousou no Frieren - S01E07.mkv"),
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
        "Specials/[Judas] Sousou no Frieren - PV2.mkv",
        "Specials/PV2.mkv",
        "Specials/[Judas] PV2 [1080p].mkv",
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
