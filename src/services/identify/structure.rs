//! What a title claims (season, part, episodes, year, format) and how an
//! entry fits each claim: `Yes`, `No`, or `Unknown` when the entry's data
//! can't say. Only claims the title makes are judged.
//!
//! # The final season
//!
//! `The Final Season` is a season with no number (`Claims::final_season`).
//! An entry fits when any of its names says it, and in a franchise where
//! none does the claim is not judged. A target that fails it is refused
//! even when the numbers fit no part (`the_final_season`), unless the name
//! says a word of the target's own titles the final season lacks (a
//! spin-off). Those are its romaji, English and native titles: only the
//! target has alternate ones, so every entry is asked.
//!
//! By such a title alone the final season's own entries look alike as
//! well. The one whose own titles add nothing (`Part 2`, `Kanketsu-hen`)
//! is meant when the numbers are its own. Beside a word of the entry's own
//! titles its alternate titles don't count (`named_for`,
//! `Franchise::own_titled`: the franchise built without them). They are
//! mostly the show's plain name, which every part's release says in full,
//! and a one-episode special took a part's pack by one. They can still
//! refuse a title that doesn't fit the entry.
//!
//! A year no part has (`S04 - 2020`, where AniList dates the first 2021)
//! means neither another season nor a part whose name has more words. A
//! pack that lists other seasons too still spans. `The Final Season 2`
//! counts its parts.

use crate::services::release_title::ParsedTitle;

use super::graph::{EntryCard, Field, Franchise, NameFields};
use super::reading;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Yes,
    No,
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Claims {
    /// One explicit season (never season 0, the specials season).
    pub season: Option<i32>,
    /// The season is only the number the title's name ends in
    /// (`Sousou no Frieren 2 - 05`, `TitleView::read_in`).
    pub season_after_name: bool,
    /// Several seasons (`S01-S04`): a pack across entries.
    pub multi_season: bool,
    /// Every season the title names, season 0 aside.
    pub seasons: Vec<i32>,
    /// The title is a pack's (`ParsedTitle::is_batch`).
    pub pack: bool,
    pub part: Option<i32>,
    /// The part is not in the main name but right after `The Final
    /// Season`, in brackets or not.
    pub part_beside: bool,
    /// `The Final Season`, a season with no number.
    pub final_season: bool,
    /// `part` comes from a note, not from the name (`(Season 1 Part 2)`).
    pub part_noted: bool,
    /// First and last episode the title names, an episode 0 before others
    /// left out.
    pub episodes: Option<(i32, i32)>,
    /// The number is marked as the last one (`13 END`).
    pub finale: bool,
    pub special: bool,
    /// A pack that brings specials beside its episodes (`01-24 + OVA`).
    pub brings_specials: bool,
    pub movie: bool,
    pub year: Option<i32>,
    /// The year written beside the show's name (`ParsedTitle::name_year`).
    pub name_year: Option<i32>,
    /// That year follows a film (`ParsedTitle::name_year_after_film`).
    pub name_year_after_film: bool,
    /// The year a span there ends in (`ParsedTitle::name_year_end`).
    pub name_year_end: Option<i32>,
    /// The years a pack spans (`ParsedTitle::year_span`).
    pub year_span: Option<(i32, i32)>,
}

