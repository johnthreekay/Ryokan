//! Which file of a series folder is which episode, for an import that is
//! about to replace some, and whether one of them is something else.
//!
//! A template without the series' name gives a second part's episode 12 the
//! name `S01E12.mkv`. In a folder numbered as TVDB numbers the show, that
//! is its episode 1. An import retires the file at its own name, so it asks
//! here first.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::RangeInclusive;
use std::path::Path;

use sqlx::SqlitePool;

use super::names::Library;
use super::{SeriesFiles, base_name, is_commentary_among, names_a_later_part, read_for, run_of};
use crate::models::series::Series;
use crate::services::grab_commit::GrabSeries;
use crate::services::media::EpisodeFile;
use crate::services::post_processing::ReleaseNames;
use crate::services::{monitoring, release_title};

/// A series folder as it was read before an import placed anything in it.
///
/// Files named alike are read together, and an import takes that reading
/// apart: `S01E13` is known to be episode 1 by the `S01E14` beside it, which
/// the new episode 2 replaces. So load this once, from the scan taken before
/// the first file lands, and judge every file of the pass by it. What landed
/// or went since comes from a new scan (`now`) and from the history as it is
/// by then (`imports`).
pub(crate) struct TakenNames {
    /// Every file that was there, as its name reads.
    scanned: Vec<EpisodeFile>,
    /// The ones Ryokan is not known to have imported
    /// ([`ReleaseNames::is_the_import`]). It numbers its imports from 1, and
    /// named like files that count on from the earlier entries they hide
    /// that those do.
    read: SeriesFiles,
    /// The files in `read`.
    strangers: HashSet<String>,
    /// Those of them that only seem to be an import ([`named_by_mistake`]).
    mistaken: HashSet<String>,
    /// Those that [`number_the_show`] is not sure of.
    unsure: HashSet<String>,
    /// Those that are [`left_open`].
    open: HashMap<String, RangeInclusive<i32>>,
}

impl TakenNames {
    /// `scanned` is the scan of the whole folder, before [`super::read_files`].
    pub(crate) async fn load(
        db: &SqlitePool,
        row: &Series,
        scanned: &[EpisodeFile],
        imports: &ReleaseNames,
    ) -> Self {
        let mistaken = named_by_mistake(scanned, imports);
        let standing = standing_imports(scanned, imports);
        let others: Vec<EpisodeFile> = scanned
            .iter()
            .filter(|f| !standing.contains(&f.filename))
            .cloned()
            .collect();
        let strangers = others.iter().map(|f| f.filename.clone()).collect();
        let total = i64::from(row.episodes.unwrap_or(0));
        let library = Library::default();
        let read = read_for(db, row.id, Some(row), total, others, &library, true).await;
        let count = monitoring::known_episode_count(db, row, None).await;
        let offset = row.numbering().absolute_offset();
        // The ones that surely count on are read as another episode than
        // their names say, and are no question any more.
        let named: HashMap<&str, i32> = scanned
            .iter()
            .map(|f| (f.filename.as_str(), f.episode_number))
            .collect();
        let as_named = read
            .own
            .iter()
            .filter(|f| named.get(f.filename.as_str()) == Some(&f.episode_number));
        let names = GrabSeries::for_file_names(db, row).await;
        let of_the_show = as_named.filter(|f| !says_which_part(&names, f));
        Self {
            scanned: scanned.to_vec(),
            strangers,
            mistaken,
            unsure: number_the_show(&read.own, count, offset),
            open: left_open(of_the_show, count, offset, |f| imports.release_on_record(f)),
            read,
        }
    }

