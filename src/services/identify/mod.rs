//! Which franchise entry a release belongs to, decided by comparing the
//! release against the target and every entry it could be confused with.
//!
//! The alias gates answer "does this title name the target?". This
//! answers the next question: given that it does, does another entry of
//! the same franchise fit it better? The target is presumed; a rival has
//! to prove it, on the first of four tiers that holds:
//!
//! - S (structure): the target fails a claim the title makes (season,
//!   part, episode, year, format), the rival fits every claim, and the
//!   rival's names hold every franchise word the target's do.
//!   `Fruits Basket (2019) - 25` for the 2001 series.
//! - A (names more): the rival's names hold the title's franchise
//!   words the target's hold, and more, and either name the rival fully
//!   or explain two more words. `Jujutsu Kaisen: Shimetsu Kaiyuu - Zenpen
//!   - 06` for the first season.
//! - B (names fully): the same franchise words, the title says the
//!   whole of a rival name but not of any target name, and the rival fits
//!   every claim. `JoJo no Kimyou na Bouken - 01-03` for Steel Ball Run.
//! - C (marker convention): the same words, equally complete, but
//!   every name of the target carries a season or part marker the title
//!   doesn't state and the rival's don't, and the rival fits every claim.
//!   `Spy x Family - 05` for Part 2.
//!
//! "Names fully" and "names as well" read a sequel marker the title
//! doesn't state as one more unsaid word on the rival's side
//! (`JUJUTSU KAISEN Season 3` is not said by `Jujutsu Kaisen - 05`); the
//! target's side of B and C reads names without markers, so a target
//! named only by its marker is C's case.
//!
//! A year beside the title's name that the target had ended by is a veto
//! with no rival in reach: `Pocket Monsters (2023) 161` is not the 1997
//! series', though AniList links the two by no edge the walk takes. A year
//! the target was still running in is one when a later series of that name
//! began in it: `Doraemon (2005) - 946` is not the 1979 series', which
//! ended that year. The other way round, a target titled with a year
//! (`Pocket Monsters (2023)`) is neither the show titled with another
//! (`Pocket Monsters (2019)`) nor the one of the bare name: a title that
//! leaves the year out and carries that name on with words the target has
//! no name for (`Pocket Monsters (Pokemon) - Full Diamond & Pearl`) is
//! vetoed too.
//!
//! Nor does it need one for the number a title's name ends in, when that
//! is not the target's season: `Spy X Family 3 - 03` is not the first
//! season's, with or without an entry for the third.
//!
//! With no veto, a rival that names the title at least as well (or fits
//! claims the target fails) makes the verdict `Ambiguous`, unless notes
//! beside the name or a marker the title states point at the target.
//! Several seasons, or an episode range no entry holds alone, is
//! `Spans` for the entries it runs through and a veto for the others
//! (`pack_title`), unless the year beside the name comes after the
//! target's run and is not that of a film the pack lists. A title with no
//! franchise words, or with words no entry has and no entry named in
//! full, is `Neither`.
//!
//! Missing data (no synonyms, unknown counts, no TVDB row) only removes
//! vetoes: a claim an entry can't judge is `Unknown`, which never
//! confirms a rival, and two entries' names are compared only on the
//! name fields both have. There are no weights.
//!
//! The decision is pure: the franchise comes in as data
//! (`graph::FranchiseGraph`), read out of the metadata caches by
//! `load::load_franchise` or built from a detail's own relations by
//! `Franchise::from_detail`.

mod folder;
mod graph;
mod load;
mod names;
mod pack;
mod pack_title;
mod reading;
mod shared;
mod specials;
mod structure;
mod unrelated;

use std::borrow::Cow;
use std::collections::HashSet;

pub use folder::folder_is_another_entrys;
pub use graph::{
    EntryCard, Franchise, FranchiseGraph, GraphEdge, GraphNode, NumberedSeason, OffsetRow,
    Relation, TvdbRow,
};
pub use load::{
    GraphIndex, MAX_CHAIN, cached_series_details, load_franchise, load_franchises_for_details,
    load_franchises_for_series, load_graph, load_listed_franchise, tracked_entries,
};
pub(crate) use reading::cut_at_number;
pub use reading::respelled;

pub use names::SeasonName;
pub use pack::{FileOwner, OwnerEntry, PackOwners, files_of_other_entries};
pub use specials::{SpecialOf, Specials, is_titled_as_another, special_of, whose_specials};
pub use unrelated::{LibraryShows, SeriesWords, is_titled_by_its_episode, say_a_show};

use crate::services::auto_search::numbered_show;
use crate::services::misgrab::verdict::content_tokens;
use crate::services::release_title::{self, ClaimRule, ParsedTitle, fold};
use graph::{Field, NameFields};
use names::NameForm;
pub(crate) use names::{clean_title, is_the_name_of, is_the_show_of};
use pack_title::Pack;
use structure::{Claims, Fit, Fits, ToldBy};

/// Which tier a rival's veto rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Structure,
    NamesMore,
    NamesFully,
    Marker,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Structure => "structure",
            Self::NamesMore => "names_more",
            Self::NamesFully => "names_fully",
            Self::Marker => "marker",
        }
    }

    /// Whether the title's name decided, and not its season tag, year or
    /// numbers, or a marker it doesn't state.
    pub fn is_by_name(self) -> bool {
        matches!(self, Self::NamesMore | Self::NamesFully)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rival {
    /// `None` when the title says it is another show by its year, or
    /// another entry by the words its name goes on with or the number it
    /// ends in, and no entry of the franchise is that one.
    pub entry: Option<i64>,
    pub title: String,
    pub tier: Tier,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing fits better than the target.
    Target,
    /// Another entry fits better: a veto.
    Rival(Rival),
    /// The claims cover several entries, the target among them (a pack
    /// across seasons): never a veto.
    Spans,
    /// Another entry fits as well as the target.
    Ambiguous { entry: i64, title: String },
    /// The title says nothing about this franchise: no veto.
    Neither,
}

impl Verdict {
    pub fn is_veto(&self) -> bool {
        matches!(self, Self::Rival(_))
    }
}

/// Identify a release title against a franchise.
pub fn identify(franchise: &Franchise, title: &str) -> Verdict {
    identify_parsed(franchise, &release_title::parse(title))
}

/// [`identify`] for a title already parsed.
pub fn identify_parsed(franchise: &Franchise, parsed: &ParsedTitle) -> Verdict {
    identify_prepared(franchise, &PreparedTitle::of(parsed))
}

/// The number the show's name ends in when it can only be a season or a part
/// of that show, whichever show it is: the 3 of `Spy X Family 3 - 01`. Which
/// entry it is, if any, is [`identify`]'s to say (`Alien 9 - 03`).
pub fn number_after_name(parsed: &ParsedTitle) -> Option<i32> {
    reading::after_the_name(parsed, &parsed.name_zones().names)
}

/// The other series of the franchise that `name`, the show's name off a
/// numbered file kept in the target's own folder, says it is of: `JoJo no
/// Kimyou na Bouken - Diamond wa Kudakenai` in Stardust Crusaders' folder.
/// Whether the file is theirs is for its number to say
/// ([`OtherSeries::has`]).
///
/// Where the file is kept says it is the target's, so [`identify`]'s answer
/// is not enough: a season's files often go by the franchise's bare name,
/// a synonym AniList has under one season, or a romanization no entry has
/// (`Maken-ki Two` for `Maken-Ki! Tsuu`). The name has to say some of the
/// target's words and, past them, one of the other's own titles that no
/// name of the target holds. No number does, however it is written (`Ranma
/// ½` for `Ranma 1/2 (2024)`, `Lupin the 3rd` for `Lupin III: PART 6`), and
/// what a name leaves out ([`Tier::Marker`]) proves nothing. A film's or a
/// special's files go by too many short names, so only a series asks and
/// only a series answers.
pub fn another_series_by_name(franchise: &Franchise, name: &str) -> Option<OtherSeries> {
    let target = franchise.target();
    if !target.is_series() {
        return None;
    }
    let title = PreparedTitle::of(&release_title::parse(name));
    let Verdict::Rival(Rival {
        entry: Some(rival),
        tier: Tier::NamesMore | Tier::NamesFully,
        ..
    }) = identify_prepared(franchise, &title)
    else {
        return None;
    };
    let view = &*title.view.spelled_in(franchise);
    let words = |entry: &EntryCard, fields: &[Field]| -> HashSet<String> {
        fields
            .iter()
            .filter(|field| target.names.has(**field))
            .flat_map(|field| entry.names.get(*field))
            .flat_map(|form| form.latin.iter().cloned())
            .filter(|word| view.latin.contains(word))
            .collect()
    };
    let ours = words(target, &NameFields::ALL);
    let rival = franchise.entry(rival).filter(|r| !r.is_single_entry())?;
    let theirs: HashSet<String> = words(rival, &NameFields::CANONICAL)
        .into_iter()
        .filter(|word| {
            !ours.contains(word)
                && !names::says_no_entry(word)
                && word.chars().all(char::is_alphabetic)
        })
        .collect();
    if ours.is_empty() || theirs.is_empty() {
        return None;
    }
    // The rival, and whoever else goes by its words: a later part's
    // episodes often count on under the first part's name.
    let named: Vec<&EntryCard> = franchise
        .entries()
        .iter()
        .filter(|entry| entry.id != target.id)
        .filter(|entry| !words(entry, &NameFields::ALL).is_disjoint(&theirs))
        .collect();
    let together: Option<i32> = named.iter().map(|entry| entry.episodes).sum();
    Some(OtherSeries {
        theirs: named
            .iter()
            .flat_map(|entry| structure::episode_frames(entry))
            .chain([(1, together)])
            .collect(),
        ours: structure::episode_frames(target),
    })
}

/// What [`another_series_by_name`] found: the numbers its episodes and the
/// target's can have, as [`structure::episode_frames`].
#[derive(Debug, Clone)]
pub struct OtherSeries {
    theirs: Vec<(i32, Option<i32>)>,
    ours: Vec<(i32, Option<i32>)>,
}

impl OtherSeries {
    /// Whether the file numbered `episode` is the other series'. Not when
    /// only the target counts that far: then the words are an arc's
    /// (`One Piece - Fish-Man Island - 523`, beside a recut of that arc in
    /// 21 episodes).
    pub fn has(&self, episode: i32) -> bool {
        let within = |frames: &[(i32, Option<i32>)]| {
            frames
                .iter()
                .any(|&(first, last)| first <= episode && last.is_none_or(|last| episode <= last))
        };
        within(&self.theirs) || !within(&self.ours)
    }
}

/// A title read once for judging against many franchises (reading its
/// names runs the release-title parser on each).
pub struct PreparedTitle {
    view: TitleView,
    /// The same title without its first-season tag, when that tag names no
    /// episode (`Show S01`, never `S01E05`) and could be an indexer's.
    untagged: Option<TitleView>,
}

impl PreparedTitle {
    pub fn of(parsed: &ParsedTitle) -> Self {
        let view = TitleView::of(parsed);
        let tags_an_episode = parsed
            .episodes
            .as_ref()
            .is_some_and(|c| c.rule == ClaimRule::Tag);
        // In brackets of its own (`(S01+02+Movie)`, `[Season 01]`) it is
        // the group's word on what the release holds.
        let outside_brackets = || {
            let names = parsed.name_zones().names;
            parsed.seasons.loose_first
                || names
                    .iter()
                    .any(|name| names::split_at_idle_tag(&names::clean_words(name)).is_some())
        };
        let untagged = (view.claims.season == Some(1) && !tags_an_episode && outside_brackets())
            .then(|| view.without_season(parsed));
        Self { view, untagged }
    }
}

/// [`identify`] for a [`PreparedTitle`].
pub fn identify_prepared(franchise: &Franchise, title: &PreparedTitle) -> Verdict {
    // By every name of the target, its alternate titles too: a number one
    // of them holds is no season.
    let read = title.view.read_in(franchise);
    let untagged = title.untagged.as_ref().map(|v| v.spelled_in(franchise));
    let untagged = untagged.as_deref();
    let named = named_for(franchise, &read);
    let verdict = verdict_in(named, &read, untagged);
    // The alternate titles can still refuse a title the target doesn't fit:
    // `Shingeki no Kyojin The Final Season Ep. 88-89` is not part 2's twelve
    // episodes.
    if !std::ptr::eq(named, franchise)
        && !verdict.is_veto()
        && Evidence::own(named.target(), &read).fits.incompatible()
    {
        let by_alternates = verdict_in(franchise, &read, untagged);
        if by_alternates.is_veto() {
            return by_alternates;
        }
    }
    verdict
}

/// A lone first-season tag is written on every entry by some groups, by
/// Prowlarr's and Jackett's Nyaa and by their AnimeBytes, so it rules no
/// entry out: a rival that wins the title without the tag wins it with
/// the tag, on its words or on another claim the target fails
/// ([`fails_past_its_tag`]). Not on being named in full alone: `The Rose
/// of Versailles Season 1` says the series and not the film of that name.
fn verdict_in(franchise: &Franchise, title: &TitleView, untagged: Option<&TitleView>) -> Verdict {
    let counted = shared::counted(franchise, title);
    let view = counted.as_ref().unwrap_or(title);
    // Seasons named by their marks alone (`K-On!` / `K-On!!`) clean to one
    // name, and `K-On` keeps no word `judge` counts. Marks the title adds
    // name the other season. Marks it lacks may be dropped ones, so they
    // only keep a `Neither` from passing: a `Target` there rests on a
    // season tag or other evidence beyond the name.
    let verdict = match view.marked_rival(franchise) {
        Some((r, true)) => {
            let all: Vec<Evidence> = franchise
                .entries()
                .iter()
                .map(|e| Evidence::own(e, view))
                .collect();
            let holders = shared::holders(franchise, view, &all);
            let reason = format!("the title is {}'s name exactly, marks and all", r.title);
            shared::rival(franchise, &holders, r, Tier::NamesFully, reason)
        }
        Some((r, false)) => match judge(franchise, view) {
            Verdict::Neither => Verdict::Ambiguous {
                entry: r.id,
                title: r.title.clone(),
            },
            verdict => verdict,
        },
        None => judge(franchise, view),
    };
    if verdict.is_veto() {
        return verdict;
    }
    let Some(untagged) = untagged else {
        return verdict;
    };
    let counted = shared::counted(franchise, untagged);
    let untagged = counted.as_ref().unwrap_or(untagged);
    match judge(franchise, untagged) {
        Verdict::Rival(r)
            if r.tier == Tier::NamesMore
                || r.tier == Tier::Structure
                    && fails_past_its_tag(franchise.target(), &untagged.claims) =>
        {
            Verdict::Rival(r)
        }
        _ => verdict,
    }
}

/// Whether the target fails a claim that says more than a first-season
/// tag: the final season, a year, a format, a part, or episodes that start
/// past its own. A run that starts among them and ends later (`S01
/// [01-26]` of a 25-episode season) is that season with something counted
/// in.
fn fails_past_its_tag(target: &EntryCard, claims: &Claims) -> bool {
    let fits = structure::fit(target, claims);
    [fits.final_season, fits.year, fits.format, fits.part].contains(&Some(Fit::No))
        || claims
            .episodes
            .is_some_and(|(first, _)| structure::episode_fit(target, first, first) == Fit::No)
}

/// The franchise with the target's names as they count for this title.
///
/// An alternate title is mostly the show's plain name (`Attack on Titan`,
/// `进击的巨人`), which every release of the final season says in full,
/// whichever part it is of: a one-episode special took the first part's 16
/// episodes by it. The parts' own titles tell them apart, so beside those
/// it doesn't count. It does for a title that says none of them.
fn named_for<'f>(franchise: &'f Franchise, view: &TitleView) -> &'f Franchise {
    franchise
        .own_titled
        .as_deref()
        .filter(|own| {
            view.claims.final_season && !Evidence::own(own.target(), view).said.is_empty()
        })
        .unwrap_or(franchise)
}