impl Claims {
    /// The claims of a parsed title. The part is `main_part`, read from
    /// the main name, else the one right after `The Final Season`, which
    /// is often in brackets, else a later part a note binds to its season
    /// (`(Season 1 Part 2)`). No other: a `Part 2` in an episode's own
    /// title (`Tokyo Colony No 1-Part 2`) is no claim about the show. A
    /// noted `Part 1` is none either: no entry's name says it, so nothing
    /// could fit it.
    pub fn of(parsed: &ParsedTitle, main_part: Option<i32>) -> Self {
        let positive: Vec<i32> = parsed
            .seasons
            .numbers
            .iter()
            .copied()
            .filter(|s| *s > 0)
            .collect();
        let hint_only = parsed.seasons.hint_only;
        let season = match positive.as_slice() {
            [one] if !hint_only => Some(*one),
            _ => None,
        };
        let named = main_part.or(parsed.final_season_part).filter(|p| *p > 0);
        let noted = parsed
            .seasons
            .noted_part
            .filter(|p| *p > 1 && named.is_none() && season.is_some());
        let part = named.or(noted);
        let episodes = if parsed.extra || parsed.half_episode {
            None
        } else {
            parsed.episodes.as_ref().map(|c| {
                let first = c.list.iter().copied().min().unwrap_or(c.first);
                let last = c.list.iter().copied().max().unwrap_or(c.last).max(first);
                // An episode 0 a pack brings along is outside every entry's
                // count: `S3 (00-12)` is the season `S3 (01-12)` is.
                let first = if last > 0 { first.max(1) } else { first };
                (first, last)
            })
        };
        Self {
            season,
            season_after_name: false,
            multi_season: positive.len() > 1,
            seasons: positive,
            pack: parsed.is_batch(),
            part,
            part_beside: main_part.is_none() && noted.is_none(),
            final_season: parsed.final_season,
            part_noted: noted.is_some(),
            episodes,
            finale: parsed.end_marker,
            special: parsed.special || parsed.is_season_zero(),
            brings_specials: parsed.includes_specials,
            movie: parsed.movie,
            year: parsed.year,
            name_year: parsed.name_year,
            name_year_after_film: parsed.name_year_after_film,
            name_year_end: parsed.name_year_end,
            year_span: parsed.year_span,
        }
    }

    /// Whether the title states this marker as its season or part.
    pub fn states(&self, marker: i32) -> bool {
        self.season == Some(marker) || self.part == Some(marker)
    }
}

/// One entry's fit to each claim; `None` where the title makes no claim.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Fits {
    pub season: Option<Fit>,
    pub final_season: Option<Fit>,
    pub part: Option<Fit>,
    pub episode: Option<Fit>,
    pub year: Option<Fit>,
    pub format: Option<Fit>,
}

impl Fits {
    fn all(&self) -> [(&'static str, Option<Fit>); 6] {
        [
            ("season", self.season),
            ("final season", self.final_season),
            ("part", self.part),
            ("episode", self.episode),
            ("year", self.year),
            ("format", self.format),
        ]
    }

    /// Some claim is `No`.
    pub fn incompatible(&self) -> bool {
        self.first_no().is_some()
    }

    /// Every claim the title makes is `Yes`.
    pub fn confirmed(&self) -> bool {
        self.all()
            .iter()
            .all(|(_, f)| f.is_none_or(|f| f == Fit::Yes))
    }

    /// Some claim is `No`, and only numbering claims (season, part,
    /// episode): numbers a frame the franchise doesn't know could hold.
    /// A final season, year or format the entry fails is the title saying
    /// it is another entry.
    pub fn misnumbered_only(&self) -> bool {
        self.incompatible()
            && [self.final_season, self.year, self.format]
                .iter()
                .all(|f| *f != Some(Fit::No))
    }

    /// The first claim the entry fails, for reasons.
    pub fn first_no(&self) -> Option<&'static str> {
        self.all()
            .iter()
            .find(|(_, f)| *f == Some(Fit::No))
            .map(|(name, _)| *name)
    }
}

pub(super) fn fit(entry: &EntryCard, claims: &Claims) -> Fits {
    // `The Final Season 2 - 01` counts the final season's parts.
    let final_part = claims.final_season && entry.final_season == Some(true);
    Fits {
        season: match claims.season {
            Some(season) if final_part && entry.parts.contains(&season) => Some(Fit::Yes),
            // A number after the name is as often a part's or a film's.
            Some(season) if claims.season_after_name && reading::counts(entry, season) => {
                Some(Fit::Yes)
            }
            Some(season) => Some(season_fit(entry, &[season])),
            None if !claims.multi_season => None,
            // A film or OVA comes beside the seasons a pack counts,
            // whatever number its own name carries.
            None if !entry.is_series() => Some(Fit::Unknown),
            None => Some(season_fit(entry, &claims.seasons)),
        },
        final_season: entry
            .final_season
            .filter(|_| claims.final_season)
            .map(|named| if named { Fit::Yes } else { Fit::No }),
        part: claims.part.map(|p| part_fit(entry, p)),
        episode: claims.episodes.map(|(first, last)| {
            // A special's number is no episode of a TV or movie entry.
            if claims.special && !is_special_format(entry) {
                Fit::Unknown
            } else if claims.finale && first == last && entry.counted_with_zero == Some(last) {
                // The episode 0 counted as 1 (`The Cross - 13 END`).
                Fit::Yes
            } else {
                episode_fit(entry, first, last)
            }
        }),
        year: claims.year.map(|y| year_fit(entry, y)),
        format: format_fit(entry, claims),
    }
}

