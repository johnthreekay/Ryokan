//! Which video of a download is the film, or a one-episode entry's, where
//! the names alone do not say (`single_entry`, asked first): its file is
//! named after the franchise (`Movie 23`), or nothing is cached to compare
//! names with. Most disc releases put trailers, menus and interviews beside
//! it, so it is told by what the other videos are, where they sit and how
//! big they are.
//!
//! No answer is the safe one: the download waits and nothing in the library
//! is touched.

use std::path::Path;

use crate::models::series::Series;
use crate::services::auto_search::{normalize_title, part_number_of_titles};
use crate::services::download_client::DownloadFile;
use crate::services::media;
use crate::services::release_title::{self, SeriesAnchors};

use super::single_entry::SingleEntryFiles;

fn base_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The names a file of the entry can carry.
fn names_of(row: &Series) -> Vec<String> {
    let mut names = row.alternate_title_list();
    names.extend(
        [
            &row.title,
            &row.title_romaji,
            &row.title_english,
            &row.title_native,
        ]
        .map(String::clone),
    );
    names
}

/// Whether the number `base` reads as is its film's: it follows a film or
/// part word, and no name of the entry counts another film.
fn numbered_as_the_film(base: &str, span: media::EpisodeSpan, names: &[String]) -> bool {
    let counted = |text: &str| -> Vec<i32> {
        super::FILM_NUMBER
            .captures_iter(text)
            .filter_map(|caps| caps[1].parse().ok())
            .collect()
    };
    let titles: Vec<&str> = names.iter().map(String::as_str).collect();
    let number = span.first;
    span.season.is_none()
        && span.last == number
        && counted(base).contains(&number)
        && titles
            .iter()
            .map(|title| counted(title))
            .all(|numbers| numbers.is_empty() || numbers.contains(&number))
        // Roman numerals too (`Kizumonogatari II`).
        && part_number_of_titles(&titles).is_none_or(|part| part == number)
}

/// Whether a folder or a label (`NCOP`, `Trailer`) calls the file an extra.
pub(super) fn is_an_extra(file: &DownloadFile, anchors: &SeriesAnchors) -> bool {
    media::path_names_extras(&file.name) || super::name_is_an_extra(&file.name, anchors)
}

/// The show a file's own name gives, in the form names are compared in.
fn show_of(file: &DownloadFile) -> String {
    let parsed = release_title::parse(base_name(&file.name));
    normalize_title(parsed.series_title.as_deref().unwrap_or_default())
}

/// Completes what the names said of the entry `row` (`single_entry`): the
/// film where they decided nothing, and with the film known, every other
/// video nothing calls an extra. Those are the download's own, so an import
/// that places only the film is not whole.
pub(super) fn complete(
    mut read: SingleEntryFiles,
    files: &[DownloadFile],
    videos: &[usize],
    row: &Series,
    anchors: &SeriesAnchors,
) -> SingleEntryFiles {
    if !read.decided() {
        read.entry = find(files, videos, &names_of(row), anchors);
    }
    if let Some(film) = read.entry {
        read.others.extend(beside(files, videos, film, anchors));
    }
    read
}

/// The film among `videos`, the wanted ones, by their place in `files`,
/// the client's whole list. `names` ([`names_of`]) and `anchors` are the
/// entry's.
///
/// It is the one unnumbered video left once the extras are set aside. When
/// more are left, it is the one named as the entry, with every other
/// unnumbered one in a folder below it (`SPs/`, `Interviews/`): numbers
/// beside a film count its interviews (`Extra 01`) or are other entries'
/// episodes. Nothing is picked that is smaller than a video outside the
/// extras folders: the film is then that one, unticked or misread. Except
/// when the one video ticked has the film's own number, in a pack of films.
fn find(
    files: &[DownloadFile],
    videos: &[usize],
    names: &[String],
    anchors: &SeriesAnchors,
) -> Option<usize> {
    let (numbered, plain): (Vec<usize>, Vec<usize>) = videos
        .iter()
        .copied()
        .filter(|&idx| !is_an_extra(&files[idx], anchors))
        .partition(|&idx| {
            let name = &files[idx].name;
            media::parse_file_path_for(name, anchors)
                .is_some_and(|span| !numbered_as_the_film(base_name(name), span, names))
        });
    let folder = |idx: usize| {
        Path::new(&files[idx].name)
            .parent()
            .unwrap_or_else(|| Path::new(""))
    };
    let idx = plain.iter().copied().find(|&idx| {
        plain.iter().all(|&other| {
            other == idx || folder(other) != folder(idx) && folder(other).starts_with(folder(idx))
        })
    })?;

    let film = &files[idx];
    // `Show - 13.5` says it is no episode, unlike a name that says nothing.
    if release_title::parse(base_name(&film.name)).half_episode {
        return None;
    }
    if plain.len() + numbered.len() > 1 {
        let show = show_of(film);
        if show.is_empty() || !names.iter().any(|name| normalize_title(name) == show) {
            return None;
        }
    }
    if videos.len() == 1 && media::parse_file_path_for(&film.name, anchors).is_some() {
        return Some(idx);
    }
    let outsized = files.iter().any(|f| {
        super::is_video_file(&f.name) && !media::path_names_extras(&f.name) && f.size > film.size
    });
    (!outsized).then_some(idx)
}