    /// The series' own files among those there `now`, each under the
    /// episodes it holds: Ryokan's imports, this pass's too, under the ones
    /// they were imported for, the rest as they were read. Ask
    /// [`Self::is_something_else`] before one of them is replaced.
    pub(crate) fn own(&self, now: &[EpisodeFile], imports: &ReleaseNames) -> Vec<EpisodeFile> {
        let is_new = |f: &EpisodeFile| !self.strangers.contains(&f.filename);
        let new_names: HashSet<_> = now.iter().filter(|f| is_new(f)).map(stem).collect();
        // The history says a name and no folder, and is then about a new
        // file of that name and not about the one that was there.
        let (imported, others): (Vec<_>, Vec<_>) = now
            .iter()
            .partition(|f| is_import(imports, f) && (is_new(f) || !new_names.contains(&stem(f))));
        let others: HashSet<&str> = others.iter().map(|f| f.filename.as_str()).collect();
        self.read
            .own
            .iter()
            .filter(|f| others.contains(f.filename.as_str()))
            .chain(imported)
            .cloned()
            .collect()
    }

    /// The files whose season may be the series' or another's. An import
    /// replaces none of them, and lands beside them. Not the ones that are
    /// named after something else for all anyone can tell: they say nothing
    /// of the episode.
    pub(crate) fn unclear(&self) -> impl Iterator<Item = &EpisodeFile> {
        let read = &self.read;
        read.unclear.iter().filter(|f| !read.is_unplaced(f))
    }

    /// [`SeriesFiles::is_commentary_beside`] for one of [`Self::own`], as the
    /// folder is `now`.
    pub(crate) fn is_commentary_beside(
        &self,
        file: &EpisodeFile,
        now: &[EpisodeFile],
        imports: &ReleaseNames,
    ) -> bool {
        file.is_commentary() && {
            let own = self.own(now, imports);
            is_commentary_among(file, own.iter().chain(&self.read.unclear))
        }
    }

    /// Whether the file at `path` is the one Ryokan imported for one of
    /// `episodes`.
    pub(crate) fn is_the_import(
        &self,
        path: &str,
        mut episodes: RangeInclusive<i32>,
        imports: &ReleaseNames,
    ) -> bool {
        !self.mistaken.contains(path) && episodes.any(|n| imports.is_the_import(path, n))
    }

    /// Whether the file at `path`, below the series folder, is or may be
    /// something else than `episodes`: another episode, another season's or
    /// another series'. Not a file that Ryokan imported for one of them.
    /// Nothing is known of a path that was not in the scan, so that is
    /// `false` too, and the caller's to handle.
    ///
    /// `now` and `imports` are as for [`Self::own`]: a file that can be
    /// either of two episodes goes once the other one is there under
    /// another name. Its commentary does not: an import of the episode
    /// leaves that where it is.
    pub(crate) fn is_something_else(
        &self,
        path: &str,
        episodes: RangeInclusive<i32>,
        now: &[EpisodeFile],
        imports: &ReleaseNames,
    ) -> bool {
        let holds = |f: &EpisodeFile| f.episodes().any(|n| episodes.contains(&n));
        let Some(file) = self.scanned.iter().find(|f| f.filename == path) else {
            return false;
        };
        let as_named = file.episode_number..=file.episode_number;
        if self.is_the_import(path, episodes.clone(), imports)
            || holds(file) && self.is_the_import(path, as_named, imports)
        {
            return false;
        }
        let mut here = self.read.own.iter().filter(|f| f.filename == path);
        let mut maybe = self.read.maybe.iter().filter(|f| f.filename == path);
        let may_be_the_only_one = |mut counted_on: RangeInclusive<i32>| {
            !counted_on.all(|n| imports.has_another_import(n, path, now))
        };
        !here.any(holds)
            || maybe.any(|f| !holds(f))
            || self.unsure.contains(path)
            || self
                .open
                .get(path)
                .cloned()
                .is_some_and(|on| file.is_commentary() || may_be_the_only_one(on))
    }
}

fn is_import(imports: &ReleaseNames, file: &EpisodeFile) -> bool {
    imports.is_the_import(&file.filename, file.episode_number)
}