fn judge(franchise: &Franchise, view: &TitleView) -> Verdict {
    let target = franchise.target();
    let mut t = Evidence::own(target, view);
    let names = view.exact_in(franchise);

    let all: Vec<Evidence> = franchise
        .entries()
        .iter()
        .map(|e| Evidence::own(e, view))
        .collect();
    if all.iter().all(|e| e.said.is_empty()) {
        return Verdict::Neither;
    }
    // A part in brackets that no entry has (`Part 3` of the final season,
    // for the two specials that are it) rules the other parts out and
    // leaves nobody else in doubt.
    let part_is_nobodys =
        view.claims.part_beside && all.iter().all(|e| e.fits.part != Some(Fit::Yes));
    let settle_part = |e: &mut Evidence| {
        if part_is_nobodys && e.fits.part == Some(Fit::Unknown) {
            e.fits.part = None;
        }
    };
    settle_part(&mut t);
    if let Some(show) = show_of_the_season(franchise, view, &names, &t) {
        return Verdict::Rival(Rival {
            entry: Some(show.id),
            title: show.title.clone(),
            tier: Tier::Structure,
            reason: format!("the title is a season of {}", show.title),
        });
    }
    // A number that is another entry's in the numbering the two share fits
    // no other way of counting.
    let holders = shared::holders(franchise, view, &all);
    if holders[franchise.target].is_some() {
        t.fits.episode = Some(Fit::No);
    }
    // `(Season 1 Part 2)` is the second cour's pack. The first cour's name
    // says no part, so alone it can't be judged by one: it fails when an
    // entry of its chain is that part and fits all else the title says.
    if view.claims.part_noted
        && target.parts.is_empty()
        && all.iter().enumerate().any(|(i, e)| {
            i != franchise.target
                && e.entry.on_chain
                && e.fits.part == Some(Fit::Yes)
                && e.fits.confirmed()
        })
    {
        t.fits.part = Some(Fit::No);
    }
    let rival = |r: &EntryCard, tier: Tier, reason: String| {
        shared::rival(franchise, &holders, r, tier, reason)
    };

    // `against` reads a subset of the fields `own` does: an entry whose
    // own names say nothing of the title says nothing as a rival either.
    let mut rivals: Vec<Evidence> = franchise
        .entries()
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != franchise.target && !all[*i].said.is_empty())
        .map(|(i, r)| {
            let mut r = Evidence::against(r, target, view);
            settle_part(&mut r);
            if holders[i] == Some(franchise.target) {
                r.fits.episode = Some(Fit::No);
            }
            r
        })
        .filter(|r| !r.said.is_empty())
        .collect();
    // The year beside the title's name when it is another show's: a later
    // one's of that name, one the target had ended by, or not the year the
    // target's own title has.
    let later_shows = settle_year(&mut t, &mut rivals, view);
    settle_shared_shows_year(&mut t, &mut rivals, &view.claims, &names);
    let another = structure::another_shows_year(franchise, &view.claims);
    let other_year = later_shows.or(another.map(|other| other.year));
    // Groups date a pack by its first season (`(2013-2021) (Season 1+2+3)`),
    // so with such a year no season in it is the target's: `Fruits Basket
    // (2019) S1 & S2 & S3` is the remake's, no pack across the 2001 series'
    // own, and `Fairy Tail Season 5-7 | FAIRY TAIL (2014)` holds nothing of
    // the 2009 series. A film listed last may have brought its own year.
    let dated_elsewhere =
        other_year.is_some() && !structure::is_the_films_year(franchise, &view.claims);
    // Another show the title carries the target's name on to.
    let namesake = view.carried_past_the_year(franchise, &names, &t);
    // `The Final Season` is one season: a pack of it is no pack across the
    // others, however many episodes it counts.
    let another_season = t.fits.final_season == Some(Fit::No) && !view.claims.multi_season;
    if !dated_elsewhere && !another_season && namesake.is_none() {
        match pack_title::of(franchise, view, &t, &all) {
            Some(Pack::Spans) => return Verdict::Spans,
            Some(Pack::Others(r)) => {
                return Verdict::Rival(Rival {
                    entry: Some(r.id),
                    title: r.title.clone(),
                    tier: Tier::Structure,
                    reason: format!(
                        "the title's episodes start with {}'s and hold none of the target's",
                        r.title
                    ),
                });
            }
            None => {}
        }
    }

    let (rivals, unfit): (Vec<Evidence>, Vec<Evidence>) =
        rivals.into_iter().partition(|r| !r.fits.incompatible());
    // Among equal rivals, the closer one: fewer unsaid words, then an
    // entry on the target's main chain.
    let closeness = |r: &Evidence| (r.unsaid_marked.unwrap_or(usize::MAX), !r.entry.on_chain);
    // A tag of season 2 or later is the title saying which season it
    // is. `S01` is also what a group writes on every entry.
    let later_season = view.claims.season.is_some_and(|s| s > 1);
    // Only numbers fail the target, and not a later season's tag.
    let misnumbered =
        t.fits.misnumbered_only() && !(later_season && t.fits.season == Some(Fit::No));
    // Rivals the notes tell the target apart from: a note finishes the
    // target's name with words the rival has no name for, so the rival's
    // shorter name being said in full proves nothing.
    let noted: HashSet<i64> = rivals
        .iter()
        .filter(|r| view.note_completes(target, r.entry).is_some())
        .map(|r| r.entry.id)
        .collect();
    let veto = rivals
        .iter()
        .filter_map(|r| {
            // The title's name is exactly the target's and runs on from
            // the rival's: the name has said which of the two it is.
            let past = TitleView::names_past(&names, target, r.entry);
            veto(&t, r, past && misnumbered, past).map(|(tier, reason)| (tier, r, reason))
        })
        .filter(|(tier, r, _)| {
            !(noted.contains(&r.entry.id) && matches!(tier, Tier::NamesFully | Tier::Marker))
        })
        .min_by_key(|(tier, r, _)| (*tier, closeness(r)));
    if let Some((tier, r, reason)) = veto {
        return rival(r.entry, tier, reason);
    }
    // The number's owner may lack the name the title says (no synonyms
    // cached yet), so the structure tier could not compare the two.
    if let Some(owner) = holders[franchise.target].map(|i| all[i].entry) {
        let reason = format!("the title's episode is {}'s", owner.title);
        return rival(owner, Tier::Structure, reason);
    }

    // A note that finishes a rival's name the title's name starts, with
    // words the target has no name for, names the rival: `Stardust
    // Crusaders (Battle in Egypt) Episode 01` is the second cour's. Not
    // the tie-break below, which the notes decide for the target only:
    // here the words that tell the two entries apart are in the note and
    // nowhere else, so without it the rival is never in the running.
    if let Some((r, words)) = rivals
        .iter()
        .chain(unfit.iter().filter(|r| r.fits.misnumbered_only()))
        .filter(|r| r.said.is_superset(&t.said) && !noted.contains(&r.entry.id))
        .filter_map(|r| Some((r, view.note_completes(r.entry, target)?)))
        .min_by_key(|(r, _)| closeness(r))
    {
        let reason = format!(
            "a note finishes {}'s name with {}",
            r.entry.title,
            words.join(" ")
        );
        return rival(r.entry, Tier::NamesFully, reason);
    }

    // A rival the title names in full, with more of its words than the
    // target's, is the title's subject even when its season or episode
    // numbers fit no frame the franchise knows (`BLEACH Thousand-Year
    // Blood War S01E43`: Disney+ numbers the four cours as one season).
    // A year or format it fails still rules it out (`Ranma 1/2 (2024)`).
    // So does a later season's tag that is the target's, when the target's
    // names say as much of the title as one of the rival's: the first
    // season only has a synonym the second lacks (`侦探已经死了。 第二季 /
    // The Detective Is Already Dead Season 2 - 02`).
    if let Some(r) = unfit
        .iter()
        .filter(|r| {
            r.fits.misnumbered_only()
                && r.unsaid_marked == Some(0)
                && r.said.len() > t.said.len()
                && r.said.is_superset(&t.said)
                && !(later_season
                    && r.fits.season == Some(Fit::No)
                    && t.fits.season == Some(Fit::Yes)
                    && r.said_in_the_words_of(&t, target, view))
        })
        .min_by_key(|r| closeness(r))
    {
        let mut extra: Vec<&str> = r.said.difference(&t.said).map(String::as_str).collect();
        extra.sort_unstable();
        let reason = format!("{} also names {}", r.entry.title, extra.join(" "));
        return rival(r.entry, Tier::NamesMore, reason);
    }

    // The same when the difference is a word `NameForm` drops (a lone
    // letter): the title's name is exactly the rival's and runs on from
    // the target's (`Toaru Kagaku no Railgun T - S01E05`, from a group
    // that tags every entry `S01`). The name decides even when the tag
    // fits the target. A later season's tag still stands: `Nisekoi -
    // False Love - S02` is the second season's.
    if let Some(r) = rivals
        .iter()
        .chain(unfit.iter().filter(|r| r.fits.misnumbered_only()))
        .filter(|r| {
            r.said.is_superset(&t.said)
                && !(later_season && r.fits.season == Some(Fit::No))
                && TitleView::names_past(&names, r.entry, target)
        })
        .min_by_key(|r| closeness(r))
    {
        let reason = format!("the title is {}'s name exactly", r.entry.title);
        return rival(r.entry, Tier::NamesFully, reason);
    }

    // Or the rival's name short of its last subtitle: `One Piece - Episode
    // of Sabo - 01` is the special AniList calls `ONE PIECE: Episode of Sabo
    // - 3-Kyoudai no Kizuna ...`, and was grabbed as the series' episode 1.
    // An entry of that exact name comes first, above.
    if let Some(r) = rivals
        .iter()
        .chain(unfit.iter().filter(|r| r.fits.misnumbered_only()))
        .filter(|r| {
            r.said.len() > t.said.len()
                && r.said.is_superset(&t.said)
                && !(later_season && r.fits.season == Some(Fit::No))
                && TitleView::shortens_past(&names, r.entry, target)
        })
        .min_by_key(|r| closeness(r))
    {
        let reason = format!("the title is {}'s name, shortened", r.entry.title);
        return rival(r.entry, Tier::NamesFully, reason);
    }
    // Or its last subtitle alone, with more than the target's name in it:
    // `The End of Evangelion` for the series someone also calls `Evangelion`.
    if let Some(r) = rivals
        .iter()
        .filter(|r| {
            r.said.is_superset(&t.said) && !later_season && view.is_the_subtitle_of(r.entry, target)
        })
        .min_by_key(|r| closeness(r))
    {
        let reason = format!("the title is {}'s subtitle", r.entry.title);
        return rival(r.entry, Tier::NamesMore, reason);
    }

    // A name that says two or more words only another entry's names
    // hold names that entry too, whatever it says of the target's:
    // `Re:Zero kara Hajimeru Isekai Seikatsu S4 - Break Time` is a pack
    // of the season's Break Time shorts, and taken as the season's
    // episodes it replaced them on disk.
    if !t.said.is_empty()
        && let Some((r, words)) = rivals
            .iter()
            .chain(unfit.iter().filter(|r| r.fits.misnumbered_only()))
            .map(|r| (r, words_only_in(r, target, view)))
            .filter(|(_, words)| words.len() >= 2)
            .min_by_key(|(r, words)| {
                (
                    r.fits.incompatible(),
                    !r.fits.confirmed(),
                    std::cmp::Reverse(words.len()),
                    closeness(r),
                )
            })
    {
        let reason = format!(
            "the title also names {} by {}",
            r.entry.title,
            words.join(" ")
        );
        return rival(r.entry, Tier::NamesFully, reason);
    }

    // Franchise words, but no entry's name said in full and words no
    // entry has: another show sharing a word (`Mushoku no Eiyuu` beside
    // `Mushoku Tensei`).
    let vocabulary: HashSet<&str> = franchise
        .entries()
        .iter()
        .flat_map(|e| NameFields::ALL.iter().flat_map(|f| e.names.get(*f)))
        .flat_map(|f| f.latin.iter().map(String::as_str))
        .collect();
    let foreign = view.latin.iter().any(|t| !vocabulary.contains(t.as_str()));
    if t.said.is_empty() || foreign && all.iter().all(|e| e.unsaid.is_none_or(|u| u > 0)) {
        return Verdict::Neither;
    }

    if let Some((title, words)) = namesake {
        return Verdict::Rival(Rival {
            entry: None,
            title,
            tier: Tier::NamesFully,
            reason: format!(
                "the title goes on with {}, which no name of {} has",
                words.join(" "),
                target.title
            ),
        });
    }

    let ties: Vec<&Evidence> = rivals
        .iter()
        .filter(|r| ties_with(&t, r) && !noted.contains(&r.entry.id))
        .collect();
    // The title's name ends in a number, the target is no season of that
    // number, and no entry that is one took the title above: a season the
    // franchise doesn't hold yet, or holds without its number. Where the
    // target's season isn't known, its whole name said before the number
    // still makes it another one.
    if view.claims.season_after_name
        && let Some(number) = view.claims.season
        && (t.fits.season == Some(Fit::No)
            || t.fits.season == Some(Fit::Unknown) && t.unsaid_marked == Some(0))
    {
        return Verdict::Rival(Rival {
            entry: None,
            title: view.name.clone(),
            tier: Tier::Structure,
            reason: format!(
                "the title's name ends in {number}, and {} is no season {number}",
                target.title
            ),
        });
    }
    // The title's name carries another show's year, one in reach or not
    // (`Pocket Monsters (2023)` hangs off the 1997 series by no edge the
    // franchise walk takes).
    if let Some(year) = other_year {
        // An entry of that year only when the title says its whole name:
        // `Pocket Monsters: Mezase Pokémon Master` is of 2023 too. One
        // whose numbers don't fit is no tie: `Fruits Basket (2019) S3` is
        // a later entry's than the one that began in 2019.
        let of_that_year = ties
            .iter()
            .filter(|r| r.fits.year == Some(Fit::Yes) && r.unsaid_marked == Some(0))
            .min_by_key(|r| closeness(r));
        let reason = match another.map(|other| other.told_by) {
            Some(ToldBy::Title(own)) => {
                format!("the title says {year}, and {} is of {own}", target.title)
            }
            Some(ToldBy::End) => format!("the title says {year}, after {} ended", target.title),
            Some(ToldBy::Start(last)) => format!(
                "the title says {year} to {last}, before {} began",
                target.title
            ),
            None => format!("the title says {year}, the year of a later show of that name"),
        };
        return match of_that_year {
            Some(r) => rival(r.entry, Tier::Structure, reason),
            None => Verdict::Rival(Rival {
                entry: None,
                title: view.dated_name(year),
                tier: Tier::Structure,
                reason,
            }),
        };
    }
    if view.claims.final_season
        && !view.claims.multi_season
        && let Some(r) = the_final_season(franchise, &t, view)
    {
        let part = view
            .claims
            .part
            .filter(|_| r.fits.part == Some(Fit::Yes))
            .map_or(String::new(), |part| format!("'s part {part}"));
        let reason = format!(
            "the title says the final season{part}, which is {}",
            r.entry.title
        );
        return rival(r.entry, Tier::Structure, reason);
    }
    if ties.is_empty() {
        return Verdict::Target;
    }

    // Sonarr's identity: a title whose name is exactly an entry's (clean
    // titles equal, years and season words kept) is that entry's. It
    // decides a tie either way: `Fruits Basket 1st Season - 01 ~ 25` is
    // the 2019 remake's AniList title, not the 2001 series'.
    // Not where the name was cut to be one and could be cut from the
    // other's as well.
    let is_exact = |r: &&&Evidence| TitleView::is_exactly(&names, r.entry);
    let is_open = |r: &&&Evidence| view.leaves_open(&names, target, r.entry);
    let nearest = if TitleView::is_exactly(&names, target) {
        ties.iter()
            .filter(|r| is_exact(r) || is_open(r))
            .min_by_key(|r| closeness(r))
    } else {
        if let Some(r) = ties
            .iter()
            .filter(|r| is_exact(r) && !is_open(r))
            .min_by_key(|r| closeness(r))
        {
            let reason = format!("the title is {}'s name exactly", r.entry.title);
            return rival(r.entry, Tier::NamesFully, reason);
        }
        ties.iter().min_by_key(|r| closeness(r))
    };
    let Some(r) = nearest else {
        return Verdict::Target;
    };

    // What the title writes beside or in its name breaks a remaining tie
    // for the target only, too weak to veto with: notes naming the target,
    // or a marker the target's names carry and the rival's don't
    // (`Spy x Family Part 2 - 05`).
    if view.notes_name(target) && !view.notes_name(r.entry)
        || t.names_stated_marker && !r.names_stated_marker
    {
        return Verdict::Target;
    }

    // Two cours of one name that TVDB files as two seasons: the tag is
    // the cour's whose season it is. `Kusuriya no Hitorigoto - S03E10` is
    // the first cour's. The second, `3rd Season Part 2`, is TVDB's season
    // 4 and has the 3 from its name only.
    let files = |entry: &EntryCard| structure::tvdb_files(entry, &view.claims);
    let one_show = |r: &Evidence| {
        target.frames.tvdb_show.is_some() && target.frames.tvdb_show == r.entry.frames.tvdb_show
    };
    match files(target) {
        Some(true) if one_show(r) && files(r.entry) == Some(false) => return Verdict::Target,
        Some(false) => {
            if let Some(r) = ties
                .iter()
                .find(|r| one_show(r) && files(r.entry) == Some(true))
            {
                return Verdict::Rival(Rival {
                    entry: Some(r.entry.id),
                    title: r.entry.title.clone(),
                    tier: Tier::Structure,
                    reason: format!("TVDB files the season and episode under {}", r.entry.title),
                });
            }
        }
        _ => {}
    }
    Verdict::Ambiguous {
        entry: r.entry.id,
        title: r.entry.title.clone(),
    }
}

