//! Which files of a pack belong to another entry of the franchise.
//!
//! A pack of several seasons numbers each from 1 and says which one a file
//! is only in the file's name (`Code Geass - 01`, `Code Geass Season 2 -
//! 01`). [`super::identify`] answers for a release title. Here the files of
//! one download answer for each other: a name is held against the target only
//! beside files that name another entry than it does, so a pack whose files
//! all carry one name is the release's own business, however it spells it. Its
//! numbers can still say that it begins with an earlier season.
//!
//! # The rules
//!
//! `identify` answers for a release title. The files of one download also
//! answer for each other, and `pack.rs` uses that both ways: a file is
//! another entry's only beside files that are not (a pack with one name
//! throughout is judged by its numbers alone, below), and then weaker
//! evidence is enough.
//!
//! - **The name counts, never the number.** `13` to `24` can be the target's
//!   own or the next season's, which the numbering rules decide.
//! - **A name counts when two files with different episodes carry it**, and
//!   only what stands before the number: an episode's title can hold another
//!   entry's words (`43 Final Battle Tokyo II`, `11 - Road to Berlin`).
//! - **Three strengths** (`Says`). Something of the other entry's that the
//!   target lacks is enough alone. One word of it (`Code Geass R2`), or a
//!   name that only says less than the target's, holds only beside the
//!   target's own files with the same episode numbers: without those it is a
//!   spelling, or one season named two ways. It is decided for a name, not a
//!   file, so the episodes past the other season's last number go with
//!   theirs.
//! - **A name no entry has** (`Code Geass R1`, `White Album 2`, `Show
//!   Eyecatch`) is not the target's beside the target's fuller or exact name
//!   with the same number. A season tag is no such difference where TVDB
//!   gives the target both (`Bleach - S01E01` and `S02E01`;
//!   `File::target_in`).
//! - **Names of different words are not compared.** `Nekomonogatari ~Shiro~`
//!   and `Kabukimonogatari` are arcs of one series. A name with none of the
//!   target's words and one no entry has is not judged.
//! - **The marks are read off the file name** (`with_its_marks`): the parsed
//!   name ends at the `+` of `Seitokaichou!+!`. What they say is
//!   `marked_rival`'s to judge.
//! - **The owner's titles hold every word of the name**, except a word the
//!   target's own files say too, which is how the release spells the show
//!   (`To Aru` for `Toaru`). `White Album 2` is no season of `White Album`
//!   but a show AniList does not link to it. The entries are held against
//!   each other by every name they have, whatever fields the target lacks: a
//!   season announced last month has no English title, and `S02E02` of an
//!   English pack was an OVA's for having the English name among its
//!   synonyms.
//! - **A season tag counts in the target's own TVDB show** (`Frames.tvdb`
//!   keeps the show beside the season). Season 2 of JoJo's Bizarre Adventure
//!   is Stardust Crusaders, and the 2000 OVA is season 2 of a show of its
//!   own: when the target's show has the season, an entry only another show
//!   has there is no candidate for the tag alone (`only_elsewhere`). An entry
//!   another show has is still found by its name (`Show By Rock!!
//!   Mashumairesh!!`). The tag may mean the other show after all, when the
//!   run is too long for this one's season or the name is exactly the other's
//!   title: then the file is `Unclear`.
//! - **An episode past the end of its season is nobody's** (KonoSuba's
//!   `S01E11 OVA` of ten): the spin-off with twelve episodes does not get it.
//!   The numbers are compared before the entries of other shows are dropped,
//!   so that it stays `Unclear`.
//! - **An untold first season goes with the later ones of its name.** `Dragon
//!   Ball Z - S01E01` could be Dragon Ball Z Kai's, but not beside `Dragon
//!   Ball Z - S06E21`, which is Dragon Ball Z's. And a TV series' pack with
//!   no episode of it holds no special of it, but for one with its exact
//!   title (`Overlord S00E45`).
//! - **The show's seasons are not a specials entry's**
//!   (`is_of_the_shows_seasons`). TVDB has Break Time 2nd Season among Re:Zero's
//!   specials, and `ReZERO - S02E05` is an episode of the show's second season,
//!   not of that one. Only a pack of several seasons says so, and a file that
//!   names the shorts is theirs under any tag.
//! - **`FileOwner::Unclear`** is another entry's file that no single entry
//!   answers to (that one, or `Love Live! 2nd Season` with two). It is left,
//!   never guessed: a place in a range of numbers does not claim it either
//!   (`SiblingMatch::by_number`).
//! - **`OwnerEntry::tagged`** is where the season tag says the owner's
//!   numbers count from. `S02E01` of a series TVDB splits is its episode 21,
//!   not its first, so auto-expand takes that offset alone, and leaves files
//!   of two such seasons behind (a route has one offset).
//! - **A run counted from the show's first episode is not in the target's
//!   numbers** (`give_back_earlier_episodes`). `Fate/Zero - 01` to `- 25` in
//!   a pack of the second season is twelve episodes after thirteen: the run
//!   starts at or below the target's offset (`counts_on`, `None` where it is
//!   settled how they are read) and ends past its own last number. Under an
//!   earlier entry's exact title, ending where the target does and with no
//!   gap behind the offset, it is split where each season begins; any other
//!   such run is `Unclear`. A run that names the target is left alone, since
//!   its numbers can go on into the next entry.
//! - **The release and its folders have a say in that** (`is_named_for`). With
//!   one name on every file nothing is split unless they go by the first
//!   season too (`Show 2nd Season (01-24)` can be the second and the third),
//!   and the seasons before the target add up to `counts_on` (`reach`): the
//!   second half of a fourth season counts on from its first half alone. The
//!   run may then also end inside a season (`Aikatsu 001-114`, thirteen into
//!   the third show), but not within `A_COUNT_OFF` of a border it misses:
//!   there AniList and the release count differently. Folders that each count
//!   from 1 are no such run. The owner of a file split off has the one offset
//!   of its season in the run, whichever of the season's files are ticked.
//! - **TVDB counts where the offset gives no file away**
//!   (`counted_on_tvdb`). AniList has no prequel of Bananya (2019), and counts
//!   Fate/Zero before Unlimited Blade Works' second season. The rule is the
//!   same one, over the entries TVDB has one after the other, and
//!   `PackOwners::split_at` tells auto-expand what the target's files count on
//!   from. A run it can't place whole is read as if it had not been asked:
//!   the offset's rule holds back what it can't tell, this one does not.
//! - **A season's later part is told by where TVDB has it**
//!   (`leave_earlier_parts`). A pack titled `S2 (01-25)` can number its files
//!   with no word of the season, and AniList starts Re:Zero's second part over
//!   at 1. The title says which season they count in, so the part's files are
//!   the ones past the episodes before it there. Where the run is too long for
//!   the part and does not end with it, all of it is `Unclear`: by their own
//!   numbers the first part's files would land as the second's.
//! - **A special goes with the episodes written like it**
//!   (`give_specials_to_their_season`): `Show S2 [SP01]` beside `Show S2
//!   [01]` is the second season's, whichever the pack was taken for.
//! - **The names' reading replaces the older one**
//!   (`auto_expand::prefer_names`), offset included. A range of numbers takes
//!   `Mob Psycho 100 II - 13` alone, past the first season's twelve, as
//!   episode 1. Where the names leave the offset open, what a range took of
//!   the entry is left too.
//! - **The client's whole list is read, whatever is ticked** (`whole_list`,
//!   from `PendingGrab.file_list_json` for the picker). The second season's
//!   files ticked alone all carry one name, which is no other entry's.
//! - **The franchise is the cached one with what the detail lists beside it**
//!   (`load_listed_franchise`): the caches can lack a sequel found through a
//!   neighbor's relations, and a franchise of the detail's relations alone
//!   has no TVDB seasons to read a tag by. An alternate title that is another
//!   entry's own is left out of it (`Franchise::titles_another`): as the
//!   target's it would claim that entry's files.
//! - `tests/identify_corpora.rs::PACKS` holds real packs with the entries
//!   their files go to.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex_lite::Regex;

use super::graph::{EntryCard, Franchise, NameFields, TvdbPlace};
use super::names::{clean_title, marked_title};
use super::structure::Fit;
use super::{Evidence, PreparedTitle, Tier, TitleView, Verdict, identify_prepared};
use crate::services::release_title::{self, ParsedTitle};
use crate::services::{auto_search, media};

/// What a file that is not the target's belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOwner {
    /// This entry and no other.
    Entry(OwnerEntry),
    /// Another entry, but the name fits several (`Love Live! 2nd Season -
    /// 01` in a franchise with two of them).
    Unclear,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerEntry {
    pub id: i64,
    pub title: String,
    /// How many earlier episodes the file numbers of this entry may count on
    /// from: 0, then its place in the franchise's and in TVDB's numbering. Only
    /// where it begins, for a file of a run that was split there.
    pub offsets: Vec<i32>,
    /// The one of them this file's season tag gives, when TVDB has the entry
    /// there and the number is one of its episodes.
    pub tagged: Option<i32>,
    /// Whether the file is a special of this TV series: it goes to its
    /// `Specials`, and its number is no episode's.
    pub special: bool,
}

impl OwnerEntry {
    fn of(entry: &EntryCard, tagged: Option<i32>, special: bool) -> Self {
        let places = entry.frames.tvdb.iter();
        Self {
            id: entry.id,
            title: entry.title.clone(),
            offsets: [0, entry.frames.absolute]
                .into_iter()
                .chain(places.filter_map(|place| tvdb_place(entry, place.season)?.before))
                .collect(),
            tagged,
            special,
        }
    }
}

impl FileOwner {
    /// Whether the name gives the file, an episode, to one entry. A subtitle
    /// can still say more of any other (`Show S2 - OVA 1 - Lost Harbor`).
    pub fn is_sure(&self) -> bool {
        matches!(self, Self::Entry(entry) if !entry.special)
    }
}

/// How a name says it is not the target's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Says {
    /// Something of the other entry's that the target lacks.
    Outright,
    /// One word of the other entry's (`Code Geass R2`), which can also be a
    /// spelling the target's titles don't have.
    AWord,
    /// Only less than the target's own names do.
    Less,
}

/// The show's name as a file writes it, whether it is the target's to the
/// last mark, and its season and part.
type Name = (Vec<String>, bool, Option<i32>, Option<i32>);

/// One episode file, read for the comparison.
struct File {
    index: usize,
    episodes: (i32, i32),
    name: Name,
    title: PreparedTitle,
    /// Set when the name is not the target's.
    other: Option<Says>,
    /// The one other entry the name is the title of, to the last mark, and
    /// whether marks are what tells it from the target.
    titled: Option<i64>,
    by_marks: bool,
    /// The target's words the name holds, whether it states the marker a
    /// name of the target carries, whether it states the target's later season,
    /// and whether it is the target's name alone, to the last mark.
    said: HashSet<String>,
    states_marker: bool,
    states_season: bool,
    verbatim: bool,
    /// The TVDB shows that have the target at this episode of the season the
    /// name states, the first when it states none.
    target_in: HashSet<i64>,
    /// The season of the tag its number counts within.
    tag: Option<i32>,
}

/// What the files of a download belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackOwners {
    /// For each file, what it belongs to when that is not the target.
    pub files: Vec<Option<FileOwner>>,
    /// How many earlier episodes the target's own files count on from, where
    /// the pack says so and it is not the series' offset.
    pub split_at: Option<i32>,
}

impl PackOwners {
    /// Every one of `count` files the target's.
    pub fn none(count: usize) -> Self {
        Self {
            files: vec![None; count],
            split_at: None,
        }
    }
}

