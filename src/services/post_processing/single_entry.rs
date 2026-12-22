//! Which file of a download is a film's, or a one-episode entry's.
//!
//! Such an entry has one slot and most of its releases write no number, so
//! in a pack that also holds a series (`Show S1 + Movie`) the numbers point
//! at the wrong file: `Show - S01E01` reads as the film's episode 1, and
//! the film's own file as no episode. Here the file's name decides: the one
//! that is named as the entry takes the slot, and a run of numbered files is
//! the entry's only when no series of the franchise can claim it.
//!
//! The whole list is read, the files left unticked too: `Show - S01E01`
//! ticked alone looks like a film's one file until the rest is seen.
//!
//! The film can also come along in a pack grabbed for its series, and
//! nobody picked it then. It lands where the library has no file for it.
//! A file on disk is replaced only by an upgrade, whoever made the grab
//! (`BatchPlan::named_entries`). A film refused there is no failure of the
//! series' import, and it is left behind only where a whole import deletes
//! the download at once (move mode, usenet).
//!
//! One file ticked alone is a person's answer unless its name is a series'
//! episode, one that leaves the show out included (`S01E01 - Title`,
//! `Season 1/01 - Title`). A film word, the film's own title or a count no
//! higher than the franchise's films makes it a film's.
//!
//! TVDB counts a show's films and OVAs through as season 0, so the number
//! there is of no use: `Show - S00E08 - The Harbor` is told by the title after
//! it (`identify::special_of`). An entry's only special is its episode 1
//! whatever it is called (`cour_tags::own_specials`).
//!
//! A run of films (`01` to `08`, each its own entry) keeps its numbers, one
//! tagged as a TVDB season under another name included
//! (`may_count_its_parts`: `Monogatari - S09E02 - Kizumonogatari` of
//! three), and a film AniList gives several episodes is not read this way
//! at all. Over the corpus's 761 multi-file packs and every one-episode
//! entry of their franchises, a file numbered 1 was some such entry's in
//! 3,344 pairs and is in 232; the 59 files found by name were all the right
//! ones.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use regex_lite::Regex;
use sqlx::SqlitePool;

use crate::models::{metadata_cache, series::Series};
use crate::services::identify::{self, Franchise, SpecialOf};
use crate::services::manual_import::parse;
use crate::services::release_title::{self, ParsedTitle, SeriesAnchors};
use crate::services::{grab_commit, media};

/// The number `01 - The Harbor.mkv`, `01. The Harbor.mkv` and `01.mkv` begin
/// at. The parser reads it into the title, so each such file would name a
/// show of its own.
static FIRST_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:\[[^\]]*\]\s*)*(\d{1,3})(?:v\d)?[\s._\[(-]").expect("FIRST_NUMBER compiles")
});

/// What a nameless file has before its title: `13 - `, `S01E13 - `.
static ITS_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:\[[^\]]*\]\s*)*(?:s\d{1,2})?(?:e|ep|episode\s*)?\d{1,3}(?:v\d)?[\s._-]+")
        .expect("ITS_NUMBER compiles")
});

/// A video of the download.
#[derive(Clone, Debug)]
pub(crate) struct PackFile {
    pub(crate) idx: usize,
    pub(crate) name: String,
    /// Ticked, so the import may land it.
    pub(crate) wanted: bool,
}

impl PackFile {
    /// The videos of a file list, each by its place in it, all wanted. A
    /// file left out of the list is an empty name in its place
    /// (`grab_commit::selected_file_names`).
    pub(crate) fn all_of<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<PackFile> {
        names
            .into_iter()
            .enumerate()
            .filter(|(_, name)| crate::services::auto_search::is_media_filename(name))
            .map(|(idx, name)| PackFile {
                idx,
                name: name.to_string(),
                wanted: true,
            })
            .collect()
    }
}

/// The files of one download read for a film or one-episode entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SingleEntryFiles {
    /// The one wanted file named as the entry. `None` when no file is, or
    /// several are: which one is then not known.
    pub(crate) entry: Option<usize>,
    /// A file is named as the entry and none such is wanted: its own file is
    /// in the download, unticked.
    pub(crate) left_out: bool,
    /// Numbered files that are not the entry's, and wanted ones that have
    /// another film's number (`Movie II`). The import adds the unnumbered
    /// ones beside it (`film::complete`).
    pub(crate) others: HashSet<usize>,
}

impl SingleEntryFiles {
    /// Whether the names decided anything. If not, the files' numbers
    /// stand.
    pub(crate) fn decided(&self) -> bool {
        self.entry.is_some() || !self.others.is_empty()
    }
}

/// Whether the series has one slot, for [`read_for_series`] to find the
/// file of. A film AniList gives several episodes has numbered files of
/// its own.
pub(crate) fn has_one_slot(row: &Series) -> bool {
    one_slot(&row.format, row.episodes)
}

