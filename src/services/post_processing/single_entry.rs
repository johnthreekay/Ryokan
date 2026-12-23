//! Which file of a download is a film's, or a one-episode entry's.
//!
//! Such an entry has one slot and most of its releases write no number, so
//! in a pack that also holds a series (`Show S1 + Movie`) the numbers point
//! at the wrong file: `Show - S01E01` reads as the film's episode 1, and
//! the film's own file as no episode. Here the file's name decides: the one
//! that is named as the entry takes the slot, and a run of numbered files is
//! read for it only when no series of the franchise can claim it. Such a run
//! is of films, and one file of it is the entry's.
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
//! `Season 1/01 - Title`), or another film's (below). A film word, the film's
//! own title or a count no higher than the franchise's films makes it a film's.
//!
//! TVDB counts a show's films and OVAs through as season 0, so the number
//! there is of no use: `Show - S00E08 - The Harbor` is told by the title after
//! it (`identify::special_of`), and so is a season's episode 0 (`S06E00`). An
//! entry's only special is its episode 1 whatever it is called
//! (`cour_tags::own_specials`).
//!
//! A run of films (`01` to `08`, each its own entry) gives the entry one
//! file, and the rest are never its episodes 2 and 3
//! (`identify::read_run_of_films`). It is the file with the film's own words
//! in its name (`names_the_target_film`), else the one with the number the
//! film's titles write in the count named most like the run: 1 for the
//! franchise's oldest film, or its part in a run tagged as a TVDB season
//! under another name (`may_count_its_parts`: `Monogatari - S09E02 -
//! Kizumonogatari` of three). Nothing is read from a wider count (`Sailor
//! Moon Movie 2` for `Eternal Part 2`), another show's name (`Dragon Ball Z
//! Movie 1` for a `Dragon Ball` film), or for a later film that has neither a
//! number nor a subtitle. An OVA counted with the films (`Chapter 8`) has the
//! file with its number, unless the title behind it is another entry's (`8 -
//! Future Gospel`, `is_titled_as_another`), ticked alone or not. Nor is a film
//! the special made for it, which has its number. A run under a name that is
//! this film's alone is the film in pieces and keeps its numbers, unless the
//! files say `Movie 2`.
//!
//! One file ticked alone is the film only where the names leave that open. With
//! the film's own file known, by its words or its number, any other stays in the
//! client. With none known, the one ticked is taken unless it has another film's
//! words or number (`may_be_the_targets_number`): `Movie 1` is no second film.
//! That holds for an entry a person picked, not for a match of the Search page
//! ([`read_for_a_match`]).
//!
//! A film AniList gives several episodes is not read this way at all. Over the
//! corpus's 761 multi-file packs and every one-episode entry of their
//! franchises, a file numbered 1 was some such entry's in 3,344 pairs and is
//! in 232; the 59 files found by name were all the right ones.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

use regex_lite::Regex;
use sqlx::SqlitePool;

use crate::models::{metadata_cache, series::Series};
use crate::services::auto_search::{
    normalize_title, numbered_show, numbers_a_film, show_without_part_words,
};
use crate::services::identify::{self, Franchise, RunOfFilms, SpecialOf};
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

/// A number in a file's name: `8`, `08v2`, `8.0`, `E08`.
static NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:ep?)?(\d{1,3})(?:\.\d)?(?:v\d)?\b").expect("NUMBER compiles")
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
    /// Numbered files that are not the entry's, the other films of a run
    /// included, and wanted ones that have another film's number (`Movie
    /// II`). The import adds the unnumbered ones beside it
    /// (`film::complete`).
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

/// A video that is no extra or sample, and what its name says.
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

impl Video<'_> {
    fn title(&self) -> &str {
        self.parsed.series_title.as_deref().unwrap_or_default()
    }

    /// The file's number and the show before it. A title can say `Movie 2`
    /// where the name has no episode.
    fn place_in_a_run(&self) -> Option<(String, i32)> {
        if let Some((show, number)) = numbered_show(self.title())
            && self.span.map_or_else(
                // `Show Season 1 - Part 2` is no film.
                || release_title::parse(&show).seasons.numbers.is_empty(),
                |span| span.first == number,
            )
        {
            return Some((show, number));
        }
        let number = self.span?.first;
        // The title of `Show - 5.0 - Subtitle` is `Show - Subtitle`.
        let file = normalize_title(self.file);
        let mut show = self.title();
        while !file.contains(&normalize_title(show))
            && let Some((before, _)) = show.rsplit_once(" - ")
        {
            show = before;
        }
        Some((show_without_part_words(show), number))
    }

    /// What the name has behind the file's number: `Future Gospel.mkv`.
    fn after_its_number(&self) -> Option<String> {
        let (_, number) = self.place_in_a_run()?;
        let name = self.file.replace('_', " ");
        let its_number = NUMBER
            .captures_iter(&name)
            .find(|c| c[1].parse() == Ok(number))?;
        let after = &name[its_number.get(0)?.end()..];
        let title = after.trim_start_matches([' ', '.', '-', ':', ')', ']']);
        Some(title.to_string())
    }
}

/// `files` are the download's videos for this entry. With no `franchise`
/// to ask, no file is known to be the entry's by name, and a run is never
/// taken for it.
pub(crate) fn read(
    files: &[PackFile],
    anchors: &SeriesAnchors,
    franchise: Option<&Franchise>,
) -> SingleEntryFiles {
    read_files(files, anchors, franchise, true)
}

/// [`read`] for an entry nobody picked, the closest match to a release: a
/// run of films is left undecided. The film ticked in it may be another than
/// the match, and is not to be filed as it.
pub(crate) fn read_for_a_match(
    files: &[PackFile],
    anchors: &SeriesAnchors,
    franchise: Option<&Franchise>,
) -> SingleEntryFiles {
    read_files(files, anchors, franchise, false)
}