/// For each file of a download, what it belongs to when that is not the
/// franchise's target. `names` is the client's whole file list, a file the
/// client skips included: what a skipped file is called still says what the
/// names of the others mean. Only numbered episode files are judged by name,
/// and a special by theirs. An episode the target's numbering merely can't
/// hold stays the target's.
///
/// `counts_on` is how many earlier episodes a file of the target may count on
/// from, where its numbers are read either way; `None` where it is settled how
/// they are read. `release` is the title the download was grabbed under.
pub fn files_of_other_entries(
    franchise: &Franchise,
    names: &[String],
    release: &str,
    counts_on: Option<i32>,
) -> PackOwners {
    let mut out = PackOwners::none(names.len());
    if franchise.entries().len() < 2 {
        return out;
    }
    let mut files: Vec<File> = names
        .iter()
        .enumerate()
        .filter_map(|(index, name)| read(franchise, index, name))
        .collect();

    // An episode's own title can hold a word or a number of another entry's
    // name (`43 Final Battle Tokyo II`). The show's name is on every file.
    let repeated: Vec<bool> = files
        .iter()
        .map(|f| {
            files
                .iter()
                .any(|o| o.index != f.index && o.name == f.name && o.episodes != f.episodes)
        })
        .collect();
    let mut repeated = repeated.into_iter();
    files.retain(|_| repeated.next().unwrap_or(false));

    // The weaker readings hold only beside the target's own files, seen by
    // both having the same episode numbers. What holds for one file of a name
    // holds for the name.
    let a_word = names_beside(&files, |f, own| {
        f.other == Some(Says::AWord) && matches!(own.other, None | Some(Says::Less))
    });
    let less = names_beside(&files, |f, own| {
        f.other == Some(Says::Less) && own.other.is_none() && own.names_target_better_than(f)
    });
    for file in &mut files {
        match file.other {
            Some(Says::AWord) if !a_word.contains(&file.name) => file.other = None,
            Some(Says::Less) if !less.contains(&file.name) => file.other = None,
            _ => {}
        }
    }
    // A name no entry has says nothing by itself (`Code Geass R1`, `White
    // Album 2`). Beside the target's fuller or exact name with the same
    // number it is not the target's. A season is no such difference: TVDB
    // gives one entry several.
    let lacking = names_beside(&files, |f, own| {
        f.other.is_none()
            && !f.said.is_empty()
            && own.other.is_none()
            && (own.says_more_than(f) || own.is_exact_beside(f))
    });
    for file in &mut files {
        if file.other.is_none() && lacking.contains(&file.name) {
            file.other = Some(Says::Less);
        }
    }

    // A word the target's own files say too (`To Aru` for `Toaru`) is how
    // this release spells the show, and tells no entry from another.
    let spelling: HashSet<&String> = files
        .iter()
        .filter(|f| f.other.is_none())
        .flat_map(|f| &f.title.view.latin)
        .collect();
    let last_of = |name: &Name| {
        let named = files.iter().filter(|f| f.name == *name);
        named.map(|f| f.episodes.1).max().unwrap_or(0)
    };
    let mut owners: Vec<Option<Option<i64>>> = files
        .iter()
        .map(|f| {
            f.other.map(|_| {
                f.titled
                    .filter(|_| f.by_marks)
                    .or_else(|| the_one(franchise, f, last_of(&f.name), &spelling))
            })
        })
        .collect();
    // One name throughout: nothing to compare. Only its numbers can still say
    // that an earlier season is in the pack.
    let one_name = owners.windows(2).all(|pair| pair[0] == pair[1]);
    if one_name && owners.first() != Some(&None) {
        if counts_on.is_some() {
            leave_earlier_parts(franchise, release, names, &files, &mut out);
        }
        return out;
    }
    // `Dragon Ball Z - S01E01` could be Dragon Ball Z Kai's. Beside a
    // `Dragon Ball Z - S06E01` that is Dragon Ball Z's, it is not.
    let given: HashSet<(&Vec<String>, i64)> = files
        .iter()
        .zip(&owners)
        .filter_map(|(f, owner)| Some((&f.name.0, (*owner)??)))
        .collect();
    let mut has_the_shows_seasons = false;
    for (owner, f) in owners.iter_mut().zip(&files) {
        if f.other.is_none()
            && !f.states_season
            && !f.states_marker
            && f.titled.is_some_and(|id| given.contains(&(&f.name.0, id)))
        {
            *owner = Some(f.titled);
        }
        if owner.is_none() && is_of_the_shows_seasons(franchise, f, &files) {
            *owner = Some(None);
            has_the_shows_seasons = true;
        }
    }
    let goes_by = |entry: &EntryCard, counts_on: i32| {
        let in_the_first = files.iter().filter(|f| f.episodes.0 <= counts_on);
        let folders = in_the_first.flat_map(|f| names[f.index].split(['/', '\\']).rev().skip(1));
        counts_each_number_once(&files, names)
            && is_named_for(franchise, entry, release)
            && !folders
                .collect::<HashSet<_>>()
                .into_iter()
                .any(|folder| says_a_later_season(franchise, folder))
    };
    let mut begins_after = vec![None; files.len()];
    if let Some(counts_on) = counts_on {
        let by_offset = |show: Option<&EntryCard>| {
            let seasons = show.map(|show| counted_from(franchise, show, counts_on));
            (counts_on, seasons.unwrap_or_default())
        };
        let split = give_back_earlier_episodes(
            franchise,
            &files,
            &mut owners,
            by_offset,
            one_name,
            goes_by,
        );
        if let Some(split) = split {
            begins_after = split.begins_after;
        } else if owners.iter().all(Option::is_none) {
            match give_back_earlier_episodes_on_tvdb(franchise, &files, &mut owners, goes_by) {
                Some(split) => {
                    begins_after = split.begins_after;
                    out.split_at = split.counts_on;
                }
                None => leave_earlier_parts(franchise, release, names, &files, &mut out),
            }
        }
    }
    for ((file, owner), begins_after) in files.iter().zip(owners).zip(begins_after) {
        let Some(entry) = owner else {
            continue;
        };
        out.files[file.index] = Some(match entry.and_then(|id| franchise.entry(id)) {
            Some(entry) => {
                let tagged = tagged_season(&file.title.view)
                    .filter(|season| holds(entry, *season, file.episodes.0) == Some(true))
                    .and_then(|season| tvdb_place(entry, season)?.before);
                let mut owner = OwnerEntry::of(entry, tagged, false);
                if let Some(before) = begins_after {
                    owner.offsets = vec![before];
                }
                FileOwner::Entry(owner)
            }
            None => FileOwner::Unclear,
        });
    }
    give_specials_to_their_season(franchise, names, &files, &mut out.files);
    // A pack with no episode of the series has no special of it either, but
    // for one with its exact title.
    let target = franchise.target();
    if target.is_tv() && !has_the_shows_seasons {
        let special: Vec<Option<bool>> = names
            .iter()
            .map(|name| span_of(name).map(|span| span.special))
            .collect();
        let has_none = special
            .iter()
            .zip(&out.files)
            .all(|(special, owner)| *special != Some(false) || owner.is_some());
        for ((owner, name), special) in out.files.iter_mut().zip(names).zip(special) {
            if has_none && owner.is_none() && special == Some(true) && !Written::on(name, target) {
                *owner = Some(FileOwner::Unclear);
            }
        }
    }
    out
}

/// `Show S2 [SP01]` is a special of the season whose episodes are `Show S2
/// [01]`. Every season numbers its own from 1, so filed with the target it
/// would pass for the target's.
///
/// The names have to be written alike to the letter. The parser reads them by
/// what follows (`Show 2 [SP01]` without the `2`), which gave a second
/// season's special to the first. A folder that holds other seasons' episodes
/// alone speaks against the name, and then the file stays where it is.
///
/// Only a TV season has specials. In any other entry's files the marker is
/// part of the name and `[SP01]` its first episode, so nothing can take one.
/// `S00E05` counts the whole show's specials and names no season.
fn give_specials_to_their_season(
    franchise: &Franchise,
    names: &[String],
    files: &[File],
    out: &mut [Option<FileOwner>],
) {
    if !franchise.target().is_tv() {
        return;
    }
    let owner_of = |f: &File, out: &[Option<FileOwner>]| match &out[f.index] {
        Some(FileOwner::Entry(entry)) => Some(Some(entry.id)),
        Some(FileOwner::Unclear) => Some(None),
        None => None,
    };
    for (index, path) in names.iter().enumerate() {
        let Some(written) = name_of_special(path) else {
            continue;
        };
        let alike: Vec<&File> = files
            .iter()
            .filter(|f| is_numbered_after(&written, &names[f.index], f.episodes.0))
            .collect();
        let mut written_so: HashMap<&Name, usize> = HashMap::new();
        for f in &alike {
            *written_so.entry(&f.name).or_default() += 1;
        }
        // `Show 2 [02]` is written like `Show [02]`, but `Show 2 [03]` is not.
        let mut owners = alike
            .iter()
            .filter(|f| written_so[&f.name] > 1)
            .map(|f| owner_of(f, out));
        let Some(Some(owner)) = owners.next() else {
            continue;
        };
        if !owners.all(|other| other == Some(owner))
            || !episodes_beside(path, names, files).any(|f| owner_of(f, out) == Some(owner))
        {
            continue;
        }
        let season = owner
            .and_then(|id| franchise.entry(id))
            .filter(|entry| entry.is_tv());
        out[index] = Some(match season {
            Some(entry) => FileOwner::Entry(OwnerEntry::of(entry, None, true)),
            None => FileOwner::Unclear,
        });
    }
}

/// What a file name puts between the show's name and a number.
const BEFORE_A_NUMBER: &[char] = &[' ', '.', '_', '-', '[', '(', '#'];

/// The marker of a special, and the number after it.
static RE_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^a-z])((?:ova|oad|sp|specials?)[ ._\-]*(\d{1,3})?)(?:v\d)?(?:[^a-z0-9]|$)")
        .expect("RE_MARKER compiles")
});

fn file_name(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    base.to_lowercase()
}

/// All that a special's file name has before the marker: `[g] show 2` of
/// `[G] Show 2 - OVA 1` and `[G] Show 2 - 13 (OVA)`. `None` for any other file.
fn name_of_special(path: &str) -> Option<String> {
    let base = file_name(path);
    let span = span_of(path);
    let is_special = match span {
        Some(span) => span.special && span.season != Some(0),
        None => auto_search::is_media_filename(path) && media::has_special_marker(&base),
    };
    let marker = RE_MARKER.captures(&base).filter(|_| is_special)?;
    let mut name = base[..marker.get(1)?.start()].trim_end_matches(BEFORE_A_NUMBER);
    // The number can come first. After the bare name it can be the season's
    // (`Show 2 OVA`), unless a season tag holds it (`Show - S02E13 (OVA)`).
    if marker.get(2).is_none()
        && let Some(span) = span
    {
        let before = name.trim_end_matches(|c: char| c.is_ascii_digit());
        let season_tag = before
            .strip_suffix('e')
            .filter(|tag| span.season.is_some() && tag.ends_with(|c: char| c.is_ascii_digit()));
        if name[before.len()..].parse() == Ok(span.first) {
            if let Some(tag) = season_tag {
                name = tag;
            } else if before.trim_end().ends_with(['-', '[', '(']) {
                name = before.trim_end_matches(BEFORE_A_NUMBER);
            }
        }
    }
    name.contains(char::is_alphabetic).then(|| name.to_string())
}

/// Whether a file's name is `name` and then the number: `Show 2 - 05`, and
/// `Show S02E05` for `show s02`.
fn is_numbered_after(name: &str, path: &str, number: i32) -> bool {
    let base = file_name(path);
    let Some(rest) = base.strip_prefix(name) else {
        return false;
    };
    let rest = rest.trim_start_matches(BEFORE_A_NUMBER);
    let rest = ["episode", "ep", "e"]
        .iter()
        .find_map(|word| rest.strip_prefix(word))
        .unwrap_or(rest)
        .trim_start_matches(BEFORE_A_NUMBER);
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    rest[..digits].parse() == Ok(number)
}

/// The episodes in the nearest folder around a file that has any.
fn episodes_beside<'a>(
    path: &'a str,
    names: &'a [String],
    files: &'a [File],
) -> impl Iterator<Item = &'a File> {
    let is_in = |folder: &str, f: &File| {
        names[f.index]
            .strip_prefix(folder)
            .is_some_and(|rest| folder.is_empty() || rest.starts_with(['/', '\\']))
    };
    let mut folder = path;
    loop {
        folder = folder
            .rsplit_once(['/', '\\'])
            .map_or("", |(outer, _)| outer);
        if folder.is_empty() || files.iter().any(|f| is_in(folder, f)) {
            break;
        }
    }
    files.iter().filter(move |f| is_in(folder, f))
}