/// The files Ryokan's imports left that are still there, by their path. Each
/// has the number of its episode in its name. `scanned` is the whole folder.
pub(super) fn standing_imports(scanned: &[EpisodeFile], imports: &ReleaseNames) -> HashSet<String> {
    let mistaken = named_by_mistake(scanned, imports);
    scanned
        .iter()
        .filter(|f| is_import(imports, f) && !mistaken.contains(&f.filename))
        .map(|f| f.filename.clone())
        .collect()
}

fn stem(file: &EpisodeFile) -> Option<&OsStr> {
    Path::new(&file.filename).file_stem()
}

/// The files that share a name with one of Ryokan's imports and are not
/// known to be it. The history has the name without the folder, and is asked
/// without the container, which a script may have changed. So an old
/// `S01E12.mp4`, or the one in `Season 1/`, seems to be the episode 12 that
/// Ryokan left as `Season 01/S01E12.mkv`, also once that is deleted.
///
/// The import has the container on record, or no file named alike beside it
/// that is not Ryokan's. Of several that do, none is known to be it. Neither
/// is a file with nothing beside it and another container: a script changes
/// that of every import.
fn named_by_mistake(scanned: &[EpisodeFile], imports: &ReleaseNames) -> HashSet<String> {
    let mut named: HashMap<(Option<&OsStr>, i32), Vec<&EpisodeFile>> = HashMap::new();
    // The runs with a file Ryokan is not known to have imported, and those
    // with one it surely did not.
    let mut mixed_runs: HashSet<&str> = HashSet::new();
    let mut strange_runs: HashSet<&str> = HashSet::new();
    for file in scanned {
        if is_import(imports, file) {
            let episode = (stem(file), file.episode_number);
            named.entry(episode).or_default().push(file);
            continue;
        }
        mixed_runs.insert(run_of(file));
        if !imports.imported(file) {
            strange_runs.insert(run_of(file));
        }
    }
    let on_record = |f: &EpisodeFile| imports.has_the_recorded_name(f);
    let is_apart = |f: &EpisodeFile| !mixed_runs.contains(run_of(f));
    let is_alone = |f: &EpisodeFile| {
        let mut others = scanned.iter().filter(|o| o.filename != f.filename);
        !others.any(|o| run_of(o) == run_of(f))
    };
    let is_apart_from_strangers = |f: &EpisodeFile| !strange_runs.contains(run_of(f));
    let tests: [&dyn Fn(&EpisodeFile) -> bool; 3] =
        [&on_record, &is_apart, &is_apart_from_strangers];
    let mut mistaken = HashSet::new();
    for alike in named.into_values() {
        let mut left = alike.clone();
        for is_the_import in tests {
            if left.iter().any(|f| is_the_import(f)) {
                left.retain(|f| is_the_import(f));
            }
        }
        let the_import = match left.as_slice() {
            [one] if on_record(one) => Some(&one.filename),
            [one] if is_apart(one) && !is_alone(one) => Some(&one.filename),
            _ => None,
        };
        let names = alike.iter().map(|f| &f.filename);
        mistaken.extend(names.filter(|name| Some(*name) != the_import).cloned());
    }
    mistaken
}

/// Whether the file is of a later season by its tag, folder or name, whose
/// numbers start with that season. `Part 2` is no season, and its files are
/// often numbered on from the first part's.
fn is_of_a_later_season(file: &EpisodeFile) -> bool {
    let named = release_title::named_season(base_name(file));
    [file.season_number, named].iter().flatten().any(|s| *s > 1)
}