/// Settles whose the year beside the title's name is: the series of that
/// name that began in it or is titled with it. A remake can begin in the
/// year the original ends, which then fits both: `Doraemon (2005)` is the
/// series that began that April, not the one of 1979 that ran until March.
/// An earlier entry the title names by the same words fails the year.
/// Answers with the year when the target is such an entry.
///
/// The title has to say one of the show's names in every word, lone
/// letters and markers too, and nothing that only the earlier entry is. A
/// year of the run is that entry's own otherwise: `Dragon Ball (1989)`
/// says no name of Dragon Ball Z, which began that year, and `Vanguard G
/// Z (2018)` names the series that ended in 2018, not the plain
/// `Vanguard` that followed it. Groups date a disc by its own year too:
/// `Tokyo Ghoul (2015) (Season 1)` is not `Tokyo Ghoul √A`, the second
/// season, though that began in 2015. A show titled with the year is that
/// show whatever season a group calls it (`Fairy Tail - S2 (2014) - 102`:
/// TVDB files it as season 5).
///
/// Whether the show's own episodes fit doesn't matter: it has no count
/// while it airs. A film or OVA is no such show.
fn settle_year(t: &mut Evidence, rivals: &mut [Evidence], view: &TitleView) -> Option<i32> {
    let year = view.claims.name_year?;
    let shows: Vec<&Evidence> = std::iter::once(&*t)
        .chain(&*rivals)
        .filter(|e| {
            e.entry.is_series()
                && !e.said.is_empty()
                && e.unsaid_marked == Some(0)
                && e.fits.format != Some(structure::Fit::No)
                && structure::is_own_year(e.entry, year)
                && view.says_every_word(e.entry, year)
        })
        .collect();
    // A claim of the title the earlier entry fits and the show doesn't.
    let only = |entry, show| entry == Some(structure::Fit::Yes) && show != entry;
    let is_a_shows = |e: &Evidence| {
        structure::is_a_later_year(e.entry, year)
            && shows.iter().any(|show| {
                show.said == e.said
                    && !only(e.fits.format, show.fits.format)
                    && (!only(e.fits.season, show.fits.season)
                        || structure::is_titled_with(show.entry, year))
                    && !view.says_a_word_only_of(e.entry, show.entry)
            })
    };
    let targets = is_a_shows(t);
    let theirs: Vec<bool> = rivals.iter().map(is_a_shows).collect();
    for (r, _) in rivals.iter_mut().zip(theirs).filter(|(_, lost)| *lost) {
        r.fits.year = Some(structure::Fit::No);
    }
    if targets {
        t.fits.year = Some(structure::Fit::No);
    }
    targets.then_some(year)
}

/// Fails the year for every entry that has it from its TVDB show alone and
/// leaves it to the one the title is ([`has_the_year_alone`]).
fn settle_shared_shows_year(
    t: &mut Evidence,
    rivals: &mut [Evidence],
    claims: &Claims,
    names: &[&ExactName],
) {
    let is_anothers = |e: &Evidence| {
        std::iter::once(&*t).chain(&*rivals).any(|own| {
            has_the_year_alone(own, e, claims)
                // `Railgun T (2009)` is Railgun T's name exactly, whatever
                // the year.
                && !TitleView::names_past(names, e.entry, own.entry)
        })
    };
    let targets = is_anothers(t);
    let theirs: Vec<bool> = rivals.iter().map(is_anothers).collect();
    for (r, _) in rivals.iter_mut().zip(theirs).filter(|(_, lost)| *lost) {
        r.fits.year = Some(Fit::No);
    }
    if targets {
        t.fits.year = Some(Fit::No);
    }
}

/// Whether the year beside the title's name is `own`'s and not `other`'s,
/// which has it only from the TVDB show that holds both: TVDB files every
/// Pocket Monsters series in one show of 1997, and `Pocket Monsters (1997)
/// - 72` is not the one of 2023.
///
/// Groups do write that year on a later season (`JoJo's Bizarre Adventure
/// (2012) S05E12`), so the title has to say the same words of both names,
/// and all else it claims has to fit `own`. A season tag or number that is
/// not `own`'s leaves the year to both, and so does a pack across seasons
/// or a span of years that goes on past `own`'s.
fn has_the_year_alone(own: &Evidence, other: &Evidence, claims: &Claims) -> bool {
    let Some(year) = claims.name_year.filter(|_| !claims.multi_season) else {
        return false;
    };
    structure::is_only_its_shows_year(other.entry, year)
        && structure::own_year_fit(own.entry, year) == Fit::Yes
        && own.said == other.said
        && own.fits.confirmed()
        && claims
            .name_year_end
            .is_none_or(|end| structure::own_year_fit(own.entry, end) == Fit::Yes)
}

/// Whether a first-season tag says `other` as much as `named`: it can be
/// `other`'s, and is not `named`'s alone. TVDB files a remake as a show
/// with a season 1 of its own, a second cour in its series' season, and a
/// series' season 1 is not its OVA's.
fn first_season_as_much(other: &EntryCard, named: &EntryCard) -> bool {
    match (
        structure::season_fit(other, &[1]),
        structure::season_fit(named, &[1]),
    ) {
        (Fit::No, _) => false,
        (_, Fit::No | Fit::Unknown) => true,
        (Fit::Unknown, Fit::Yes) => false,
        (Fit::Yes, Fit::Yes) => {
            let of = |entry: &EntryCard| entry.frames.first_season_of().collect::<Vec<_>>();
            let (shows, own) = (of(other), of(named));
            other.is_tv() && !named.is_tv()
                || shows.is_empty()
                || shows.iter().any(|show| !own.contains(show))
        }
    }
}

/// The entry a title's `The Final Season` means, when that is not the
/// target. The title's numbers may fit no part of it (a box of all three
/// counts 01-28). Nor need its year for a target the title rules out:
/// `S04 - 2020` is the final season AniList dates 2021, and never the
/// first. Nor need it share a word with the title: a name in Chinese is
/// known by the target's alternate title alone.
fn the_final_season<'f>(
    franchise: &'f Franchise,
    t: &Evidence,
    view: &TitleView,
) -> Option<Evidence<'f>> {
    let target = franchise.target();
    // For another season, and for a part of another year, whoever fits best.
    let elsewhere = t.fits.final_season == Some(Fit::No) || t.fits.year == Some(Fit::No);
    // A word of the target's own titles in the name (a spin-off's) is not
    // the final season's. Not its synonyms, which AniList lists apart for
    // each entry, nor its alternate titles, which only the target has.
    let titles = Evidence::with_fields(target, view, |f| {
        f != Field::Alternates && NameFields::CANONICAL.contains(&f)
    });
    let r = franchise
        .entries()
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != franchise.target)
        .map(|(_, entry)| Evidence::against(entry, target, view))
        .filter(|r| r.fits.final_season == Some(Fit::Yes))
        .filter(|r| elsewhere || !r.fits.incompatible() || r.fits.misnumbered_only())
        .filter(|r| r.said.is_superset(&titles.said))
        .min_by_key(|r| {
            (
                !r.entry.on_chain,
                r.fits.incompatible(),
                r.fits.incompatible() && !r.fits.misnumbered_only(),
                r.unsaid_marked.unwrap_or(usize::MAX),
            )
        })?;
    let names_r_better = r
        .unsaid_marked
        .zip(titles.unsaid_marked)
        .is_some_and(|(theirs, own)| theirs < own);
    let means_r = match (t.fits.final_season, t.fits.part) {
        (Some(Fit::No), _) => true,
        (Some(Fit::Yes), Some(Fit::No)) => r.fits.part != Some(Fit::No),
        // `The Final Season (2020)` is no part AniList dates 2022.
        (Some(Fit::Yes), _) if t.fits.year == Some(Fit::No) => names_r_better,
        // An alternate title alone names every entry of the final season
        // alike. With numbers of its own, the one whose own titles add
        // nothing to it is meant.
        (Some(Fit::Yes), _) => {
            titles.said.is_empty()
                && !r.fits.incompatible()
                && r.fits.episode == Some(Fit::Yes)
                && names_r_better
        }
        _ => false,
    };
    means_r.then_some(r)
}

/// Whether a rival that fits every claim names the title at least as
/// well as the target and fits as well.
fn ties_with(t: &Evidence, r: &Evidence) -> bool {
    // A rival fits as well only if it shows every claim the target
    // shows: one whose data can't say (an unannounced entry) is no
    // tie for a target that fits.
    let fits_as_well = !(t.fits.confirmed() && !r.fits.confirmed());
    names_as_well(t, r) && fits_as_well || t.fits.incompatible() && r.said.is_superset(&t.said)
}

/// The rival's names hold every franchise word the target's do, and the
/// title leaves no more of them unsaid.
fn names_as_well(t: &Evidence, r: &Evidence) -> bool {
    r.said.is_superset(&t.said)
        && match (r.unsaid_marked, t.unsaid_marked) {
            (Some(ru), Some(tu)) => ru <= tu,
            (Some(_), None) => true,
            _ => false,
        }
}

/// The Latin words of the title's main name that the rival's names hold
/// and no name of the target does, numbers aside, sorted.
fn words_only_in<'a>(r: &'a Evidence<'_>, target: &EntryCard, view: &TitleView) -> Vec<&'a str> {
    let theirs = |word: &str| {
        NameFields::ALL
            .iter()
            .flat_map(|f| target.names.get(*f))
            .any(|form| form.latin.iter().any(|t| t == word))
    };
    let mut words: Vec<&str> = r
        .said
        .iter()
        .map(String::as_str)
        .filter(|w| view.latin.contains(*w) && !w.chars().all(|c| c.is_ascii_digit()) && !theirs(w))
        .collect();
    words.sort_unstable();
    words
}

/// An entry the title fits as well as the target ([`tied_entry`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tie {
    pub entry: i64,
    pub title: String,
}

/// The closest entry that fits every claim of the title and that the
/// title names at least as well as the target. Notes and a stated
/// marker break no tie here, and an exact name only when it tells the
/// two apart by more than a word that says no entry: `Little Witch
/// Academia [BD]` is the 2017 series' as much as the 2013 film's, though
/// AniList titles the series "Little Witch Academia (TV)" and
/// [`identify`] answers `Target` for the film; `Bocchi the Rock! Re` is
/// not `Bocchi the Rock! Re:Re:`.
///
/// For a caller whose match rests on less than the title naming the
/// target (RSS reading a title with no episode as a one-episode entry's,
/// or the franchise's name with a number as a sequel's): a title another
/// entry claims as well is not the target's, in the library or not.
/// `None` when the title says none of the target's words: missing data
/// never makes a tie.
pub fn tied_entry(franchise: &Franchise, parsed: &ParsedTitle) -> Option<Tie> {
    let view = TitleView::of_in(parsed, franchise);
    let franchise = named_for(franchise, &view);
    let t = Evidence::own(franchise.target(), &view);
    if t.said.is_empty() {
        return None;
    }
    ties(franchise, &view, &t)
        .min_by_key(|r| (r.unsaid_marked.unwrap_or(usize::MAX), !r.entry.on_chain))
        .map(|r| Tie {
            entry: r.entry.id,
            title: r.entry.title.clone(),
        })
}

/// Every entry [`tied_entry`] picks the closest of.
fn ties<'a>(
    franchise: &'a Franchise,
    view: &'a TitleView,
    t: &'a Evidence<'a>,
) -> impl Iterator<Item = Evidence<'a>> {
    let target = franchise.target();
    let names = view.exact_in(franchise);
    // The title's name is exactly the target's, and no title of `other`
    // is that name give or take a word that says no entry.
    let told_apart = move |other: &EntryCard| {
        !view.leaves_open(&names, target, other)
            && names.iter().any(|n| {
                n.is_a_title_of(target)
                    && !other
                        .exact_names
                        .iter()
                        .any(|theirs| names::same_but_for_kind_words(&n.name, theirs))
            })
    };
    franchise
        .entries()
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != franchise.target)
        .map(move |(_, r)| Evidence::against(r, target, view))
        .filter(|r| !r.said.is_empty() && !r.fits.incompatible() && ties_with(t, r))
        .filter(move |r| !told_apart(r.entry))
}

/// Whether the title states a season, and not one the target answers to,
/// for a show that goes on as other entries: `Sousou no Frieren (Season 3)`
/// for the first season. [`identify`] says nothing of it while the entry of
/// that season is not in the franchise (not announced, or past the one
/// step a series just added knows).
///
/// Not when the target's seasons are unknown, nor when the name has a word
/// that of the show's entries only the target has: a group's own count
/// beside a season's subtitle (`Yuukaku-hen (Season 2)`, TVDB's third).
pub fn names_another_season(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    let target = franchise.target();
    let view = TitleView::of(parsed);
    let view = view.spelled_in(franchise);
    let stated = &view.claims.seasons;
    if parsed.seasons.hint_only
        || stated.is_empty()
        || target.is_single_entry()
        || target.seasons.is_empty()
        || stated.iter().any(|s| target.seasons.contains(s))
    {
        return false;
    }
    let own = Evidence::own(target, &view);
    let mut others = franchise
        .entries()
        .iter()
        .enumerate()
        .filter(|(i, e)| *i != franchise.target && e.on_chain && e.is_series())
        .peekable();
    others.peek().is_some() && others.any(|(_, e)| words_only_in(&own, e, &view).is_empty())
}