/// How far from a season's border a run can end and still mean it: the release
/// counts an episode AniList does not, or lacks one.
const A_COUNT_OFF: i32 = 3;

/// A season with its first and last number in a run.
struct Place {
    id: i64,
    from: i32,
    to: i32,
}

/// `Fate/Zero - 01` to `- 25` in a pack of the second season: twelve episodes
/// after thirteen. The run begins below `counts_on` and ends past the target's
/// own last number, so it is not in the target's numbers. Filed by them, the
/// first season would land as the second and the rest as a third.
///
/// Under an earlier entry's exact title, and ending where the target does, the
/// run is the show counted from its first episode: what is past `counts_on` is
/// the target's. It may end elsewhere when the whole pack `goes_by` that title,
/// but not near a season's end, where a count that is off by one would move
/// every number. Any other run of this kind is not known. One that names the
/// target is left alone: its numbers can run on into the next entry.
///
/// In a pack with `one_name` no file speaks for the target. It is left alone
/// unless all of it `goes_by` the first of the seasons the target counts on.
///
/// `counted` says how many episodes the target counts on from in a run under
/// an entry's title, and the seasons of that run. `None` when no run is of this
/// kind.
fn give_back_earlier_episodes(
    franchise: &Franchise,
    files: &[File],
    owners: &mut [Option<Option<i64>>],
    counted: impl Fn(Option<&EntryCard>) -> (i32, Vec<Place>),
    one_name: bool,
    goes_by: impl Fn(&EntryCard, i32) -> bool,
) -> Option<Split> {
    let target = franchise.target();
    let count = target.episodes.filter(|n| *n > 0)?;
    let of_a_run = |f: &File, owner: &Option<Option<i64>>| {
        owner.is_none() && f.tag.is_none() && !f.verbatim && !f.states_marker && !f.states_season
    };
    let mut runs: HashMap<&Name, (Option<i64>, BTreeSet<i32>)> = HashMap::new();
    for (f, _) in files
        .iter()
        .zip(owners.iter())
        .filter(|(f, owner)| of_a_run(f, owner))
    {
        let (titled, numbers) = runs.entry(&f.name).or_default();
        *titled = f.titled;
        numbers.extend(f.episodes.0..=f.episodes.1);
    }
    // The seasons each run is counted through, none where that is not known.
    let mut read: HashMap<&Name, Vec<Place>> = HashMap::new();
    let mut split_at = None;
    for (name, (titled, numbers)) in &runs {
        let (Some(&first), Some(&end)) = (numbers.first(), numbers.last()) else {
            continue;
        };
        let show = titled.and_then(|id| franchise.entry(id));
        let (counts_on, seasons) = counted(show);
        // A disc can hold one episode more than AniList counts.
        if counts_on <= 0 || first > counts_on || end <= counts_on.max(count + 1) {
            continue;
        }
        let through =
            reach(&seasons, counts_on) && show.is_some_and(|show| goes_by(show, counts_on));
        if one_name && !(through && files.iter().all(|f| f.name == **name)) {
            continue;
        }
        let last = counts_on + count;
        let whole = (counts_on + 1..=last.min(end)).all(|n| numbers.contains(&n));
        let ends_there = end == last || through && ends_in_one(&seasons, end);
        let known = whole && ends_there;
        split_at = split_at.or(known.then_some(counts_on));
        read.insert(name, if known { seasons } else { Vec::new() });
    }
    if read.is_empty() {
        return None;
    }
    let mut begins_after = vec![None; files.len()];
    for ((f, owner), begins_after) in files.iter().zip(owners).zip(&mut begins_after) {
        let Some(seasons) = read.get(&f.name).filter(|_| of_a_run(f, owner)) else {
            continue;
        };
        let mut holding = seasons
            .iter()
            .filter(|s| s.from <= f.episodes.0 && f.episodes.1 <= s.to);
        *owner = match (holding.next(), holding.next()) {
            (Some(season), None) if season.id == target.id => None,
            (Some(season), None) => {
                *begins_after = Some(season.from - 1);
                Some(Some(season.id))
            }
            _ => Some(None),
        };
    }
    Some(Split {
        begins_after,
        counts_on: split_at,
    })
}

/// [`give_back_earlier_episodes`] by TVDB's count, for a pack under one name
/// that the target's offset gave no file of to another: AniList has no prequel
/// of Bananya (2019), and Unlimited Blade Works' second season has the 25
/// episodes of Fate/Zero before it. Only a run with a place for every file is
/// split, and any other is read as before.
fn give_back_earlier_episodes_on_tvdb(
    franchise: &Franchise,
    files: &[File],
    owners: &mut [Option<Option<i64>>],
    goes_by: impl Fn(&EntryCard, i32) -> bool,
) -> Option<Split> {
    let by_tvdb = |show: Option<&EntryCard>| {
        let seasons = show.map(|show| counted_on_tvdb(franchise, show));
        let seasons = seasons.unwrap_or_default();
        let own = seasons.iter().find(|s| s.id == franchise.target().id);
        (own.map_or(0, |own| own.from - 1), seasons)
    };
    let mut given = owners.to_vec();
    let split = give_back_earlier_episodes(franchise, files, &mut given, by_tvdb, true, goes_by)?;
    if split.counts_on.is_none() || given.contains(&Some(None)) {
        return None;
    }
    owners.clone_from_slice(&given);
    Some(split)
}

/// Where the files of a run were split.
struct Split {
    /// For each file given to another season, how many episodes of the run come
    /// before that season. A few of its files, ticked alone, no longer say so:
    /// 14 to 25 of My Hero Academia's second season, which has 25, are its 1 to
    /// 12.
    begins_after: Vec<Option<i32>>,
    /// The episodes before the target's, where that is known.
    counts_on: Option<i32>,
}

/// The places of the entries TVDB has one after the other, from `show` on, in
/// a run counted from its first episode. Empty where one between it and the
/// target has no one place or no count.
fn counted_on_tvdb(franchise: &Franchise, show: &EntryCard) -> Vec<Place> {
    let target = franchise.target();
    let [own] = target.frames.tvdb[..] else {
        return Vec::new();
    };
    let mut placed: Vec<(i32, Option<i32>, &EntryCard)> = franchise
        .entries()
        .iter()
        .flat_map(|e| e.frames.tvdb.iter().map(move |p| (p, e)))
        .filter(|(p, _)| p.show == own.show && p.season > 0)
        .map(|(p, e)| (p.season, p.before, e))
        .collect();
    placed.sort_by_key(|(season, before, _)| (*season, before.is_none(), *before));
    let mut places: Vec<Place> = Vec::new();
    let mut next = None;
    for (season, before, entry) in placed {
        if places.is_empty() && entry.id != show.id {
            continue;
        }
        let count = entry
            .episodes
            .filter(|n| *n > 0 && entry.frames.tvdb.len() == 1);
        // Each begins where the one before it ends, or a season does.
        let follows = |before: i32| {
            next.is_none_or(|(at_season, at)| {
                (season, before) == (at_season, at) || (season, before) == (at_season + 1, 0)
            })
        };
        let Some((before, count)) = before.filter(|before| follows(*before)).zip(count) else {
            break;
        };
        let from = places.last().map_or(1, |last| last.to + 1);
        places.push(Place {
            id: entry.id,
            from,
            to: from + count - 1,
        });
        next = Some((season, before + count));
    }
    if places.iter().any(|place| place.id == target.id) {
        places
    } else {
        Vec::new()
    }
}

/// `Show S2 (01-25)` taken for the second part of that season, with files that
/// leave the season out: `Show - 01` to `- 25`. AniList counts the part from 1,
/// so the first part's files would pass for its own.
///
/// The title says which season the numbers count in and TVDB how many episodes
/// of it come before the target. A run that begins among those and is too long
/// for the target alone is the season's. Where it ends as the season does with
/// the target, the target's files are the ones past the earlier parts, which
/// stay in the download as they do where the files say `S2 - 01`. Where it does
/// not, no file is known to be the target's. Files that state a season for
/// their numbers are for `cour_tags` to read.
fn leave_earlier_parts(
    franchise: &Franchise,
    release: &str,
    names: &[String],
    files: &[File],
    out: &mut PackOwners,
) {
    let target = franchise.target();
    let mut parsed = release_title::parse(release);
    parsed.episodes = None;
    let Some(season) = tagged_season(&TitleView::of(&parsed)) else {
        return;
    };
    let before = tvdb_place(target, season).and_then(|place| place.before);
    let Some((before, count)) = before
        .zip(target.episodes)
        .filter(|(b, c)| *b > 0 && *c > 0)
    else {
        return;
    };
    let spans: Vec<(usize, media::EpisodeSpan)> = names
        .iter()
        .enumerate()
        .filter_map(|(index, name)| Some((index, span_of(name)?)))
        .filter(|(_, span)| !span.special)
        .collect();
    let say_where_they_count = spans
        .iter()
        .any(|(_, span)| span.season.or(span.marked_season).is_some())
        || files.iter().any(|f| {
            let (_, verbatim, stated, part) = &f.name;
            *verbatim || part.is_some() || stated.is_some_and(|s| s != season)
        });
    let mut numbers: Vec<i32> = spans.iter().flat_map(|(_, span)| span.episodes()).collect();
    numbers.sort_unstable();
    let (Some(&first), Some(&last)) = (numbers.first(), numbers.last()) else {
        return;
    };
    let end = before + count;
    let fits = last == end
        && numbers.windows(2).all(|pair| pair[0] < pair[1])
        && (before + 1..=end).all(|episode| numbers.contains(&episode));
    // A disc can hold a few episodes more than AniList counts, so a run a
    // little longer than the target can still be its own, unless it fits.
    let spare = if fits { 1 } else { A_COUNT_OFF };
    if say_where_they_count || first > before || last <= before.max(count + spare) {
        return;
    }
    for (index, span) in spans {
        if !fits || span.first <= before {
            out.files[index] = Some(FileOwner::Unclear);
        }
    }
    out.split_at = fits.then_some(before);
}

/// The places of `show`, the target and the TV seasons between and after them
/// in a run counted from the show's first episode. The offsets count nothing
/// else, and a season with none begins a count of its own.
fn counted_from(franchise: &Franchise, show: &EntryCard, counts_on: i32) -> Vec<Place> {
    let target = franchise.target();
    let place = |e: &EntryCard, before: i32| {
        let count = e.episodes.filter(|n| *n > 0)?;
        Some(Place {
            id: e.id,
            from: before + 1,
            to: before + count,
        })
    };
    let counts_on_too = |e: &EntryCard| e.format == "TV" && e.frames.absolute > 0;
    let own = place(target, counts_on);
    let last = own.as_ref().map_or(0, |own| own.to);
    let leads_to_target =
        |e: &EntryCard| franchise.seasons_after(e).iter().any(|e| e.id == target.id);
    let between = franchise.seasons_after(show).into_iter();
    let between = between.filter(|e| e.id != target.id && leads_to_target(e));
    let after = franchise.seasons_after(target).into_iter();
    let after = after.filter(|e| e.id != show.id && e.frames.absolute >= last);
    std::iter::once(show)
        .filter(|e| e.frames.absolute == 0)
        .chain(between.chain(after).filter(|e| counts_on_too(e)))
        .filter_map(|e| place(e, e.frames.absolute))
        .chain(own)
        .collect()
}

/// Whether the seasons follow each other from 1 up to `counts_on`. The target
/// can also count on from a later one (the second half of a fourth season).
fn reach(seasons: &[Place], counts_on: i32) -> bool {
    let mut end = 0;
    while let Some(next) = seasons
        .iter()
        .find(|s| s.from == end + 1 && s.to <= counts_on)
    {
        end = next.to;
    }
    end == counts_on
}