pub(super) fn is_special_format(entry: &EntryCard) -> bool {
    matches!(entry.format.as_str(), "OVA" | "ONA" | "SPECIAL")
}

/// Whether one of `claimed` is a season the entry answers to.
pub(super) fn season_fit(entry: &EntryCard, claimed: &[i32]) -> Fit {
    if entry.seasons.is_empty() {
        Fit::Unknown
    } else if entry.seasons.iter().any(|s| claimed.contains(s)) {
        Fit::Yes
    } else {
        Fit::No
    }
}

fn part_fit(entry: &EntryCard, part: i32) -> Fit {
    if entry.parts.is_empty() {
        Fit::Unknown
    } else if entry.parts.contains(&part) {
        Fit::Yes
    } else {
        Fit::No
    }
}

/// Every numbering the entry's episodes may be written in, as
/// `(first, last)` with `last` unknown when the count is.
pub(super) fn episode_frames(entry: &EntryCard) -> Vec<(i32, Option<i32>)> {
    let count = entry.episodes;
    let span = |before: i32| (before + 1, count.map(|c| before + c));
    let mut frames = vec![span(0)];
    if entry.frames.absolute > 0 {
        frames.push(span(entry.frames.absolute));
    }
    for place in &entry.frames.tvdb {
        match place.before {
            // An entry TVDB splits across seasons starts mid-entry there
            // (`62-77` is a season's `1-16`).
            Some(before) if before != 0 => {
                let (lo, hi) = span(before);
                frames.push((lo.max(1), hi));
            }
            Some(_) => {}
            // In a TVDB season at an unknown place.
            None => frames.push((1, None)),
        }
    }
    // `Kizumonogatari - 02` is the second movie.
    if entry.is_single_entry() {
        for n in entry
            .sequence
            .into_iter()
            .chain(entry.parts.iter().copied())
        {
            frames.push((n, Some(n)));
        }
    }
    frames
}

pub(super) fn episode_fit(entry: &EntryCard, first: i32, last: i32) -> Fit {
    let frames = episode_frames(entry);
    if frames
        .iter()
        .any(|&(lo, hi)| hi.is_some_and(|hi| lo <= first && last <= hi))
    {
        return Fit::Yes;
    }
    if frames.iter().any(|&(lo, hi)| hi.is_none() && lo <= first) {
        return Fit::Unknown;
    }
    Fit::No
}

/// Whether TVDB files the title's `S03E10` under this entry. `None` when
/// the title gives no such tag, or the mappings don't say where every
/// episode of the entry sits. `S01` is no such tag: groups write it on
/// any entry.
pub(super) fn tvdb_files(entry: &EntryCard, claims: &Claims) -> Option<bool> {
    let season = claims.season.filter(|s| *s > 1)?;
    let (first, last) = claims.episodes?;
    if claims.special || claims.part.is_some() || entry.frames.tvdb.is_empty() {
        return None;
    }
    // Counted with its episode 0, the number is not TVDB's.
    if claims.finale && entry.counted_with_zero == Some(last) {
        return None;
    }
    let count = entry.episodes?;
    let mut holds = false;
    for place in &entry.frames.tvdb {
        let before = place.before?;
        holds |= place.season == season && before < first && last <= before + count;
    }
    Some(holds)
}

/// A title of the entry, in one of `fields`, carries the year.
fn titled_in(entry: &EntryCard, fields: &[Field], year: i32) -> bool {
    fields
        .iter()
        .flat_map(|f| entry.names.get(*f))
        .any(|form| form.year == Some(year))
}

/// Whether the year is the entry's: of its run, in a title of it, or the
/// first of its TVDB show, which groups write on every season.
pub(super) fn year_fit(entry: &EntryCard, year: i32) -> Fit {
    if entry.frames.tvdb_start_year == Some(year) {
        return Fit::Yes;
    }
    own_year_fit(entry, year)
}

/// [`year_fit`] by the entry alone, its TVDB show aside.
pub(super) fn own_year_fit(entry: &EntryCard, year: i32) -> Fit {
    if titled_in(
        entry,
        &[Field::Romaji, Field::English, Field::Synonyms],
        year,
    ) {
        return Fit::Yes;
    }
    match entry.season_year {
        None => Fit::Unknown,
        Some(start) => {
            let end = entry.end_year.unwrap_or(start).max(start);
            if (start..=end).contains(&year) {
                Fit::Yes
            } else {
                Fit::No
            }
        }
    }
}