pub(crate) fn one_slot(format: &str, episodes: Option<i32>) -> bool {
    media::EntryShape::of(format, episodes).is_single() && episodes.is_none_or(|n| n <= 1)
}

/// [`read`] for a library row, with the franchise out of the metadata
/// caches. `None` for an entry with several episodes.
pub(crate) async fn read_for_series(
    db: &SqlitePool,
    row: &Series,
    files: Vec<PackFile>,
) -> Option<SingleEntryFiles> {
    if !has_one_slot(row) {
        return None;
    }
    let franchise = match metadata_cache::get_by_series_id(db, row.id).await {
        Ok(Some(cached)) => Some(
            identify::load_franchise(
                db,
                &cached.detail,
                row.cumulative_prior_episodes,
                &row.alternate_title_list(),
            )
            .await,
        ),
        _ => None,
    };
    let anchors = grab_commit::series_anchors(row);
    let every_file = files.iter().map(|f| f.idx).collect();
    // Several parses a file, and a pack can hold hundreds.
    Some(
        tokio::task::spawn_blocking(move || {
            read(&files, &anchors, franchise.as_ref().map(Arc::as_ref))
        })
        .await
        .unwrap_or(SingleEntryFiles {
            others: every_file,
            ..Default::default()
        }),
    )
}

