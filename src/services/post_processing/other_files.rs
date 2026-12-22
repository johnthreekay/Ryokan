//! Files of a pack that read as a series' episodes and are not: a later
//! season's that says so without a tag, and another work's under its own
//! name in a folder of its own. Both restart at 1, on the numbers of the
//! series' own files.

use std::collections::HashSet;

use crate::services::media::EpisodeSpan;
use crate::services::release_title::{self, ClaimRule, SeriesAnchors};

/// One video of a pack whose name reads as an episode.
pub(crate) struct NamedFile<'a> {
    pub(crate) idx: usize,
    /// The path inside the download.
    pub(crate) path: &'a str,
    pub(crate) span: EpisodeSpan,
}

/// Which of a pack's files are a later season's, for a series that can only
/// be a first season (`first_season_only`): every one with such a tag
/// (`S02E01`), and the ones that say it in words (`Show S2 - 01`, `Show III
/// - 1`, `Season 2/Show - 01`) when the pack counts each season from 1.
///
/// That is seen by a number both a marked file and an unmarked one hold.
/// Without it the words say too little: AniList can hold two seasons as one
/// entry, whose `Season 2/Show - 13` is its own episode 13, and a group can
/// call a series' only season its second.
pub(crate) fn later_season_files(files: &[NamedFile<'_>]) -> HashSet<usize> {
    let (tagged, untagged): (Vec<_>, Vec<_>) = files
        .iter()
        .partition(|f| f.span.season.is_some_and(|season| season > 1));
    let (marked, own): (Vec<_>, Vec<_>) = untagged.into_iter().partition(|f| {
        f.span.season.is_none() && season_in_words(f.path).is_some_and(|season| season > 1)
    });
    let held: HashSet<i32> = own.iter().flat_map(|f| f.span.episodes()).collect();
    let each_from_one = marked
        .iter()
        .any(|f| f.span.episodes().any(|n| held.contains(&n)));
    tagged
        .into_iter()
        .chain(marked.into_iter().filter(|_| each_from_one))
        .map(|f| f.idx)
        .collect()
}

/// The one season a file's name gives outside a tag, or else the nearest
/// folder that gives any (`Complete [S01-S03]` gives three, so none).
fn season_in_words(path: &str) -> Option<i32> {
    let mut parts = path.rsplit(['/', '\\']).map(release_title::parse);
    let file = parts.next()?;
    if matches!(&file.episodes, Some(claim) if claim.rule == ClaimRule::Tag) {
        return None;
    }
    let said = std::iter::once(file)
        .chain(parts)
        .map(|name| name.seasons)
        .find(|seasons| !seasons.hint_only && !seasons.numbers.is_empty())?;
    match said.numbers.as_slice() {
        [season] => Some(*season),
        _ => None,
    }
}

/// Whether a file is named as the series, in full, or as another work,
/// `Some(false)`: with a word none of the series' names has. No name
/// (`01.mkv`) and a part of a longer one say neither.
pub(super) fn is_named_as(file_name: &str, names: &SeriesAnchors) -> Option<bool> {
    let name = release_title::parse(file_name).series_title?;
    if names.is_one_in_full(&name) {
        return Some(true);
    }
    let is_a_name = name.chars().any(char::is_alphabetic);
    (is_a_name && !names.knows_every_word_of(&name)).then_some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::media;

    fn later(paths: &[&str]) -> Vec<usize> {
        let files: Vec<NamedFile<'_>> = paths
            .iter()
            .enumerate()
            .map(|(idx, path)| NamedFile {
                idx,
                path,
                span: media::parse_file_path_for(
                    path,
                    &SeriesAnchors::new(&["Mob Psycho 100", "Overlord", "Show Title"]),
                )
                .unwrap_or_else(|| panic!("no episode in {path}")),
            })
            .collect();
        let mut found: Vec<usize> = later_season_files(&files).into_iter().collect();
        found.sort_unstable();
        found
    }

    #[test]
    fn a_season_in_words_is_read_from_the_name_or_its_folder() {
        assert_eq!(
            later(&[
                "Mob Psycho 100 (Season 1) [2016]/[ShafinKun] Mob Psycho 100 - 01 720p BD Dual Audio HEVC.mkv",
                "Mob Psycho 100 (Season 2) [2019]/[ShafinKun] Mob Psycho 100 S2 - 01 720p Dual Audio x265.mkv",
                "Mob Psycho 100 (Season 2) [2019]/[ShafinKun] Mob Psycho 100 S2 - 13 720p Dual Audio x265.mkv",
                "Mob Psycho 100 (Season 3) [2022]/[ShafinKun] Mob Psycho 100 III - 1 720p Dual Audio.mkv",
            ]),
            vec![1, 2, 3]
        );
        // The name alone, with no folder to say it.
        assert_eq!(
            later(&[
                "[HorribleSubs] Overlord - 01 [1080p].mkv",
                "[HorribleSubs] Overlord II - 01 [1080p].mkv",
                "[HorribleSubs] Overlord III - 01 [1080p].mkv",
            ]),
            vec![1, 2]
        );
        // The folder alone. The pack's own folder names all of them.
        assert_eq!(
            later(&[
                "[Group] Show Title S01-S03/Season 1/[Group] Show Title - 01.mkv",
                "[Group] Show Title S01-S03/2nd Season/[Group] Show Title - 01.mkv",
                "[Group] Show Title S01-S03/Season 03/01.mkv",
            ]),
            vec![1, 2]
        );
    }

    #[test]
    fn a_season_in_words_says_nothing_where_the_numbers_go_on() {
        // One entry of 24 episodes in two folders.
        assert_eq!(
            later(&[
                "Season 1/[Group] Show Title - 12.mkv",
                "Season 2/[Group] Show Title - 13.mkv",
                "Season 2/[Group] Show Title - 14.mkv",
            ]),
            Vec::<usize>::new()
        );
        // A pack of one season, whatever its group calls it.
        assert_eq!(
            later(&[
                "[Group] Show Title S2 - 01.mkv",
                "[Group] Show Title S2 - 02.mkv",
            ]),
            Vec::<usize>::new()
        );
        // Discs and volumes are no seasons.
        assert_eq!(
            later(&[
                "Disc 1/[Group] Show Title - 01.mkv",
                "Disc 2/[Group] Show Title - 01v2.mkv",
                "Vol. 2/[Group] Show Title - 01.mkv",
            ]),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn a_tag_says_its_season_by_itself() {
        assert_eq!(
            later(&[
                "Season 2/[Group] Show Title - S01E01.mkv",
                "[Group] Show Title - S02E13.mkv",
            ]),
            vec![1]
        );
    }

    #[test]
    fn a_name_with_a_word_the_series_has_not_is_another_works() {
        let names = SeriesAnchors::new(&["Mob Psycho 100"]);
        for name in [
            "[Judas] Mob Psycho 100 - S01E01.mkv",
            "[ShafinKun] Mob Psycho 100 III - 1 720p Dual Audio.mkv",
        ] {
            assert_eq!(is_named_as(name, &names), Some(true), "{name}");
        }
        let mini = "[Judas] Mob Psycho Mini - S01E01.mkv";
        assert_eq!(is_named_as(mini, &names), Some(false));
        assert_eq!(is_named_as("01.mkv", &names), None);
        // The first series' name is part of the second's.
        let names = SeriesAnchors::new(&["Code Geass: Hangyaku no Lelouch R2"]);
        assert_eq!(is_named_as("Code Geass - 01.mkv", &names), None);
    }
}