/// Whether a run up to `end` stops where one of the seasons does, or well
/// inside one.
fn ends_in_one(seasons: &[Place], end: i32) -> bool {
    let near = |border: i32| (end - border).abs() <= A_COUNT_OFF;
    let inside = seasons.iter().any(|s| (s.from..=s.to).contains(&end));
    seasons.iter().any(|s| s.to == end)
        || inside && !seasons.iter().any(|s| near(s.from - 1) || near(s.to))
}

/// Whether a release's title is `entry`'s and no other's, a tag of the first
/// season aside, and says nothing of a later one: `Fate/Zero 2nd Season (01-25)`
/// can go on into a third.
fn is_named_for(franchise: &Franchise, entry: &EntryCard, release: &str) -> bool {
    let parsed = release_title::parse(release);
    let view = TitleView::of(&parsed);
    let names = view.exact_in(franchise);
    // The parser takes the slash of `Fate/Zero` for one between two names.
    let whole = parsed.series_title.as_deref().map(clean_title);
    let is_titled = |e: &EntryCard| {
        TitleView::is_exactly(&names, e)
            || whole
                .as_ref()
                .is_some_and(|name| e.exact_names.contains(name))
    };
    let mut entries = franchise.entries().iter();
    !says_a_later_season(franchise, release) && entries.all(|e| is_titled(e) == (e.id == entry.id))
}

/// Seasons in folders of their own can each count from 1 under the show's name.
/// A `v2` beside its first is the same episode.
fn counts_each_number_once(files: &[File], names: &[String]) -> bool {
    let folder = |f: &File| {
        let path = names[f.index].rsplit_once(['/', '\\']);
        path.map(|(folder, _)| folder)
    };
    let mut held_in = HashMap::new();
    files
        .iter()
        .all(|f| *held_in.entry(f.episodes).or_insert(folder(f)) == folder(f))
}

fn says_a_later_season(franchise: &Franchise, name: &str) -> bool {
    let parsed = release_title::parse(name);
    let claims = TitleView::of(&parsed).claims;
    !claims.seasons.is_empty() && !claims.seasons.contains(&1)
        || claims.part.is_some_and(|part| part > 1)
        || claims.final_season
        || Written::of(name, &parsed).is_some_and(|name| name.is_titled(franchise.target()))
}

fn span_of(path: &str) -> Option<media::EpisodeSpan> {
    if !auto_search::is_media_filename(path) {
        return None;
    }
    media::parse_file_path_for(path, &release_title::SeriesAnchors::default())
}

/// The names of the files `holds` is true of beside another file with one of
/// their episode numbers.
fn names_beside(files: &[File], holds: impl Fn(&File, &File) -> bool) -> HashSet<Name> {
    files
        .iter()
        .filter(|f| {
            files
                .iter()
                .any(|own| own.shares_a_number(f) && holds(f, own))
        })
        .map(|f| f.name.clone())
        .collect()
}

impl File {
    fn shares_a_number(&self, other: &File) -> bool {
        self.episodes.0 <= other.episodes.1 && other.episodes.0 <= self.episodes.1
    }

    fn says_more_than(&self, other: &File) -> bool {
        self.said.len() > other.said.len() && self.said.is_superset(&other.said)
    }

    /// Never across names of different words: the arcs of one series
    /// (`Nekomonogatari ~Shiro~`, `Kabukimonogatari`) are all its own. A later
    /// season's tag is no better a name than the first's when TVDB has the
    /// target in both.
    fn names_target_better_than(&self, other: &File) -> bool {
        self.says_more_than(other)
            || self.is_exact_beside(other)
            || self.said.is_superset(&other.said)
                && (self.states_marker && !other.states_marker
                    || self.states_season
                        && !other.states_season
                        && self.target_in.is_disjoint(&other.target_in))
    }

    fn is_exact_beside(&self, other: &File) -> bool {
        self.verbatim && !other.verbatim && self.said.is_superset(&other.said)
    }
}

fn read(franchise: &Franchise, index: usize, path: &str) -> Option<File> {
    let span = span_of(path).filter(|span| !span.special)?;
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let mut parsed = release_title::parse(base);
    if parsed.movie {
        return None;
    }
    // Numbers alone never make a file another entry's: the numbering rules
    // read `13` to `24` as the target's own or as the next season's.
    parsed.episodes = None;
    parsed.ambiguous_number = parsed
        .ambiguous_number
        .filter(|n| !(span.first..=span.last).contains(n));
    let written = Written::of(base, &parsed)?;
    let mut title = PreparedTitle::of(&parsed);
    title.view = title.view.spelled_in(franchise).into_owned();
    let marked: Vec<_> = written.marked().cloned().collect();
    if let Some(untagged) = &mut title.untagged {
        untagged.marked.clone_from(&marked);
    }
    title.view.marked = marked;
    let target = franchise.target();
    let own = Evidence::own(target, &title.view);
    let verbatim = franchise
        .entries()
        .iter()
        .all(|e| written.is_titled(e) == (e.id == target.id));
    // A name with none of the target's words and one that no entry has is an
    // arc's or another show's: a word shared with an entry says too little.
    let foreign = |word: &String| {
        !franchise
            .entries()
            .iter()
            .any(|e| Evidence::own(e, &title.view).said.contains(word))
    };
    if own.said.is_empty() && title.view.latin.iter().any(foreign) {
        return None;
    }
    let marked_rival = title.view.marked_rival(franchise);
    let other = marked_rival
        .filter(|(_, on_purpose)| *on_purpose)
        .map(|_| Says::Outright)
        .into_iter()
        .chain(by_identity(franchise, &title).filter(|says| !(verbatim && *says == Says::Less)))
        .chain(by_a_word(franchise, &title.view, &own))
        .min();
    let mut exactly = franchise.entries().iter().filter(|e| written.is_titled(e));
    let titled = match (exactly.next(), exactly.next()) {
        (Some(only), None) if only.id != target.id => Some(only.id),
        _ => None,
    };
    let season = title.view.claims.season.unwrap_or(1);
    let target_in = target
        .frames
        .tvdb
        .iter()
        .filter(|p| p.season == season && p.holds(target.episodes, span.first) != Some(false))
        .map(|p| p.show)
        .collect();
    Some(File {
        index,
        target_in,
        tag: span.season,
        episodes: (span.first, span.last),
        other,
        states_marker: own.names_stated_marker,
        // `S01` is what a group writes on every entry.
        states_season: own.fits.season == Some(Fit::Yes)
            && title.view.claims.season.is_some_and(|s| s > 1),
        said: own.said,
        verbatim,
        titled,
        // A season stated beside the name says more than an exact title where
        // more than the marks tells the entries apart.
        by_marks: marked_rival.is_some(),
        name: (
            written.0.into_iter().map(|(clean, _)| clean).collect(),
            verbatim,
            title.view.claims.season,
            title.view.claims.part,
        ),
        title,
    })
}

/// The show's names as a file writes them, each as `names::clean_title` and
/// `names::marked_title` read it.
struct Written(Vec<(String, String)>);

impl Written {
    /// `None` for `11 - Road to Berlin.mkv`: its only words are the
    /// episode's title, which comes after the number.
    fn of(base: &str, parsed: &ParsedTitle) -> Option<Self> {
        let first = parsed.series_title.as_deref()?.split_whitespace().next()?;
        let start = base.find(first)?;
        let mut depth = 0;
        let numbered = base[..start].chars().any(|c| {
            match c {
                '[' | '(' => depth += 1,
                ']' | ')' => depth -= 1,
                _ => {}
            }
            depth == 0 && c.is_ascii_digit()
        });
        (!numbered).then(|| {
            Self(
                parsed
                    .name_zones()
                    .names
                    .iter()
                    .map(|name| {
                        let clean = clean_title(name);
                        // The parsed name ends at the `+` of `!+!`.
                        let whole = with_its_marks(&base[start..], name);
                        let marked = if clean_title(whole) == clean {
                            marked_title(whole)
                        } else {
                            marked_title(name)
                        };
                        (clean, marked)
                    })
                    .collect(),
            )
        })
    }

    /// Whether the file is named as `entry` is titled.
    fn on(path: &str, entry: &EntryCard) -> bool {
        let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
        Self::of(base, &release_title::parse(base)).is_some_and(|name| name.is_titled(entry))
    }

    /// The names with a mark. One without says nothing of marks.
    fn marked(&self) -> impl Iterator<Item = &(String, String)> {
        self.0.iter().filter(|(clean, marked)| marked != clean)
    }

    /// Whether a name is one of `entry`'s titles.
    fn is_titled(&self, entry: &EntryCard) -> bool {
        let mut names = self.0.iter();
        names.any(|(clean, marked)| entry.is_titled(clean, marked))
    }
}

/// The start of `text` that holds `name` and the marks after its last word.
fn with_its_marks<'a>(text: &'a str, name: &str) -> &'a str {
    let mut left = name.chars().filter(|c| c.is_alphanumeric()).count();
    let end = text.char_indices().find_map(|(at, c)| {
        let word = c.is_alphanumeric();
        if left == 0 && (word || c.is_whitespace() || "_-[(".contains(c)) {
            return Some(at);
        }
        left -= usize::from(word);
        None
    });
    &text[..end.unwrap_or(text.len())]
}

/// [`super::identify`]'s own answer.
fn by_identity(franchise: &Franchise, title: &PreparedTitle) -> Option<Says> {
    let names = title.view.exact_in(franchise);
    match identify_prepared(franchise, title) {
        Verdict::Rival(rival) => match rival.tier {
            Tier::Structure | Tier::NamesMore => Some(Says::Outright),
            Tier::NamesFully
                if rival
                    .entry
                    .and_then(|id| franchise.entry(id))
                    .is_some_and(|r| TitleView::names_past(&names, r, franchise.target())) =>
            {
                Some(Says::Outright)
            }
            Tier::NamesFully | Tier::Marker => Some(Says::Less),
        },
        Verdict::Ambiguous { .. } => Some(Says::Less),
        Verdict::Target | Verdict::Spans | Verdict::Neither => None,
    }
}

/// Every word of the name is another entry's, one of them not the target's:
/// too little for a release title, which can hold a word of anything.
fn by_a_word(franchise: &Franchise, title: &TitleView, own: &Evidence) -> Option<Says> {
    let target = franchise.target();
    let more = |r: &Evidence| {
        !r.fits.incompatible()
            && r.said.len() > own.said.len()
            && r.said.is_superset(&own.said)
            && title.latin.iter().all(|word| r.said.contains(word))
    };
    let another = franchise
        .entries()
        .iter()
        .filter(|e| e.id != target.id)
        .any(|e| more(&Evidence::against(e, target, title)));
    (another && !own.said.is_empty()).then_some(Says::AWord)
}