fn read_files(
    files: &[PackFile],
    anchors: &SeriesAnchors,
    franchise: Option<&Franchise>,
    reads_runs: bool,
) -> SingleEntryFiles {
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
            let show = (normalize_title(show), span.is_some_and(|s| s.special));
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
        let is_a_special = |s: &media::EpisodeSpan| {
            s.first == s.last && (s.season == Some(0) || s.season.is_some() && s.first == 0)
        };
        let one_special = |v: &Video| v.span.filter(is_a_special);
        let specials: Vec<&Video> = videos
            .iter()
            .filter(|v| {
                let named_so = |f: &Franchise| {
                    identify::special_of(f, v.file) == Some(SpecialOf::Target)
                        || v.span.is_some_and(|s| s.season == Some(0))
                            && !in_a_run(v)
                            && identify::names_only_the_target(f, &v.parsed)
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
    // is its episode 1 then, and with it unticked nothing else is the film.
    if !named.is_empty() {
        let is_named = |v: &Video| named.iter().any(|n| n.idx == v.idx);
        let left_out = !named.iter().any(|v| v.wanted);
        let others = videos
            .iter()
            .filter(|v| (v.span.is_some() || left_out && v.wanted) && !is_named(v))
            .map(|v| v.idx)
            .collect();
        return SingleEntryFiles {
            entry,
            left_out,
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
        let mut read = match a_season {
            Some(episode) => SingleEntryFiles {
                others: HashSet::from([episode.idx]),
                ..Default::default()
            },
            None if reads_runs => read_run_of_films(&videos, franchise),
            None => SingleEntryFiles::default(),
        };
        // Ticked alone or not, another film's number is not the entry's.
        for film in other_films {
            read.entry = read.entry.filter(|entry| *entry != film.idx);
            read.others.insert(film.idx);
        }
        return read;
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

/// The show's name as a run's files write it, and each file's number.
type Run<'v, 'f> = (String, Vec<(i32, &'v Video<'f>)>);

/// Reads a pack in which every run can be of films (`Movie 1` to `Movie 5`).
/// The entry is the file with its own number or its own words, or where no
/// file has them, the one ticked. The rest are other entries', never its
/// episodes 2 and 3.
fn read_run_of_films(videos: &[Video], franchise: Option<&Franchise>) -> SingleEntryFiles {
    let undecided = SingleEntryFiles::default();
    let Some(franchise) = franchise else {
        return undecided;
    };
    let mut runs: HashMap<String, Run> = HashMap::new();
    for v in videos.iter().filter(|v| !v.show.1) {
        if let Some((show, number)) = v.place_in_a_run() {
            runs.entry(normalize_title(&show))
                .or_insert_with(|| (show, Vec::new()))
                .1
                .push((number, v));
        }
    }
    runs.retain(|_, (_, run)| run.iter().any(|(number, _)| *number != run[0].0));
    if runs.is_empty() {
        return undecided;
    }

    let highest = |run: &[(i32, &Video)]| run.iter().map(|(number, _)| *number).max().unwrap_or(0);
    // The film's number in each run that says it.
    let mut own_numbers: HashMap<&String, i32> = HashMap::new();
    let mut films: Vec<(i32, &Video)> = Vec::new();
    for (name, (show, run)) in &runs {
        let highest = highest(run);
        // `Monogatari - S09E02 - Kizumonogatari` has a series' name, and is
        // here because it counts the film's parts.
        let counts_its_parts = run.iter().all(|(_, v)| {
            identify::may_be_a_series_episode(franchise, &v.parsed)
                && identify::may_count_its_parts(franchise, v.file, &v.parsed, highest)
        });
        let counts_films = run.iter().all(|(_, v)| numbers_a_film(v.title()));
        let part =
            identify::part_of_the_target(franchise).filter(|_| counts_its_parts && !counts_films);
        let count = part.map_or_else(
            || identify::read_run_of_films(franchise, show, counts_films),
            RunOfFilms::Counts,
        );
        if let RunOfFilms::Counts(number) = count {
            own_numbers.insert(name, number);
        }
        match count {
            RunOfFilms::No => return undecided,
            // `Movie 3` and `Finale Part 3` count no OVAs or specials.
            RunOfFilms::Counts(_)
                if franchise.target().format != "MOVIE"
                    && run.iter().any(|(_, v)| v.parsed.movie || v.span.is_none()) => {}
            RunOfFilms::Counts(number) => {
                films.extend(run.iter().filter(|(theirs, _)| *theirs == number));
            }
            RunOfFilms::TargetUnknown => {}
        }
    }
    // The film's own words in a file's name go before its number, also where
    // the file spells the show another way than the run. A special made for the
    // film has them too (`Ordinal Scale - Sword Art Offline - 01`), so outside
    // the runs the file's only number has to be a film's (`Movie 1`).
    let named = |v: &Video| identify::names_the_target_film(franchise, v.title());
    let in_runs = || runs.values().flat_map(|(_, run)| run).copied();
    let is_in_a_run = |v: &Video| in_runs().any(|(_, other)| other.idx == v.idx);
    let films_outside = videos
        .iter()
        .filter(|v| {
            !v.show.1 && v.parsed.episodes.is_none() && numbers_a_film(v.title()) && !is_in_a_run(v)
        })
        .filter_map(|v| Some((v.place_in_a_run()?.1, v)));
    let told: Vec<(i32, &Video)> = in_runs()
        .chain(films_outside)
        .filter(|(_, v)| named(v) == Some(true))
        .collect();
    if !told.is_empty() && told.iter().all(|(number, _)| *number == told[0].0) {
        films = told;
    }
    let is_titled_as_another = |v: &Video| {
        let title = v.after_its_number();
        title.is_some_and(|title| identify::is_titled_as_another(franchise, &title))
    };
    films.retain(|(_, v)| {
        !v.parsed.half_episode
            && v.span.is_none_or(|s| s.first == s.last)
            && named(v) != Some(false)
    });

    let mut ticked = videos.iter().filter(|v| v.wanted);
    let ticked_alone = ticked.next().filter(|_| ticked.next().is_none());
    if let Some(only) = ticked_alone {
        let is_the_one = |(_, v): &(i32, &Video)| v.idx == only.idx;
        let is_named = named(only);
        if films.iter().any(is_the_one) {
            films.retain(is_the_one);
        } else if films.is_empty() || is_named == Some(true) {
            let Some((name, show, run, place)) = runs.iter().find_map(|(name, (show, run))| {
                Some((name, show, run, run.iter().copied().find(is_the_one)?))
            }) else {
                return undecided;
            };
            let may_be_its_number = || {
                let counted = own_numbers.get(name).copied();
                let last = Some(highest(run));
                identify::may_be_the_targets_number(franchise, show, place.0, counted, last)
            };
            let is_the_film = is_named.unwrap_or_else(may_be_its_number);
            films = is_the_film.then_some(place).into_iter().collect();
        }
    }
    // Ticked alone or not.
    films.retain(|(_, v)| !is_titled_as_another(v));
    let mut wanted = films.iter().filter(|(_, v)| v.wanted);
    let entry = match (wanted.next(), wanted.next()) {
        (Some((_, only)), None) => Some(only.idx),
        _ => None,
    };
    // Two copies of the first film are both its episode 1. Two of film 2
    // are no episode 2.
    let is_the_film = |v: &Video| {
        films
            .iter()
            .any(|(number, film)| *number == 1 && film.idx == v.idx)
    };
    let is_ticked_alone = |v: &Video| ticked_alone.is_some_and(|only| only.idx == v.idx);
    let others = videos
        .iter()
        .filter(|v| v.span.is_some() || is_in_a_run(v) || is_ticked_alone(v))
        .filter(|v| Some(v.idx) != entry && !is_the_film(v))
        .map(|v| v.idx)
        .collect();
    SingleEntryFiles {
        entry,
        left_out: !films.is_empty() && films.iter().all(|(_, v)| !v.wanted),
        others,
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
    /// under a name that is not theirs. Each film has the file with its
    /// number.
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
        for (film, (id, title)) in [
            (9260, "Kizumonogatari I: Tekketsu-hen"),
            (21399, "Kizumonogatari II: Nekketsu-hen"),
            (21400, "Kizumonogatari III: Reiketsu-hen"),
        ]
        .into_iter()
        .enumerate()
        {
            let franchise = graph.build(id, &[]).unwrap();
            let read = |names: &[String]| read_names(names, title, Some(&franchise));
            let films = read(&run(9, 3, " - Kizumonogatari"));
            assert_eq!(films, only_film(film, 3), "{title}");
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

    /// The file at `film` is the entry's, and no other of the `files` is.
    fn only_film(film: usize, files: usize) -> SingleEntryFiles {
        SingleEntryFiles {
            entry: Some(film),
            others: (0..files).filter(|idx| *idx != film).collect(),
            ..Default::default()
        }
    }

    fn none_of(files: usize) -> SingleEntryFiles {
        SingleEntryFiles {
            entry: None,
            others: (0..files).collect(),
            ..Default::default()
        }
    }

    /// `(id, romaji, english, year)` of the films of one franchise.
    fn films_of(target: i64, films: &[(i64, &str, &str, i32)]) -> Franchise {
        graph_of(films).build(target, &[]).unwrap()
    }

    fn graph_of(films: &[(i64, &str, &str, i32)]) -> FranchiseGraph {
        FranchiseGraph {
            nodes: films
                .iter()
                .map(|(id, romaji, english, year)| GraphNode {
                    id: *id,
                    title_romaji: romaji.to_string(),
                    title_english: english.to_string(),
                    format: "MOVIE".to_string(),
                    episodes: Some(1),
                    season_year: Some(*year),
                    ..GraphNode::default()
                })
                .collect(),
            edges: films
                .windows(2)
                .map(|pair| GraphEdge {
                    from: pair[1].0,
                    to: pair[0].0,
                    relation: "PREQUEL".to_string(),
                })
                .collect(),
            ..FranchiseGraph::default()
        }
    }

    /// Films numbered through, each its own entry: `01` is the first film's,
    /// also when the films follow a series with another name, and the later
    /// ones are not its episodes.
    #[test]
    fn a_run_of_films_has_one_file_for_the_first() {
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
        assert_eq!(read, only_film(0, 4));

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
        assert_eq!(read, only_film(0, 4));
        // The series' own run is not the first film's.
        let read = read_names(
            &run("Tank Club"),
            "Tank Club Finale Part 1",
            Some(&after_a_series),
        );
        assert_eq!(read.others, (0..4).collect());
        // Cut in pieces, under a name that is this film's alone.
        let read = read_names(&run("Film Saga Dawn"), "Film Saga: Dawn", Some(&films));
        assert_eq!(read, SingleEntryFiles::default());
    }

    /// Of a pack of numbered films a later one has its own file, whatever
    /// place its titles and the files give the number.
    #[test]
    fn a_later_film_has_the_file_with_its_number() {
        let keroro = [
            (
                2407,
                "Keroro Gunsou Movie 1",
                "Sergeant Keroro: The Super Duper Movie",
                2006,
            ),
            (
                2408,
                "Keroro Gunsou Movie 2: Shinkai no Princess de Arimasu!",
                "Sergeant Keroro: The Super Duper Movie 2",
                2007,
            ),
            (
                5290,
                "Keroro Gunsou Movie 3: Tenkuu Daikessen de Arimasu!",
                "Sergeant Keroro: The Super Duper Movie 3",
                2008,
            ),
        ];
        let broken_blade = [
            (6772, "Break Blade 1: Kakusei no Toki", "Broken Blade", 2010),
            (
                8514,
                "Break Blade 2: Ketsubetsu no Michi",
                "Broken Blade 2",
                2010,
            ),
            (
                9252,
                "Break Blade 3: Kyoujin no Ato",
                "Broken Blade 3",
                2010,
            ),
        ];
        let heavens_feel = [
            (
                20791,
                "Fate/stay night [Heaven's Feel] I. presage flower",
                "Fate/stay night [Heaven's Feel] I. presage flower",
                2017,
            ),
            (
                21718,
                "Fate/stay night [Heaven's Feel] II. lost butterfly",
                "Fate/stay night [Heaven's Feel] II. lost butterfly",
                2019,
            ),
            (
                21719,
                "Fate/stay night [Heaven's Feel] III. spring song",
                "Fate/stay night [Heaven\u{2019}s Feel] III. spring song",
                2020,
            ),
        ];
        let numbered = |name: &str| -> Vec<String> {
            (1..=3)
                .map(|n| name.replace("{}", &n.to_string()))
                .collect()
        };
        let garden_of_sinners = [
            (
                2593,
                "Kara no Kyoukai: Fukan Fuukei",
                "the Garden of sinners Chapter 1: Thanatos. (Overlooking View)",
                2007,
            ),
            (
                3782,
                "Kara no Kyoukai: Satsujin Kousatsu (Zen)",
                "the Garden of sinners Chapter 2: \u{2026}and nothing heart. (Murder Speculation Part A)",
                2008,
            ),
            (
                3783,
                "Kara no Kyoukai: Tsuukaku Zanryuu",
                "the Garden of sinners Chapter 3: ever cry, never life. (Remaining Sense of Pain)",
                2008,
            ),
        ];
        for (films, files) in [
            (
                &keroro,
                numbered("Keroro Super Duper Movie {} [1080p] [NETFLIX].mkv"),
            ),
            (
                &garden_of_sinners,
                [
                    "1.0 - Overlooking View",
                    "2.0 - Murder Speculation (Part 1)",
                    "3.0 - Remaining Sense of Pain",
                ]
                .map(|film| format!("[Fortissimo] Kara no Kyoukai - {film}.mkv"))
                .to_vec(),
            ),
            (
                &broken_blade,
                numbered("[youshikibi] Broken Blade - Movie {} (BD 1280x720 h264 AC3).mp4"),
            ),
            (
                &heavens_feel,
                numbered("[naiyas] Fate Stay Night Heaven's Feel - 0{} [BD 1080P].mkv"),
            ),
        ] {
            for (idx, (id, title, ..)) in films.iter().enumerate() {
                let read = read_names(&files, title, Some(&films_of(*id, films)));
                assert_eq!(read, only_film(idx, 3), "{title}");
            }
        }
        // Two files with its number: neither is known to be it, and neither
        // is its episode 2.
        let mut files = numbered("Keroro Super Duper Movie {} [1080p] [NETFLIX].mkv");
        files.push("Keroro Super Duper Movie 2 [720p] [NETFLIX].mkv".to_string());
        let film_2 = films_of(2408, &keroro);
        let read = read_names(&files, keroro[1].1, Some(&film_2));
        assert_eq!(read, none_of(4));
        // Of the two, the one ticked is the person's answer. The third film
        // is not.
        let read = one_ticked(&files, 1, keroro[1].1, &film_2);
        assert_eq!(read, only_film(1, 4));
        let read = one_ticked(&files, 2, keroro[1].1, &film_2);
        assert_eq!((read.entry, read.left_out), (None, true));
        assert!(read.others.contains(&2));
    }

    const CHAPTER_8: &str = "Kara no Kyoukai: Shuushou";

    /// The eighth part of seven films, an OVA.
    fn chapter_8() -> Franchise {
        let mut graph = graph_of(&[
            (
                2593,
                "Kara no Kyoukai: Fukan Fuukei",
                "the Garden of sinners Chapter 1: Thanatos. (Overlooking View)",
                2007,
            ),
            (
                5205,
                "Kara no Kyoukai: Satsujin Kousatsu (Kou)",
                "the Garden of sinners Chapter 7: \u{2026}\u{2026}not nothing heart. (Murder Speculation Part B)",
                2009,
            ),
            (
                6624,
                "Kara no Kyoukai Remix: Gate of seventh heaven",
                "",
                2009,
            ),
            (
                6954,
                "Kara no Kyoukai: Shuushou",
                "the Garden of sinners Chapter 8: The Final Chapter",
                2011,
            ),
            (
                14807,
                "Kara no Kyoukai: Mirai Fukuin",
                "the Garden of sinners -recalled out summer-",
                2013,
            ),
        ]);
        graph.nodes[3].format = "OVA".to_string();
        graph.nodes[3].synonyms = vec!["The Garden of Sinners: Epilogue".to_string()];
        graph.nodes[4].synonyms = vec!["The Garden of Sinners: Future Gospel".to_string()];
        graph.build(6954, &[]).unwrap()
    }

    /// It has the file with its number, and no film's.
    #[test]
    fn a_part_of_another_format_is_counted_with_the_films() {
        let chapter_8 = chapter_8();
        let read = |names: &[String]| read_names(names, CHAPTER_8, Some(&chapter_8));
        // nyaa.si 1933539 and 2079423.
        for number in ["", ".0"] {
            let files = [
                format!("1{number} - Overlooking View"),
                format!("7{number} - Murder Speculation (Second Half)"),
                format!("8{number} - Epilogue"),
                format!("9{number} - Future Gospel"),
            ]
            .map(|film| format!("[Fortissimo] Kara no Kyoukai - {film}.mkv"));
            assert_eq!(read(&files), only_film(2, 4), "{number}");
        }
        // nyaa.si 1195526 numbers the films alone.
        let films: Vec<String> = (1..=7)
            .map(|n| format!("[Cleo]Kara_no_Kyoukai_-_{n:02}_(10bit_BD1080p_x265).mkv"))
            .collect();
        assert_eq!(read(&films), none_of(7));
    }

    /// The number is the OVA's and the title a film's, ticked alone or not.
    #[test]
    fn a_file_titled_as_another_entry_is_not_the_part_with_its_number() {
        let chapter_8 = chapter_8();
        for number in ["- 08", "08", "- E08"] {
            let pack = |title: &str| {
                [
                    "- 01 - Overlooking View".to_string(),
                    "- 07 - Murder Speculation (Part B)".to_string(),
                    format!("{number} - {title}"),
                    "- 09 - Extra Chorus".to_string(),
                ]
                .map(|file| format!("[G] Kara no Kyoukai {file} (BD 1080p).mkv"))
            };
            for film in ["Future Gospel", "Mirai Fukuin", "Gate of Seventh Heaven"] {
                let files = pack(film);
                let read = read_names(&files, CHAPTER_8, Some(&chapter_8));
                assert_eq!(read, none_of(4), "{number} - {film}");
                let alone = one_ticked(&files, 2, CHAPTER_8, &chapter_8);
                assert_eq!(alone, none_of(4), "{number} - {film}, ticked alone");
            }
            for own in ["Epilogue", "Shuushou"] {
                let read = read_names(&pack(own), CHAPTER_8, Some(&chapter_8));
                assert_eq!(read, only_film(2, 4), "{number} - {own}");
            }
        }
    }

    /// The special of the fourth film has its number too, and the film's file
    /// is not the special's.
    #[test]
    fn a_film_is_not_the_special_counted_with_it() {
        let mut graph = graph_of(&[
            (
                101595,
                "Princess Principal: Crown Handler - Chapter 1",
                "Princess Principal: ~Crown Handler~ 1",
                2021,
            ),
            (
                186716,
                "Princess Principal: Crown Handler - Chapter 4",
                "",
                2025,
            ),
            (
                203127,
                "Princess Principal: Crown Handler - Chapter 4: Fabulous Platypus",
                "",
                2026,
            ),
        ]);
        graph.nodes[2].format = "OVA".to_string();
        let special = graph.build(203127, &[]).unwrap();
        // nyaa.si 2179719.
        let files = [1, 4].map(|n| {
            format!("[Anime-FLAC] Princess Principal - Crown Handler Chapter {n} (BDRip 1080p HEVC FLAC).mkv")
        });
        let read = read_names(&files, &graph.nodes[2].title_romaji, Some(&special));
        assert_eq!(read, none_of(2));
    }

    /// The specials have their films' numbers, and a title of their own behind
    /// them.
    #[test]
    fn a_special_made_for_a_film_is_not_the_film() {
        let graph = corpus_graph();
        let index = graph.index();
        // nyaa.si 2181346.
        let titles = [
            "Busy Easy Money",
            "Revealing Reviews",
            "Cost for Custom Cars",
            "Fabulous Platypus",
        ];
        let files: Vec<String> = (1..)
            .zip(titles)
            .map(|(n, title)| {
                format!("[Anime-FLAC] Princess Principal - Crown Handler Chapter {n} - {title} (BD 1080p HEVC FLAC).mkv")
            })
            .collect();
        let films = [101595, 129759, 137612, 186716];
        let specials = [135255, 143202, 166977, 203127];
        // `Custom` is a word of releases, and ends the third's title.
        for ticked in [0, 1, 3] {
            for (id, entry) in [(films[ticked], None), (specials[ticked], Some(ticked))] {
                let node = graph.nodes.iter().find(|n| n.id == id).unwrap();
                let show = index.franchise(id).unwrap();
                let read = one_ticked(&files, ticked, &node.title_romaji, &show);
                assert_eq!(read.entry, entry, "{}", node.title_romaji);
            }
        }
    }

    /// `Golgo 13` counts nothing: its film gets no episode of the series, which
    /// AniList does not relate to it.
    #[test]
    fn a_number_every_entry_has_counts_no_films() {
        let mut graph = graph_of(&[
            (1760, "Golgo 13", "Golgo 13: The Professional", 1983),
            (1761, "Golgo 13: QUEEN BEE", "Golgo 13: Queen Bee", 1998),
        ]);
        graph.nodes[1].format = "OVA".to_string();
        // nyaa.si 383370.
        let files: Vec<String> = (3..=5)
            .map(|n| format!("[Seisenshi]_Golgo_13_{n:02}_-_[DVD][H264][1024x560][AC3].mkv"))
            .collect();
        for id in [1760, 1761] {
            let read = read_names(&files, "Golgo 13", graph.build(id, &[]).as_ref());
            assert_eq!(read.entry, None, "{id}");
        }
    }

    /// nyaa.si 405889: the first film's file spells the show apart from the
    /// others' and has the film's own words.
    #[test]
    fn a_film_named_in_full_is_found_beside_a_run_spelled_another_way() {
        let films = films_of(
            452,
            &[
                (
                    452,
                    "Inuyasha: Toki wo Koeru Omoi",
                    "InuYasha the Movie: Affections Touching Across Time",
                    2001,
                ),
                (
                    450,
                    "Inuyasha: Kagami no Naka no Mugenjo",
                    "InuYasha the Movie 2: The Castle Beyond the Looking Glass",
                    2002,
                ),
                (
                    451,
                    "Inuyasha: Tenka Hadou no Ken",
                    "InuYasha the Movie 3: Swords of an Honorable Ruler",
                    2003,
                ),
            ],
        );
        let files = [
            "Inuyasha Movie 1/Inu Yasha Movie 1 - Affections Touching Across Time.mkv",
            "Inuyasha Movie 2/Inuyasha Movie 2.mkv",
            "Inuyasha Movie 3/Inuyasha Movie 3.mkv",
        ]
        .map(|file| format!("Inuyasha All 4 Movies/{file}"));
        let read = read_names(&files, "Inuyasha: Toki wo Koeru Omoi", Some(&films));
        assert_eq!(read, only_film(0, 3));
    }

    /// The special made for the first film has the film's words and a number of
    /// its own.
    #[test]
    fn a_special_named_after_a_film_is_not_the_film() {
        let mut graph = graph_of(&[
            (
                21403,
                "Sword Art Online: Ordinal Scale",
                "Sword Art Online the Movie: Ordinal Scale",
                2017,
            ),
            (
                124140,
                "Sword Art Online: Progressive - Hoshinaki Yoru no Aria",
                "Sword Art Online the Movie -Progressive- Aria of a Starless Night",
                2021,
            ),
            (
                140999,
                "Sword Art Online: Progressive - Kuraki Yuuyami no Scherzo",
                "Sword Art Online the Movie -Progressive- Scherzo of Deep Night",
                2022,
            ),
            (
                101965,
                "Sword Art Online: Ordinal Scale - Sword Art Offline",
                "Sword Art Online Movie: Ordinal Scale - Sword Art Offline",
                2017,
            ),
        ]);
        graph.nodes[3].format = "SPECIAL".to_string();
        let ordinal_scale = graph.build(21403, &[]).unwrap();
        for special in [
            "Sword Art Online: Ordinal Scale - Sword Art Offline - 01",
            "Sword Art Online Movie: Ordinal Scale - Sword Art Offline - 01",
        ] {
            let files = [
                "Sword Art Online Movie 1",
                "Sword Art Online Movie 2",
                "Sword Art Online Movie 3",
                special,
            ]
            .map(|file| format!("[G] {file}.mkv"));
            let title = &graph.nodes[0].title_romaji;
            let read = read_names(&files, title, Some(&ordinal_scale));
            assert_eq!(read, only_film(0, 4), "{special}");
        }
    }

    /// A film with no number of its own is told by its subtitle, and its
    /// file is not known without one.
    #[test]
    fn a_film_without_a_number_is_told_by_its_subtitle_or_not_at_all() {
        let made_in_abyss = [
            (
                101343,
                "Made in Abyss: Tabidachi no Yoake",
                "Made in Abyss: Journey's Dawn",
                2019,
            ),
            (
                101344,
                "Made in Abyss: Hourou Suru Tasogare",
                "Made in Abyss: Wandering Twilight",
                2019,
            ),
            (
                100643,
                "Made in Abyss: Fukaki Tamashii no Reimei",
                "Made in Abyss: Dawn of the Deep Soul",
                2020,
            ),
        ];
        let named: Vec<String> = [
            "Movie 1 - Tabidachi no Yoake",
            "Movie 2 - Hourou Suru Tasogare",
            "Movie 3 - Fukaki Tamashii no Reimei",
        ]
        .iter()
        .map(|film| format!("Made in Abyss {film} - ENG 720p WEB x264 -ReUpload (HIDIVE).mkv"))
        .collect();
        let bare: Vec<String> = (1..=3)
            .map(|n| format!("[Group] Made in Abyss Movie {n} [1080p].mkv"))
            .collect();
        for (idx, (id, title, ..)) in made_in_abyss.iter().enumerate() {
            let films = films_of(*id, &made_in_abyss);
            let read = read_names(&named, title, Some(&films));
            assert_eq!(read, only_film(idx, 3), "{title}");
            let read = read_names(&bare, title, Some(&films));
            assert_eq!(read, none_of(3), "{title}");
        }
    }

    /// `Movie 2` in a file's title counts films, also where the name has no
    /// episode, the franchise has no other film or the count is long.
    #[test]
    fn a_title_that_says_movie_counts_films() {
        let bleach = [
            (
                1686,
                "BLEACH: MEMORIES OF NOBODY",
                "Bleach the Movie: Memories of Nobody",
                2006,
            ),
            (
                2889,
                "BLEACH: The DiamondDust Rebellion - Mou Hitotsu no Hyourinmaru",
                "Bleach the Movie: The DiamondDust Rebellion",
                2007,
            ),
            (
                4835,
                "BLEACH: Fade to Black - Kimi no Na wo Yobu",
                "Bleach the Movie: Fade to Black",
                2008,
            ),
        ];
        let files = [
            "01: Memories of Nobody",
            "02: The DiamondDust Rebellion",
            "03: Fade to Black",
        ]
        .map(|film| format!("[NP-Complete] Bleach Movie {film}.mkv"));
        for (idx, (id, title, ..)) in bleach.iter().enumerate() {
            let read = read_names(&files, title, Some(&films_of(*id, &bleach)));
            assert_eq!(read, only_film(idx, 3), "{title}");
        }

        let keroro = [
            "Keroro Super Duper Movie 1 [1080p] [NETFLIX].mkv",
            "Keroro Super Duper Movie 2 [1080p] [NETFLIX].mkv",
            "Keroro Super Duper Movie 3 [1080p] [NETFLIX].mkv",
        ];
        let crayon = [
            "[BuriBuri] Crayon Shin-chan - Movie 10 [1080p].mkv",
            "[BuriBuri] Crayon Shin-chan - Movie 24 [1080p].mkv",
            "[BuriBuri] Crayon Shin-chan - Movie 25 [1080p].mkv",
        ];
        for (films, files, film) in [
            (
                &[(
                    2407,
                    "Keroro Gunsou Movie 1",
                    "Sergeant Keroro: The Super Duper Movie",
                    2006,
                )][..],
                &keroro[..],
                0,
            ),
            (
                &[(
                    100289,
                    "Crayon Shin-chan: Bakusui! Yumemi World Dai Totsugeki",
                    "Crayon Shin-chan Movie 24: Bakusui! Yumemi World Dai Totsugeki",
                    2016,
                )],
                &crayon,
                1,
            ),
        ] {
            let (id, romaji, english, _) = films[0];
            let names = with(Vec::new(), files);
            let read = read_names(&names, romaji, Some(&films_of(id, films)));
            assert_eq!(read, only_film(film, files.len()), "{english}");
        }

        // The name before the number ends in what is counted.
        let mut love_live = graph_of(&[
            (
                166476,
                "Love Live! Nijigasaki Gakuen School Idol Doukoukai: Kanketsu-hen 1",
                "Love Live! Nijigasaki High School Idol Club The Movie \u{2013} Finale \u{2013} Chapter 1",
                2024,
            ),
            (
                183384,
                "Love Live! Nijigasaki Gakuen School Idol Doukoukai: Kanketsu-hen 2",
                "",
                2025,
            ),
        ]);
        love_live.nodes.push(GraphNode {
            id: 113970,
            title_romaji: "Love Live! Nijigasaki Gakuen School Idol Doukoukai".to_string(),
            title_english: "Love Live! Nijigasaki High School Idol Club".to_string(),
            format: "TV".to_string(),
            episodes: Some(13),
            season_year: Some(2020),
            ..GraphNode::default()
        });
        love_live.edges.push(GraphEdge {
            from: 166476,
            to: 113970,
            relation: "PREQUEL".to_string(),
        });
        let files = ["1 [1080p h.265]", "2 (1080p)"].map(|chapter| {
            format!("Love Live! Nijigasaki High School Idol Club the Movie - Chapter {chapter}.mkv")
        });
        let title = love_live.nodes[0].title_romaji.clone();
        let read = read_names(&files, &title, love_live.build(166476, &[]).as_ref());
        assert_eq!(read, only_film(0, 2));
    }

    /// Another show's films, a later film known as one by a synonym alone,
    /// and a season in parts: no file is known to be the film.
    #[test]
    fn a_run_that_is_not_of_the_films_show_gives_it_nothing() {
        let dragon_ball = [
            (
                502,
                "Dragon Ball: Shen Long no Densetsu",
                "Dragon Ball: Curse of the Blood Rubies",
                1986,
            ),
            (
                894,
                "Dragon Ball Z: Ora no Gohan wo Kaese!!",
                "Dragon Ball Z: Dead Zone",
                1989,
            ),
        ];
        let files = [
            "Dragon Ball Z - Movie 01 - Dead Zone [720p-BDRip][Unison Fansub].mkv",
            "Dragon Ball Z - Movie 15 - Resurrection 'F' [DragonTeam&CF&B][remux][720p][1676C2FE].mkv",
        ]
        .map(String::from);
        let read =
            |id: i64, title: &str| read_names(&files, title, Some(&films_of(id, &dragon_ball)));
        assert_eq!(read(502, dragon_ball[0].1), none_of(2));
        assert_eq!(read(894, dragon_ball[1].1), only_film(0, 2));

        let gundam = [
            (
                1091,
                "Kidou Senshi Gundam II: Ai Senshi-hen",
                "Mobile Suit Gundam II: Soldiers of Sorrow",
                1981,
            ),
            (
                1092,
                "Kidou Senshi Gundam III: Meguriai Sora-hen",
                "Mobile Suit Gundam III: Encounters in Space",
                1982,
            ),
        ];
        let reconguista = [
            (
                114334,
                "Gundam: G no Reconguista II - Bellri Gekishin",
                "Reconguista in G the Movie II Bellri\u{2019}s Fierce Charge",
                2020,
            ),
            (
                132324,
                "Gundam: G no Reconguista III - Uchuu kara no Isan",
                "Reconguista in G the Movie III Legacy from Space",
                2021,
            ),
        ];
        let files = [
            "[EG]Mobile_Suit_Gundam_Movie_II_BD(Triple-Audio)[B9F6FD65].mkv",
            "[EG]Mobile_Suit_Gundam_Movie_III_BD(Triple-Audio)[47A4AA14].mkv",
        ]
        .map(String::from);
        for idx in 0..2 {
            let (id, title, ..) = gundam[idx];
            let read = read_names(&files, title, Some(&films_of(id, &gundam)));
            assert_eq!(read, only_film(idx, 2), "{title}");
            let (id, title, ..) = reconguista[idx];
            let read = read_names(&files, title, Some(&films_of(id, &reconguista)));
            assert_eq!(read, none_of(2), "{title}");
        }

        let mut mygo = graph_of(&[
            (
                173174,
                "BanG Dream! It's MyGO!!!!!: Haru no Hidamari, Mayoi Neko",
                "",
                2024,
            ),
            (
                182241,
                "BanG Dream! It's MyGO!!!!!: Utau, Bokura ni Nareru Uta & FILM LIVE",
                "",
                2024,
            ),
        ]);
        for (node, n) in mygo.nodes.iter_mut().zip(1..) {
            node.synonyms = vec![format!("BanG Dream! It's MyGO!!!!! Movie {n}")];
        }
        let files = [
            "Part 1 Spring Sunshine, Lost Cat",
            "Part 2 Sing, Songs That Become Us & Film Live",
        ]
        .map(|film| {
            format!("[DBD-Raws][MyGO!!!!! The Movie - {film}][1080P][BDRip][HEVC-10bit][FLAC].mkv")
        });
        for (id, title, wanted) in [
            (173174, mygo.nodes[0].title_romaji.clone(), only_film(0, 2)),
            (182241, mygo.nodes[1].title_romaji.clone(), none_of(2)),
        ] {
            let films = mygo.build(id, &[]).unwrap();
            assert_eq!(read_names(&files, &title, Some(&films)), wanted, "{title}");
        }

        let one_piece = films_of(
            459,
            &[
                (459, "ONE PIECE (Movie)", "ONE PIECE: The Movie", 2000),
                (
                    460,
                    "ONE PIECE: Nejimaki-jima no Bouken",
                    "One Piece: Clockwork Island Adventure",
                    2001,
                ),
            ],
        );
        let files: Vec<String> = (1..=3)
            .map(|n| format!("[df68] One Piece Season 01 - Part {n} [1080p][x264][JPN][SUB].mkv"))
            .collect();
        let read = read_names(&files, "ONE PIECE (Movie)", Some(&one_piece));
        // `Part 2` and `Part 3` have another film's number.
        assert_eq!((read.entry, read.others), (None, HashSet::from([1, 2])));
    }

    /// The films of a franchise counted through give a later pair of films
    /// no number: `Sailor Moon Movie 2` is the film of 1994.
    #[test]
    fn a_wider_count_is_not_the_films_own() {
        let films = films_of(
            103712,
            &[
                (
                    531,
                    "Bishoujo Senshi Sailor Moon R: THE MOVIE",
                    "Sailor Moon R: The Movie",
                    1993,
                ),
                (
                    997,
                    "Bishoujo Senshi Sailor Moon S: Kaguya Hime no Koibito",
                    "Sailor Moon S Movie: Hearts in Ice",
                    1994,
                ),
                (
                    103713,
                    "Bishoujo Senshi Sailor Moon: Eternal - Zenpen",
                    "Pretty Guardian Sailor Moon Eternal The Movie Part 1",
                    2021,
                ),
                (
                    103712,
                    "Bishoujo Senshi Sailor Moon: Eternal - Kouhen",
                    "Pretty Guardian Sailor Moon Eternal The Movie Part 2",
                    2021,
                ),
            ],
        );
        let title = "Pretty Guardian Sailor Moon Eternal The Movie Part 2";
        let run = |show: &str, last: i32| -> Vec<String> {
            (1..=last)
                .map(|n| format!("[Group] {show} Movie {n} [1080p].mkv"))
                .collect()
        };
        let read = read_names(&run("Sailor Moon", 3), title, Some(&films));
        assert_eq!(read, none_of(3));
        let read = read_names(&run("Sailor Moon Eternal", 2), title, Some(&films));
        assert_eq!(read, only_film(1, 2));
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
            assert!(read.others.contains(&(1 - own)), "{title}");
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
                let entry = (ticked == own).then_some(ticked);
                let refused = (1..files.len()).filter(|idx| Some(*idx) != entry);
                assert_eq!(read.entry, entry, "{title}: {ticked}");
                assert_eq!(read.others, refused.collect(), "{title}: {ticked}");
            }
        }
        // What is left out is no reason to refuse the one ticked.
        let show = franchise(1090, &gundam);
        let read = one_ticked(&files, 0, "Mobile Suit Gundam I", &show);
        assert_eq!(read, SingleEntryFiles::default());
    }

    /// A run of films is read for each of them with each file ticked alone. The
    /// file is the film's own or no film's, also where only their order says
    /// which film it is.
    #[test]
    fn another_film_of_the_run_ticked_alone_is_not_the_film() {
        type Film = (i64, &'static str, &'static str, i32);
        let one_piece: &[Film] = &[
            (459, "ONE PIECE (Movie)", "ONE PIECE: The Movie", 2000),
            (
                460,
                "ONE PIECE: Nejimaki-jima no Bouken",
                "One Piece: Clockwork Island Adventure",
                2001,
            ),
            (
                461,
                "ONE PIECE: Chinjuu-jima no Chopper Oukoku",
                "One Piece: Chopper\u{2019}s Kingdom on the Island of Strange Animals",
                2002,
            ),
        ];
        let inuyasha: &[Film] = &[
            (
                452,
                "Inuyasha: Toki wo Koeru Omoi",
                "InuYasha the Movie: Affections Touching Across Time",
                2001,
            ),
            (
                450,
                "Inuyasha: Kagami no Naka no Mugenjo",
                "InuYasha the Movie 2: The Castle Beyond the Looking Glass",
                2002,
            ),
            (
                451,
                "Inuyasha: Tenka Hadou no Ken",
                "InuYasha the Movie 3: Swords of an Honorable Ruler",
                2003,
            ),
            (
                449,
                "Inuyasha: Guren no Houraijima",
                "InuYasha the Movie 4: Fire on the Mystic Island",
                2004,
            ),
        ];
        let edinburgh: &[Film] = &[
            (
                141352,
                "Nanatsu no Taizai: Ensa no Edinburgh - Zenpen",
                "The Seven Deadly Sins: Grudge of Edinburgh Part 1",
                2022,
            ),
            (
                2,
                "Nanatsu no Taizai: Ensa no Edinburgh - Kouhen",
                "The Seven Deadly Sins: Grudge of Edinburgh Part 2",
                2023,
            ),
        ];
        let dededede: &[Film] = &[
            (
                146609,
                "Dead Dead Demon's Dededededestruction Zenshou",
                "",
                2024,
            ),
            (
                176218,
                "Dead Dead Demon's Dededededestruction Koushou",
                "",
                2024,
            ),
        ];
        let keroro: &[Film] = &[
            (
                2407,
                "Keroro Gunsou Movie 1",
                "Sergeant Keroro: The Super Duper Movie",
                2006,
            ),
            (
                2408,
                "Keroro Gunsou Movie 2: Shinkai no Princess de Arimasu!",
                "Sergeant Keroro: The Super Duper Movie 2",
                2007,
            ),
            (
                5290,
                "Keroro Gunsou Movie 3: Tenkuu Daikessen de Arimasu!",
                "Sergeant Keroro: The Super Duper Movie 3",
                2008,
            ),
        ];
        // The packs of nyaa.si 1176800, 405889, 1739919, 2169761 and 1196187.
        for (films, show, format, alternate, files) in [
            (
                one_piece,
                (21, "ONE PIECE", "ONE PIECE", 1999),
                "MOVIE",
                "",
                &[
                    "[Hakata Ramen] One Piece - Movie 01 - One Piece the Movie.mkv",
                    "[Hakata Ramen] One Piece - Movie 02 - Adventures on Clockwork Island.mkv",
                    "[Hakata Ramen] One Piece - Movie 03 - Chopper's Kingdom in the Strange Animal Island.mkv",
                    "[Hakata Ramen] One Piece - Movie 04 - The Adventure of Dead End.mkv",
                ][..],
            ),
            (
                inuyasha,
                (249, "Inuyasha", "InuYasha", 2000),
                "MOVIE",
                "",
                &[
                    "Inuyasha Movie 1/Inu Yasha Movie 1 - Affections Touching Across Time.mkv",
                    "Inuyasha Movie 2/Inuyasha Movie 2.mkv",
                    "Inuyasha Movie 3/Inuyasha Movie 3.mkv",
                    "Inuyasha Movie 4/Inuyasha Movie 4.mkv",
                ],
            ),
            (
                edinburgh,
                (20789, "Nanatsu no Taizai", "The Seven Deadly Sins", 2014),
                "ONA",
                "",
                &[
                    "[Anime Time] The Seven Deadly Sins - Grudge of Edinburgh Part 01.mkv",
                    "[Anime Time] The Seven Deadly Sins - Grudge of Edinburgh Part 02.mkv",
                ],
            ),
            (
                dededede,
                (
                    177697,
                    "Dead Dead Demon's Dededededestruction",
                    "DEAD DEAD DEMONS DEDEDEDE DESTRUCTION",
                    2024,
                ),
                "MOVIE",
                "Dead Dead Demons Dededede Destruction",
                &[
                    "Dead Dead Demons Dededede Destruction Movie 1 BDRip 1080p AV1 Opus.mkv",
                    "Dead Dead Demons Dededede Destruction Movie 2 BDRip 1080p AV1 Opus.mkv",
                ],
            ),
            (
                keroro,
                (516, "Keroro Gunsou", "Sgt. Frog", 2004),
                "MOVIE",
                "",
                &[
                    "Keroro Gunsou Movies/Keroro Gunsou Movie 1.mp4",
                    "Keroro Gunsou Movies/Keroro Gunsou Movie 2.mp4",
                    "Keroro Gunsou Movies/Keroro Gunsou Movie 3.mp4",
                ],
            ),
        ] {
            let mut graph = graph_of(films);
            for film in &mut graph.nodes {
                film.format = format.to_string();
            }
            let (id, romaji, english, year) = show;
            graph.nodes.push(GraphNode {
                id,
                title_romaji: romaji.to_string(),
                title_english: english.to_string(),
                format: "TV".to_string(),
                episodes: Some(18),
                season_year: Some(year),
                ..GraphNode::default()
            });
            graph.edges.push(GraphEdge {
                from: films[0].0,
                to: id,
                relation: "PARENT".to_string(),
            });
            let files = with(Vec::new(), files);
            for (own, (film, title, ..)) in films.iter().enumerate() {
                for alternates in [vec![], vec![alternate.to_string()]] {
                    let franchise = graph.build(*film, &alternates).unwrap();
                    for ticked in 0..files.len() {
                        let read = one_ticked(&files, ticked, title, &franchise);
                        let entry = (ticked == own).then_some(ticked);
                        let told = (read.entry, read.others.contains(&ticked));
                        assert_eq!(told, (entry, entry.is_none()), "{title}: {}", files[ticked]);
                    }
                }
            }
        }
    }

    /// AniList's own entries, as the AnimeTosho corpus has them.
    fn corpus_graph() -> FranchiseGraph {
        let corpus = include_bytes!("../../../tests/fixtures/animetosho-corpus/franchises.json.gz");
        let mut vendored: serde_json::Value =
            serde_json::from_reader(flate2::read::GzDecoder::new(&corpus[..])).unwrap();
        serde_json::from_value(vendored["graph"].take()).unwrap()
    }

    /// The numbered films of nyaa.si 1498115, against all that AniList has.
    /// Its shorts and crossovers between them put the 19th film in place 22.
    #[test]
    fn films_that_no_release_numbers_do_not_move_the_others() {
        let graph = corpus_graph();
        let index = graph.index();
        let names = |show: &str, films: usize| -> Vec<String> {
            let name = |n| format!("[Group] {show} Movie {n:02}.mkv");
            (1..=films).map(name).collect()
        };
        let doraemon = names("Doraemon", 25);
        let films = [
            3727, 2662, 2671, 2667, 2672, 2669, 2665, 2657, 2658, 2666, 2677, 2670, 2661, 2659,
            2676, 2674, 2675, 2678, 2664, 2668, 7045, 2654, 2655, 2393, 2656,
        ];
        let read_for = |files: &[String], film: i64, ticked: usize| {
            let node = graph.nodes.iter().find(|n| n.id == film).unwrap();
            let show = index.franchise(film).unwrap();
            one_ticked(files, ticked, &node.title_romaji, &show).entry
        };
        let refused: Vec<usize> = (0..films.len())
            .filter(|&own| read_for(&doraemon, films[own], own) != Some(own))
            .map(|own| own + 1)
            .collect();
        assert_eq!(refused, [0; 0]);
        // AniList knows another film as `Doraemon Movie 16`.
        assert_eq!(read_for(&doraemon, films[18], 15), None);
        // And these two as `Doraemon Movie 23` and `One Piece Movie 03`.
        let one_piece = names("One Piece -", 6);
        let taken = [(&doraemon, films[22]), (&one_piece, 461)].map(|(files, film)| {
            let takes = |&ticked: &usize| read_for(files, film, ticked).is_some();
            (0..files.len()).filter(takes).collect::<Vec<_>>()
        });
        assert_eq!(taken, [[22], [2]]);
        // The 5th is between `Movie 1` and `Movie 16`, the 19th between that
        // one and `Movie 23`, and the 25th after it.
        for (own, its_run) in [(4, 1..15), (18, 16..22), (24, 23..25)] {
            for ticked in (0..doraemon.len()).filter(|ticked| !its_run.contains(ticked)) {
                assert_eq!(
                    read_for(&doraemon, films[own], ticked),
                    None,
                    "{own} {ticked}"
                );
            }
        }
    }

    /// EMBER's files (the AnimeTosho corpus). `Part 3` is the first of the last
    /// two, which a synonym says and the count does not.
    #[test]
    fn a_name_of_the_film_goes_before_its_place_in_the_run() {
        let mut graph = graph_of(&[
            (
                146984,
                "Shingeki no Kyojin: The Final Season - Kanketsu-hen Zenpen",
                "Attack on Titan Final Season THE FINAL CHAPTERS Special 1",
                2023,
            ),
            (
                162314,
                "Shingeki no Kyojin: The Final Season - Kanketsu-hen Kouhen",
                "Attack on Titan Final Season THE FINAL CHAPTERS Special 2",
                2023,
            ),
        ]);
        for (film, part) in graph.nodes.iter_mut().zip(3..) {
            film.format = "SPECIAL".to_string();
            film.synonyms = vec![format!("Shingeki no Kyojin: The Final Season Part {part}")];
        }
        let files = [3, 4].map(|part| {
            format!(
                "[EMBER] Shingeki no Kyojin - The Final Season Part {part} [BDRip] \
                 [1080p Dual Audio HEVC DDP].mkv"
            )
        });
        for own in 0..2 {
            let GraphNode {
                id, title_romaji, ..
            } = &graph.nodes[own];
            let show = graph.build(*id, &[]).unwrap();
            for ticked in 0..2 {
                let read = one_ticked(&files, ticked, title_romaji, &show);
                let entry = (ticked == own).then_some(ticked);
                assert_eq!(read.entry, entry, "{title_romaji}: {ticked}");
                assert_eq!(
                    read.others.contains(&ticked),
                    entry.is_none(),
                    "{title_romaji}"
                );
            }
        }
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
            // Of a run of films it is the entry.
            assert!(read.entry.is_none_or(|entry| entry == 0), "{names:?}");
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