/// Whether the year is the entry's for its TVDB show only: the first
/// season's, and in no title the entry has or the user gave it.
pub(super) fn is_only_its_shows_year(entry: &EntryCard, year: i32) -> bool {
    entry.frames.tvdb_start_year == Some(year)
        && own_year_fit(entry, year) == Fit::No
        && !is_titled_with(entry, year)
}

/// The year beside a title's name that says it is another show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OtherYear {
    pub year: i32,
    pub told_by: ToldBy,
}

/// What of the target's an [`OtherYear`] does not go with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToldBy {
    /// It had ended by that year.
    End,
    /// It began after this year, the last of the title's span.
    Start(i32),
    /// Its own title has this year.
    Title(i32),
}

/// A year of the title that is none of the target's.
pub(super) fn another_shows_year(franchise: &Franchise, claims: &Claims) -> Option<OtherYear> {
    over_before(franchise.target(), claims).or_else(|| another_name_year(franchise, claims))
}

/// The years of a pack that were over before the entry began, with a year to
/// spare: it holds nothing of the entry, whatever show it is
/// (`Monster [2004-2005]` for an OVA of 2019 with that synonym) and even when
/// the span starts with the entry's TVDB show (`Fairy Tail (2009-2014)` for
/// the series of 2018). A lone year says less: groups write the first
/// season's on every later one.
fn over_before(entry: &EntryCard, claims: &Claims) -> Option<OtherYear> {
    let (first, last) = claims.year_span?;
    let over = last + 1 < entry.season_year?;
    let titled = (first..=last).any(|year| is_titled_with(entry, year));
    // Numbered on into the entry, the pack holds it whatever its years say
    // (`Gintama EP 001-316 (2006-2013)`, where 266 is of 2015).
    let before = entry.frames.absolute;
    let reached = before > 0 && claims.episodes.is_some_and(|(_, to)| to > before);
    (over && !titled && !reached).then_some(OtherYear {
        year: first,
        told_by: ToldBy::Start(last),
    })
}

/// The year beside the title's name when it is none of the target's: the
/// target had ended by then, with a year to spare for a disc or a season
/// running over New Year, or its own title has a year, which AniList writes
/// to tell shows of one name apart (`Pocket Monsters (2019) - 40` for
/// `Pocket Monsters (2023)`). A year off counts as the same: a premiere in
/// December. So does a span that holds it (`(1998-2013)`).
///
/// `None` for a later year than the target's own while it has no end year
/// (an airing show's releases carry the year of the episode) and for a year
/// one of the user's alternate titles has. An earlier year says nothing of a
/// target titled without one, nor does an earlier season's of any: groups
/// write the first season's on a later one (`Show S02 (2013)`).
fn another_name_year(franchise: &Franchise, claims: &Claims) -> Option<OtherYear> {
    let year = claims.name_year?;
    let entry = franchise.target();
    let by_alternate = titled_in(entry, &[Field::Alternates], year);
    if by_alternate || year_fit(entry, year) != Fit::No {
        return None;
    }
    if entry.end_year.is_some_and(|end| year > end + 1) {
        return Some(OtherYear {
            year,
            told_by: ToldBy::End,
        });
    }
    let earlier_season = franchise.entries().iter().any(|e| {
        e.on_chain && e.season_year == Some(year) && entry.season_year.is_some_and(|own| year < own)
    });
    let last = claims.name_year_end.unwrap_or(year);
    let on_air = entry.end_year.is_none();
    let titled = [Field::Romaji, Field::English]
        .iter()
        .flat_map(|f| entry.names.get(*f))
        .find_map(|form| form.year)
        .filter(|own| !(year - 1..=last + 1).contains(own) && !earlier_season)
        .filter(|&own| !(on_air && year > own))?;
    Some(OtherYear {
        year,
        told_by: ToldBy::Title(titled),
    })
}