/// The one entry beside the target that a name means: it fits what the name
/// states, holds every word of it that is not the release's `spelling` of the
/// show, and every other such entry has more in its titles that the name
/// leaves out. `None` when two are left. `last` is the highest episode of the
/// files with this name.
fn the_one(
    franchise: &Franchise,
    file: &File,
    last: i32,
    spelling: &HashSet<&String>,
) -> Option<i64> {
    let (title, episode) = (&file.title.view, file.episodes.0);
    let target = franchise.target();
    let mut fitting: Vec<Evidence> = franchise
        .entries()
        .iter()
        .filter(|e| e.id != target.id)
        .map(|e| Evidence::own(e, title))
        .filter(|r| {
            !r.said.is_empty()
                && !r.fits.incompatible()
                && title
                    .latin
                    .iter()
                    .all(|word| r.said.contains(word) || spelling.contains(word))
        })
        .collect();
    // A season tag counts in the target's own TVDB show. When that show has the
    // season, an entry only another show has in one of that number is not it
    // for the tag alone (an OVA that is season 2 of its own show). The tag may
    // still be the other show's: when the run is too long for this one's
    // season, or the name is exactly the other's title. Then it is not known.
    let in_season = |e: &EntryCard| title.claims.season.is_some_and(|s| at_home(e, target, s));
    let season_here: Vec<Evidence> = franchise
        .entries()
        .iter()
        .filter(|e| e.id != target.id && in_season(e))
        .map(|e| Evidence::own(e, title))
        .collect();
    let by_tag_alone = |r: &Evidence| {
        title
            .claims
            .season
            .is_some_and(|season| only_elsewhere(r.entry, target, season))
            && season_here.iter().any(|h| r.said.is_subset(&h.said))
    };
    if let Some(season) = title.claims.season {
        let too_long = !fits_run(franchise, target, season, last);
        let names = title.exact_in(franchise);
        let is_exactly = |e: &EntryCard| TitleView::is_exactly(&names, e);
        let titled_here = season_here.iter().any(|h| is_exactly(h.entry));
        if fitting.iter().any(|r| {
            by_tag_alone(r)
                && fits_run(franchise, r.entry, season, last)
                && (too_long || is_exactly(r.entry) && !titled_here)
        }) {
            return None;
        }
    }
    // TVDB's season 3 is several entries, each with its part of the numbers.
    let elsewhere = |e: &EntryCard| {
        tagged_season(title).is_some_and(|season| holds(e, season, episode) == Some(false))
    };
    if fitting.iter().any(|r| !elsewhere(r.entry)) {
        fitting.retain(|r| !elsewhere(r.entry));
    }
    // After the numbers: an episode past the end of the season is not the
    // spin-off's for being within its count.
    fitting.retain(|r| !by_tag_alone(r));
    fitting.retain(|r| r.fits.confirmed());
    let unsaid: Vec<(i64, Vec<BTreeSet<String>>)> = fitting
        .iter()
        .map(|r| (r.entry.id, unsaid_names(r.entry, title)))
        .collect();
    let covers = |a: &[BTreeSet<String>], b: &[BTreeSet<String>]| {
        !a.is_empty()
            && b.iter()
                .all(|theirs| a.iter().any(|ours| ours.is_subset(theirs)))
    };
    unsaid
        .iter()
        .find(|(id, ours)| {
            unsaid
                .iter()
                .filter(|(other, _)| other != id)
                .all(|(_, theirs)| covers(ours, theirs) && !covers(theirs, ours))
        })
        .map(|(id, _)| *id)
}

/// The season a name states for its numbers to count in. A name that states
/// the part too (`Season 2 Part 2 - 01`) numbers from that.
fn tagged_season(title: &TitleView) -> Option<i32> {
    title.claims.season.filter(|_| title.claims.part.is_none())
}

/// Whether TVDB has the entry at this episode of a season. `None` when its
/// place there or its length is not known.
fn holds(entry: &EntryCard, season: i32, episode: i32) -> Option<bool> {
    let place = tvdb_place(entry, season)?;
    place.holds(entry.episodes, episode)
}

/// Whether `season` of a TVDB show `of` is in has the entry.
fn at_home(entry: &EntryCard, of: &EntryCard, season: i32) -> bool {
    entry
        .frames
        .tvdb
        .iter()
        .any(|p| p.season == season && of.frames.tvdb.iter().any(|o| o.show == p.show))
}

/// Whether `file` is of a numbered season of the show, for a target that TVDB
/// has among the specials alone: it goes by another entry's title, and TVDB
/// has an entry at that episode of the season its tag gives. `ReZERO - S02E05`
/// is no episode of Break Time 2nd Season, whose own `2` counts the shorts.
///
/// Only a download with several seasons among its `files` says so: one that
/// has a single season can be the target's own, numbered as a group likes.
fn is_of_the_shows_seasons(franchise: &Franchise, file: &File, files: &[File]) -> bool {
    let (Some(season), Some(show)) = (
        file.tag.filter(|season| *season > 0),
        file.titled.and_then(|id| franchise.entry(id)),
    ) else {
        return false;
    };
    franchise.among_specials
        && franchise.target().frames.tvdb.is_empty()
        && files
            .iter()
            .any(|f| f.tag.is_some_and(|tag| tag > 0 && tag != season))
        && franchise.entries().iter().any(|entry| {
            at_home(entry, show, season) && holds(entry, season, file.episodes.0) == Some(true)
        })
}

/// Whether nothing but a place in another TVDB show than the target's makes
/// the entry one of `season`.
fn only_elsewhere(entry: &EntryCard, target: &EntryCard, season: i32) -> bool {
    entry.frames.tvdb.iter().any(|p| p.season == season)
        && !at_home(entry, target, season)
        && !NameFields::CANONICAL
            .iter()
            .flat_map(|field| entry.names.get(*field))
            .any(|form| form.season == Some(season))
}

/// Whether `season` of `of`'s TVDB show goes up to episode `last`, one more
/// allowed for a disc's extra. True when its length is not known.
fn fits_run(franchise: &Franchise, of: &EntryCard, season: i32, last: i32) -> bool {
    let mut ends = franchise
        .entries()
        .iter()
        .filter(|e| at_home(e, of, season))
        .map(|e| {
            let (place, count) = tvdb_place(e, season).zip(e.episodes)?;
            Some(place.before? + count)
        });
    ends.any(|end| end.is_none_or(|end| last <= end + 1))
}

/// Where in a TVDB season the entry's own episodes begin. `None` when the
/// mappings give it two places there: then neither is known.
fn tvdb_place(entry: &EntryCard, season: i32) -> Option<TvdbPlace> {
    let mut places = entry
        .frames
        .tvdb
        .iter()
        .filter(|p| p.season == season && p.before.is_some());
    let first = *places.next()?;
    places
        .all(|place| place.before == first.before)
        .then_some(first)
}