/// Whether a pack whose `numbers` run past the target's last episode is the
/// target's and the next entry's of the same season, whole: `Mushoku Tensei
/// S2 (01-24)` for the first of the two entries AniList has it as. The
/// import gives each its files. Under an earlier season's name the same
/// numbers are that season and the target's
/// (`Numbering::pack_spans_entries`): `Sono Bisque Doll wa Koi wo Suru
/// (01-24)` for the second.
///
/// The title has to say the target's season, or be exactly its name and no
/// earlier entry's. A season in three entries is not one: the import can't
/// tell two that follow apart (`auto_expand`), and refuses the pack.
pub fn holds_the_target_and_the_next(
    franchise: &Franchise,
    parsed: &ParsedTitle,
    numbers: &HashSet<i32>,
) -> bool {
    let Some(next) = numbers
        .iter()
        .max()
        .and_then(|last| shared::ends_after_target(franchise, *last))
    else {
        return false;
    };
    let target = franchise.target();
    let view = TitleView::of(parsed);
    let stated = &view.claims.seasons;
    if !parsed.seasons.hint_only && !stated.is_empty() {
        return stated.iter().all(|s| target.seasons.contains(s));
    }
    let names = view.exact_in(franchise);
    TitleView::is_exactly(&names, target)
        && !franchise.entries().iter().enumerate().any(|(i, e)| {
            i != franchise.target && i != next && e.on_chain && TitleView::is_exactly(&names, e)
        })
}

/// Whether the target and `entry` are, in that order, the entries AniList has
/// one season as.
pub fn is_the_next_part(franchise: &Franchise, entry: i64) -> bool {
    let entries = franchise.entries();
    entries
        .iter()
        .position(|e| e.id == entry)
        .is_some_and(|at| {
            let mut ends = entries[at].frames.spans.iter().filter_map(|s| s.last);
            ends.any(|last| shared::ends_after_target(franchise, last) == Some(at))
        })
}

/// Whether a pack of several seasons (`Season 1-3`) holds the target's and
/// one before it. The import reads each season's files from their own
/// episode 1, so unless it knows the earlier files for another entry's it
/// finds two for one episode and refuses the pack.
pub fn holds_an_earlier_season(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    let own = franchise.target().seasons_in_a_pack();
    let held = || parsed.seasons.numbers.iter().filter(|s| **s > 0);
    !parsed.seasons.hint_only
        && !franchise.target().is_single_entry()
        && held().any(|season| own.contains(season))
        && held().min().is_some_and(|first| !own.contains(first))
}

/// Whether a numbered file, one of a run, can be another entry's episode,
/// for a target with one episode: the name names an entry with several at
/// least as well, or it leaves part of the target's name out and either
/// gives a season or has no other entry to be compared with.
///
/// Numbers don't rule that entry out, as they do in [`tied_entry`]:
/// `Ghost in the Shell - Stand Alone Complex - S03E01` is no episode of
/// the entries AniList has under that name, and still not the 1995 film.
pub fn may_be_a_series_episode(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    let view = TitleView::of_in(parsed, franchise);
    let franchise = named_for(franchise, &view);
    let target = franchise.target();
    let t = Evidence::own(target, &view);
    let nothing_to_go_by = franchise.entries().len() == 1 || view.claims.season.is_some();
    if t.said.is_empty() || nothing_to_go_by && t.unsaid_marked != Some(0) {
        return true;
    }
    franchise
        .entries
        .iter()
        .filter(|entry| entry.id != target.id && !entry.is_single_entry())
        .map(|entry| Evidence::against(entry, target, &view))
        .any(|r| (!r.fits.incompatible() || r.fits.misnumbered_only()) && names_as_well(&t, &r))
}

/// The place of a film in its run (`Kizumonogatari II`, `Part 3`).
fn film_part(entry: &EntryCard) -> Option<i32> {
    let part = entry.sequence.or_else(|| entry.parts.iter().max().copied());
    part.filter(|_| entry.is_single_entry())
}

pub fn part_of_the_target(franchise: &Franchise) -> Option<i32> {
    film_part(franchise.target())
}

/// Whether one of the entry's names has the word.
fn names_hold(entry: &EntryCard, word: &str) -> bool {
    NameFields::ALL
        .iter()
        .flat_map(|field| entry.names.get(*field))
        .any(|form| form.latin.iter().any(|w| w == word))
}

/// Where a film's name has a number that another film's name has a different
/// one of after the same words (`Crown Handler - Chapter 2` beside `Chapter
/// 1`), and the number. Every film has the 3 of `Persona 3 the Movie: #1`,
/// the show's own.
fn counted_at(franchise: &Franchise, film: &EntryCard, name: &NameForm) -> Option<(usize, i32)> {
    let others = || {
        franchise
            .entries
            .iter()
            .filter(|entry| entry.id != film.id && entry.is_single_entry())
            .flat_map(|entry| entry.names.all())
    };
    (1..name.words.len()).rev().find_map(|at| {
        let own = film_number_in(name.words.get(at)?)?;
        others()
            .filter(|other| other.words.get(..at) == name.words.get(..at))
            .filter_map(|other| film_number_in(other.words.get(at)?))
            .any(|number| number != own)
            .then_some((at, own))
    })
}

fn film_number_in(word: &str) -> Option<i32> {
    word.parse().ok().filter(|n| (1..100).contains(n))
}

/// The numbers a film's titles count it by: its [`film_part`], and the ones
/// [`counted_at`] finds in its names.
fn film_places(franchise: &Franchise, film: &EntryCard) -> Vec<i32> {
    let names = film.names.all().filter(|_| film.is_single_entry());
    film_part(film)
        .into_iter()
        .chain(names.filter_map(|name| Some(counted_at(franchise, film, name)?.1)))
        .collect()
}

/// The number a release has where the names of the franchise's films count
/// them, whatever comes after it: 5 for `Digimon Adventure tri. 5 -
/// Coexistência`, 1 for `Crown Handler Chapter 1 + Extras`. `None` for one
/// that has a word of the target's which the film of that number lacks: the
/// parser reads `EVANGELION:3.0+1.11 THRICE UPON A TIME` as `1 11`.
fn place_in_the_run(franchise: &Franchise, view: &TitleView, parsed: &ParsedTitle) -> Option<i32> {
    let beside = match parsed.beside_name {
        Some(release_title::BesideName::Number(number)) => Some(number),
        _ => None,
    };
    let films = || franchise.entries.iter().filter(|e| e.is_single_entry());
    let counted = || {
        films().flat_map(|film| {
            let names = film.names.all();
            names.filter_map(|name| Some(&name.words[..counted_at(franchise, film, name)?.0]))
        })
    };
    let names = parsed.name_zones().names;
    let (place, before) = names.iter().enumerate().find_map(|(i, name)| {
        let words = names::clean_words(name);
        counted().find_map(|before| {
            let place = match words.strip_prefix(before)? {
                [] => beside.filter(|n| i == 0 && (1..100).contains(n)),
                [number, ..] => film_number_in(number),
            };
            Some((place?, before))
        })
    })?;
    let target = franchise.target();
    let its_film = films().find(|film| film_places(franchise, film).contains(&place));
    let names_the_target = view.latin.iter().any(|word| {
        word.parse::<i32>().is_err()
            && !before.contains(word)
            && names_hold(target, word)
            && !its_film.is_some_and(|film| names_hold(film, word))
    });
    (!names_the_target).then_some(place)
}

/// Whether the release is another film of the run the target is one part
/// of. Groups number such films by their place, so `Girls und Panzer das
/// Finale - 01` is the first film, though 1 is also the number of Part 3's
/// one episode. A release that says its part, or a word no other film of
/// the run has (`Nekketsu-hen - 01`), has named its film, unless the number
/// stands where the run's own names have theirs ([`place_in_the_run`]). No
/// film's place is 0: `S06E00 Recap Part 1` is a show's special.
pub fn is_another_film_of_the_run(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    let view = TitleView::of_in(parsed, franchise);
    let own = film_places(franchise, franchise.target());
    if own.is_empty() || view.claims.special {
        return false;
    }
    if let Some(place) = place_in_the_run(franchise, &view, parsed) {
        return !own.contains(&place);
    }
    // `Kizumonogatari 01`, with nothing to say it is an episode's. Not a
    // number after the film's own (`Evangelion 3.33`).
    let is_said = |own: &i32| view.latin.iter().any(|word| word.parse() == Ok(*own));
    let lone = view.lone_number.filter(|n| {
        view.claims.episodes.is_none() && !own.iter().any(|own| own != n && is_said(own))
    });
    let Some((first, last)) = view.claims.episodes.or(lone.map(|n| (n, n))) else {
        return false;
    };
    if first < 1 || view.latin.is_empty() {
        return false;
    }
    let says_its_part = |own: i32| {
        view.claims.states(own)
            || parsed.name_zones().names.iter().any(|name| {
                let form = NameForm::of(name);
                [form.season, form.part, form.sequence].contains(&Some(own))
            })
    };
    if own
        .iter()
        .any(|own| (first..=last).contains(own) || says_its_part(*own))
    {
        return false;
    }
    let is_the_number = |word: &str| lone.is_some_and(|n| word.parse() == Ok(n));
    franchise
        .entries
        .iter()
        .filter(|entry| {
            let mut words = view.latin.iter();
            words.all(|word| is_the_number(word) || names_hold(entry, word))
        })
        .any(|entry| {
            let places = film_places(franchise, entry);
            places.iter().any(|place| !own.contains(place))
        })
}

/// Whether `file` is one of a run, numbered no higher than `highest`, that
/// counts the films of a target released in parts. `Monogatari - S09E01`
/// to `S09E03` are the three Kizumonogatari films, though the show they
/// name is not the target. A run longer than the parts AniList has is a
/// series', and so is one that an entry with several episodes fits by its
/// name. An entry whose season AniList doesn't say (`Monogatari Series: Off
/// & Monster Season`) fits any, so it yields to a file that names the film
/// after the number.
pub fn may_count_its_parts(
    franchise: &Franchise,
    file: &str,
    parsed: &ParsedTitle,
    highest: i32,
) -> bool {
    let target = franchise.target();
    let parts = franchise.entries.iter().filter_map(film_part).max();
    if film_part(target).is_none() || parts.is_none_or(|parts| highest > parts) {
        return false;
    }
    let view = TitleView::of_in(parsed, franchise);
    let written: Vec<String> = reading::split(&franchise.apart, &NameForm::of(file).latin);
    let names_the_film_beside = |series: &EntryCard| {
        written
            .iter()
            .any(|word| names_hold(target, word) && !names_hold(series, word))
    };
    !franchise
        .entries
        .iter()
        .filter(|entry| !entry.is_single_entry())
        .map(|entry| Evidence::against(entry, target, &view))
        .any(|r| {
            !r.said.is_empty()
                && !r.fits.incompatible()
                && (r.fits.confirmed() || !names_the_film_beside(r.entry))
        })
}

/// The target's place among the parts of a film where its titles say it in
/// a word: `Free!: the Final Stroke - Kouhen` is the second, or the third of
/// a film that has a middle part (`Chuuhen`) too. Releases write the number
/// (`The Final Stroke Part 2`).
fn part_in_a_word(franchise: &Franchise) -> Option<i32> {
    let names = || franchise.target().names.all();
    if names().any(|name| name.before_middle_part().is_some()) {
        return Some(2);
    }
    let halves: Vec<String> = names().filter_map(NameForm::before_second_half).collect();
    let has_a_middle = || {
        franchise
            .entries()
            .iter()
            .flat_map(|entry| entry.names.all())
            .filter_map(NameForm::before_middle_part)
            .any(|film| halves.contains(&film))
    };
    (!halves.is_empty()).then(|| if has_a_middle() { 3 } else { 2 })
}

/// Whether one of the entry's names has the number, in any of its places.
fn has_number(entry: &EntryCard, number: i32) -> bool {
    entry.names.all().any(|form| {
        [form.season, form.part, form.sequence].contains(&Some(number))
            || reading::holds(form, number)
    })
}

/// Whether `number`, as a name counts a film, is another film's than the
/// target's. A first film is seldom called that.
fn is_another_films(franchise: &Franchise, number: i32) -> bool {
    let target = franchise.target();
    if has_number(target, number) {
        return false;
    }
    match part_in_a_word(franchise) {
        Some(part) => number != part,
        None => number != 1 || film_part(target).is_some(),
    }
}

/// The number a name counts a film by, as a Roman numeral it ends in
/// (`Mobile Suit Gundam Movie II`) or a part anywhere in it (`Kabaneri of
/// the Iron Fortress Part 2 Life That Burns`): the readers of episode
/// numbers see none there. Not the numeral of a show's own name (`Lupin
/// III`).
pub fn film_number(parsed: &ParsedTitle) -> Option<i32> {
    parsed.name_zones().names.iter().find_map(|name| {
        let form = NameForm::of(name);
        let numeral = form.sequence.filter(|n| form.season == Some(*n));
        form.part.or(numeral)
    })
}

/// Whether a file's name has the number of another film than the target
/// ([`film_number`]).
pub fn has_another_films_number(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    film_number(parsed).is_some_and(|number| is_another_films(franchise, number))
}

/// The name's words as the entries' names have them: one the franchise also
/// writes apart is in its pieces.
fn form_in(franchise: &Franchise, name: &str) -> NameForm {
    let mut form = NameForm::of(name);
    form.respell(|said| reading::split(&franchise.apart, said));
    form
}

/// Whether what the words of a name leave out says it is not the target's:
/// how often it has one (`Bocchi the Rock! Re` and `Re Re` are two films), or
/// the number of another film.
fn is_told_apart_by_count(franchise: &Franchise, view: &TitleView, parsed: &ParsedTitle) -> bool {
    let target = franchise.target();
    parsed.name_zones().names.iter().any(|name| {
        let form = form_in(franchise, name);
        let said_otherwise = form.latin.iter().any(|word| {
            let own: Vec<usize> = target.names.all().map(|own| own.times(word)).collect();
            own.iter().any(|n| *n > 0) && !own.contains(&form.times(word))
        });
        (said_otherwise && !is_two_names(target, view, &form))
            || [form.part, form.sequence, view.lone_number]
                .into_iter()
                .flatten()
                .any(|number| is_another_films(franchise, number))
    })
}

/// Whether `form` is two names of the target one after the other (`Patema
/// Inverted - Sakasama no Patema`): it says twice what both have.
fn is_two_names(target: &EntryCard, view: &TitleView, form: &NameForm) -> bool {
    let is_said = |name: &&NameForm| {
        name.latin.iter().all(|word| form.latin.contains(word))
            && name.cjk.iter().all(|run| view.cjk_text.contains(run))
    };
    let own: Vec<&NameForm> = target.names.all().filter(is_said).collect();
    let is_both = |a: &NameForm, b: &NameForm| {
        a.latin != b.latin
            && form
                .latin
                .iter()
                .all(|word| form.times(word) == a.times(word) + b.times(word))
    };
    own.iter().any(|a| own.iter().any(|b| is_both(a, b)))
}