/// Whether the year beside a pack's name is that of the film it lists
/// last (`S01 > S04 + FILM Mugenjou Hen 2025`), which dates none of its
/// seasons: the franchise has a film of that year, and no series that
/// began then and could be the first season of another show's pack.
pub(super) fn is_the_films_year(franchise: &Franchise, claims: &Claims) -> bool {
    let Some(year) = claims.name_year.filter(|_| claims.name_year_after_film) else {
        return false;
    };
    let of_year = || {
        franchise
            .entries()
            .iter()
            .filter(|e| e.season_year == Some(year))
    };
    of_year().any(|e| e.format == "MOVIE")
        && !of_year().any(|e| e.is_series() && !e.seasons.iter().any(|s| *s > 1))
}

/// A title of the entry, one of the user's included, carries the year.
pub(super) fn is_titled_with(entry: &EntryCard, year: i32) -> bool {
    titled_in(entry, &NameFields::ALL, year)
}

/// Whether the year is the entry's own: it began then, or a title of it
/// or its TVDB show carries the year.
pub(super) fn is_own_year(entry: &EntryCard, year: i32) -> bool {
    entry.season_year == Some(year)
        || entry.frames.tvdb_start_year == Some(year)
        || is_titled_with(entry, year)
}

/// Whether the year came after the entry began and is not its own: it
/// was still running then, or had ended.
pub(super) fn is_a_later_year(entry: &EntryCard, year: i32) -> bool {
    entry.season_year.is_some_and(|began| began < year) && !is_own_year(entry, year)
}

fn format_fit(entry: &EntryCard, claims: &Claims) -> Option<Fit> {
    if claims.movie {
        return Some(match entry.format.as_str() {
            "MOVIE" => Fit::Yes,
            "TV" | "TV_SHORT" => Fit::No,
            _ => Fit::Unknown,
        });
    }
    if claims.special {
        return Some(if is_special_format(entry) {
            Fit::Yes
        } else {
            Fit::Unknown
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::identify::graph::{FranchiseGraph, GraphNode, OffsetRow};
    use crate::services::release_title;

    fn franchise() -> crate::services::identify::Franchise {
        let node = |id, romaji: &str, format: &str, episodes, year| GraphNode {
            id,
            title_romaji: romaji.to_string(),
            format: format.to_string(),
            episodes: Some(episodes),
            season_year: Some(year),
            ..GraphNode::default()
        };
        FranchiseGraph {
            nodes: vec![
                node(1, "Show", "TV", 12, 2019),
                node(2, "Show 2nd Season", "TV", 12, 2021),
                node(3, "Show II: The Movie", "MOVIE", 1, 2022),
            ],
            offsets: vec![OffsetRow {
                id: 2,
                episodes: 12,
            }],
            ..FranchiseGraph::default()
        }
        .build(1, &[])
        .unwrap()
    }

    fn fits(id: i64, title: &str) -> Fits {
        let f = franchise();
        fit(
            f.entry(id).unwrap(),
            &Claims::of(&release_title::parse(title), None),
        )
    }

    #[test]
    fn episodes_fit_any_numbering() {
        assert_eq!(fits(2, "[G] Show - 05").episode, Some(Fit::Yes));
        assert_eq!(fits(2, "[G] Show - 17").episode, Some(Fit::Yes));
        assert_eq!(fits(2, "[G] Show - 25").episode, Some(Fit::No));
        assert_eq!(fits(1, "[G] Show - 17").episode, Some(Fit::No));
        // A movie's part number.
        assert_eq!(fits(3, "[G] Show - 02").episode, Some(Fit::Yes));
        assert_eq!(fits(3, "[G] Show - 03").episode, Some(Fit::No));
    }

    #[test]
    fn seasons_years_and_formats_are_judged_only_when_claimed() {
        let f = fits(1, "[G] Show S02E05");
        assert_eq!((f.season, f.episode), (Some(Fit::No), Some(Fit::Yes)));
        assert!(f.incompatible() && !f.confirmed());
        assert_eq!(fits(2, "[G] Show S02E05").season, Some(Fit::Yes));
        assert_eq!(fits(1, "[G] Show (2021) - 05").year, Some(Fit::No));
        assert_eq!(fits(2, "[G] Show (2021) - 05").year, Some(Fit::Yes));
        assert_eq!(fits(1, "[G] Show Movie (BD)").format, Some(Fit::No));
        assert_eq!(fits(3, "[G] Show Movie (BD)").format, Some(Fit::Yes));
        let none = fits(1, "[G] Show (BD)");
        assert!(none.confirmed() && !none.incompatible());
    }
}