/// What lies beside the film among `videos` and nothing calls an extra.
fn beside(
    files: &[DownloadFile],
    videos: &[usize],
    film: usize,
    anchors: &SeriesAnchors,
) -> Vec<usize> {
    let is_left = |idx: &usize| *idx != film && !is_an_extra(&files[*idx], anchors);
    videos.iter().copied().filter(is_left).collect()
}

/// With no film found, a video that makes `first`, the file read as
/// episode 1, doubtful as the entry's one episode: a bigger one that is not
/// of one run with it (`01`, `02`). `first` is then as likely an extra
/// beside the film (`Interview 01`) or another entry's episode.
pub(super) fn bigger_than_the_first(
    files: &[DownloadFile],
    videos: &[usize],
    first: usize,
    anchors: &SeriesAnchors,
) -> Option<usize> {
    // What stands before the first number, so an episode's own title after
    // it does not count.
    let run = |file: &DownloadFile| -> String {
        let show = show_of(file);
        let before = show.split(|c: char| c.is_ascii_digit()).next();
        before.unwrap_or_default().trim_end().to_string()
    };
    let numbered = |file: &DownloadFile| {
        media::parse_file_path_for(&file.name, anchors).is_some()
            || release_title::parse(base_name(&file.name)).half_episode
    };
    let first = &files[first];
    videos.iter().copied().find(|&idx| {
        let file = &files[idx];
        file.size > first.size
            && !is_an_extra(file, anchors)
            && !(numbered(file) && run(file) == run(first))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 2] = ["Show Title Movie 3: Subtitle", "Show Title the Movie"];

    /// Files of the given size, the ones marked `false` unticked.
    fn lists(names: &[&str], files: &[(&str, i64, bool)]) -> (Vec<String>, Vec<DownloadFile>) {
        let files = files.iter().map(|&(name, size, wanted)| DownloadFile {
            name: name.to_string(),
            size,
            progress: 1.0,
            wanted,
        });
        (
            names.iter().map(|n| n.to_string()).collect(),
            files.collect(),
        )
    }

    fn picked(names: &[&str], files: &[(&str, i64, bool)]) -> Option<usize> {
        let (names, files) = lists(names, files);
        let videos: Vec<usize> = (0..files.len()).filter(|&idx| files[idx].wanted).collect();
        find(&files, &videos, &names, &SeriesAnchors::new(&names))
    }

    fn doubted_by(names: &[&str], first: (&str, i64, bool), other: (&str, i64, bool)) -> bool {
        let (names, files) = lists(names, &[first, other]);
        bigger_than_the_first(&files, &[0, 1], 0, &SeriesAnchors::new(&names)).is_some()
    }

    #[test]
    fn what_is_left_when_the_film_is_unticked_is_not_the_film() {
        let kept = [
            ("Film/Extras/Interview.mkv", 200, true),
            ("Film/Feature.mkv", 300, true),
        ];
        assert_eq!(picked(&NAMES, &kept), Some(1));
        let film = ("Film/Show Title.mkv", 4000, false);
        assert_eq!(picked(&NAMES, &[kept[0], kept[1], film]), None);
    }

    #[test]
    fn an_episode_or_half_episode_is_no_film() {
        for name in ["Film/Show Title - 05.mkv", "Film/Show Title - 13.5.mkv"] {
            let files = [(name, 4000, true), ("Film/Extras/Menu.mkv", 20, true)];
            assert_eq!(picked(&NAMES, &files), None, "{name}");
        }
    }

    #[test]
    fn beside_a_number_the_film_is_the_biggest_under_the_entrys_name() {
        let numbered = ("Film/Show Title - 05.mkv", 900, true);
        let named = ("Film/Show Title the Movie.mkv", 4000, true);
        assert_eq!(picked(&NAMES, &[named, numbered]), Some(0));
        for film in [
            ("Film/Other Work.mkv", 4000, true),
            ("Film/Show Title the Movie.mkv", 800, true),
        ] {
            assert_eq!(picked(&NAMES, &[film, numbered]), None, "{film:?}");
        }
    }

    #[test]
    fn a_first_episode_is_doubtful_beside_a_bigger_video_of_no_run_with_it() {
        let first = ("Pack/Show Title - 01.mkv", 300, true);
        for (other, doubtful) in [
            (("Pack/Show Title - 02.mkv", 310, true), false),
            (("Pack/Show Title - Staff Talk.mkv", 100, true), false),
            (("Pack/Extras/Stage Greeting.mkv", 900, true), false),
            (("Pack/Show Title - Subtitle.mkv", 900, true), true),
            (("Pack/Other Work - 02.mkv", 900, true), true),
        ] {
            assert_eq!(doubted_by(&NAMES, first, other), doubtful, "{other:?}");
        }
        // One run although the rest of the names differs (the AnimeTosho
        // corpus, 459085, 684967 and 270892).
        for (first, next) in [
            (
                "Attack on Titan - The Final Season - S04P03 - THE FINAL CHAPTERS - Special 1.mkv",
                "Attack on Titan - The Final Season - S04P04 - THE FINAL CHAPTERS - Special 2.mkv",
            ),
            (
                "[nekotan] Encouragement of Climb S00E01 (S01E13) (BD 1080p x265 10-bit Opus).mkv",
                "[nekotan] Encouragement of Climb S00E02 (S02E6.5) (BD 1080p x265 10-bit Opus).mkv",
            ),
            (
                "01 - The Monster Of The Abyss.mkv",
                "03 - The Golden Vampire Princess.mkv",
            ),
        ] {
            assert!(
                !doubted_by(&[], (first, 300, true), (next, 900, true)),
                "{next}"
            );
        }
    }

    #[test]
    fn a_film_number_is_the_films_unless_the_entry_is_another_film() {
        let third = [
            ("Film/Show Title - Movie 3 [1080p].mkv", 4000, true),
            ("Film/Show Title - Movie 3 - Trailer [1080p].mkv", 40, true),
        ];
        assert_eq!(picked(&NAMES, &third), Some(0));
        assert_eq!(picked(&["Show Title: Subtitle"], &third), Some(0));
        for other in [
            "Show Title Movie 2: Other",
            "Show Title Movie 22: Other",
            "Show Title II: Other",
        ] {
            assert_eq!(picked(&[other], &third), None, "{other}");
        }
        // Two of the franchise's films, and the smaller one ticked alone.
        let films = |second: bool| {
            [
                ("Films/Show Title - Movie 2 [1080p].mkv", 4100, second),
                ("Films/Show Title - Movie 3 [1080p].mkv", 4000, true),
            ]
        };
        assert_eq!(picked(&NAMES, &films(true)), None);
        assert_eq!(picked(&NAMES, &films(false)), Some(1));
    }

    #[test]
    fn what_nothing_calls_an_extra_lies_beside_the_film() {
        let (names, files) = lists(
            &NAMES,
            &[
                ("Film/Show Title the Movie.mkv", 4000, true),
                ("Film/Show Title the Movie - Trailer.mkv", 40, true),
                ("Film/Extras/Menu.mkv", 40, true),
                ("Film/SPs/Stage Greeting.mkv", 700, true),
                ("Film/Show Title - 05.mkv", 900, true),
            ],
        );
        let anchors = SeriesAnchors::new(&names);
        assert_eq!(beside(&files, &[0, 1, 2, 3, 4], 0, &anchors), [3, 4]);
    }

    #[test]
    fn a_video_above_the_folders_is_the_film_only_under_the_entrys_name() {
        let below = ("Film/SPs/Stage Greeting.mkv", 700, true);
        assert_eq!(
            picked(
                &NAMES,
                &[("Film/Show Title the Movie.mkv", 4000, true), below]
            ),
            Some(0)
        );
        assert_eq!(
            picked(&NAMES, &[("Film/Other Work.mkv", 4000, true), below]),
            None
        );
    }
}