/// Of a series' own files, read as their names say, those that may number
/// the show from its first entry on and not this one, by the numbers of the
/// files named alike. `S01E02` is the first part's beside an `S01E23` that
/// only the show as a whole has.
///
/// A number one past the entry's `count` can be an OVA's (`S01E13` after 12
/// episodes). It is, where the entry's first episodes are there too.
fn number_the_show(own: &[EpisodeFile], count: i32, offset: i32) -> HashSet<String> {
    if count <= 0 || offset <= 0 {
        return HashSet::new();
    }
    let mut runs: HashMap<&str, Vec<&EpisodeFile>> = HashMap::new();
    for file in own.iter().filter(|f| !is_of_a_later_season(f)) {
        runs.entry(run_of(file)).or_default().push(file);
    }
    let all = offset.saturating_add(count);
    runs.into_values()
        .filter(|run| {
            let past = |n: i32| {
                run.iter()
                    .any(|f| f.episode_last > n && f.episode_last <= all)
            };
            let has_the_first = run
                .iter()
                .any(|f| f.episode_last > 0 && f.episode_number <= count.min(offset));
            if has_the_first {
                past(count.saturating_add(1))
                    && !run.iter().all(|f| names_a_later_part(base_name(f)))
            } else {
                past(count)
            }
        })
        .flatten()
        .map(|f| f.filename.clone())
        .collect()
}

/// The files whose number can be the entry's own or count on from the
/// `offset` episodes before it, with nothing that says which, and the
/// episodes they hold if it counts on. `S01E13` alone is one in a part of 13
/// episodes after 12, and so are `S01E14` to `S01E22` in one of 22 after 13.
///
/// One of the entry's first episodes, named alike, says that the numbers
/// are its own. Not when that file may be an import of Ryokan's (`on_record`
/// is the release the history has it under), which says nothing of the files
/// it did not import, or imported from another release.
///
/// Only for names that do not say which part of the show they are of
/// ([`says_which_part`]). The others number that part.
fn left_open<'a>(
    own: impl Iterator<Item = &'a EpisodeFile>,
    count: i32,
    offset: i32,
    on_record: impl Fn(&'a EpisodeFile) -> Option<&'a str>,
) -> HashMap<String, RangeInclusive<i32>> {
    if offset <= 0 {
        return HashMap::new();
    }
    let first_ones = if count > 0 { count.min(offset) } else { offset };
    let mut runs: HashMap<&str, Vec<&EpisodeFile>> = HashMap::new();
    for file in own {
        runs.entry(run_of(file)).or_default().push(file);
    }
    let mut open = HashMap::new();
    for run in runs.into_values() {
        let (first, later): (Vec<_>, Vec<_>) = run
            .into_iter()
            .partition(|f| f.episode_number <= first_ones);
        let releases: HashSet<Option<&str>> = first.into_iter().map(&on_record).collect();
        for file in later {
            let says_it = |release: &Option<&str>| release.is_none() || *release == on_record(file);
            if file.episode_number > offset && !releases.iter().any(says_it) {
                let counted_on = file.episode_number - offset..=file.episode_last - offset;
                open.insert(file.filename.clone(), counted_on);
            }
        }
    }
    open
}

/// Whether the file's name says that it is of this entry and not of the
/// show as a whole: by its season or part, or by a name the entries before
/// it lack. `86 EIGHTY-SIX - S01E12` in the second part's folder does not,
/// and neither does a name with no show in it, or one that Ryokan does not
/// know (`SPYxFAMILY - S01E13`).
fn says_which_part(names: &GrabSeries, file: &EpisodeFile) -> bool {
    is_of_a_later_season(file)
        || show_named_in(file).is_some_and(|show| names.is_named_in(&release_title::parse(show)))
}

/// The file's name up to its number, where that names a show.
pub(super) fn show_named_in(file: &EpisodeFile) -> Option<&str> {
    (!says_only_a_number(file)).then(|| up_to_the_number(file))
}

/// The file's name up to its episode number, and that. What follows is the
/// episode's title (`S01E12 - Shin Part 2`), not the show's.
fn up_to_the_number(file: &EpisodeFile) -> &str {
    let base = base_name(file);
    let before = run_of(file).rsplit('/').next().map_or(0, str::len);
    let digits = base[before..].bytes().take_while(u8::is_ascii_digit);
    &base[..before + digits.count()]
}

