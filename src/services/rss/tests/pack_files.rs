//! What a pack's file list says about a later part of its season.

use super::super::pack_files::holds_the_part;
use super::matcher::series;
use rstest::rstest;

/// "Shingeki no Kyojin Season 3 Part 2": 10 episodes after 49 of the show
/// and 12 of TVDB's season 3, when that season is on record.
fn titan(on_record: bool) -> crate::models::series::Series {
    let mut row = series(1, "Shingeki no Kyojin Season 3 Part 2", 10, 49);
    row.cumulative_offset_source = "walk".to_string();
    if on_record {
        row.cumulative_offset_season = Some(3);
        row.cumulative_offset_season_prior = Some(12);
    }
    row
}

/// Read with the row's own numbering, as most packs are.
fn holds(row: &crate::models::series::Series, files: &[String]) -> bool {
    holds_the_part(row, row.numbering(), files)
}

fn tagged(numbers: std::ops::RangeInclusive<i32>) -> Vec<String> {
    numbers
        .map(|n| format!("Attack.on.Titan.S03E{n:02}.1080p.BluRay.x265.FLAC.2.0-GapMoe.mkv"))
        .collect()
}

fn bare(numbers: std::ops::RangeInclusive<i32>) -> Vec<String> {
    numbers
        .map(|n| {
            format!(
                "[BlurayDesuYo] Shingeki no Kyojin (Season 3) - {n:02} (BD 1920x1080 10bit FLAC).mkv"
            )
        })
        .collect()
}

#[rstest]
#[case::the_whole_season(tagged(1..=22), true)]
#[case::the_second_part_by_its_tags(tagged(13..=22), true)]
#[case::the_first_part_by_its_tags(tagged(1..=12), false)]
#[case::one_episode_short(tagged(1..=21), false)]
#[case::the_second_part_counted_on(bare(50..=59), true)]
#[case::the_first_part_counted_on(bare(38..=49), false)]
// The import reads `- 01` as the second part's own.
#[case::numbered_from_one(bare(1..=22), false)]
#[case::no_videos(Vec::new(), false)]
fn a_seasons_pack_holds_the_second_part_when_every_episode_is_there(
    #[case] files: Vec<String>,
    #[case] expected: bool,
) {
    assert_eq!(holds(&titan(true), &files), expected);
}

#[test]
fn a_tag_places_nothing_while_the_season_is_not_on_record() {
    // Nothing says how many of season 3's episodes come before the row.
    assert!(!holds(&titan(false), &tagged(1..=22)));
    assert!(holds(&titan(false), &bare(50..=59)));
}

#[test]
fn a_series_with_no_episode_count_can_not_be_covered() {
    let mut row = titan(true);
    row.episodes = None;
    assert!(!holds(&row, &tagged(1..=22)));
}

#[test]
fn a_recap_between_the_parts_is_no_episode() {
    let mut row = series(1, "86: Eighty Six Part 2", 12, 11);
    row.cumulative_offset_source = "rule".to_string();
    row.cumulative_offset_season = Some(1);
    row.cumulative_offset_season_prior = Some(11);
    let file =
        |n: &str| format!("86 - Eighty-Six - S01E{n} - MULTi 480p WEB x264 -NanDesuKa (CR).mkv");
    let mut files: Vec<String> = (1..=11).map(|n| file(&format!("{n:02}"))).collect();
    files.push(file("11.5"));
    assert!(!holds(&row, &files));
    files.extend((12..=23).map(|n| file(&n.to_string())));
    assert!(holds(&row, &files));
}