/// What a run of numbered files is to a target that is one release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOfFilms {
    /// Nothing says it counts films. It can be the target cut in pieces.
    No,
    /// It counts films, and this is the target's number.
    Counts(i32),
    /// It counts films, and which one is the target is not known.
    TargetUnknown,
}

/// The other entries of the franchise that are one release.
fn other_single_entries(franchise: &Franchise) -> impl Iterator<Item = &EntryCard> {
    let target = franchise.target().id;
    let entries = franchise.entries.iter();
    entries.filter(move |entry| entry.id != target && entry.is_single_entry())
}

/// The word with its long vowels written short. Titles do both, within one
/// franchise too (`Tenchi Muyou!`, `Tenchi Muyo!`).
fn without_long_vowels(word: &str) -> Vec<u8> {
    let mut last = 0;
    word.bytes()
        .filter(|b| {
            let long = matches!((last, b), (b'o', b'o' | b'u') | (b'u', b'u'));
            last = *b;
            !long
        })
        .collect()
}

/// [`names_hold`], long vowels written short.
fn has_word(entry: &EntryCard, word: &str) -> bool {
    let word = without_long_vowels(word);
    NameFields::ALL
        .iter()
        .flat_map(|field| entry.names.get(*field))
        .flat_map(|form| &form.latin)
        .any(|written| without_long_vowels(written) == word)
}

fn has_letter(entry: &EntryCard, letter: &String) -> bool {
    NameFields::ALL
        .iter()
        .flat_map(|field| entry.names.get(*field))
        .any(|form| form.letters.contains(letter))
}

/// Whether the words stand together in one of the entry's names.
fn has_phrase(entry: &EntryCard, words: &[String]) -> bool {
    let words: Vec<Vec<u8>> = words.iter().map(|w| without_long_vowels(w)).collect();
    NameFields::ALL
        .iter()
        .flat_map(|field| entry.names.get(*field))
        .any(|form| {
            let name: Vec<Vec<u8>> = form.latin.iter().map(|w| without_long_vowels(w)).collect();
            !words.is_empty() && name.windows(words.len()).any(|part| part == words)
        })
}

/// The words of a name by whose they are, the target's or another entry's.
/// Bare numbers are not counted.
#[derive(Default)]
struct FilmWords {
    ours: Vec<String>,
    theirs: usize,
    shared: usize,
    unknown: usize,
}

impl FilmWords {
    fn of(franchise: &Franchise, others: &[&EntryCard], name: &str) -> Self {
        let target = franchise.target();
        let mut words = Self::default();
        for word in form_in(franchise, name).latin {
            // A synonym's `Movie 4` counts other films than `Shippuuden
            // Movie 4` does.
            if word.len() < 3 && word.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let another = others.iter().any(|entry| has_word(entry, &word));
            match (has_word(target, &word), another) {
                (true, false) => words.ours.push(word),
                (false, true) => words.theirs += 1,
                (true, true) => words.shared += 1,
                (false, false) => words.unknown += 1,
            }
        }
        words
    }
}

/// Whether the name of a film's file has the target's own words (`Movie 1 -
/// Journey's Dawn`), or another film's. `None` when it says neither. One
/// word of a longer subtitle is no sign: `Love That Cries Out in Battle` is
/// not `Love Is the Pulse of the Stars`.
pub fn names_the_target_film(franchise: &Franchise, name: &str) -> Option<bool> {
    let target = franchise.target();
    let (films, rest): (Vec<_>, Vec<_>) =
        other_single_entries(franchise).partition(|entry| entry.format == target.format);
    // With no other film known every word would be the target's own.
    if films.is_empty() {
        return None;
    }
    let words = FilmWords::of(franchise, &films, name);
    let ours = words.ours.len();
    if ours == 0 {
        return (words.theirs > 0).then_some(false);
    }
    // A special made for a film has that film's name in its own.
    let is_that_film = |entry: &&EntryCard| {
        entry.format == "MOVIE" && words.ours.iter().all(|word| has_word(entry, word))
    };
    let told = words.unknown == 0 || ours > 1 && words.unknown <= ours + words.shared;
    (told && words.theirs == 0 && !rest.iter().any(is_that_film)).then_some(true)
}

/// Reads a run of numbered files named `show`, which no series can claim
/// (`may_be_a_series_episode`), against the films the target is one of.
/// `counts_films` when the files say so themselves (`Movie 2`). Otherwise a
/// run beside no other film, or under the target's own name, is the target
/// in pieces.
///
/// The target's number is the one its titles write, in the count named most
/// like the run: 2 is `Mobile Suit Gundam II` to a run named so, not `Zeta
/// Gundam: A New Translation II`. A number another entry has in a name as
/// near is the show's own (`Lupin III`), or one of two counts. With no
/// number in its titles only the franchise's oldest film is known: the
/// first.
pub fn read_run_of_films(franchise: &Franchise, show: &str, counts_films: bool) -> RunOfFilms {
    let target = franchise.target();
    let run = form_in(franchise, show);
    let others: Vec<&EntryCard> = franchise
        .entries
        .iter()
        .filter(|entry| entry.id != target.id)
        .collect();
    let words = FilmWords::of(franchise, &others, show);
    let mut films: Vec<&EntryCard> = other_single_entries(franchise)
        .filter(|entry| entry.format == target.format)
        .collect();
    // The last part of a run of films can be an OVA (`Chapter 8`). Its titles
    // count it with them. A number they share is the show's (`Golgo 13`).
    let counted_with_it = |entry: &&EntryCard| {
        entry.counted.iter().any(|(words, theirs)| {
            let mut ours = target.counted.iter();
            ours.any(|(own, number)| *number > 1 && number != theirs && own == words)
        })
    };
    let of_another_format = films.is_empty() && !counts_films;
    if of_another_format {
        films = other_single_entries(franchise)
            .filter(counted_with_it)
            .collect();
    }
    let in_pieces = films.is_empty() || !words.ours.is_empty() && words.theirs == 0;
    if in_pieces && !counts_films {
        return RunOfFilms::No;
    }

    // How many words the run's name and a counted show's do not share.
    let apart = |words: &[String]| {
        let missing =
            |from: &[String], of: &[String]| of.iter().filter(|word| !from.contains(word)).count();
        missing(words, &run.latin) + missing(&run.latin, words)
    };
    // After words that no other film has, a number counts something else
    // (`Narutimate Hero 3`).
    let shared = |words: &[String]| {
        words
            .iter()
            .all(|word| films.iter().any(|film| has_word(film, word)))
    };
    let own = target
        .counted
        .iter()
        .filter(|(words, _)| films.is_empty() || shared(words))
        .map(|(words, number)| (apart(words), *number))
        .min()
        .filter(|(near, number)| {
            !others
                .iter()
                .flat_map(|entry| &entry.counted)
                .any(|(words, theirs)| theirs == number && apart(words) <= *near)
        });
    let year = |entry: &EntryCard| entry.season_year.or(entry.end_year);
    let is_known_older = |film: &EntryCard, or_as_old: bool| {
        year(film)
            .zip(year(target))
            .is_some_and(|(theirs, ours)| theirs < ours || or_as_old && theirs == ours)
    };
    if let Some((_, number)) = own
        && [run.part, run.sequence].contains(&Some(number))
    {
        return RunOfFilms::No;
    }
    // Another show's: `Naruto Shippuuden Movie 1` for a film of `Naruto`,
    // `Mobile Suit Gundam Movie II` for one of `Mobile Suit Zeta Gundam`.
    if !has_phrase(target, &run.latin)
        || letter_at_the_end(show, &run).is_some_and(|letter| !has_letter(target, letter))
    {
        return RunOfFilms::TargetUnknown;
    }
    let mut named_so = films
        .iter()
        .filter(|film| run.latin.iter().all(|word| has_word(film, word)));
    match own {
        Some((near, number)) => {
            // Under a wider name the run can count more films than the
            // titles do: `Sailor Moon Movie 2` is not `Sailor Moon Eternal
            // Part 2`.
            let before_it = named_so.filter(|film| is_known_older(film, false)).count();
            if near > 0 && usize::try_from(number).is_ok_and(|n| before_it >= n) {
                RunOfFilms::TargetUnknown
            } else {
                RunOfFilms::Counts(number)
            }
        }
        None => {
            let is_later = |film: &EntryCard| {
                film_part(film).is_some_and(|part| part > 1)
                    || film.counted_by_synonyms.iter().any(|(words, number)| {
                        *number > 1 && run.latin.iter().all(|word| words.contains(word))
                    })
            };
            let may_come_first = |film: &EntryCard| {
                is_known_older(film, !is_later(film))
                    && film.counted.iter().all(|(_, number)| *number <= 1)
            };
            if of_another_format
                || films.is_empty()
                || is_later(target)
                || named_so.any(|film| may_come_first(film))
            {
                RunOfFilms::TargetUnknown
            } else {
                RunOfFilms::Counts(1)
            }
        }
    }
}

/// The letter a run's name ends in (`Dragon Ball Z`), which is of the show.
fn letter_at_the_end<'a>(show: &str, run: &'a NameForm) -> Option<&'a String> {
    let last = show.split_whitespace().last()?;
    run.letters.iter().find(|l| l.eq_ignore_ascii_case(last))
}

/// Whether the file with `number` in a run of films named `show` can be the
/// target's. `counted` is its number by [`read_run_of_films`], and `last` the
/// run's highest, unknown for a release by itself. A name of the target with
/// the number goes first: the third part of a season can be the first of its
/// last chapters. With no `counted`, a target whose titles give it another
/// number in this run has that one only. The films known to come before it and
/// after it have theirs, and so does one whose titles write a number after the
/// run's name: a film between `Movie 16` and `Movie 23` is one of 17 to 22. A
/// run named after another show (`Dragon Ball Z Movie 1`) has none of it.
pub fn may_be_the_targets_number(
    franchise: &Franchise,
    show: &str,
    number: i32,
    counted: Option<i32>,
    last: Option<i32>,
) -> bool {
    let target = franchise.target();
    if has_number(target, number) {
        return true;
    }
    if let Some(own) = counted {
        return own == number;
    }
    let run = form_in(franchise, show);
    let is_the_run = |words: &[String]| {
        words.iter().all(|word| run.latin.contains(word))
            && run.latin.iter().all(|word| words.contains(word))
    };
    let mut own = target.counted.iter().chain(&target.counted_by_synonyms);
    if own.any(|(words, _)| is_the_run(words)) {
        return false;
    }
    let numbers = |film: &EntryCard| -> Vec<i32> {
        let counts = film.counted.iter().chain(&film.counted_by_synonyms);
        let of_the_run = counts.filter(|(words, _)| is_the_run(words));
        of_the_run.map(|(_, theirs)| *theirs).collect()
    };
    let is_counted_so = |film: &EntryCard| numbers(film).contains(&number);
    let mut films: Vec<&EntryCard> = other_single_entries(franchise)
        .filter(|film| film.format == target.format)
        .filter(|film| run.latin.iter().all(|word| has_word(film, word)))
        .collect();
    let is_anothers = letter_at_the_end(show, &run).is_some_and(|letter| {
        !has_letter(target, letter) && films.iter().any(|film| has_letter(film, letter))
    });
    if is_anothers || other_single_entries(franchise).any(is_counted_so) {
        return false;
    }
    let year = |entry: &EntryCard| entry.season_year.or(entry.end_year);
    // Two films of one year are told apart by the relation between them.
    let comes_before = |one: &EntryCard, other: &EntryCard| {
        let years = year(one).zip(year(other)).filter(|(a, b)| a != b);
        years.map_or_else(
            || {
                franchise
                    .seasons_after(one)
                    .iter()
                    .any(|e| e.id == other.id)
            },
            |(one, other)| one < other,
        )
    };
    // Its own number is between those of the nearest films with one.
    let below = films
        .iter()
        .filter(|film| comes_before(film, target))
        .filter_map(|film| Some((numbers(film).into_iter().max()?, *film)))
        .max_by_key(|(theirs, _)| *theirs);
    let above = films
        .iter()
        .filter(|film| comes_before(target, film))
        .filter_map(|film| Some((numbers(film).into_iter().min()?, *film)))
        .min_by_key(|(theirs, _)| *theirs);
    films.retain(|film| {
        let is_past = |(_, end): (i32, &EntryCard)| end.id == film.id || comes_before(end, film);
        let is_short = |(_, end): (i32, &EntryCard)| end.id == film.id || comes_before(film, end);
        !below.is_some_and(is_short) && !above.is_some_and(is_past)
    });
    let count = |films: usize| i32::try_from(films).unwrap_or(i32::MAX);
    let place = number - below.map_or(0, |(theirs, _)| theirs);
    let Some(end) = above.map(|(theirs, _)| theirs - 1).or(last) else {
        // The franchise can lack films that no cache has, so nothing says
        // how long the run is.
        return place > 0;
    };
    let places = end - (number - place);
    let before = films.iter().filter(|film| comes_before(film, target));
    let after = films.iter().filter(|film| comes_before(target, film));
    // Shorts and crossovers are films on AniList that no release numbers. By
    // as many as it has more than the run, the film's number can be lower.
    let all = count(films.len() + 1);
    let spare = (all - places).max(0);
    let first = (count(before.count()) + 1 - spare).max(1);
    let end = (places.max(all) - count(after.count())).min(places);
    (first..=end).contains(&place)
}

/// Whether a release says by its number that it is another film of a run than
/// the target (`Patlabor 2: The Movie` for the first), and not by a word that
/// it is the target.
pub fn is_numbered_as_another_film(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    // The number the name stops at, when it is no episode's.
    let beside = match parsed.beside_name {
        Some(release_title::BesideName::Number(number)) if parsed.episodes.is_none() => {
            Some(number)
        }
        _ => None,
    };
    let is_another = |(i, name): (usize, &String)| {
        let beside = beside
            .filter(|_| i == 0)
            .map(|number| (name.clone(), number));
        let (show, number) = numbered_show(name).or(beside)?;
        let counted = match read_run_of_films(franchise, &show, true) {
            RunOfFilms::No => return None,
            RunOfFilms::Counts(own) => Some(own),
            RunOfFilms::TargetUnknown => None,
        };
        let is_named = names_the_target_film(franchise, name) == Some(true);
        let may_be = may_be_the_targets_number(franchise, &show, number, counted, None);
        Some(!is_named && !may_be)
    };
    let names = parsed.name_zones().names;
    parsed.movie && (names.iter().enumerate()).any(|name| is_another(name) == Some(true))
}

/// Whether a file's name is the target's, said in full with nothing
/// beside it, and no entry with several episodes can claim it as well.
/// `Jujutsu Kaisen 0` and `Jujutsu Kaisen 0 The Movie` for the film, not
/// `Jujutsu Kaisen`, `Jujutsu Kaisen 0 Interview` or `Jujutsu Kaisen 0 II`.
pub fn names_only_the_target(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    let view = TitleView::of_in(parsed, franchise);
    let franchise = named_for(franchise, &view);
    let target = franchise.target();
    let t = Evidence::own(target, &view);
    // What is left of the CJK text once the target's own runs are out.
    let mut cjk_left = view.cjk_text.clone();
    for run in NameFields::ALL
        .iter()
        .flat_map(|field| target.names.get(*field))
        .flat_map(|form| &form.cjk)
    {
        cjk_left = cjk_left.replace(run.as_str(), " ");
    }
    t.unsaid_marked == Some(0)
        && view.latin.iter().all(|word| t.said.contains(word))
        && !cjk_left.chars().any(names::is_cjk)
        && !t.fits.incompatible()
        // A film's `Special` is not the film.
        && t.fits.format != Some(structure::Fit::Unknown)
        && !is_told_apart_by_count(franchise, &view, parsed)
        && !ties(franchise, &view, &t).any(|r| !r.entry.is_single_entry())
}