/// Whether no show is named before the file's number: `S01E13`, `1x13`,
/// `[Group] 13`, whatever comes after it.
fn says_only_a_number(file: &EpisodeFile) -> bool {
    const NUMBER_WORDS: [&str; 13] = [
        "",
        "s",
        "season",
        "x",
        "e",
        "ep",
        "eps",
        "epi",
        "episode",
        "episodio",
        "episódio",
        "épisode",
        "第",
    ];
    let run = run_of(file);
    let before = run.rsplit('/').next().unwrap_or(run);
    let mut in_brackets = false;
    let outside: String = before
        .chars()
        .filter(|c| {
            in_brackets = match c {
                '[' => true,
                ']' => false,
                _ => return !in_brackets,
            };
            false
        })
        .collect();
    outside
        .to_lowercase()
        .split(|c: char| !c.is_alphabetic())
        .all(|word| NUMBER_WORDS.contains(&word))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{episode_tags, series};
    use crate::services::{anibridge, source};
    use crate::test_support::{
        NARUTO_SHIPPUDEN, STONE_OCEAN_2, Sequel, YOUJO_SENKI_2, in_memory_pool, seed_sequel,
    };

    fn numbered(path: &str, episode: i32) -> EpisodeFile {
        EpisodeFile {
            filename: path.to_string(),
            episode_number: episode,
            episode_last: episode,
            season_number: Some(1),
            quality: String::new(),
            size_bytes: 1,
            size_display: String::new(),
            modified_secs: None,
            is_special: false,
        }
    }

    /// Whether `13.mkv` is something else than episode 13 of a part with
    /// twelve episodes before it, beside files of the numbers `beside`.
    /// `imported` are the ones Ryokan left.
    async fn is_something_else(beside: &[i32], imported: &[i32]) -> bool {
        let db = in_memory_pool().await;
        let id = seed_sequel(&db, &STONE_OCEAN_2).await;
        for &n in imported {
            let release = format!("[Group] Stone Ocean Part 2 - {n:02} (1080p)");
            let class = source::classify_release_sync(&release, None);
            episode_tags::record_grab(&db, id, n, &class, &release, "", 1, false)
                .await
                .unwrap();
            episode_tags::mark_grab_history_completed(&db, id, n, &format!("{n:02}.mkv"), 1)
                .await
                .unwrap();
        }
        let scanned: Vec<EpisodeFile> = beside
            .iter()
            .chain([&13])
            .map(|n| numbered(&format!("Season 01/{n:02}.mkv"), *n))
            .collect();
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let imports = ReleaseNames::load(&db, id).await;
        let known = TakenNames::load(&db, &row, &scanned, &imports).await;
        assert!(!known.is_something_else("Season 01/Special.mkv", 13..=13, &scanned, &imports));
        known.is_something_else("Season 01/13.mkv", 13..=13, &scanned, &imports)
    }

    /// The mappings do not know the show, so that `38` is episode 26 is
    /// likely and not certain. A guess is enough to leave the file alone.
    #[tokio::test]
    async fn a_name_is_judged_beside_the_files_ryokan_did_not_import() {
        let _cache = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[]).await;
        assert!(is_something_else(&[], &[]).await, "nothing says which");
        assert!(!is_something_else(&[1, 2, 12], &[]).await);
        assert!(!is_something_else(&[], &[13]).await);
        assert!(is_something_else(&[14, 38], &[]).await);
        // Ryokan's own episode 2 says nothing of the others' numbers.
        assert!(is_something_else(&[2, 14, 38], &[2]).await);
        assert!(!is_something_else(&[14, 38], &[13]).await);
    }

    /// Whether `names`, all of one folder and in a part of twelve episodes
    /// after eleven, may number the show.
    fn number_the_show(names: &[&str]) -> bool {
        let files: Vec<EpisodeFile> = names
            .iter()
            .map(|name| EpisodeFile::at(name).unwrap_or_else(|| panic!("{name} reads as nothing")))
            .collect();
        let unsure = super::number_the_show(&files, 12, 11);
        assert!(
            unsure.is_empty() || unsure.len() == names.len(),
            "{unsure:?}"
        );
        !unsure.is_empty()
    }

    fn run(of: impl Fn(i32) -> String, numbers: RangeInclusive<i32>) -> Vec<String> {
        numbers.map(of).collect()
    }

    /// The season-1 tags of a show the mappings do not have.
    #[test]
    fn numbers_past_the_part_say_that_the_show_is_numbered() {
        let tagged = |n: i32| format!("Season 01/S01E{n:02}.mkv");
        let of = |names: Vec<String>| {
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            number_the_show(&names)
        };
        assert!(of(run(tagged, 12..=23)));
        assert!(of(run(tagged, 12..=13)), "the part's first two");
        assert!(of(run(tagged, 1..=23)), "both parts");
        assert!(!of(run(tagged, 1..=12)));
        assert!(!of(run(tagged, 12..=12)), "nothing says it");
        assert!(!of(run(tagged, 1..=13)), "an OVA after the last");
        assert!(!of(run(tagged, 24..=30)), "past the show too");
        let titled = |n: i32| format!("Season 01/S01E{n:02} - Title {n}.mkv");
        assert!(of(run(titled, 12..=23)));
    }

    /// A name that says which season or part it numbers counts from there.
    #[test]
    fn a_later_seasons_or_parts_own_numbers_are_no_shows() {
        let of = |name: fn(i32) -> String| {
            let names = run(name, 1..=23);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            number_the_show(&names)
        };
        assert!(of(|n| format!("[Group] Show - {n:02}.mkv")));
        assert!(!of(|n| format!("Season 02/S02E{n:02}.mkv")));
        assert!(!of(|n| format!("Season 02/[Group] Show - {n:02}.mkv")));
        assert!(!of(|n| format!("[Group] Show S2 - {n:02}.mkv")));
        assert!(!of(|n| format!("Season 01/[Group] Show S2 - {n:02}.mkv")));
        assert!(!of(|n| format!("Show Part 2 - S01E{n:02}.mkv")));
    }

    fn reads_as(names: &[&str]) -> Vec<EpisodeFile> {
        let reading = |name: &&str| EpisodeFile::at(name).unwrap();
        names.iter().map(reading).collect()
    }

    /// Which of `names`, in a part of `count` episodes after `offset`, are
    /// left open. `on_record` are the releases the history has some under.
    fn left_open(
        names: &[&str],
        (count, offset): (i32, i32),
        on_record: &[(&str, &'static str)],
    ) -> Vec<String> {
        let files = reads_as(names);
        let release = |f: &EpisodeFile| {
            let has_it = on_record.iter().find(|(name, _)| *name == f.filename);
            has_it.map(|(_, release)| *release)
        };
        let open = super::left_open(files.iter(), count, offset, release);
        let mut open: Vec<String> = open.into_keys().collect();
        open.sort();
        open
    }

    #[test]
    fn a_number_the_part_has_twice_is_open_until_a_first_episode_is_there() {
        let part = (13, 12);
        let none: [String; 0] = [];
        assert_eq!(left_open(&["S01E13.mkv"], part, &[]), ["S01E13.mkv"]);
        assert_eq!(left_open(&["S01E13.mkv"], (0, 12), &[]), ["S01E13.mkv"]);
        assert_eq!(left_open(&["S01E13.mkv"], (13, 0), &[]), none);
        assert_eq!(left_open(&["S01E12.mkv"], part, &[]), none, "too low");
        assert_eq!(left_open(&["S01E03.mkv", "S01E13.mkv"], part, &[]), none);
        // One named another way says nothing of this one.
        let apart = ["Season 1/S01E03.mkv", "Season 01/S01E13.mkv"];
        assert_eq!(left_open(&apart, part, &[]), [apart[1]]);
    }

    /// Ryokan numbers its imports from 1, whatever the old files do.
    #[test]
    fn a_first_episode_on_record_speaks_for_its_own_release_only() {
        let names = ["S01E02.mkv", "S01E13.mkv"];
        let of = |on_record: &[(&str, &'static str)]| left_open(&names, (13, 12), on_record);
        assert_eq!(of(&[(names[0], "[Group] A")]), [names[1]]);
        assert_eq!(
            of(&[(names[0], "[Group] A"), (names[1], "[Group] B")]),
            [names[1]]
        );
        let batch = [(names[0], "[Group] A"), (names[1], "[Group] A")];
        assert!(of(&batch).is_empty());
        assert!(of(&[(names[1], "[Group] A")]).is_empty());
    }

    #[test]
    fn a_name_that_says_no_show_is_known_by_its_words() {
        for (name, only_a_number) in [
            ("Season 01/S01E13.mkv", true),
            ("Season 01/S01E13 - The Informants Memory.mkv", true),
            ("Season 01/S01E13 [WEBDL-1080p].mkv", true),
            ("Show (2022)/1x13.mkv", true),
            ("[Group] 13 [1080p].mkv", true),
            ("[Group] Episode 13.mkv", true),
            ("E13.mkv", true),
            ("第13話.mkv", true),
            ("Episodio 13.mkv", true),
            ("Season 01/Show - S01E13.mkv", false),
            ("[Group] Show - 13.mkv", false),
        ] {
            let file = EpisodeFile::at(name).unwrap_or_else(|| panic!("{name} reads as nothing"));
            assert_eq!(says_only_a_number(&file), only_a_number, "{name}");
        }
    }

    /// Whatever numbers its releases have, and with the entry before it in
    /// the cache or not yet.
    #[tokio::test]
    async fn a_name_says_which_part_it_is_of_or_only_the_show() {
        /// Only the punctuation tells it from the entry before.
        const K_ON_2: Sequel = Sequel {
            anilist_id: 7791,
            romaji: "K-ON!!",
            english: "K-ON! Season 2",
            episodes: 26,
            prequel_id: 5680,
            prequel_romaji: "K-ON!",
            prequel_english: "K-ON!",
            prequel_episodes: 13,
        };
        for (part, name, says_it) in [
            (
                &STONE_OCEAN_2,
                "JoJo's Bizarre Adventure - STONE OCEAN Part 2 - S01E13.mkv",
                true,
            ),
            (
                &STONE_OCEAN_2,
                "Season 01/JoJo's Bizarre Adventure - STONE OCEAN - S01E13.mkv",
                false,
            ),
            (
                &NARUTO_SHIPPUDEN,
                "Season 01/Naruto - Shippuden - S01E230.mkv",
                true,
            ),
            (&NARUTO_SHIPPUDEN, "NARUTO - Shippuuden - 230.mkv", true),
            (&NARUTO_SHIPPUDEN, "Season 01/Naruto - S01E230.mkv", false),
            (&NARUTO_SHIPPUDEN, "[Group] Naruto - 230.mkv", false),
            (&YOUJO_SENKI_2, "Youjo Senki II - S01E12.mkv", true),
            (&YOUJO_SENKI_2, "Season 02/Youjo Senki - 12.mkv", true),
            (&YOUJO_SENKI_2, "Youjo Senki - S01E12.mkv", false),
            (&YOUJO_SENKI_2, "S01E12.mkv", false),
            (
                &STONE_OCEAN_2,
                "JoJo's Bizarre Adventure - STONE OCEAN - S01E13 - Title Part 2.mkv",
                false,
            ),
            (&STONE_OCEAN_2, "JJBA - S01E13.mkv", false),
            (&YOUJO_SENKI_2, "YoujoSenki - S01E12.mkv", false),
            (&K_ON_2, "Season 01/K-ON!! - S01E14.mkv", true),
            (&K_ON_2, "Season 01/K-ON! - S01E14.mkv", false),
        ] {
            let file = EpisodeFile::at(name).unwrap_or_else(|| panic!("{name} reads as nothing"));
            let db = in_memory_pool().await;
            let id = seed_sequel(&db, part).await;
            for (source, setting) in [("walk", "auto"), ("walk", "absolute"), ("split", "auto")] {
                sqlx::query(
                    "UPDATE series SET cumulative_offset_source = ?, episode_numbering = ?",
                )
                .bind(source)
                .bind(setting)
                .execute(&db)
                .await
                .unwrap();
                let row = series::get_by_id(&db, id).await.unwrap().unwrap();
                let names = GrabSeries::for_file_names(&db, &row).await;
                assert_eq!(says_which_part(&names, &file), says_it, "{name}: {source}");
            }
            // Until `K-ON!` is cached, it is `K-ON!!` by its words.
            if part.anilist_id == K_ON_2.anilist_id {
                continue;
            }
            sqlx::query("DELETE FROM provider_metadata_cache")
                .execute(&db)
                .await
                .unwrap();
            let row = series::get_by_id(&db, id).await.unwrap().unwrap();
            let names = GrabSeries::for_file_names(&db, &row).await;
            assert_eq!(says_which_part(&names, &file), says_it, "{name}: uncached");
        }
    }

    /// An import of the release `[Group] Show - {n:02}` left `record` for
    /// each of `episodes`. Which of `names` only seem to be one of them?
    async fn named_by_mistake(record: &[(&str, i32)], names: &[&str]) -> Vec<String> {
        let db = in_memory_pool().await;
        let id = seed_sequel(&db, &STONE_OCEAN_2).await;
        for &(name, n) in record {
            let release = format!("[Group] Show - {n:02} (1080p)");
            let class = source::classify_release_sync(&release, None);
            episode_tags::record_grab(&db, id, n, &class, &release, "Group", 1, false)
                .await
                .unwrap();
            episode_tags::mark_grab_history_completed(&db, id, n, name, 1)
                .await
                .unwrap();
        }
        let imports = ReleaseNames::load(&db, id).await;
        let mistaken = super::named_by_mistake(&reads_as(names), &imports);
        let mut mistaken: Vec<String> = mistaken.into_iter().collect();
        mistaken.sort();
        mistaken
    }

    #[tokio::test]
    async fn an_import_is_told_from_the_files_named_like_it() {
        let ours = [("S01E12.mkv", 12), ("S01E11.mkv", 11)];
        let of = |names: &'static [&str]| named_by_mistake(&ours, names);
        let none: [String; 0] = [];
        assert_eq!(of(&["Season 01/S01E12.mkv"]).await, none);
        // The container on record says which.
        assert_eq!(
            of(&["Season 01/S01E12.mkv", "Season 1/S01E12.mp4"]).await,
            ["Season 1/S01E12.mp4"]
        );
        // So do the old files beside the other one.
        let old = &[
            "Season 1/S01E12.mkv",
            "Season 1/S01E13.mkv",
            "Season 01/S01E12.mkv",
        ];
        assert_eq!(of(old).await, ["Season 1/S01E12.mkv"]);
        // Nothing does here.
        let either = &["Season 1/S01E12.mkv", "Season 01/S01E12.mkv"];
        assert_eq!(
            of(either).await,
            ["Season 01/S01E12.mkv", "Season 1/S01E12.mkv"]
        );
        // The import is gone, and one that was there before has its name.
        let gone = &["Season 01/S01E12.mp4", "Season 01/S01E13.mp4"];
        assert_eq!(of(gone).await, ["Season 01/S01E12.mp4"]);
        // A script made another container of every import.
        let converted = &["Season 01/S01E11.mp4", "Season 01/S01E12.mp4"];
        assert_eq!(of(converted).await, none);
        assert_eq!(of(&converted[1..]).await, ["Season 01/S01E12.mp4"]);
    }
}