/// `files` are the download's videos for this entry. With no `franchise`
/// to ask, no file is known to be the entry's by name, and a run is never
/// taken for it.
pub(crate) fn read(
    files: &[PackFile],
    anchors: &SeriesAnchors,
    franchise: Option<&Franchise>,
) -> SingleEntryFiles {
    struct Video<'a> {
        idx: usize,
        wanted: bool,
        /// The file's own name, its folders left out, and the folders.
        file: &'a str,
        folder: &'a str,
        parsed: ParsedTitle,
        span: Option<media::EpisodeSpan>,
        /// The show the file names, by which a run is told from files that
        /// only share a folder (another job's, in a usenet client's).
        show: (String, bool),
        /// The name begins at the number, with no show before it.
        nameless: bool,
    }
    let videos: Vec<Video> = files
        .iter()
        .filter(|f| {
            !media::path_names_extras(&f.name)
                && !super::name_is_an_extra(&f.name, anchors)
                && !super::is_sample_file(&f.name)
        })
        .map(|f| {
            let (folder, base) = f.name.rsplit_once(['/', '\\']).unwrap_or(("", &f.name));
            let parsed = release_title::parse(base);
            let span = media::parse_file_path_for(&f.name, anchors);
            let show = parsed.series_title.as_deref().unwrap_or_default();
            // Not `86 - Eighty-Six - S01E01`.
            let begins_at_its_number = FIRST_NUMBER
                .captures(base)
                .is_some_and(|c| span.is_some_and(|s| c[1].parse() == Ok(s.first)));
            let show = (
                crate::services::auto_search::normalize_title(show),
                span.is_some_and(|s| s.special),
            );
            Video {
                idx: f.idx,
                wanted: f.wanted,
                file: base,
                folder,
                parsed,
                span,
                nameless: show.0.is_empty() || begins_at_its_number,
                show,
            }
        })
        .collect();

    let mut numbers: HashMap<&(String, bool), HashSet<i32>> = HashMap::new();
    for v in &videos {
        if let Some(span) = v.span {
            numbers.entry(&v.show).or_default().insert(span.first);
        }
    }
    let in_a_run =
        |v: &Video| v.span.is_some() && numbers.get(&v.show).is_some_and(|n| n.len() > 1);

    let mut named: Vec<&Video> = videos
        .iter()
        .filter(|v| {
            !v.parsed.half_episode
                && !in_a_run(v)
                && v.span.is_none_or(|s| s.first == 1)
                && franchise.is_some_and(|f| identify::names_only_the_target(f, &v.parsed))
        })
        .collect();
    // Its name on one of the show's specials, whatever the number.
    if !named.iter().any(|v| v.wanted) {
        let one_special = |v: &Video| v.span.filter(|s| s.season == Some(0) && s.first == s.last);
        let specials: Vec<&Video> = videos
            .iter()
            .filter(|v| {
                let named_so = |f: &Franchise| {
                    identify::special_of(f, v.file) == Some(SpecialOf::Target)
                        || !in_a_run(v) && identify::names_only_the_target(f, &v.parsed)
                };
                !v.parsed.half_episode
                    && one_special(v).is_some()
                    && franchise.is_some_and(named_so)
            })
            .collect();
        // Under two numbers it is in two parts, and neither is known to be
        // the entry.
        let numbers: HashSet<i32> = specials
            .iter()
            .filter_map(|v| one_special(v).map(|s| s.first))
            .collect();
        if numbers.len() == 1 {
            named = specials;
        }
    }
    let mut wanted_named = named.iter().filter(|v| v.wanted);
    let entry = match (wanted_named.next(), wanted_named.next()) {
        (Some(only), None) => Some(only.idx),
        _ => None,
    };
    // The entry's own file is in the download, ticked or not: no number
    // is its episode 1 then.
    if !named.is_empty() {
        let is_named = |v: &Video| named.iter().any(|n| n.idx == v.idx);
        let others = videos
            .iter()
            .filter(|v| v.span.is_some() && !is_named(v))
            .map(|v| v.idx)
            .collect();
        return SingleEntryFiles {
            entry,
            left_out: !named.iter().any(|v| v.wanted),
            others,
        };
    }

    let is_a_series = |v: &Video| {
        let Some(franchise) = franchise else {
            return true;
        };
        let highest = numbers.get(&v.show).and_then(|n| n.iter().max());
        identify::may_be_a_series_episode(franchise, &v.parsed)
            && !highest.is_some_and(|last| {
                identify::may_count_its_parts(franchise, v.file, &v.parsed, *last)
            })
    };
    let mut ticked = files.iter().filter(|f| f.wanted);
    let ticked_alone = match (ticked.next(), ticked.next()) {
        (Some(only), None) => videos.iter().find(|v| v.idx == only.idx),
        _ => None,
    };
    // A season whose file names leave the show out: `S01E01 - ...`,
    // `Season 1/01 - ...`. Its episode is no film, whoever ticks it. Films
    // are named so too, and are told by a film word (`Movie 1 - Ephemeral
    // Bond`) or by being no more than the franchise has.
    let of_a_nameless_season = |v: &Video| {
        let Some(span) = v.span.filter(|s| v.nameless && !s.special) else {
            return false;
        };
        let beside_it: HashSet<i32> = videos
            .iter()
            .filter(|other| other.nameless && other.folder == v.folder)
            .filter_map(|other| other.span.filter(|s| !s.special))
            .map(|s| s.last)
            .collect();
        let films = franchise.map_or(0, Franchise::single_entries);
        let last_folder = v.folder.rsplit(['/', '\\']).next().unwrap_or_default();
        let has_a_season = span.season.is_some() || parse::folder_season(last_folder).is_some();
        beside_it.len() > 1
            && !super::counted_as_a_film(v.file, span.first)
            && (has_a_season || beside_it.iter().any(|n| *n as usize > films))
            && !franchise.is_some_and(|f| {
                let title = release_title::parse(&ITS_NUMBER.replace(v.file, ""));
                let title = title.series_title.unwrap_or_default();
                identify::ends_a_name_of_the_target(f, &title)
            })
    };
    // No reader of episode numbers sees these, so alone they would pass for
    // the film. Only what is wanted: the film's own file can be known by
    // nothing but being the one ticked.
    let other_films = videos.iter().filter(|v| {
        v.wanted
            && v.span.is_none()
            && franchise.is_some_and(|f| identify::has_another_films_number(f, &v.parsed))
    });
    let runs_of_a_series: HashSet<&(String, bool)> = videos
        .iter()
        .filter(|v| in_a_run(v) && is_a_series(v))
        .map(|v| &v.show)
        .collect();
    if runs_of_a_series.is_empty() {
        let a_season = ticked_alone.filter(|v| of_a_nameless_season(v));
        return SingleEntryFiles {
            others: a_season
                .into_iter()
                .chain(other_films)
                .map(|v| v.idx)
                .collect(),
            ..Default::default()
        };
    }
    // Beside a series, a file that names neither is the entry's only when
    // it is the one such file and says episode 1. Of two (a pack's films,
    // for an OVA) neither is known to be.
    let of_a_series = |v: &Video| v.span.is_some() && runs_of_a_series.contains(&v.show);
    let left: Vec<&Video> = videos.iter().filter(|v| !of_a_series(v)).collect();
    let the_only_one_left = match left.as_slice() {
        [v] if !v.parsed.half_episode && v.span.is_some_and(|s| (s.first, s.last) == (1, 1)) => {
            Some(v.idx)
        }
        _ => None,
    };
    // One file ticked of the pack is a person's answer, unless its name is
    // a series' episode. A special of the show can be the entry: TVDB
    // numbers a film or an OVA that way.
    let the_only_one_ticked = ticked_alone
        .filter(|v| !of_a_series(v) || v.show.1 || v.show.0.is_empty())
        .filter(|v| !of_a_nameless_season(v))
        .map(|v| v.idx);
    let others = videos
        .iter()
        .filter(|v| v.span.is_some())
        .map(|v| v.idx)
        .filter(|idx| Some(*idx) != the_only_one_left && Some(*idx) != the_only_one_ticked)
        .chain(other_films.map(|v| v.idx))
        .collect();
    SingleEntryFiles {
        others,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};

    const JUJUTSU_KAISEN_0: i64 = 131573;

    /// AniList's own entries, titles and relations.
    fn jujutsu_kaisen(target: i64) -> Franchise {
        let graph: FranchiseGraph = serde_json::from_str(include_str!(
            "../../../tests/fixtures/franchises/jujutsu-kaisen.json"
        ))
        .unwrap();
        graph.build(target, &[]).unwrap()
    }

    /// `(id, title, format, episodes)`, each the sequel of the one before.
    fn franchise(target: i64, entries: &[(i64, &str, &str, i32)]) -> Franchise {
        FranchiseGraph {
            nodes: entries
                .iter()
                .map(|(id, title, format, episodes)| GraphNode {
                    id: *id,
                    title_romaji: title.to_string(),
                    format: format.to_string(),
                    episodes: Some(*episodes),
                    ..GraphNode::default()
                })
                .collect(),
            edges: entries
                .windows(2)
                .map(|pair| GraphEdge {
                    from: pair[1].0,
                    to: pair[0].0,
                    relation: "PREQUEL".to_string(),
                })
                .collect(),
            ..FranchiseGraph::default()
        }
        .build(target, &[])
        .unwrap()
    }

    fn read_names(
        names: &[String],
        title: &str,
        franchise: Option<&Franchise>,
    ) -> SingleEntryFiles {
        let files = PackFile::all_of(names.iter().map(String::as_str));
        let anchors = SeriesAnchors::new(&[title]).with_specials_as_episodes(true);
        read(&files, &anchors, franchise)
    }

    fn film(names: &[String]) -> SingleEntryFiles {
        read_names(
            names,
            "Jujutsu Kaisen 0",
            Some(&jujutsu_kaisen(JUJUTSU_KAISEN_0)),
        )
    }

    /// The first season's 24 files in `[Sokudo] Jujutsu Kaisen S1+0 Movie`.
    fn season_one() -> Vec<String> {
        (1..=24)
            .map(|n| {
                format!(
                    "[Sokudo] Jujutsu Kaisen S1 Movie [1080p BD AV1][dual audio]/[Sokudo] \
                     Jujutsu Kaisen - S01E{n:02} [1080p BD AV1][multi audio].mkv"
                )
            })
            .collect()
    }

    fn with(mut names: Vec<String>, more: &[&str]) -> Vec<String> {
        names.extend(more.iter().map(|name| name.to_string()));
        names
    }

    /// `[smol] Monogatari (Season 9)`: the three films as one TVDB season,
    /// under a name that is not theirs. Their numbers stand.
    #[test]
    fn a_run_of_the_films_own_parts_is_no_series() {
        let graph: FranchiseGraph = serde_json::from_str(include_str!(
            "../../../tests/fixtures/franchises/monogatari.json"
        ))
        .unwrap();
        let run = |season: i32, last: i32, after: &str| -> Vec<String> {
            (1..=last)
                .map(|n| format!("[smol] Monogatari - S{season:02}E{n:02}{after} (BD 1080p).mkv"))
                .collect()
        };
        for (id, title) in [
            (9260, "Kizumonogatari I: Tekketsu-hen"),
            (21399, "Kizumonogatari II: Nekketsu-hen"),
            (21400, "Kizumonogatari III: Reiketsu-hen"),
        ] {
            let franchise = graph.build(id, &[]).unwrap();
            let read = |names: &[String]| read_names(names, title, Some(&franchise));
            assert!(!read(&run(9, 3, " - Kizumonogatari")).decided(), "{title}");
            // More files than there are parts are a season's, and so are
            // files of a season some entry has or that name no film.
            for (season, last, after) in [(9, 12, " - Kizumonogatari"), (2, 3, ""), (9, 3, "")] {
                let others = read(&run(season, last, after)).others;
                assert_eq!(others.len() as i32, last, "{title}: S{season:02}{after}");
            }
        }
    }

    #[test]
    fn the_file_named_as_the_film_is_the_film_and_the_season_is_not() {
        let names = with(
            season_one(),
            &[
                "[Sokudo] Jujutsu Kaisen S1 Movie [1080p BD AV1][dual audio]/[Sokudo] Jujutsu Kaisen 0 [1080p BD AV1][multi audio].mkv",
            ],
        );
        let read = film(&names);
        assert_eq!(read.entry, Some(24));
        assert_eq!(read.others, (0..24).collect());
    }

    /// The season numbered without a tag, and the ways a film is written.
    #[test]
    fn a_film_beside_bare_numbers_is_found_by_its_name() {
        let season: Vec<String> = (1..=24)
            .map(|n| format!("[Group] Jujutsu Kaisen - {n:02} [1080p].mkv"))
            .collect();
        for name in [
            "[Group] Jujutsu Kaisen 0 [1080p].mkv",
            "[Group] Jujutsu Kaisen 0 The Movie [1080p].mkv",
            "[Group] Gekijouban Jujutsu Kaisen 0 (2021) [1080p].mkv",
            "[Group] Jujutsu Kaisen 0 - S01E01 [1080p].mkv",
            "Jujutsu.Kaisen.0.2021.1080p.BluRay.x264-GROUP.mkv",
        ] {
            let read = film(&with(season.clone(), &[name]));
            assert_eq!(read.entry, Some(24), "{name}");
            assert_eq!(read.others, (0..24).collect(), "{name}");
        }
    }

    /// No file says it is the film: nothing is taken for it, the season's
    /// first episode least of all.
    #[test]
    fn a_season_without_the_film_gives_the_film_nothing() {
        for more in [
            &[][..],
            &["[Group] Jujutsu Kaisen Special Interview [1080p].mkv"],
            &["[Group] Jujutsu Kaisen [1080p].mkv"],
            &["[Group] Jujutsu Kaisen 0 - NCOP [1080p].mkv"],
            &["[Group] Jujutsu Kaisen 0 Interview [1080p].mkv"],
            // Which of the two is the film is not known.
            &[
                "[Group] Jujutsu Kaisen 0 [1080p].mkv",
                "[Group] Jujutsu Kaisen 0 [720p].mkv",
            ],
        ] {
            let read = film(&with(season_one(), more));
            assert_eq!(read.entry, None, "{more:?}");
            assert_eq!(read.others, (0..24).collect(), "{more:?}");
        }
    }

    #[test]
    fn a_film_beside_its_extras_is_the_film() {
        let names = with(
            Vec::new(),
            &[
                "[Group] Jujutsu Kaisen 0 [1080p].mkv",
                "[Group] Jujutsu Kaisen 0 - NCED [1080p].mkv",
                "Extras/[Group] Jujutsu Kaisen 0 [1080p].mkv",
            ],
        );
        assert_eq!(film(&names).entry, Some(0));
    }

    /// A season the franchise has no entry for is still no film's run.
    #[test]
    fn a_season_unknown_to_the_franchise_gives_the_film_nothing() {
        let shell = franchise(
            1,
            &[
                (1, "Ghost in the Shell", "MOVIE", 1),
                (2, "Ghost in the Shell: Stand Alone Complex", "TV", 26),
            ],
        );
        let sins = franchise(
            1,
            &[
                (
                    1,
                    "The Seven Deadly Sins the Movie: Prisoners of the Sky",
                    "MOVIE",
                    1,
                ),
                (
                    2,
                    "The Seven Deadly Sins: Revival of the Commandments",
                    "TV",
                    24,
                ),
            ],
        );
        for (franchise, film, show) in [
            (
                &shell,
                "Ghost in the Shell",
                "Ghost in the Shell - Stand Alone Complex (2002) - S03E",
            ),
            (
                &sins,
                "The Seven Deadly Sins the Movie: Prisoners of the Sky",
                "The Seven Deadly Sins (2014) - S01E",
            ),
        ] {
            let names: Vec<String> = (1..=12).map(|n| format!("{show}{n:02}.mkv")).collect();
            let read = read_names(&names, film, Some(franchise));
            assert_eq!(read.entry, None, "{film}");
            assert_eq!(read.others, (0..12).collect(), "{film}");
        }
    }

    /// Films numbered through, each its own entry: `01` is still the first
    /// film's, also when the films follow a series with another name.
    #[test]
    fn a_run_of_films_keeps_its_numbers() {
        let run = |show: &str| -> Vec<String> {
            (1..=4)
                .map(|n| format!("[Group] {show} - {n:02} [1080p].mkv"))
                .collect()
        };
        let films = franchise(
            1,
            &[
                (1, "Film Saga: Dawn", "MOVIE", 1),
                (2, "Film Saga: Noon", "MOVIE", 1),
                (3, "Film Saga: Dusk", "MOVIE", 1),
            ],
        );
        let read = read_names(&run("Film Saga"), "Film Saga: Dawn", Some(&films));
        assert_eq!(read, SingleEntryFiles::default());

        let after_a_series = franchise(
            1,
            &[
                (9, "Tank Club", "TV", 12),
                (1, "Tank Club Finale Part 1", "MOVIE", 1),
                (2, "Tank Club Finale Part 2", "MOVIE", 1),
            ],
        );
        let read = read_names(
            &run("Tank Club Finale"),
            "Tank Club Finale Part 1",
            Some(&after_a_series),
        );
        assert_eq!(read, SingleEntryFiles::default());
        // The series' own run is not the first film's.
        let read = read_names(
            &run("Tank Club"),
            "Tank Club Finale Part 1",
            Some(&after_a_series),
        );
        assert_eq!(read.others, (0..4).collect());
    }

    /// Nothing cached to tell by: a run is not taken for the film.
    #[test]
    fn a_run_is_refused_when_the_franchise_is_unknown() {
        let names = with(season_one(), &["[Group] Jujutsu Kaisen 0 [1080p].mkv"]);
        let read = read_names(&names, "Jujutsu Kaisen 0", None);
        assert_eq!(read.entry, None);
        assert_eq!(read.others, (0..24).collect());
    }

    /// A folder a usenet client shares between jobs: another job's episode
    /// makes no run of the film's own numbered file.
    #[test]
    fn a_strangers_episode_makes_no_run() {
        let names = with(
            Vec::new(),
            &[
                "[Group] Film Saga Dawn - 01 [1080p].mkv",
                "[Group] Other Show - 05 [1080p].mkv",
            ],
        );
        let films = franchise(1, &[(1, "Film Saga: Dawn", "MOVIE", 1)]);
        let read = read_names(&names, "Film Saga: Dawn", Some(&films));
        assert!(!read.others.contains(&0), "{read:?}");
    }

    /// An OVA entry in the series' disc pack.
    #[test]
    fn an_ova_in_a_series_pack_is_found_by_its_name() {
        let show = franchise(
            2,
            &[(1, "Show Title", "TV", 12), (2, "Show Title OVA", "OVA", 1)],
        );
        let mut names: Vec<String> = (1..=12)
            .map(|n| format!("[Group] Show Title - {n:02} [BD 1080p].mkv"))
            .collect();
        names.push("[Group] Show Title OVA [BD 1080p].mkv".to_string());
        let read = read_names(&names, "Show Title OVA", Some(&show));
        assert_eq!(read.entry, Some(12));
        assert_eq!(read.others, (0..12).collect());
    }

    /// The file at `ticked` alone wanted, out of all of `names`.
    fn one_ticked(
        names: &[String],
        ticked: usize,
        title: &str,
        show: &Franchise,
    ) -> SingleEntryFiles {
        let mut files = PackFile::all_of(names.iter().map(String::as_str));
        for file in &mut files {
            file.wanted = file.idx == ticked;
        }
        let anchors = SeriesAnchors::new(&[title]).with_specials_as_episodes(true);
        read(&files, &anchors, Some(show))
    }

    #[test]
    fn one_file_ticked_is_read_beside_the_ones_left_out() {
        let show = jujutsu_kaisen(JUJUTSU_KAISEN_0);
        let film_file = "[Sokudo] Jujutsu Kaisen 0 [1080p BD AV1][multi audio].mkv";
        let names = with(season_one(), &[film_file]);
        let read = one_ticked(&names, 0, "Jujutsu Kaisen 0", &show);
        assert_eq!(read.entry, None);
        assert!(read.left_out && read.others.contains(&0));
        let read = one_ticked(&names, 24, "Jujutsu Kaisen 0", &show);
        assert_eq!((read.entry, read.left_out), (Some(24), false));
        // Without the film's file the season's run still says what it is.
        let read = one_ticked(&season_one(), 0, "Jujutsu Kaisen 0", &show);
        assert!(!read.left_out && read.others.contains(&0));
        // Two copies of the film: the one ticked.
        let names = with(season_one(), &[film_file, "Jujutsu Kaisen 0 [720p].mkv"]);
        let read = one_ticked(&names, 25, "Jujutsu Kaisen 0", &show);
        assert_eq!((read.entry, read.left_out), (Some(25), false));
    }

    /// The files of two real packs (the AnimeTosho corpus, 562978 and
    /// 582991). Each film is read for with one file ticked.
    #[test]
    fn a_film_of_the_same_words_ticked_alone_is_not_the_film() {
        let (re, re_re) = (165253, 171099);
        let bocchi = [
            (130003, "Bocchi the Rock!", "TV", 12),
            (re, "Bocchi the Rock! Re:", "MOVIE", 1),
            (re_re, "Bocchi the Rock! Re:Re:", "MOVIE", 1),
        ];
        let files = [
            "Bocchi the Rock! Re (2024).mkv",
            "Bocchi the Rock! Re Re (2024).mkv",
        ]
        .map(str::to_string);
        for (film, title, own) in [
            (re, "Bocchi the Rock! Re:", 0),
            (re_re, "Bocchi the Rock! Re:Re:", 1),
        ] {
            let show = franchise(film, &bocchi);
            let read = one_ticked(&files, own, title, &show);
            assert_eq!((read.entry, read.left_out), (Some(own), false), "{title}");
            let read = one_ticked(&files, 1 - own, title, &show);
            assert_eq!((read.entry, read.left_out), (None, true), "{title}");
        }

        // No title of the films has the year, so their own numerals are all
        // there is to go by.
        let gundam = [
            (80, "Mobile Suit Gundam", "TV", 43),
            (1090, "Mobile Suit Gundam I", "MOVIE", 1),
            (
                1091,
                "Mobile Suit Gundam II: Soldiers of Sorrow",
                "MOVIE",
                1,
            ),
            (
                1092,
                "Mobile Suit Gundam III: Encounters in Space",
                "MOVIE",
                1,
            ),
        ];
        let files = [
            "Mobile Suit Gundam 0079 Movie Ⅰ(720x480 H264 AAC).mp4",
            "Mobile Suit Gundam 0079 Movie  II (720x480 H264 AAC).mp4",
            "Mobile Suit Gundam 0079 Movie  III (720x480 H264 AAC).mp4",
        ]
        .map(str::to_string);
        for (own, (film, title, ..)) in gundam[1..].iter().enumerate() {
            let show = franchise(*film, &gundam);
            for ticked in 1..files.len() {
                let read = one_ticked(&files, ticked, title, &show);
                let refused = if ticked == own { None } else { Some(ticked) };
                assert_eq!(read.entry, None, "{title}: {ticked}");
                assert_eq!(read.others, refused.into_iter().collect(), "{title}");
            }
        }
        // What is left out is no reason to refuse the one ticked.
        let show = franchise(1090, &gundam);
        let read = one_ticked(&files, 0, "Mobile Suit Gundam I", &show);
        assert_eq!(read, SingleEntryFiles::default());
    }

    /// Beside a series, one file that names neither can be the entry, as
    /// its episode 1. Of several, or with another number, none is.
    #[test]
    fn at_most_one_file_left_beside_a_series_is_the_entrys() {
        let show = franchise(
            2,
            &[
                (1, "Show Title", "TV", 12),
                (2, "Show Title: A Quiet Day", "OVA", 1),
            ],
        );
        let season = || -> Vec<String> {
            (1..=12)
                .map(|n| format!("Show Title - S01E{n:02}.mkv"))
                .collect()
        };
        let landing = |more: &[&str]| -> Vec<usize> {
            let names = with(season(), more);
            let read = read_names(&names, "Show Title: A Quiet Day", Some(&show));
            assert_eq!(read.entry, None, "{more:?}");
            (0..names.len())
                .filter(|idx| !read.others.contains(idx))
                .collect()
        };
        assert_eq!(landing(&["Show Title - S00E01.mkv"]), [12]);
        for more in [
            &["Show Title - S00E02.mkv"][..],
            &["Show Title - S00E01-E02.mkv"],
            &["Show Title - S00E01.mkv", "Show Title - S00E02.mkv"],
            &["Movie 1 - The Harbor.mkv", "Movie 2 - The Lighthouse.mkv"],
        ] {
            assert_eq!(landing(more), Vec::<usize>::new(), "{more:?}");
        }
        // The second file may be the entry: it has no number to refuse,
        // and the import has no slot for it.
        assert_eq!(
            landing(&["Show Title - S00E01.mkv", "The Harbor.mkv"]),
            [13]
        );
    }

    /// BlackRabbit's `(2014) - S00` pack (AnimeTosho 693217). TVDB has the
    /// film at 8 among the show's specials.
    #[test]
    fn a_film_among_the_shows_specials_is_told_by_the_title_after_the_number() {
        let show = franchise(
            21684,
            &[
                (20458, "The Irregular at Magic High School", "TV", 26),
                (
                    21684,
                    "The Irregular at Magic High School The Movie: The Girl Who Summons the Stars",
                    "MOVIE",
                    1,
                ),
                (
                    130389,
                    "The Irregular at Magic High School: Reminiscence Arc",
                    "SPECIAL",
                    1,
                ),
            ],
        );
        let film = "The Irregular at Magic High School (2014) - S00E08 - The Girl Who Summons \
                    The Stars [Bluray-1080p][Opus 5.1][AV1]-BlackRabbit.mkv";
        let arc = "The Irregular at Magic High School (2014) - S00E09 - The Irregular at Magic \
                   High School Reminiscence Arc [Bluray-1080p][Opus 2.0][Dual Audio][AV1]\
                   -BlackRabbit.mkv";
        let title = "The Irregular at Magic High School The Movie: The Girl Who Summons the Stars";
        let season: Vec<String> = (1..=26)
            .map(|n| format!("The Irregular at Magic High School (2014) - S01E{n:02}.mkv"))
            .collect();
        for names in [
            with(Vec::new(), &[film, arc]),
            with(season.clone(), &[arc, film]),
        ] {
            let at = names.iter().position(|name| name == film).unwrap();
            let read = read_names(&names, title, Some(&show));
            assert_eq!(read.entry, Some(at));
            assert_eq!(read.others.len(), names.len() - 1);
        }
        // The other one ticked: the film is in the pack, and it isn't that.
        let read = one_ticked(&with(Vec::new(), &[film, arc]), 1, title, &show);
        assert_eq!(read.entry, None);
        assert!(read.others.contains(&1));
        // No title to tell by.
        let bare = ["Show Title - S00E08.mkv", "Show Title - S00E09.mkv"];
        assert_eq!(
            read_names(&with(Vec::new(), &bare), title, Some(&show)).entry,
            None
        );
        // The film's own file outranks a special with its name.
        let own =
            "The Irregular at Magic High School The Movie - The Girl Who Summons the Stars.mkv";
        let read = read_names(&with(Vec::new(), &[film, own]), title, Some(&show));
        assert_eq!(read.entry, Some(1));
        assert!(read.others.contains(&0));
    }

    /// A pack's specials are a run that could be the series' own. One of
    /// them ticked alone is a person's pick, and TVDB numbers an OVA so.
    #[test]
    fn a_special_ticked_alone_is_taken_at_its_word() {
        let show = franchise(
            2,
            &[
                (1, "Show Title", "TV", 12),
                (2, "Show Title: A Quiet Day", "OVA", 1),
            ],
        );
        let mut names: Vec<String> = (1..=12)
            .map(|n| format!("Show Title - S01E{n:02}.mkv"))
            .collect();
        names.extend((1..=3).map(|n| format!("Show Title - S00E{n:02}.mkv")));
        let title = "Show Title: A Quiet Day";
        assert_eq!(read_names(&names, title, Some(&show)).others.len(), 15);
        assert!(!one_ticked(&names, 12, title, &show).others.contains(&12));
        assert!(one_ticked(&names, 0, title, &show).others.contains(&0));
    }

    /// File names that leave the show out: a season's episode ticked for a
    /// film is still the season's, and a film counted as one is the film.
    #[test]
    fn a_nameless_episode_ticked_alone_is_no_film() {
        let show = franchise(
            2,
            &[
                (1, "Show Title", "TV", 12),
                (2, "Show Title: A Quiet Day", "MOVIE", 1),
                (3, "Show Title: A Loud Day", "MOVIE", 1),
            ],
        );
        let ticked = |names: &[String]| {
            let read = one_ticked(names, 0, "Show Title: A Quiet Day", &show);
            assert_eq!(read.entry, None, "{names:?}");
            !read.others.contains(&0)
        };
        let run = |before: &str, last: i32| -> Vec<String> {
            (1..=last)
                .map(|n| format!("{before}{n:02} - Chapter Name {n}.mkv"))
                .collect()
        };
        for before in ["S01E", "Season 1/", "Season 1/[Group] ", "", "TV/E"] {
            assert!(!ticked(&run(before, 12)), "{before}");
        }
        for name in ["{}.mkv", "{} [1080p].mkv", "{}. The Harbor.mkv"] {
            let names: Vec<String> = (1..=12)
                .map(|n| name.replace("{}", &format!("{n:02}")))
                .collect();
            assert!(!ticked(&names), "{name}");
        }
        // A season says it, however few files there are.
        assert!(!ticked(&run("S01E", 2)));
        assert!(!ticked(&run("Season 1/", 2)));

        assert!(ticked(&run("Movies/", 2)));
        let mut both = run("Movies/", 2);
        both.extend(run("TV/", 12));
        assert!(ticked(&both));
        let films: Vec<String> = (1..=4)
            .map(|n| format!("Movie {n} - Chapter Name {n}.mkv"))
            .collect();
        assert!(ticked(&films));
        // Its one file, and a season's last number with the film's name.
        assert!(ticked(&run("", 1)));
        assert!(ticked(&run("S01E", 1)));
        for (before, film) in [
            ("", "13 - A Quiet Day"),
            ("S01E", "S01E13 - Show Title: A Quiet Day"),
        ] {
            let mut names = vec![format!("{film} [1080p].mkv")];
            names.extend(run(before, 12));
            assert!(ticked(&names), "{film}");
        }
    }

    /// A show named by a number is not left out of its file names, and one
    /// episode of its own number (`7 Seeds - 07`) is still the season's.
    #[test]
    fn a_show_named_by_a_number_is_read_as_named() {
        for (title, number) in [("86 - Eighty-Six", 1), ("7 Seeds", 7)] {
            let film = format!("{title}: A Quiet Day");
            let show = franchise(2, &[(1, title, "TV", 12), (2, &film, "MOVIE", 1)]);
            for tag in ["", "S01E"] {
                let mut names: Vec<String> = (1..=12)
                    .map(|n| format!("{title} - {tag}{n:02}.mkv"))
                    .collect();
                names.push(format!("{film}.mkv"));
                let read = one_ticked(&names, number - 1, &film, &show);
                assert_eq!(read.entry, None);
                assert!(read.others.contains(&(number - 1)), "{names:?}");
                assert_eq!(one_ticked(&names, 12, &film, &show).entry, Some(12));
                // The film's file left out of the pack.
                names.pop();
                let read = one_ticked(&names, number - 1, &film, &show);
                assert!(read.others.contains(&(number - 1)), "{names:?}");
            }
        }
    }

    #[test]
    fn a_sample_is_not_a_second_film() {
        let names = with(
            season_one(),
            &[
                "[Group] Jujutsu Kaisen 0 [1080p].mkv",
                "Sample/[Group] Jujutsu Kaisen 0 [1080p].mkv",
            ],
        );
        assert_eq!(film(&names).entry, Some(24));
    }
}