/// What each of an entry's titles says that the file's name does not: words,
/// and a sequel marker or a format word as one more each.
fn unsaid_names(entry: &EntryCard, title: &TitleView) -> Vec<BTreeSet<String>> {
    NameFields::CANONICAL
        .iter()
        .flat_map(|field| entry.names.get(*field))
        .filter(|form| !form.is_empty() && form.cjk.iter().all(|c| title.says_cjk(c)))
        .map(|form| {
            let marker = form
                .sequel_marker()
                .filter(|m| !title.claims.states(*m))
                .map(|_| "#marker".to_string());
            let format = form.format_word.then(|| "#format".to_string());
            form.latin
                .iter()
                .filter(|word| !title.says_latin(word))
                .cloned()
                .chain(marker)
                .chain(format)
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::graph::{FranchiseGraph, GraphEdge, GraphNode, TvdbRow};
    use super::*;

    fn franchise(target: i64, entries: &[(i64, &str, &str, i32)]) -> Franchise {
        franchise_graph(entries).build(target, &[]).unwrap()
    }

    fn franchise_graph(entries: &[(i64, &str, &str, i32)]) -> FranchiseGraph {
        let nodes = entries
            .iter()
            .map(|&(id, title, format, episodes)| GraphNode {
                id,
                title_romaji: title.to_string(),
                format: format.to_string(),
                episodes: Some(episodes),
                ..GraphNode::default()
            })
            .collect();
        // Each entry the sequel of the one before it.
        let edges = entries
            .windows(2)
            .map(|pair| GraphEdge {
                from: pair[1].0,
                to: pair[0].0,
                relation: "PREQUEL".to_string(),
            })
            .collect();
        FranchiseGraph {
            nodes,
            edges,
            ..FranchiseGraph::default()
        }
    }

    /// `name` with `{}` as the episode, for each episode.
    fn run(name: &str, episodes: std::ops::RangeInclusive<i32>) -> Vec<String> {
        episodes
            .map(|n| name.replace("{}", &format!("{n:02}")))
            .collect()
    }

    /// Who the files of `runs` belong to, one answer for each run: `None`
    /// for the target, 0 for another entry that is not known.
    fn owners(franchise: &Franchise, runs: &[Vec<String>]) -> Vec<Option<i64>> {
        owners_counting_on(franchise, runs, "", 0)
    }

    fn owners_counting_on(
        franchise: &Franchise,
        runs: &[Vec<String>],
        release: &str,
        counts_on: i32,
    ) -> Vec<Option<i64>> {
        let owners =
            files_of_other_entries(franchise, &runs.concat(), release, Some(counts_on)).files;
        let mut from = 0;
        runs.iter()
            .map(|run| {
                let of_run: Vec<Option<i64>> = owners[from..from + run.len()]
                    .iter()
                    .map(|o| match o {
                        None => None,
                        Some(FileOwner::Unclear) => Some(0),
                        Some(FileOwner::Entry(e)) => Some(e.id),
                    })
                    .collect();
                from += run.len();
                assert!(
                    of_run.windows(2).all(|w| w[0] == w[1]),
                    "{run:?}: {of_run:?}"
                );
                of_run[0]
            })
            .collect()
    }

    const OKUSAMA: [(i64, &str, &str, i32); 3] = [
        (20984, "Okusama ga Seitokaichou!", "TV", 12),
        (900_001, "Okusama ga Seitokaichou! OVA", "OVA", 1),
        (21610, "Okusama ga Seitokaichou!+!", "TV", 12),
    ];
    const K_ON: [(i64, &str, &str, i32); 2] =
        [(5680, "K-ON!", "TV", 13), (7791, "K-ON!!", "TV", 26)];
    const KINIRO: [(i64, &str, &str, i32); 2] = [
        (16732, "Kiniro Mosaic", "TV", 12),
        (20654, "Hello!! Kiniro Mosaic", "TV", 12),
    ];
    const MOB: [(i64, &str, &str, i32); 3] = [
        (21507, "Mob Psycho 100", "TV", 12),
        (101_338, "Mob Psycho 100 II", "TV", 13),
        (140_439, "Mob Psycho 100 III", "TV", 12),
    ];
    const GEASS: [(i64, &str, &str, i32); 2] = [
        (1575, "Code Geass: Hangyaku no Lelouch", "TV", 25),
        (2904, "Code Geass: Hangyaku no Lelouch R2", "TV", 25),
    ];

    #[test]
    fn each_season_of_a_pack_is_told_by_its_name_whichever_was_grabbed() {
        let okusama = [
            run("S1/Okusama Ga Seitokaichou! - {}.mkv", 1..=12),
            run("S2/Okusama Ga Seitokaichou!+! - {}.mkv", 1..=12),
        ];
        assert_eq!(
            owners(&franchise(20984, &OKUSAMA), &okusama),
            [None, Some(21610)]
        );
        assert_eq!(
            owners(&franchise(21610, &OKUSAMA), &okusama),
            [Some(20984), None]
        );

        let k_on = [
            run("K-On! - {}.mp4", 1..=13),
            run("K-On!! - {}.mp4", 1..=26),
        ];
        assert_eq!(owners(&franchise(5680, &K_ON), &k_on), [None, Some(7791)]);
        assert_eq!(owners(&franchise(7791, &K_ON), &k_on), [Some(5680), None]);

        let kiniro = [
            run("[HorribleSubs] Kiniro Mosaic - {} [1080p].mkv", 1..=12),
            run(
                "[HorribleSubs] Hello!! Kiniro Mosaic - {} [1080p].mkv",
                1..=12,
            ),
        ];
        assert_eq!(
            owners(&franchise(16732, &KINIRO), &kiniro),
            [None, Some(20654)]
        );
        assert_eq!(
            owners(&franchise(20654, &KINIRO), &kiniro),
            [Some(16732), None]
        );

        let mob = [
            run("[DB]Mob Psycho 100_-_{}_(10bit_BD1080p_x265).mkv", 1..=12),
            run(
                "[DB]Mob Psycho 100 II_-_{}_(10bit_BD1080p_x265).mkv",
                1..=13,
            ),
            run(
                "[DB]Mob Psycho 100 III_-_{}_(10bit_BD1080p_x265).mkv",
                1..=12,
            ),
        ];
        assert_eq!(
            owners(&franchise(101_338, &MOB), &mob),
            [Some(21507), None, Some(140_439)]
        );

        let geass = [
            run("Code Geass R1 Episode {} - The Day.mkv", 1..=25),
            run("Code Geass R2 Episode {} - The Day.mkv", 1..=25),
        ];
        assert_eq!(owners(&franchise(1575, &GEASS), &geass), [None, Some(2904)]);
        assert_eq!(owners(&franchise(2904, &GEASS), &geass), [Some(0), None]);

        // The files past the other season's last number go with their name.
        let geass = [
            run("Code Geass R1 - {}.mkv", 1..=25),
            run("Code Geass R2 - {}.mkv", 1..=12),
        ];
        assert_eq!(owners(&franchise(2904, &GEASS), &geass), [Some(0), None]);

        let entries = GEASS.map(|(id, title, _, episodes)| (id, title, episodes));
        let places = [(1575, 1, 0), (2904, 2, 0)];
        let geass = [
            run("Code Geass - {}.mkv", 1..=25),
            run("Code Geass Season 2 - {}.mkv", 1..=25),
        ];
        assert_eq!(
            owners(&placed(1575, &entries, &places), &geass),
            [None, Some(2904)]
        );
        assert_eq!(
            owners(&placed(2904, &entries, &places), &geass),
            [Some(1575), None]
        );
    }

    /// A release whose files all carry one name was judged by its title, or
    /// picked by a person.
    #[test]
    fn a_pack_with_one_name_is_not_judged() {
        for (target, name) in [
            (5680, "K-On!! - {}.mp4"),
            (7791, "K-On! - {}.mp4"),
            (7791, "K-On!! - {}.mp4"),
        ] {
            assert_eq!(
                owners(&franchise(target, &K_ON), &[run(name, 1..=26)]),
                [None],
                "{name} for {target}"
            );
        }
    }

    /// The first files of a season named one way and the rest another hold
    /// different numbers: one season, not two.
    #[test]
    fn a_season_named_two_ways_stays_whole() {
        let files = [
            run("[G] Mob Psycho 100 - {}.mkv", 1..=6),
            run("[G] Mob Psycho 100 II - {}.mkv", 7..=13),
        ];
        assert_eq!(owners(&franchise(101_338, &MOB), &files), [None, None]);
    }

    #[test]
    fn an_episodes_own_title_names_no_entry() {
        let mut files = run("Code Geass {} The Day (BDRip 1080p).mkv", 1..=42);
        files.push("Code Geass 43 Final Battle Tokyo II (BDRip 1080p).mkv".to_string());
        files.push("11 - Hangyaku no Lelouch R2.mkv".to_string());
        assert_eq!(owners(&franchise(1575, &GEASS), &[files]), [None]);
    }

    /// One entry can hold several of TVDB's seasons.
    #[test]
    fn the_tvdb_seasons_of_one_entry_are_all_its_own() {
        let entries = [
            (269, "BLEACH", 366),
            (116_674, "BLEACH: Sennen Kessen-hen", 13),
        ];
        let places = [(269, 1, 0), (269, 2, 20), (116_674, 17, 0)];
        let files = [
            run("Bleach - S01E{}.mkv", 1..=20),
            run("Bleach - S02E{}.mkv", 1..=21),
        ];
        assert_eq!(
            owners(&placed(269, &entries, &places), &files),
            [None, None]
        );
    }

    /// A word on every file is the release's spelling of the show. One on the
    /// other files alone can name a show the franchise does not hold
    /// (`White Album 2` is no season of `White Album`).
    #[test]
    fn a_word_no_title_has_is_unclear_unless_the_targets_files_say_it() {
        let index = [
            (4654, "Toaru Majutsu no Index", "TV", 24),
            (8937, "Toaru Majutsu no Index II", "TV", 24),
        ];
        let files = [
            run("To_Aru_Majutsu_no_Index_-_{}.mkv", 1..=24),
            run("To_Aru_Majutsu_no_Index_II_-_{}.mkv", 1..=24),
        ];
        assert_eq!(owners(&franchise(4654, &index), &files), [None, Some(8937)]);

        let mut album = franchise_graph(&[
            (4720, "WHITE ALBUM", "TV", 13),
            (6165, "WHITE ALBUM 2nd Season", "TV", 13),
        ]);
        album.nodes[1].synonyms = vec!["White Album Second Season".to_string()];
        album.tvdb = tvdb_rows(&[(4720, 1, 0), (6165, 1, 13)]);
        let files = [
            run("(Hi10)_White_Album_-_{}_(BD_1080p)_(Coalgirls).mkv", 1..=13),
            run(
                "(Hi10)_White_Album_2_-_{}_(BD_1080p)_(Coalgirls).mkv",
                1..=13,
            ),
        ];
        assert_eq!(
            owners(&album.build(4720, &[]).unwrap(), &files),
            [None, Some(0)]
        );
    }

    /// The arcs of one series go by their own names, one of them close to
    /// another entry's title.
    #[test]
    fn an_arc_named_like_another_entry_stays_with_its_series() {
        let entries = [
            (15689, "Nekomonogatari (Kuro)", "TV", 4),
            (17074, "Monogatari Series: Second Season", "TV", 26),
        ];
        let files = [
            run("Kabukimonogatari - {}.mkv", 1..=4),
            run("Nekomonogatari ~Shiro~ - {}.mkv", 1..=5),
        ];
        assert_eq!(owners(&franchise(17074, &entries), &files), [None, None]);

        let mut graph = franchise_graph(&entries);
        graph.nodes[1].synonyms = vec![
            "Nekomonogatari White".to_string(),
            "Kabukimonogatari".to_string(),
        ];
        let franchise = graph.build(17074, &[]).unwrap();
        assert_eq!(owners(&franchise, &files), [None, None]);
    }

    /// `Love Live! 2nd Season` is the second season of two series of the
    /// franchise.
    #[test]
    fn a_name_two_entries_answer_to_is_unclear() {
        let entries = [
            (1, "Love Live! School idol project", "TV", 13),
            (2, "Love Live! School idol project 2nd Season", "TV", 13),
            (3, "Love Live! Sunshine!! 2nd Season", "TV", 13),
        ];
        let files = [
            run("[G] Love Live! - {}.mkv", 1..=13),
            run("[G] Love Live! 2nd Season - {}.mkv", 1..=13),
        ];
        assert_eq!(owners(&franchise(1, &entries), &files), [None, Some(0)]);
    }

    /// Shorts that TVDB has among the show's specials: the `2` of their name
    /// is not the show's, and its seasons are none of theirs.
    #[test]
    fn a_shows_seasons_are_not_an_entrys_among_its_specials() {
        let entries = [
            (1, "Show", 25),
            (2, "Show 2nd Season", 13),
            (3, "Show Break Time", 11),
            (4, "Show Break Time 2nd Season", 13),
        ];
        let specials = [(1, 1, 0), (2, 2, 0), (3, 0, 0), (4, 0, 29)];
        let season_1 = run("Show - S01E{}.mkv", 1..=25);
        let season_2 = run("Show - S02E{}.mkv", 1..=13);
        let shorts = run("Show Break Time - S02E{}.mkv", 1..=13);
        for target in [3, 4] {
            let franchise = placed(target, &entries, &specials);
            let own = |files: &[Vec<String>]| -> Vec<bool> {
                let owned = owners(&franchise, files);
                owned.iter().map(Option::is_none).collect()
            };
            let both = [season_1.clone(), season_2.clone()];
            assert_eq!(own(&both), [false, false], "{target}");
            // As a group can number any entry.
            assert_eq!(own(std::slice::from_ref(&season_1)), [true], "{target}");
        }
        let files = [season_1.clone(), season_2.clone(), shorts];
        let franchise = placed(4, &entries, &specials);
        assert_eq!(owners(&franchise, &files)[2], None);
        // With a season of its own there, the tag can be the target's.
        let placed_there = [(1, 1, 0), (2, 2, 0), (3, 0, 0), (4, 2, 13)];
        let franchise = placed(4, &entries, &placed_there);
        assert_eq!(owners(&franchise, &[season_1, season_2])[1], None);
    }

    /// From (entry, season, episodes of the season before its own).
    fn tvdb_rows(rows: &[(i64, i32, i32)]) -> Vec<TvdbRow> {
        rows.iter()
            .map(|&(id, season, before)| TvdbRow {
                id,
                tvdb_id: 9,
                season,
                episode_offset: Some(before),
            })
            .collect()
    }

    fn placed(target: i64, entries: &[(i64, &str, i32)], tvdb: &[(i64, i32, i32)]) -> Franchise {
        placed_graph(entries, tvdb).build(target, &[]).unwrap()
    }

    fn placed_graph(entries: &[(i64, &str, i32)], tvdb: &[(i64, i32, i32)]) -> FranchiseGraph {
        FranchiseGraph {
            nodes: entries
                .iter()
                .map(|&(id, title, episodes)| GraphNode {
                    id,
                    title_romaji: title.to_string(),
                    format: "TV".to_string(),
                    episodes: Some(episodes),
                    ..GraphNode::default()
                })
                .collect(),
            tvdb: tvdb_rows(tvdb),
            ..FranchiseGraph::default()
        }
    }

    /// TVDB numbers both halves of a season on, and its number says which
    /// half a file is of.
    #[test]
    fn a_seasons_halves_are_told_by_their_numbers() {
        let entries = [
            (1, "Show", 12),
            (2, "Show Season 2", 12),
            (3, "Show Season 2 Part 2", 10),
        ];
        let franchise = placed(1, &entries, &[(1, 1, 0), (2, 2, 0), (3, 2, 12)]);
        let files = [
            run("Show - S01E{}.mkv", 1..=12),
            run("Show - S02E{}.mkv", 1..=12),
            run("Show - S02E{}.mkv", 13..=22),
        ];
        assert_eq!(owners(&franchise, &files), [None, Some(2), Some(3)]);
        // A name that states the half counts from it.
        let files = [
            run("Show - {}.mkv", 1..=12),
            run("Show Season 2 - {}.mkv", 1..=12),
            run("Show Season 2 Part 2 - {}.mkv", 1..=10),
        ];
        assert_eq!(owners(&franchise, &files), [None, Some(2), Some(3)]);
    }

    /// `placed`, with the entries in `apart` in a TVDB show of their own.
    fn placed_apart(
        target: i64,
        entries: &[(i64, &str, i32)],
        tvdb: &[(i64, i32, i32)],
        apart: &[i64],
    ) -> Franchise {
        let mut graph = placed_graph(entries, tvdb);
        for row in &mut graph.tvdb {
            if apart.contains(&row.id) {
                row.tvdb_id = 10;
            }
        }
        graph.build(target, &[]).unwrap()
    }

    /// An OVA can be season 2 of a TVDB show of its own. `S02` in a pack of
    /// this show is not that, whether or not the number fits the OVA.
    #[test]
    fn a_season_tag_counts_in_the_targets_own_tvdb_show() {
        let entries = [
            (1, "Show (TV)", 12),
            (2, "Show: Second Arc", 12),
            (3, "Show (OVA)", 6),
            (4, "Show: Side Tale", 14),
        ];
        let places = [(1, 1, 0), (2, 2, 0), (3, 2, 0), (4, 1, 0)];
        let franchise = placed_apart(1, &entries, &places, &[3, 4]);
        let files = [
            run("Show - S01E{}.mkv", 1..=12),
            run("Show - S02E{}.mkv", 1..=12),
        ];
        assert_eq!(owners(&franchise, &files), [None, Some(2)]);
        // One past the end of the first season is not the spin-off's.
        let franchise = placed_apart(2, &entries, &places, &[3, 4]);
        let files = [
            run("Show - S01E{}.mkv", 1..=12),
            run("Show - S01E{} OVA.mkv", 13..=13),
            run("Show: Second Arc - S02E{}.mkv", 1..=12),
        ];
        assert_eq!(owners(&franchise, &files), [Some(1), Some(0), None]);
    }

    /// The run is too long for the show's own second season and fits the other
    /// show's: which of the two is meant is not known.
    #[test]
    fn a_run_only_the_other_tvdb_show_has_room_for_is_unclear() {
        let entries = [
            (1, "Show", 12),
            (2, "Show 2nd Season", 12),
            (3, "Show (1990)", 40),
        ];
        let places = [(1, 1, 0), (2, 2, 0), (3, 2, 0)];
        let franchise = placed_apart(1, &entries, &places, &[3]);
        let files = [
            run("Show - S01E{}.mkv", 1..=12),
            run("Show - S02E{}.mkv", 1..=40),
        ];
        assert_eq!(owners(&franchise, &files), [None, Some(0)]);
    }

    /// TVDB has one entry in both seasons. Its `S02` files name it no better
    /// than its `S01` files do, so a namesake does not get those.
    #[test]
    fn the_first_of_the_targets_tvdb_seasons_stays_its_own_beside_the_second() {
        let entries = [(1, "Show", 40), (2, "Show: Petit", 12)];
        let franchise = placed(1, &entries, &[(1, 1, 0), (1, 2, -20)]);
        let files = [
            run("Show - S01E{}.mkv", 1..=20),
            run("Show - S02E{}.mkv", 1..=20),
        ];
        assert_eq!(owners(&franchise, &files), [None, None]);
    }

    /// `S02E01` of an entry TVDB has in two seasons is its episode 21, as the
    /// tag says, and a number outside the season says nothing.
    #[test]
    fn a_season_tag_says_where_the_owners_numbers_count_from() {
        let entries = [(1, "Show Next", 12), (2, "Show", 40)];
        let franchise = placed(1, &entries, &[(1, 3, 0), (2, 1, 0), (2, 2, -20)]);
        let tagged = |name: &str, episodes| {
            let mut files = run("Show Next - {}.mkv", 1..=12);
            files.extend(run(name, episodes));
            let mut owners = files_of_other_entries(&franchise, &files, "", None).files;
            match owners.pop().unwrap() {
                Some(FileOwner::Entry(owner)) => (owner.id, owner.tagged),
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(tagged("Show - S02E{}.mkv", 1..=20), (2, Some(-20)));
        assert_eq!(tagged("Show - S01E{}.mkv", 1..=20), (2, Some(0)));
        assert_eq!(tagged("Show - {}.mkv", 1..=20), (2, None));
    }

    /// `Show Z - S01E01` could be Show Z New's. Beside a `Show Z - S02E01`
    /// that is Show Z's it is not, and the pack's specials are not either.
    #[test]
    fn a_first_season_goes_with_the_later_seasons_of_its_exact_name() {
        let entries = [(1, "Show Z New", 20), (2, "Show Z", 40)];
        let places = [(1, 1, 0), (2, 1, 0), (2, 2, -20)];
        let franchise = placed_apart(1, &entries, &places, &[2]);
        let files = [
            run("Show Z - S01E{}.mkv", 1..=20),
            run("Show Z - S02E{}.mkv", 1..=20),
            run("Show Z - S00E{}.mkv", 1..=2),
        ];
        assert_eq!(owners(&franchise, &files), [Some(2), Some(2), Some(0)]);
        let files = [
            run("Show Z - S01E{}.mkv", 1..=20),
            run("Show Z - S02E{}.mkv", 1..=20),
            run("Show Z New - S00E{}.mkv", 1..=2),
        ];
        assert_eq!(owners(&franchise, &files), [Some(2), Some(2), None]);
        // With episodes of its own there, the specials can be the target's.
        let files = [
            run("Show Z New - S01E{}.mkv", 1..=20),
            run("Show Z - S02E{}.mkv", 1..=20),
            run("Show Z - S00E{}.mkv", 1..=2),
        ];
        assert_eq!(owners(&franchise, &files), [None, Some(2), None]);
    }

    /// The mappings place each of two seasons at both halves of TVDB's first
    /// one, which rules neither out, and a spin-off does not get the files.
    #[test]
    fn an_entry_with_two_places_in_a_season_has_none() {
        let entries = [
            (1, "Show", 12),
            (2, "Show 2nd Season", 12),
            (3, "Show 3rd Season", 12),
            (4, "Show Petit", 12),
        ];
        let places = [
            (1, 1, 0),
            (1, 1, 12),
            (2, 1, 0),
            (2, 1, 12),
            (3, 2, 0),
            (4, 1, 0),
        ];
        let franchise = placed(3, &entries, &places);
        let files = [
            run("Show - S01E{}.mkv", 1..=24),
            run("Show - S02E{}.mkv", 1..=12),
        ];
        assert_eq!(owners(&franchise, &files), [Some(1), None]);
        let Some(FileOwner::Entry(first)) =
            &files_of_other_entries(&franchise, &files.concat(), "", None).files[12]
        else {
            unreachable!()
        };
        assert!(!first.offsets.contains(&12), "{first:?}");
    }

    /// Two seasons in one run, in a pack of the second.
    #[test]
    fn a_run_counted_from_the_first_season_is_split_where_the_target_begins() {
        let franchise = franchise(
            2,
            &[
                (1, "Fate/Zero", "TV", 13),
                (2, "Fate/Zero 2nd Season", "TV", 12),
                (3, "Fate/Zero Einzbern Consultation Room", "ONA", 6),
            ],
        );
        let pack = |name: &str, last| {
            [
                run(name, 1..=13),
                run(name, 14..=last),
                run("Fate Zero Einzbern Consultation Room - {}.mkv", 1..=6),
            ]
        };
        let both = pack("Fate Zero - {}.mkv", 25);
        let owners =
            |files: &[Vec<String>], counts_on| owners_counting_on(&franchise, files, "", counts_on);
        assert_eq!(owners(&both, 13), [Some(1), None, Some(3)]);
        // Numbers the target reads as its own say nothing of an earlier season.
        assert_eq!(owners(&both, 0), [None, None, Some(3)]);
        // It ends somewhere else, or has a gap: where it counts from is not known.
        let short = pack("Fate Zero - {}.mkv", 22);
        assert_eq!(owners(&short, 13), [Some(0), Some(0), Some(3)]);
        let mut gap = both.clone();
        gap[1].remove(3);
        assert_eq!(owners(&gap, 13), [Some(0), Some(0), Some(3)]);
        // The target's own name can run on into the next entry.
        let named = pack("Fate Zero 2nd Season - {}.mkv", 25);
        assert_eq!(owners(&named, 13), [None, None, Some(3)]);
        // With one name on every file, the release has to say so too.
        let alone = &both[..2];
        let release = "[Group] Fate/Zero (01-25) [1080p]";
        assert_eq!(owners(alone, 13), [None, None]);
        assert_eq!(
            owners_counting_on(&franchise, alone, release, 13),
            [Some(1), None]
        );
    }

    /// One name on every file, in a pack of the second of three seasons.
    #[test]
    fn a_pack_under_the_first_seasons_name_is_counted_through_the_seasons() {
        let seasons = [
            (1, "Show", "TV", 50),
            (2, "Show 2nd Season", "TV", 51),
            (3, "Show 3rd Season", "TV", 51),
        ];
        let franchise = franchise(2, &seasons);
        let pack = |name: &str, last: i32| -> Vec<Vec<String>> {
            [1..=50, 51..=last.min(101), 102..=last]
                .into_iter()
                .filter(|numbers| !numbers.is_empty())
                .map(|numbers| run(name, numbers))
                .collect()
        };
        let owners = |release: &str, files: &[Vec<String>]| {
            owners_counting_on(&franchise, files, release, 50)
        };
        let (name, release) = ("[Group] Show - {}.mkv", "[Group] Show (Batch)");
        let (first, target, third, unclear) = (Some(1), None, Some(3), Some(0));

        // With a season's end, or well inside one.
        for last in [101, 114, 152] {
            assert_eq!(
                owners(release, &pack(name, last)),
                [first, target, third][..if last > 101 { 3 } else { 2 }],
                "{last}"
            );
        }
        assert_eq!(owners(release, &pack(name, 90)), [first, target]);
        // Next to one, a count can be off. Past them all, one is missing.
        for last in [53, 98, 100, 103, 151, 153, 170] {
            let owners = owners(release, &pack(name, last));
            assert!(owners.iter().all(|o| *o == unclear), "{last}: {owners:?}");
        }
        let mut gap = pack(name, 114);
        gap[1].remove(3);
        assert_eq!(owners(release, &gap), [unclear; 3]);

        // What the pack goes by is a later season, or says nothing.
        let whole = pack(name, 101);
        for release in [
            "",
            "[Group] Another Show (001-101)",
            "[Group] Show 2nd Season (001-101)",
            "[Group] Show S2 (001-101)",
            "[Group] Show S2+S3 (001-101)",
            "[Group] Show Part 2 (001-101)",
        ] {
            assert_eq!(owners(release, &whole), [target; 2], "{release}");
        }
        for release in [
            "[Group] Show (S1+S2) (001-101)",
            "[Group] Show S01 (001-101)",
        ] {
            assert_eq!(owners(release, &whole), [first, target], "{release}");
        }
        let folder = pack("[Group] Show S2/Show - {}.mkv", 101);
        assert_eq!(owners(release, &folder), [target; 2]);
        // Files of another name, which can be a show of their own.
        let two = [pack(name, 101), vec![run("Show Two - {}.mkv", 1..=13)]].concat();
        assert_eq!(owners(release, &two), [target; 3]);
        // Each season in its own folder, and the numbers go on.
        let folders = [
            run("Season 1/Show - {}.mkv", 1..=50),
            run("Season 2/Show - {}.mkv", 51..=101),
        ];
        assert_eq!(owners(release, &folders), [first, target]);

        // Each file's numbers count from where its season begins in the run.
        let files = pack(name, 114).concat();
        let offsets: Vec<Option<Vec<i32>>> =
            files_of_other_entries(&franchise, &files, release, Some(50))
                .files
                .into_iter()
                .map(|owner| match owner {
                    Some(FileOwner::Entry(entry)) => Some(entry.offsets),
                    _ => None,
                })
                .collect();
        assert!(offsets[..50].iter().all(|o| *o == Some(vec![0])));
        assert!(offsets[50..101].iter().all(Option::is_none));
        assert!(offsets[101..].iter().all(|o| *o == Some(vec![101])));
    }

    /// Together their numbers can look like one run of the show.
    #[test]
    fn seasons_that_each_count_from_one_are_not_split() {
        let seasons = [
            (1, "Show", "TV", 12),
            (2, "Show 2nd Season", "TV", 12),
            (3, "Show 3rd Season", "TV", 24),
        ];
        let franchise = franchise(2, &seasons);
        let owners = |files: &[Vec<String>]| {
            owners_counting_on(&franchise, files, "[Group] Show (Batch)", 12)
        };
        let discs = [
            run("Disc 1/Show - {}.mkv", 1..=12),
            run("Disc 2/Show - {}.mkv", 1..=12),
            run("Disc 3/Show - {}.mkv", 1..=24),
        ];
        assert_eq!(owners(&discs), [None; 3]);
        // The same number again in one folder is another version of it.
        let mut again = vec![run("Show - {}.mkv", 1..=12), run("Show - {}.mkv", 13..=24)];
        again[1].push("Show - 20v2.mkv".to_string());
        assert_eq!(owners(&again), [Some(1), None]);
    }

    /// The second half of a fourth season counts on from the first half alone,
    /// so its numbers say nothing of the first season.
    #[test]
    fn a_target_that_counts_on_from_a_later_season_splits_nothing_of_the_first() {
        // The film between them ends the count of the first season.
        let seasons = [
            (1, "Show", "TV", 13),
            (2, "Show Movie", "MOVIE", 1),
            (3, "Show IV", "TV", 11),
            (4, "Show IV Part 2", "TV", 11),
        ];
        let franchise = franchise(4, &seasons);
        let files = [run("[Group] Show - {}.mkv", 1..=13)];
        let owners = owners_counting_on(&franchise, &files, "[Group] Show (Batch)", 11);
        assert_eq!(owners, [None]);
    }

    /// Who the files belong to, as in [`owners`], and how many of each in a
    /// row. Then where the target's own begin.
    fn read_as(
        franchise: &Franchise,
        files: &[String],
        release: &str,
        counts_on: Option<i32>,
    ) -> (Vec<(Option<i64>, usize)>, Option<i32>) {
        let read = files_of_other_entries(franchise, files, release, counts_on);
        let mut runs: Vec<(Option<i64>, usize)> = Vec::new();
        for owner in read.files {
            let owner = match owner {
                None => None,
                Some(FileOwner::Unclear) => Some(0),
                Some(FileOwner::Entry(e)) => Some(e.id),
            };
            match runs.last_mut() {
                Some((id, files)) if *id == owner => *files += 1,
                _ => runs.push((owner, 1)),
            }
        }
        (runs, read.split_at)
    }

    const TWO_PARTS_AND_A_SEASON: [(i64, &str, i32); 3] = [
        (1, "Show", 12),
        (2, "Show Part 2", 11),
        (3, "Show: Next", 13),
    ];

    /// AniList can have no prequel of a sequel, or count another show before
    /// it. TVDB has the seasons one after the other.
    #[test]
    fn a_run_the_offset_says_nothing_of_is_split_by_the_seasons_of_tvdb() {
        let franchise = placed(
            3,
            &TWO_PARTS_AND_A_SEASON,
            &[(1, 1, 0), (2, 1, 12), (3, 2, 0)],
        );
        let read = |episodes, release: &str, counts_on| {
            read_as(
                &franchise,
                &run("Show - {}.mkv", episodes),
                release,
                counts_on,
            )
        };
        let split = vec![(Some(1), 12), (Some(2), 11), (None, 13)];
        for counts_on in [0, 60] {
            assert_eq!(
                read(1..=36, "Show (01-36)", Some(counts_on)),
                (split.clone(), Some(23)),
                "{counts_on}"
            );
        }
        // A later season's release, and a count that a person settled.
        let whole = |files| (vec![(None, files)], None);
        assert_eq!(read(1..=36, "Show S2 (01-36)", Some(0)), whole(36));
        assert_eq!(read(1..=36, "Show (01-36)", None), whole(36));
        // None of the target's in it, one short of its end, one past it, and
        // none before it.
        for episodes in [1..=12, 1..=35, 1..=37, 24..=36] {
            let files = episodes.clone().count();
            let read = read(episodes.clone(), "Show", Some(0));
            assert_eq!(read, whole(files), "{episodes:?}");
        }
    }

    /// An episode or a season in none of the entries, and an entry with no one
    /// place.
    #[test]
    fn seasons_that_tvdb_has_apart_split_nothing() {
        for places in [
            [(1, 1, 0), (2, 1, 13), (3, 2, 0)].as_slice(),
            &[(1, 1, 0), (2, 1, 12), (3, 3, 0)],
            &[(1, 1, 0), (1, 2, -10), (2, 1, 12), (3, 2, 0)],
            &[(1, 1, 0), (2, 1, 12), (3, 1, 23), (3, 2, 0)],
            &[(1, 0, 0), (2, 1, 0), (3, 2, 0)],
            &[],
        ] {
            let franchise = placed(3, &TWO_PARTS_AND_A_SEASON, places);
            let files = run("Show - {}.mkv", 1..=36);
            let read = read_as(&franchise, &files, "Show (01-36)", Some(0));
            assert_eq!(read, (vec![(None, 36)], None), "{places:?}");
        }
        // Where the show's first season begins is not known.
        let places = [(1, 1, 0), (2, 1, 12), (3, 2, 0)];
        let mut graph = placed_graph(&TWO_PARTS_AND_A_SEASON, &places);
        graph.tvdb[0].episode_offset = None;
        let files = run("Show - {}.mkv", 1..=36);
        let franchise = graph.build(3, &[]).unwrap();
        let read = read_as(&franchise, &files, "Show (01-36)", Some(0));
        assert_eq!(read, (vec![(None, 36)], None));
    }

    /// A season TVDB has in one and AniList in two parts, of 13 and 12.
    fn for_the_second_part(
        release: &str,
        files: &[String],
        counts_on: Option<i32>,
    ) -> (Vec<(Option<i64>, usize)>, Option<i32>) {
        let entries = [
            (1, "Show", 12),
            (2, "Show 2nd Season", 13),
            (3, "Show 2nd Season Part 2", 12),
        ];
        let franchise = placed(3, &entries, &[(1, 1, 0), (2, 2, 0), (3, 2, 13)]);
        read_as(&franchise, files, release, counts_on)
    }

    /// The title says the season, the files only how far into it they are.
    #[test]
    fn a_season_numbered_through_is_split_for_its_second_part() {
        for (release, name) in [
            ("[Group] Show S2 (01-25)", "[Group] Show - {}.mkv"),
            ("[Group] Show 2nd Season", "Show 2nd Season/Show - {}.mkv"),
            ("[Group] Show Season 2 (01-25)", "[Group] Show 2 - {}.mkv"),
            ("[Group] Show S2 + OVA [BD]", "Episode {}.mkv"),
        ] {
            let mut files = run(name, 1..=25);
            files.push("Show - OVA.mkv".to_string());
            assert_eq!(
                for_the_second_part(release, &files, Some(25)),
                (vec![(Some(0), 13), (None, 13)], Some(13)),
                "{release} {name}"
            );
        }
    }

    /// Too long for the second part alone and not the whole season: none of
    /// the files is known to be the part's.
    #[test]
    fn a_season_that_does_not_fit_its_second_part_is_left_whole() {
        let bare = "[Group] Show - {}.mkv";
        for files in [
            run(bare, 1..=24),
            run(bare, 1..=26),
            [run(bare, 1..=19), run(bare, 21..=25)].concat(),
            [
                run("a/Show - {}.mkv", 1..=25),
                run("b/Show - {}.mkv", 1..=25),
            ]
            .concat(),
        ] {
            assert_eq!(
                for_the_second_part("[Group] Show S2 [1080p]", &files, Some(25)),
                (vec![(Some(0), files.len())], None)
            );
        }
    }

    #[test]
    fn a_run_that_can_be_the_second_parts_own_is_not_split() {
        let bare = "[Group] Show - {}.mkv";
        let (season, whole) = ("[Group] Show S2 [1080p]", 1..=25);
        for (release, name, episodes, counts_on) in [
            // Its own numbers, a disc's extra ones, and TVDB's.
            (season, bare, 1..=12, Some(25)),
            (season, bare, 1..=15, Some(25)),
            (season, bare, 14..=25, Some(25)),
            // The title states another season, the part, or several.
            ("[Group] Show S3", bare, whole.clone(), Some(25)),
            ("[Group] Show S2 Part 2", bare, whole.clone(), Some(25)),
            (
                "[Group] Show S1-S2",
                "[Group] Show X - {}.mkv",
                whole.clone(),
                Some(25),
            ),
            // The files state what their numbers count in.
            (season, "[Group] Show S2 - {}.mkv", whole.clone(), Some(25)),
            (season, "[Group] Show S02E{}.mkv", whole.clone(), Some(25)),
            (
                season,
                "[Group] Show 2nd Season Part 2 - {}.mkv",
                whole.clone(),
                Some(25),
            ),
            // The user picked how they count.
            (season, bare, whole, None),
        ] {
            let files = run(name, episodes);
            assert_eq!(
                for_the_second_part(release, &files, counts_on),
                (vec![(None, files.len())], None),
                "{release} {name}"
            );
        }
    }

    /// Every season of a disc set numbers its specials from 1.
    #[test]
    fn a_special_goes_to_the_season_whose_episodes_are_named_alike() {
        let kage = [
            (130_298, "Kage no Jitsuryokusha ni Naritakute!", "TV", 20),
            (
                161_964,
                "Kage no Jitsuryokusha ni Naritakute! 2nd season",
                "TV",
                12,
            ),
        ];
        let named = |season: &str, folder: &str, number: &str| {
            let show = "[Nekomoe kissaten&VCB-Studio] Kage no Jitsuryokusha ni Naritakute!";
            format!(
                "{show}{season} [Ma10p_1080p]/{folder}{show}{season} [{number}][Ma10p_1080p][x265_flac].mkv"
            )
        };
        let files = [
            run(&named("", "", "{}"), 1..=20),
            run(&named("", "SPs/", "SP{}"), 1..=1),
            run(&named(" S2", "", "{}"), 1..=12),
            run(&named(" S2", "SPs/", "SP{}"), 1..=1),
        ];
        let (first, second) = (Some(130_298), Some(161_964));
        assert_eq!(
            owners(&franchise(130_298, &kage), &files),
            [None, None, second, second]
        );
        assert_eq!(
            owners(&franchise(161_964, &kage), &files),
            [first, first, None, None]
        );

        // The parser leaves out a number with no episode after it, so to it
        // `Chihayafuru 2 - OVA` is no season's and `[SP01]` the first's.
        let chihaya = [
            (10_800, "Chihayafuru", "TV", 25),
            (14_397, "Chihayafuru 2", "TV", 25),
            (101_215, "Chihayafuru 3", "TV", 24),
        ];
        for special in ["- OVA", "- OVA {}", "[SP{}]", "SP{}", "OVA", "- 26 (OVA)"] {
            let files = [
                run("[Group] Chihayafuru - {} [BD 540p x264 AAC].mkv", 1..=25),
                run("[Group] Chihayafuru 2 - {} [BD 540p x264 AAC].mkv", 1..=25),
                run("[Group] Chihayafuru 3 - {} [BD 540p x264 AAC].mkv", 1..=24),
                run(
                    &format!("[Group] Chihayafuru 2 {special} [BD 540p x264 AAC].mkv"),
                    1..=1,
                ),
            ];
            for (target, owner) in [
                (10_800, Some(14_397)),
                (14_397, None),
                (101_215, Some(14_397)),
            ] {
                assert_eq!(
                    owners(&franchise(target, &chihaya), &files)[3],
                    owner,
                    "{special} for {target}"
                );
            }
        }
    }

    /// Numbered on from its season's episodes, under the season's tag.
    #[test]
    fn a_special_under_a_season_tag_goes_to_that_season() {
        let entries = [(1, "Show", "TV", 12), (2, "Show 2nd Season", "TV", 12)];
        let files = [
            run("[Group] Show - S01E{} [1080p].mkv", 1..=12),
            run("[Group] Show - S02E{} [1080p].mkv", 1..=12),
            run("[Group] Show - S01E{} (OVA) [1080p].mkv", 13..=13),
            run("[Group] Show - S02E{} (OVA) [1080p].mkv", 13..=13),
        ];
        assert_eq!(
            owners(&franchise(1, &entries), &files),
            [None, Some(2), None, Some(2)]
        );
        assert_eq!(
            owners(&franchise(2, &entries), &files),
            [Some(1), None, Some(1), None]
        );
    }

    /// Where a special's name says no season, or its folder says another, it
    /// stays with the target.
    #[test]
    fn a_special_of_no_known_season_stays_with_the_target() {
        let entries = [(1, "Show", "TV", 12), (2, "Show 2nd Season", "TV", 12)];
        let owner = |special: &str, entries: &[(i64, &str, &str, i32)], target| {
            let files = [
                run("Season 1/Show - {}.mkv", 1..=12),
                run("Season 2/Show S2 - {}.mkv", 1..=12),
                vec![special.to_string()],
            ];
            owners(&franchise(target, entries), &files)[2]
        };
        assert_eq!(owner("Specials/Show - OVA.mkv", &entries, 2), Some(1));
        assert_eq!(owner("Season 2/Show - OVA.mkv", &entries, 2), None);
        // The whole show's specials, as TVDB counts them.
        assert_eq!(owner("Specials/Show - S00E01.mkv", &entries, 2), None);
        // Written like neither season.
        assert_eq!(owner("Show Extra - OVA 1.mkv", &entries, 2), None);
        assert_eq!(owner("OVA 1.mkv", &entries, 2), None);

        // A web series has no specials, so nothing can take one of its.
        let web = [(1, "Show", "TV", 12), (2, "Show 2nd Season", "ONA", 12)];
        assert_eq!(owner("Show S2 - SP1.mkv", &web, 1), Some(0));
        // To an OVA the marker is its own name.
        let ova = [
            (1, "Show", "TV", 12),
            (2, "Show 2nd Season", "TV", 12),
            (3, "Show OVA", "OVA", 2),
        ];
        assert_eq!(owner("Show - OVA 1.mkv", &ova, 3), None);
    }
}