/// Whether a season 0 tag (`S00E01`, `ParsedTitle::is_season_zero`) can
/// number the episodes of an entry: the entry is one release (groups tag
/// films `S00E01`), a special by its format, or filed among a show's
/// specials. For any other series the tag is another entry's special:
/// `Lord of Mysteries S00E01` is no episode 1 of the ONA series.
///
/// `franchise` is the entry's. Without it, and with no mappings loaded, a
/// longer ONA or OVA does not take the tag: a special taken for an episode
/// replaces the episode.
pub fn takes_season_zero(
    format: &str,
    episodes: Option<i32>,
    franchise: Option<&Franchise>,
) -> bool {
    crate::services::media::EntryShape::of(format, episodes).is_single()
        || format == "SPECIAL"
        || franchise.is_some_and(|f| f.among_specials)
}

/// The target's place among one-release specials in a row
/// (`Franchise::place_in_run`), 1 for any other entry.
pub fn place_in_run(franchise: &Franchise) -> i32 {
    franchise.place_in_run
}

/// Whether a title that counts the episodes `first` to `last` counts past
/// a target that is one release: they are in none of its numberings, nor
/// its place among one-release entries in a row (`The Final Season Part 3
/// - 02` is the second of two specials).
pub fn counts_past_the_target(franchise: &Franchise, first: i32, last: i32) -> bool {
    let target = franchise.target();
    let place = franchise.place_in_run;
    // A film AniList gives no count for is one episode.
    let end = |lo: i32, hi: Option<i32>| match target.episodes {
        Some(_) => hi.unwrap_or(i32::MAX),
        None => hi.unwrap_or(lo),
    };
    first > 1
        && !(first..=last).contains(&place)
        && !structure::episode_frames(target)
            .into_iter()
            .any(|(lo, hi)| lo <= last && first <= end(lo, hi))
}

/// Whether a title that counts past the target ([`counts_past_the_target`],
/// from `first`) still names it: it says the whole of one of the target's
/// titles, season or part marker included, and `first` is not the number of
/// another part (`Das Finale 03` is not Part 1). The user's alternate titles
/// don't count: one is often what the releases call the whole show.
pub fn names_the_target_all_the_same(
    franchise: &Franchise,
    parsed: &ParsedTitle,
    first: i32,
) -> bool {
    let target = franchise.target();
    let numbered = |entry: &EntryCard| entry.sequence.is_some() || !entry.parts.is_empty();
    let another_part = numbered(target)
        && franchise.entries().iter().any(|e| {
            e.id != target.id
                && e.is_single_entry()
                && (e.sequence == Some(first) || e.parts.contains(&first))
        });
    let view = TitleView::of(parsed);
    let view = view.spelled_in(franchise);
    !another_part
        && Evidence::with_fields(target, &view, |f| f != Field::Alternates).unsaid_marked == Some(0)
}

/// Whether a file's title is how one of the target's names ends, and no
/// entry with several episodes has a name that ends so: `Ephemeral Bond`,
/// from a file that leaves the show out.
pub fn ends_a_name_of_the_target(franchise: &Franchise, title: &str) -> bool {
    let title = NameForm::of(title);
    let words: Vec<String> = reading::split(&franchise.apart, &title.latin);
    !words.is_empty()
        && has_a_name_ending_in(franchise.target(), &words, title.part)
        && !franchise.entries.iter().any(|entry| {
            !entry.is_single_entry() && has_a_name_ending_in(entry, &words, title.part)
        })
}

/// Whether a name of the entry ends in a title's `words`. They hold no part
/// number (`NameForm`), so `Recap Part 2` is told from `Recap Part 1` by
/// `part`.
fn has_a_name_ending_in(entry: &EntryCard, words: &[String], part: Option<i32>) -> bool {
    let is_another_part = |form: &NameForm| part.zip(form.part).is_some_and(|(a, b)| a != b);
    NameFields::ALL
        .iter()
        .flat_map(|field| entry.names.get(*field))
        .any(|form| form.latin.ends_with(words) && !is_another_part(form))
}

/// Whether a name the title lists beside its own is word for word another
/// entry's and not the target's: `Gintama S03 (VOSTFR, Gintama Enchousen,
/// Gintama Season 3)` is not the 2006 series' third season. The parser
/// takes a bracket that holds a language or a season for no name, so
/// [`identify`] never sees this one. The title's own name is for it to
/// judge: `Hunter x Hunter (2011)` is the 1999 series' but for the year.
pub fn lists_another_entry(franchise: &Franchise, title: &str) -> bool {
    let target = franchise.target();
    let own: HashSet<String> = release_title::parse(title)
        .name_zones()
        .names
        .iter()
        .map(|name| names::clean_title(name))
        .collect();
    title
        .split([',', '/', '|', '(', ')', '[', ']'])
        .map(names::clean_title)
        .filter(|name| !name.is_empty() && !own.contains(name))
        .filter(|name| !target.exact_names.contains(name))
        .any(|name| {
            franchise
                .entries()
                .iter()
                .any(|entry| entry.exact_names.contains(&name))
        })
}

/// A later show of the target's name that a release posted in the year
/// `posted` may be instead: a series off the main chain (a remake) that
/// began after the target ended and by that year, that the title names at
/// least as well and that no claim of the title rules out.
///
/// [`identify`] takes such a title for the target. `Keroro Gunsou -
/// S01E11` says nothing the 2004 series fails, the 2026 remake has no
/// episode count to fit while it airs, and one AniList titles `Magic
/// Knight Rayearth (2026)` leaves the bare name to the original. Groups
/// that write no year post the remake under that name all the same, so a
/// release posted since the remake began may be either's, and an automatic
/// path leaves it. One posted earlier is taken for the original's. That
/// assumes no sequel on its chain goes by the bare name: `Pocket Monsters`
/// posted from 2019 to 2022 is read as the 1997 series', as the releases
/// known from those years are, though the 2019 one was airing.
///
/// The show may be one the walk reaches only past another telling: AniList
/// has Berserk (2016) as the sequel of the films that are the 1997 series'
/// alternatives. And its seasons are its own, whatever number they are
/// given: the 2017 one was posted as `Berserk - 13` to `- 24`.
///
/// A spin-off is no such show for an OVA whose title says `OVA`: `Zettai
/// Karen Children - OVA` is the 2010 OVA's in 2018 too, though the title
/// leaves as many words of its name unsaid as of the 2013 series' `THE
/// UNLIMITED - Hyoubu Kyousuke`. Both have to hold, the format and the
/// words of its own: a remake under the same name can have an OVA as well.
/// A season 0 tag is not the word: `Yu-Gi-Oh! [Season 0]` is what the 1998
/// series is called, and no special of the 2000 one.
///
/// The target's own year in the title says it is the target's, though
/// TVDB may file both in one show ([`has_the_year_alone`]).
///
/// `posted` is `None` when the caller doesn't know it, which counts as
/// now: a push is a new release.
pub fn later_namesake(
    franchise: &Franchise,
    parsed: &ParsedTitle,
    posted: Option<i32>,
) -> Option<Tie> {
    let target = franchise.target();
    let ended = target.end_year?;
    let began_later = |e: &EntryCard| {
        e.season_year
            .filter(|_| !e.on_chain && e.is_series())
            .filter(|&began| began > ended && posted.is_none_or(|year| year >= began))
    };
    let later: Vec<(&EntryCard, i32)> = franchise
        .entries()
        .iter()
        .filter_map(|e| Some((e, began_later(e)?)))
        .collect();
    if later.is_empty() {
        return None;
    }
    let view = TitleView::of_in(parsed, franchise);
    let t = Evidence::own(target, &view);
    if t.said.is_empty() {
        return None;
    }
    let says_ova = view.claims.special && !view.claims.movie && parsed.seasons.numbers != [0];
    // The show by its name; the episode may be one of a later season's, and
    // a pack may run from the start of one season to the end of another.
    let holds = |r: &Evidence| {
        if has_the_year_alone(&t, r, &view.claims) {
            return false;
        }
        let only_the_targets_format = says_ova
            && t.fits.format == Some(structure::Fit::Yes)
            && r.fits.format != Some(structure::Fit::Yes);
        if only_the_targets_format && leaves_its_own_words_unsaid(r.entry, target, &view) {
            return false;
        }
        if !r.fits.incompatible() {
            return true;
        }
        let episodes = view.claims.episodes;
        let seasons = franchise.seasons_after(r.entry);
        let later = || seasons.iter().filter(|e| began_later(e).is_some());
        let one_season = later().any(|e| {
            // With no count yet it holds only what comes after the seasons
            // before it, not every pack of the original.
            let past = |(first, _)| e.episodes.is_some() || first > e.frames.absolute;
            episodes.is_none_or(past) && !structure::fit(e, &view.claims).incompatible()
        });
        let starts = |first| {
            r.entry.frames.absolute == first - 1 || later().any(|e| e.frames.absolute == first - 1)
        };
        let ends =
            |last| later().any(|e| e.episodes.is_some_and(|n| e.frames.absolute + n == last));
        one_season
            || r.fits.first_no() == Some("episode")
                && r.fits.year != Some(structure::Fit::No)
                && r.fits.format != Some(structure::Fit::No)
                && episodes.is_some_and(|(first, last)| starts(first) && ends(last))
    };
    later
        .into_iter()
        .map(|(e, began)| (Evidence::against(e, target, &view), began))
        .filter(|(r, _)| names_as_well(&t, r) && holds(r))
        .min_by_key(|(r, began)| (r.unsaid_marked, *began))
        .map(|(r, began)| Tie {
            entry: r.entry.id,
            title: with_year(&r.entry.title, began),
        })
}

/// Whether the title leaves out, of every name it could be calling `entry`
/// by, a word that no name of the target holds: `entry` has a name of its
/// own, and the title doesn't say it.
fn leaves_its_own_words_unsaid(entry: &EntryCard, target: &EntryCard, view: &TitleView) -> bool {
    let is_the_targets = |word: &String| {
        NameFields::ALL
            .iter()
            .flat_map(|f| target.names.get(*f))
            .any(|form| form.latin.contains(word))
    };
    NameFields::CANONICAL
        .iter()
        .filter(|f| target.names.has(**f))
        .flat_map(|f| entry.names.get(*f))
        .filter(|form| unsaid_in(form, view).is_some())
        .all(|form| {
            form.latin
                .iter()
                .any(|word| !view.says_latin(word) && !is_the_targets(word))
        })
}

/// `name` with the year beside it, unless it is already there.
fn with_year(name: &str, year: i32) -> String {
    if name.contains(&year.to_string()) {
        name.to_string()
    } else {
        format!("{name} ({year})")
    }
}

/// Whether the title is the target's (or a pack across its entries) and
/// says so with the year beside its name: `Pocket Monsters (2023) - 05`
/// for the 2023 series.
pub fn is_target_by_year(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    parsed
        .name_year
        .is_some_and(|year| structure::year_fit(franchise.target(), year) == structure::Fit::Yes)
        && matches!(
            identify_parsed(franchise, parsed),
            Verdict::Target | Verdict::Spans
        )
}

/// Whether the year beside the title's name is the one the target began in, and
/// no other series of the franchise did: `Unlimited Blade Works (2015) - 02` is
/// the second season's.
pub fn began_alone_in_its_year(franchise: &Franchise, parsed: &ParsedTitle) -> bool {
    let target = franchise.target();
    parsed.name_year.is_some()
        && parsed.name_year == target.season_year
        && !(franchise.entries().iter())
            .any(|e| e.id != target.id && e.is_series() && e.season_year == target.season_year)
}

/// Whether the title's name says a word that neither side of a tie has:
/// not the target, nor `entry`, which [`identify`] answered `Ambiguous`
/// with. `Rurouni Kenshin: Meiji Kenkaku Romantan - Kyoto Douran` names
/// the 1996 series and its 2023 remake equally well, and is the remake's
/// second season. While the franchise doesn't hold that entry (its
/// relations are not cached yet, or AniList has none), the word is the
/// only sign of it, and the tie is no reason to take the release. False
/// for an `entry` the franchise doesn't know.
pub fn names_past_a_tie(franchise: &Franchise, entry: i64, parsed: &ParsedTitle) -> bool {
    let Some(other) = franchise.entry(entry) else {
        return false;
    };
    let known: HashSet<&str> = [franchise.target(), other]
        .into_iter()
        .flat_map(|e| NameFields::ALL.into_iter().flat_map(|f| e.names.get(f)))
        .flat_map(|form| form.latin.iter().map(String::as_str))
        .collect();
    // Release noise (`Vol. 1`, `BDMV`) names nothing. `final` is on that
    // list for `Final Season`, which `NameForm` has already taken out:
    // here it is an entry's (`Fruits Basket the Final`).
    let names_something = |word: &str| word == "final" || !content_tokens(word).is_empty();
    parsed
        .name_zones()
        .names
        .iter()
        .flat_map(|name| -> Vec<String> {
            reading::split(&franchise.apart, &NameForm::of(name).latin)
        })
        .any(|word| !known.contains(word.as_str()) && names_something(&word))
}

/// The entry whose name the title has exactly, marks and all, when only
/// that says the title is not the target's: `New Game! - 05` for New
/// Game!!. Groups drop marks, so [`identify`] answers with a tie, and the
/// automatic paths ask this and leave the release.
///
/// `K-ON!` ties whatever else the title claims, since no word of it counts.
/// So a later season, a number or a year the other entry isn't known to
/// have keeps the title for the target (`K-ON! S2`), and so does the
/// target's own name beside the other's.
pub fn named_by_marks_alone(franchise: &Franchise, parsed: &ParsedTitle) -> Option<String> {
    let title = PreparedTitle::of(parsed);
    let read = title.view.read_in(franchise);
    let (other, false) = read.marked_rival(franchise)? else {
        return None;
    };
    let target = franchise.target();
    let names_the_target = read
        .marked
        .iter()
        .any(|(_, marked)| target.marked_names.contains(marked));
    if names_the_target
        || !matches!(
            identify_prepared(franchise, &title),
            Verdict::Ambiguous { .. }
        )
    {
        return None;
    }
    let counted = shared::counted(franchise, &read);
    let claims = &counted.as_ref().unwrap_or(&read).claims;
    let another_season = claims
        .seasons
        .iter()
        .any(|&s| s > 1 && structure::season_fit(other, &[s]) != Fit::Yes);
    let (own, theirs) = (
        structure::fit(target, claims),
        structure::fit(other, claims),
    );
    let told_apart =
        another_season || theirs.incompatible() || own.confirmed() && !theirs.confirmed();
    (!told_apart).then(|| other.title.clone())
}

/// Words a pack says of itself, which name no show.
const PACK_WORDS: &[&str] = &["full", "whole", "all"];

/// The title's side: its main names' tokens, numbers it writes, notes
/// and claims.
#[derive(Clone)]
struct TitleView {
    /// The first main name as written.
    name: String,
    latin: HashSet<String>,
    /// The main names folded, for CJK containment.
    cjk_text: String,
    /// Numbers the title writes outside its claims (`Mob Psycho 100
    /// (BD)` writes 100 though its series title stops before it).
    numbers: HashSet<String>,
    notes: Vec<NameForm>,
    notes_latin: HashSet<String>,
    notes_text: String,
    /// The notes that share no word with the main names: a note that
    /// carries the name on (`Stardust Crusaders (Battle in Egypt)`), not
    /// one that writes a whole name again (`| Higurashi Gou`), which only
    /// breaks ties.
    continued: Vec<HashSet<String>>,
    /// What the main name goes on with after a bracketed alternate name,
    /// as written.
    carried_on: Option<String>,
    claims: Claims,
    /// The number the name ends in, a season unless a name of the
    /// franchise holds it (`reading::after_the_name`).
    after_name: Option<i32>,
    /// `ParsedTitle::fraction`: a word of the name when an entry's name
    /// holds it.
    fraction: Option<String>,
    /// A number the parser can't tell from a part of the name
    /// (`Hataraku Maou-sama!! 22`).
    lone_number: Option<i32>,
    /// The part or cour stated anywhere in the title, an episode's own
    /// title included: never a claim, only a reason to hold back.
    part_word: Option<i32>,
    /// Each main name's readings ([`exact_readings`]), as written first.
    exact: Vec<Vec<ExactName>>,
    /// The main names that write a mark, without a disc volume, as
    /// `names::clean_title` and `names::marked_title` read them. A name
    /// with none says nothing of marks: groups drop them (`Kaguya-sama -
    /// Love is War` for `Love is War?`).
    marked: Vec<(String, String)>,
}

/// A name as `names::clean_title` reads it, with the words it was joined
/// from.
#[derive(Clone)]
struct ExactName {
    name: String,
    words: Vec<String>,
    /// Read without the season tag the title writes in it.
    past_tag: bool,
    /// What else of the title's name this one leaves out (`vol8`,
    /// `part02`, a second name).
    left_out: String,
    /// Read without the disc volume the title writes after it.
    past_volume: bool,
    /// The title may be the extras named beside the tag and not the season
    /// (`Show S01 OVA`).
    or_its_extras: bool,
}

impl ExactName {
    fn new(words: &[String], left_out: &[String], past_tag: bool) -> Self {
        Self {
            name: words.concat(),
            words: words.to_vec(),
            past_tag,
            left_out: left_out.concat(),
            past_volume: false,
            or_its_extras: false,
        }
    }

    /// Not the name as the title writes it.
    fn is_cut(&self) -> bool {
        self.past_tag || !self.left_out.is_empty()
    }

    /// The name is exactly one of the entry's titles. A show comes out in
    /// disc volumes, so its name is also the one before the volume:
    /// `Railgun T Vol.3` is Railgun T's name exactly, and not Railgun's. A
    /// film has none: `Little Witch Academia - Volume 5` is not the 2013
    /// film's name.
    fn is_a_title_of(&self, entry: &EntryCard) -> bool {
        entry.exact_names.contains(&self.name) && (!self.past_volume || entry.is_series())
    }

    /// The name is none of `other`'s titles and is one of them with whole
    /// words after it that say which entry it is.
    ///
    /// Format words and `series` alone don't say it: `Show + OVA` is the
    /// series and its OVA, not the entry titled `Show OVA`. Nor do they
    /// after the longest of `other`'s titles that fits, whatever stands
    /// after a shorter one: `Queen's Blade: Rurou no Senshi + Specials`
    /// runs on from `Queen's Blade` too.
    fn runs_on_from(&self, other: &EntryCard) -> bool {
        let Self { name, words, .. } = self;
        !other.exact_names.contains(name)
            && other
                .exact_names
                .iter()
                .filter_map(|shorter| {
                    let mut taken = 0;
                    let rest = words
                        .iter()
                        .skip_while(|w| {
                            let before = taken;
                            taken += w.len();
                            before < shorter.len()
                        })
                        .collect::<Vec<_>>();
                    // `shorter` ends on a word of the name, with words
                    // after it.
                    (name.starts_with(shorter.as_str())
                        && !rest.is_empty()
                        && rest.iter().map(|w| w.len()).sum::<usize>()
                            == name.len() - shorter.len())
                    .then_some(rest)
                })
                .min_by_key(Vec::len)
                .is_some_and(|rest| {
                    rest.iter()
                        .any(|w| !names::is_extra(w) && w.as_str() != "series")
                })
    }
}

impl TitleView {
    fn of(parsed: &ParsedTitle) -> Self {
        let zones = parsed.name_zones();
        let mains: Vec<NameForm> = zones.names.iter().map(|n| NameForm::of(n)).collect();
        let latin: HashSet<String> = mains.iter().flat_map(|f| f.latin.iter().cloned()).collect();
        let mut numbers: HashSet<String> = latin
            .iter()
            .filter(|t| t.chars().all(|c| c.is_ascii_digit()))
            .cloned()
            .collect();
        if let Some(n) = parsed.ambiguous_number {
            numbers.insert(n.to_string());
        }
        // Padded as written, so it says `Digimon Adventure 02` and never the
        // `2` of a sequel.
        numbers.extend(parsed.number_before_tag.clone());
        let notes: Vec<NameForm> = zones.notes.iter().map(|n| NameForm::of(n)).collect();
        let continued = notes
            .iter()
            .filter(|f| !f.latin.is_empty() && f.latin.iter().all(|t| !latin.contains(t)))
            .map(|f| f.latin.iter().cloned().collect())
            .collect();
        Self {
            name: zones.names.first().cloned().unwrap_or_default(),
            latin,
            cjk_text: fold(&zones.names.join(" ")),
            numbers,
            notes_latin: notes.iter().flat_map(|f| f.latin.iter().cloned()).collect(),
            notes_text: fold(&zones.notes.join(" ")),
            notes,
            continued,
            carried_on: zones.carried_on,
            claims: Claims::of(parsed, mains.iter().find_map(|f| f.part)),
            after_name: reading::after_the_name(parsed, &zones.names),
            fraction: parsed.fraction.clone(),
            lone_number: parsed
                .ambiguous_number
                .filter(|_| !parsed.extra && !parsed.half_episode),
            part_word: parsed.seasons.part,
            exact: zones
                .names
                .iter()
                .map(|n| exact_readings(n, parsed))
                .collect(),
            marked: zones
                .names
                .iter()
                .map(|n| names::text_before_volume(n))
                .flat_map(|n| {
                    [
                        Some(n),
                        names::text_before_idle_tag(n),
                        names::text_before_tagged_number(n),
                    ]
                })
                .flatten()
                .flat_map(|n| [Some(n), names::text_before_chapter_word(n)])
                .flatten()
                .map(|n| (names::clean_title(n), names::marked_title(n)))
                .filter(|(clean, marked)| !clean.is_empty() && marked.len() > clean.len())
                .collect(),
        }
    }

    /// [`TitleView::of`], read by the names of `franchise`
    /// ([`TitleView::read_in`]).
    fn of_in(parsed: &ParsedTitle, franchise: &Franchise) -> Self {
        let view = Self::of(parsed);
        let read = match view.read_in(franchise) {
            Cow::Owned(read) => Some(read),
            Cow::Borrowed(_) => None,
        };
        read.unwrap_or(view)
    }

    /// The entry the title's name is exactly, marks and all, when it is
    /// the target's only once the marks are dropped (`K-On!! - 05` is
    /// K-ON!!'s, not K-ON!'s, though both clean to `kon`), and whether the
    /// title's marks were written on purpose. Groups drop marks (Season 2
    /// packs of New Game!! titled `New Game!`), so marks the target's name
    /// holds with some left out prove nothing; any others do.
    fn marked_rival<'f>(&self, franchise: &'f Franchise) -> Option<(&'f EntryCard, bool)> {
        let target = franchise.target();
        self.marked.iter().find_map(|(clean, marked)| {
            if !target.exact_names.contains(clean) || target.marked_names.contains(marked) {
                return None;
            }
            let rival = franchise
                .entries()
                .iter()
                .enumerate()
                .filter(|(i, e)| *i != franchise.target && e.marked_names.contains(marked))
                .map(|(_, e)| e)
                .min_by_key(|e| !e.on_chain)?;
            let written = &marked[clean.len()..];
            let on_purpose = target
                .marked_names
                .iter()
                .filter(|m| names::clean_title_of_marked(m) == clean.as_str())
                .all(|m| !dropped_from(written, &m[clean.len()..]));
            Some((rival, on_purpose))
        })
    }

    /// Without the season claim, nor what says less than the tag does:
    /// - a year not beside the name, a disc's or the release's (`Season 1
    ///   BD + Ovas 2020 ver.`).
    /// - a film the title holds beside its season (`Season 1, Specials &
    ///   Movie`, `S1+0 Movie`): the release is a film only when the name
    ///   says so before the tag.
    fn without_season(&self, parsed: &ParsedTitle) -> Self {
        let mut view = self.clone();
        view.claims.season = None;
        view.claims.year = view.claims.name_year;
        let films_name = |name: &String| {
            let words = names::clean_words(name);
            let named = names::split_at_idle_tag(&words).map_or(&words[..], |(before, _)| before);
            release_title::parse(&named.join(" ")).movie
        };
        view.claims.movie = view.claims.movie && parsed.name_zones().names.iter().any(films_name);
        view
    }

    /// Each main name in the first of its readings that is exactly a title
    /// of some entry, else as written. A cut one says nothing beside a
    /// whole one that goes on from it or names the same entry.
    fn exact_in(&self, franchise: &Franchise) -> Vec<&ExactName> {
        let entries = franchise.entries();
        let names_an_entry = |n: &&ExactName| entries.iter().any(|e| n.is_a_title_of(e));
        let mut names: Vec<&ExactName> = self
            .exact
            .iter()
            .filter_map(|readings| readings.iter().find(names_an_entry).or(readings.first()))
            .collect();
        let whole: Vec<&ExactName> = names
            .iter()
            .copied()
            .filter(|n| !n.is_cut() && names_an_entry(n))
            .collect();
        let said_by = |whole: &ExactName, cut: &ExactName| {
            whole.name.starts_with(&cut.name)
                || entries
                    .iter()
                    .any(|e| whole.is_a_title_of(e) && cut.is_a_title_of(e))
        };
        names.retain(|n| !n.is_cut() || !whole.iter().any(|w| said_by(w, n)));
        names
    }

    /// One of the names is exactly one of the entry's titles.
    fn is_exactly(names: &[&ExactName], entry: &EntryCard) -> bool {
        names.iter().any(|n| n.is_a_title_of(entry))
    }

    /// Whether a name that is exactly one of two entries' titles only because
    /// something was left out of it leaves open which of them it is: the
    /// other's title goes on from the name with
    /// - what a release leaves out ([`names::is_name_told_apart`]), and a tag
    ///   the name had says the other as much ([`first_season_as_much`]).
    ///   `Fruits Basket S01` is how the 2019 remake is released too.
    /// - a later part, and the name had more than the tag. `Season 01 Part 02`
    ///   and `Vol 5` need not be the first part's, whose title has no number.
    ///
    /// So does one whose title may be the extras' alone. A volume by itself
    /// leaves it open only for the entry it names, when that is `a`, the one
    /// asked: `Bungou Stray Dogs - Vol.01` is not the second season's, though
    /// AniList also calls that `Bungou Stray Dogs (2016)`.
    fn leaves_open(&self, names: &[&ExactName], a: &EntryCard, b: &EntryCard) -> bool {
        names.iter().filter(|n| n.is_cut()).any(|n| {
            let sides = [(a, b), (b, a)];
            let asked = if n.past_tag { &sides[..] } else { &sides[..1] };
            asked.iter().any(|(named, other)| {
                let a_later_part = other.parts.iter().any(|&part| part > 1)
                    && !(n.past_tag && structure::season_fit(other, &[1]) == Fit::No)
                    // What was left out may be the entry's other name.
                    && !(n.left_out.is_empty() || named.exact_names.contains(&n.left_out));
                n.is_a_title_of(named)
                    && (n.or_its_extras
                        || other.exact_names.iter().any(|title| {
                            if names::is_name_told_apart(&n.name, title, self.claims.name_year) {
                                !n.past_tag || first_season_as_much(other, named)
                            } else {
                                a_later_part && *title != n.name && title.starts_with(&n.name)
                            }
                        }))
            })
        })
    }

    /// The title's name is exactly one of `entry`'s titles and runs on
    /// from one of `other`'s by whole words that say which entry it is:
    /// `Toaru Kagaku no Railgun T` is Railgun T's name and Railgun's
    /// with a `T` after it, `Grand Blue Season 3` Grand Blue's with a
    /// season. It names `entry` and not `other`, whatever `NameForm`
    /// keeps of the difference (it drops a lone letter, and generic words
    /// like the `Ni` of `Baka to Test to Shoukanjuu Ni!`).
    fn names_past(names: &[&ExactName], entry: &EntryCard, other: &EntryCard) -> bool {
        names
            .iter()
            .any(|exact| exact.is_a_title_of(entry) && exact.runs_on_from(other))
    }

    /// [`TitleView::names_past`] for a title that leaves out the last
    /// subtitle of `entry`'s name, when `other`'s has no such part.
    fn shortens_past(names: &[&ExactName], entry: &EntryCard, other: &EntryCard) -> bool {
        names.iter().any(|exact| {
            entry.short_names.contains(&exact.name)
                && !other.short_names.contains(&exact.name)
                && exact.runs_on_from(other)
        })
    }

    /// The title's name, its season tag aside, is the last subtitle of
    /// `entry`'s, no title of `other`'s nor a part of one, and has one of
    /// `other`'s titles in it.
    fn is_the_subtitle_of(&self, entry: &EntryCard, other: &EntryCard) -> bool {
        let parts = [
            &other.exact_names,
            &other.short_names,
            &other.last_subtitles,
        ];
        let mut whole = (self.exact.iter().flatten()).filter(|exact| exact.left_out.is_empty());
        whole.any(|exact| {
            entry.last_subtitles.contains(&exact.name)
                && !parts.iter().any(|part| part.contains(&exact.name))
                && (0..exact.words.len()).any(|from| {
                    let mut run = String::new();
                    exact.words[from..].iter().any(|word| {
                        run.push_str(word);
                        other.exact_names.contains(&run)
                    })
                })
        })
    }

    /// The title's main names hold every word of one of the entry's
    /// canonical names, `year` aside, the words `NameForm` drops included.
    fn says_every_word(&self, entry: &EntryCard, year: i32) -> bool {
        let year = year.to_string();
        NameFields::CANONICAL
            .iter()
            .flat_map(|f| entry.names.get(*f))
            .any(|form| form.words.iter().all(|w| *w == year || self.writes(w)))
    }

    /// The title's main names hold a word that a name of `entry` has and
    /// none of `other` does.
    fn says_a_word_only_of(&self, entry: &EntryCard, other: &EntryCard) -> bool {
        fn words(entry: &EntryCard) -> HashSet<&str> {
            NameFields::ALL
                .iter()
                .flat_map(|f| entry.names.get(*f))
                .flat_map(|form| form.words.iter().map(String::as_str))
                .collect()
        }
        words(entry)
            .difference(&words(other))
            .any(|w| self.writes(w))
    }

    /// The word is in one of the title's main names as written.
    fn writes(&self, word: &str) -> bool {
        self.exact
            .iter()
            .filter_map(|readings| readings.first())
            .any(|as_written| as_written.words.iter().any(|w| w == word))
    }

    /// The words by which a note carrying the name on finishes one of
    /// `entry`'s canonical names: the title's name says part of it, one
    /// note the rest, and no name of `other` holds a word of that note.
    /// A note naming an entry whole (`(Keroro Gunsou)` beside `KERORO`)
    /// finishes nothing: that is an alternate title, and notes naming an
    /// entry only break a tie for the target. Nor does a note listing
    /// both (`Arise Specials (Logicoma Beat & Another Mission)`, where
    /// `Logicoma Beat` is the target's). Only name fields both entries
    /// have are read, and a name's own season, part or format marker has
    /// to be stated, as for any name said in full.
    fn note_completes(&self, entry: &EntryCard, other: &EntryCard) -> Option<Vec<String>> {
        if self.continued.is_empty() {
            return None;
        }
        let others: HashSet<&str> = NameFields::ALL
            .iter()
            .flat_map(|f| other.names.get(*f))
            .flat_map(|form| form.latin.iter().map(String::as_str))
            .collect();
        let notes: Vec<&HashSet<String>> = self
            .continued
            .iter()
            .filter(|note| note.iter().all(|t| !others.contains(t.as_str())))
            .collect();
        if notes.is_empty() {
            return None;
        }
        NameFields::CANONICAL
            .into_iter()
            .filter(|f| other.names.has(*f))
            .flat_map(|f| entry.names.get(f))
            .filter(|form| {
                form.cjk.iter().all(|c| self.says_cjk(c))
                    && form.sequel_marker().is_none_or(|m| self.claims.states(m))
                    && (!form.format_word || self.claims.special || self.claims.movie)
            })
            .find_map(|form| {
                let (said, rest): (Vec<&String>, Vec<&String>) =
                    form.latin.iter().partition(|t| self.says_latin(t));
                let finished = !said.is_empty()
                    && !rest.is_empty()
                    && notes
                        .iter()
                        .any(|note| rest.iter().all(|t| note.contains(*t)));
                finished.then(|| rest.into_iter().cloned().collect())
            })
    }

    /// The show the title names when its name is the target's with the
    /// year left out, and goes on with words the target has no name for:
    /// `Pocket Monsters (Pokemon) - Full Diamond & Pearl` is not `Pocket
    /// Monsters (2023)`'s, whose year says the bare name is another
    /// show's. That show's name as the title writes it, and the words.
    ///
    /// A missing year alone proves nothing: groups leave it out of the
    /// target's own releases too. Nor do the words alone: they may be an
    /// arc of the target's or the release's own (`Full Original Series`).
    /// Not when the target goes by the bare name as well (a title the user
    /// gave it), nor when an entry in reach does and the numbers fit the
    /// target: the two are compared as any others then.
    fn carried_past_the_year(
        &self,
        franchise: &Franchise,
        names: &[&ExactName],
        t: &Evidence,
    ) -> Option<(String, Vec<String>)> {
        let target = franchise.target();
        let carried_on = self.carried_on.as_deref()?;
        let year = target.season_year?;
        let without_its_year = |name: &str| {
            target
                .exact_names
                .iter()
                .any(|own| own.strip_prefix(name) == Some(year.to_string().as_str()))
        };
        let writes_its_year = self
            .claims
            .year
            .is_some_and(|y| structure::year_fit(target, y) != Fit::No);
        let named = |e: &EntryCard| Self::is_exactly(names, e);
        let compared = t.fits.confirmed() && franchise.entries().iter().any(named);
        if writes_its_year
            || named(target)
            || compared
            || !self
                .exact
                .iter()
                .flatten()
                .any(|n| without_its_year(&n.name))
        {
            return None;
        }
        let words: Vec<String> = NameForm::of(carried_on)
            .latin
            .into_iter()
            .filter(|w| !PACK_WORDS.contains(&w.as_str()))
            .collect();
        let known = NameFields::ALL
            .iter()
            .flat_map(|f| target.names.get(*f))
            .any(|form| words.iter().any(|w| form.latin.contains(w)));
        (!words.is_empty() && !known).then(|| (format!("{} {carried_on}", self.name), words))
    }

    /// The title's name with the year it writes beside it, for a show the
    /// franchise has no entry of.
    fn dated_name(&self, year: i32) -> String {
        with_year(&self.name, year)
    }

    fn says_latin(&self, token: &str) -> bool {
        self.latin.contains(token)
            || self.numbers.contains(token.trim_start_matches('0'))
            || self.numbers.contains(token)
    }

    fn says_cjk(&self, run: &str) -> bool {
        self.cjk_text.contains(run)
    }

    /// Whether the notes say one of the entry's canonical names in full.
    fn notes_name(&self, entry: &EntryCard) -> bool {
        !self.notes.is_empty()
            && NameFields::CANONICAL
                .iter()
                .flat_map(|f| entry.names.get(*f))
                .any(|form| {
                    !form.is_empty()
                        && form.latin.iter().all(|t| self.notes_latin.contains(t))
                        && form
                            .cjk
                            .iter()
                            .all(|c| self.notes_text.contains(c.as_str()))
                })
    }
}

/// Whether `marks` is `full` with some marks left out.
fn dropped_from(marks: &str, full: &str) -> bool {
    let mut rest = full.chars();
    marks.chars().all(|m| rest.any(|f| f == m))
}

/// A main name as written, then without the volume it ends in, then,
/// where a season tag that says nothing the name needs stands in it
/// (`names::split_at_idle_tag`): with the title's year for the tag
/// (`Doraemon S01 (2005)`), without the tag (`Railgun T S01`, `JoJo's
/// Bizarre Adventure S01 - Stardust Crusaders`), each side of it (`Railgun
/// S S01 - Toaru Kagaku no Railgun S`), and the side before it without a
/// volume or episode numbers (`Railgun T 24 S01`), never without a year.
///
/// Extras a plus lists beside the season never get here: the parser takes
/// them out of the name (`Show S01 + OVA`, `Show + OVA S01`). Ones written
/// there without a plus (`Show S01 OVA`, `Show & OVA S01`) are the pack's or
/// all it holds, so the title may be the entry's titled `Show OVA` too.
fn exact_readings(name: &str, parsed: &ParsedTitle) -> Vec<ExactName> {
    let words = names::clean_words(name);
    let whole = names::before_volume(&words);
    let volume = &words[whole.len()..];
    let mut readings = vec![ExactName::new(&words, &[], false)];
    if !volume.is_empty() {
        readings.push(ExactName {
            past_volume: true,
            ..ExactName::new(whole, volume, false)
        });
    }
    if let Some((before, after)) = names::split_at_idle_tag(whole) {
        let extras_after = names::are_extras(after);
        let or_its_extras = extras_after
            || before.last().is_some_and(|w| names::is_extra(w))
                && names::joins_its_last_word(name);
        let after = if extras_after { &[] } else { after };
        let past_volume = !volume.is_empty();
        let mut past_tag = |name: &[String], left_out: &[String], past_volume| {
            readings.push(ExactName {
                past_volume,
                or_its_extras,
                ..ExactName::new(name, left_out, true)
            });
        };
        if let Some(year) = parsed.name_year {
            let dated = [before, &[year.to_string()]].concat();
            past_tag(&dated, after, past_volume);
        }
        past_tag(&[before, after].concat(), volume, past_volume);
        past_tag(before, after, past_volume);
        past_tag(after, before, past_volume);
        let mut name = names::before_volume(before);
        let past_volume = past_volume || name.len() < before.len();
        past_tag(name, &before[name.len()..], past_volume);
        while let [shorter @ .., number] = name
            && names::is_plain_number(number)
        {
            name = shorter;
            past_tag(name, &before[name.len()..], past_volume);
        }
    }
    readings.retain(|n| !n.name.is_empty());
    readings
}

/// What one entry's names and data say about the title.
struct Evidence<'a> {
    entry: &'a EntryCard,
    fits: Fits,
    /// X: the title's franchise words the entry's names hold.
    said: HashSet<String>,
    /// U: the fewest distinctive words of a canonical name the title
    /// leaves unsaid (`None`: no canonical name to judge). Markers are no
    /// words here.
    unsaid: Option<usize>,
    /// U counting an unstated season or part marker, and an unstated
    /// format word, as one more unsaid word each: `JUJUTSU KAISEN Season
    /// 3` and `HUNTER×HUNTER OVA` are not said in full by a title that
    /// names neither.
    unsaid_marked: Option<usize>,
    /// M: every Latin canonical name carries a season or part marker the
    /// title doesn't state.
    marked: bool,
    /// A Latin canonical name carries the marker the title states.
    names_stated_marker: bool,
}

impl<'a> Evidence<'a> {
    /// Against its own names, every field.
    fn own(entry: &'a EntryCard, view: &TitleView) -> Self {
        Self::with_fields(entry, view, |_| true)
    }

    /// A rival against the target: only the name fields the target has.
    fn against(entry: &'a EntryCard, target: &EntryCard, view: &TitleView) -> Self {
        Self::with_fields(entry, view, |f| target.names.has(f))
    }

    fn with_fields(entry: &'a EntryCard, view: &TitleView, keep: impl Fn(Field) -> bool) -> Self {
        let mut said = HashSet::new();
        for field in NameFields::ALL.into_iter().filter(|f| keep(*f)) {
            for form in entry.names.get(field) {
                said.extend(form.latin.iter().filter(|t| view.says_latin(t)).cloned());
                said.extend(form.cjk.iter().filter(|c| view.says_cjk(c)).cloned());
            }
        }
        let counts: Vec<(usize, usize)> = NameFields::CANONICAL
            .into_iter()
            .filter(|f| keep(*f))
            .flat_map(|f| entry.names.get(f))
            .filter_map(|form| {
                let u = unsaid_in(form, view)?;
                let marker = form.sequel_marker().is_some_and(|m| !view.claims.states(m));
                let format = form.format_word && !(view.claims.special || view.claims.movie);
                Some((u, u + usize::from(marker) + usize::from(format)))
            })
            .collect();
        let unsaid = counts.iter().map(|c| c.0).min();
        let unsaid_marked = counts.iter().map(|c| c.1).min();
        let latin_names: Vec<&NameForm> = [Field::Romaji, Field::English, Field::Alternates]
            .into_iter()
            .flat_map(|f| entry.names.get(f))
            .collect();
        let marked = !latin_names.is_empty()
            && latin_names
                .iter()
                .all(|form| form.sequel_marker().is_some_and(|m| !view.claims.states(m)));
        let names_stated_marker = latin_names
            .iter()
            .any(|form| form.sequel_marker().is_some_and(|m| view.claims.states(m)));
        Self {
            entry,
            fits: structure::fit(entry, &view.claims),
            said,
            unsaid,
            unsaid_marked,
            marked,
            names_stated_marker,
        }
    }

    /// Whether the title says one of this rival's canonical names in full
    /// with no word but those the target's names say too.
    fn said_in_the_words_of(&self, t: &Evidence, target: &EntryCard, view: &TitleView) -> bool {
        NameFields::CANONICAL
            .into_iter()
            .filter(|f| target.names.has(*f))
            .flat_map(|f| self.entry.names.get(f))
            .any(|form| {
                unsaid_in(form, view) == Some(0)
                    && form
                        .latin
                        .iter()
                        .chain(&form.cjk)
                        .all(|w| t.said.contains(w))
            })
    }
}

/// How many of a name's distinctive Latin words the title leaves unsaid.
/// CJK runs never count against a name, but a name whose CJK the title
/// doesn't hold can't be judged by its Latin words alone.
fn unsaid_in(form: &NameForm, view: &TitleView) -> Option<usize> {
    if form.is_empty() || form.cjk.iter().any(|c| !view.says_cjk(c)) {
        return None;
    }
    Some(form.latin.iter().filter(|t| !view.says_latin(t)).count())
}

/// The title's name can be exactly the target's and run on from the
/// rival's (`TitleView::names_past`). The name then says which of the
/// two it is, and two tiers stand down:
/// - `numbers_aside`: only numbers fail the target as well. Numbers
///   that fit the rival (an `S01` tag on `Railgun T`, on `Grand Blue
///   Season 3`) do not hand it the title by structure.
/// - `marker_in_name`: the marker the target's names carry is in the
///   title's name, whether or not the title states it as a season
///   (`[Mob Psycho 100 II]` in brackets, where a Roman numeral is no
///   season), so the marker tier has nothing to go on.
fn veto(
    t: &Evidence,
    r: &Evidence,
    numbers_aside: bool,
    marker_in_name: bool,
) -> Option<(Tier, String)> {
    let r_confirmed = r.fits.confirmed();
    if t.fits.incompatible() && r_confirmed && r.said.is_superset(&t.said) && !numbers_aside {
        let failed = t.fits.first_no().unwrap_or("claim");
        return Some((
            Tier::Structure,
            format!(
                "the title's {failed} fits {} and not the target",
                r.entry.title
            ),
        ));
    }
    if r.said.len() > t.said.len() && r.said.is_superset(&t.said) {
        let mut extra: Vec<&str> = r.said.difference(&t.said).map(String::as_str).collect();
        extra.sort_unstable();
        if r.unsaid_marked == Some(0) || extra.len() >= 2 {
            return Some((
                Tier::NamesMore,
                format!("{} also names {}", r.entry.title, extra.join(" ")),
            ));
        }
    }
    if r.said == t.said
        && r_confirmed
        && r.unsaid_marked == Some(0)
        && t.unsaid.is_some_and(|u| u > 0)
    {
        return Some((
            Tier::NamesFully,
            format!("the title says {} in full", r.entry.title),
        ));
    }
    if r.said == t.said
        && r_confirmed
        && r.unsaid.is_some()
        && r.unsaid == t.unsaid
        && t.marked
        && !r.marked
        && !marker_in_name
    {
        return Some((
            Tier::Marker,
            format!(
                "every name of the target carries a marker the title doesn't state; {} has none",
                r.entry.title
            ),
        ));
    }
    None
}

/// The show whose season the title is, when the target is an OVA or special
/// of several episodes beside it: `One Punch Man S01 (Season 1 + OVAs +
/// OAD)` is the show's, whatever extras it lists, and the import files its
/// episodes as the OVA's. The title has to say the show's name in full, and
/// nothing more of the target's: `Hellsing Ultimate S01` is the OVA of that
/// name. `None` for an entry TVDB counts as that season itself, and for a
/// film or one-episode entry, which `rss::WholeEntry` judges.
fn show_of_the_season<'f>(
    franchise: &'f Franchise,
    view: &TitleView,
    names: &[&ExactName],
    t: &Evidence,
) -> Option<&'f EntryCard> {
    let target = franchise.target();
    let claims = &view.claims;
    if target.is_series()
        || target.is_single_entry()
        || claims.special
        || claims.movie
        || !(claims.season.is_some() || claims.multi_season)
        // Neither a pack nor an episode is a title the parser made nothing
        // of (`(season 2) episode 22 OAD v2`).
        || !(claims.pack || claims.episodes.is_some())
        || target
            .seasons_in_a_pack()
            .iter()
            .any(|season| claims.seasons.contains(season))
    {
        return None;
    }
    // `Show OVA S01` is "Show (OVA)" by its whole name. `Show S01` is not
    // "Show" beside "Show (TV)".
    let is_its_own = |show: &EntryCard| {
        names.iter().any(|n| {
            n.is_a_title_of(target)
                && !n.is_a_title_of(show)
                && n.words.iter().any(|word| names::is_extra(word))
        })
    };
    franchise
        .entries()
        .iter()
        .filter(|e| e.is_series() && !is_its_own(e))
        .filter(|e| !TitleView::names_past(names, target, e))
        .filter(|e| {
            let show = Evidence::against(e, target, view);
            !show.said.is_empty()
                && show.unsaid_marked == Some(0)
                && show.said.is_superset(&t.said)
                && !show.fits.incompatible()
                // `Tokyo Babylon (1992) S01` beside "Tokyo BABYLON 2021".
                && !(t.fits.year == Some(Fit::Yes) && show.fits.year != Some(Fit::Yes))
        })
        .min_by_key(|e| !e.on_chain)
}

#[cfg(test)]
mod tests;
