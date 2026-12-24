//! Entries whose episodes count through one numbering.
//!
//! AniList cuts a season into entries where TVDB and the release groups
//! count straight through it: `S4 - 12` is the first episode of DanMachi
//! IV's second cour, `Stardust Crusaders - 27` Egypt-hen's third. An
//! entry's other two ways of counting (its own from 1, and on from every
//! season before it) hold some of the same numbers, so a number under a
//! name the cours share has to be read in the numbering they share:
//! [`holder`] says whose it is.
//!
//! An entry that holds the number only by one of those other counts fails
//! its episode claim, and the holder vetoes. Limits:
//!
//! - It stands down when the title tells the entry apart from the holder
//!   (`told_apart`: a word, a stated part or season, `Cour 4 Episode 1`),
//!   when the title has only a name an earlier season shares and the
//!   number counts every season (`JoJo's Bizarre Adventure - 27` for
//!   Stardust Crusaders), when a number in the name is neither entry's
//!   (`Spy x Family 3 - 01`), and when a curated rule joins two whole
//!   seasons rather than two cours of one.
//! - A number no dash marks (`Hataraku Maou-sama!! 22`) is read as an
//!   episode only where it separates the target from another entry this
//!   way (`counted`).
//! - A cour with no episode count holds nothing. A first cour with an
//!   episode 0 holds 0 to 12: `Mushoku Tensei S2 - 13` is the second
//!   cour's first. Some groups count that episode 0 as 1, so a 13 marked
//!   `END` is not read as the second cour's (`The Cross - 13 END`).

use std::collections::HashMap;

use super::graph::{EntryCard, Franchise, FranchiseGraph, NameFields};
use super::structure::Fit;
use super::{Evidence, ExactName, Rival, Tier, TitleView, Verdict, unsaid_in};
use crate::services::anime_relations;

/// A numbering entries share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Shared {
    /// One season of a TVDB show.
    Season { tvdb_id: i64, season: i32 },
    /// On from this entry's own episodes, under its name (a curated
    /// rule).
    From(i64),
}

/// The numbers an entry's episodes have in a [`Shared`] numbering;
/// `last` is unknown when the count is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Span {
    pub shared: Shared,
    pub first: i32,
    pub last: Option<i32>,
}

impl Span {
    fn holds(&self, (first, last): (i32, i32)) -> bool {
        self.first <= first && self.last.is_some_and(|l| last <= l)
    }

    /// Both count in one numbering, one after the other.
    fn beside(&self, other: &Span) -> bool {
        let before = |a: &Span, b: &Span| a.last.is_some_and(|l| l < b.first);
        self.shared == other.shared && (before(self, other) || before(other, self))
    }
}

/// Every entry's spans, by entry.
pub(super) fn spans_of(graph: &FranchiseGraph) -> HashMap<i64, Vec<Span>> {
    let mut out: HashMap<i64, Vec<Span>> = HashMap::new();
    // Each rule source's own episodes end before the first entry its
    // rules count on to.
    let mut sources: HashMap<i64, i32> = HashMap::new();
    for node in &graph.nodes {
        let count = node.episodes.filter(|n| *n > 0);
        let mut rows = graph
            .tvdb
            .iter()
            .filter(|r| r.id == node.id && r.season > 0);
        // Not an entry TVDB cuts into several seasons: how much of it each
        // one holds is not in the data.
        if let (Some(row), None) = (rows.next(), rows.next())
            // -1: the season starts at an episode 0.
            && let Some(before) = row.episode_offset.filter(|o| *o >= -1)
        {
            out.entry(node.id).or_default().push(Span {
                shared: Shared::Season {
                    tvdb_id: row.tvdb_id,
                    season: row.season,
                },
                first: before + 1,
                last: count.map(|c| before + c),
            });
        }
        for rule in anime_relations::offsets_for(node.id, node.mal_id) {
            let source = graph.nodes.iter().find(|n| {
                n.id != node.id
                    && (Some(n.id) == rule.source.anilist
                        || n.mal_id.is_some() && n.mal_id == rule.source.mal)
            });
            let Some(source) = source.filter(|_| graph.rule_describes(node, rule)) else {
                continue;
            };
            out.entry(node.id).or_default().push(Span {
                shared: Shared::From(source.id),
                first: rule.episodes + 1,
                last: count.or(rule.dst_end).map(|c| rule.episodes + c),
            });
            // One episode more than come before the rule's first is an
            // episode 0: Mushoku Tensei II's 13 are 0 to 12, and 13 is the
            // next cour's.
            let last = match source.episodes.unwrap_or(0) {
                count if count == rule.episodes + 1 => rule.episodes,
                count => count.max(rule.episodes),
            };
            sources
                .entry(source.id)
                .and_modify(|l| *l = last.min(*l))
                .or_insert(last);
        }
    }
    for (id, last) in sources {
        out.entry(id).or_default().push(Span {
            shared: Shared::From(id),
            first: 1,
            last: Some(last),
        });
    }
    out
}

/// The entry that counts on from the target's last episode in a numbering
/// the two share and ends at `last`: Egypt-hen for the 48 of Stardust
/// Crusaders, 24 of them the target's. By its place in the franchise.
pub(super) fn ends_after_target(franchise: &Franchise, last: i32) -> Option<usize> {
    let target = franchise.target();
    let count = target.episodes?;
    let from_one = |shared: Shared| {
        target
            .frames
            .spans
            .iter()
            .any(|own| own.shared == shared && own.first == 1)
    };
    franchise.entries().iter().position(|e| {
        e.id != target.id
            && e.frames.spans.iter().any(|theirs| {
                theirs.first == count + 1 && theirs.last == Some(last) && from_one(theirs.shared)
            })
    })
}

/// [`holder`] for every entry, by its place in the franchise.
pub(super) fn holders(
    franchise: &Franchise,
    view: &TitleView,
    all: &[Evidence],
) -> Vec<Option<usize>> {
    let names = view.exact_in(franchise);
    (0..all.len())
        .map(|i| holder(franchise, view, &names, all, i))
        .collect()
}

/// The veto of `rival`, or under a name it shares with another entry, of
/// the one whose episode the title's number is: RSS hands the release to
/// the entry a veto names.
pub(super) fn rival(
    franchise: &Franchise,
    holders: &[Option<usize>],
    rival: &EntryCard,
    tier: Tier,
    reason: String,
) -> Verdict {
    let entries = franchise.entries();
    let owner = entries
        .iter()
        .position(|e| e.id == rival.id)
        .and_then(|i| holders[i])
        .filter(|i| *i != franchise.target)
        .map_or(rival, |i| &entries[i]);
    Verdict::Rival(Rival {
        entry: Some(owner.id),
        title: owner.title.clone(),
        tier,
        reason,
    })
}

/// The view with a number no dash or word marks as an episode read as
/// one: `Hataraku Maou-sama!! 22` is the second cour's where 22 is one of
/// its numbers in the season it shares with the first. `None` when the
/// number doesn't tell the target from another entry that way, or is part
/// of a name (`Mob Psycho 100`, a sequel's `2`).
pub(super) fn counted(franchise: &Franchise, view: &TitleView) -> Option<TitleView> {
    let number = view.lone_number?;
    if view.claims.episodes.is_some() || franchise.entries().iter().any(|e| in_a_name(e, number)) {
        return None;
    }
    let mut counted = view.clone();
    counted.claims.episodes = Some((number, number));
    let all: Vec<Evidence> = franchise
        .entries()
        .iter()
        .map(|e| Evidence::own(e, &counted))
        .collect();
    let holders = holders(franchise, &counted, &all);
    (holders[franchise.target].is_some() || holders.contains(&Some(franchise.target)))
        .then_some(counted)
}

fn in_a_name(entry: &EntryCard, number: i32) -> bool {
    let digits = number.to_string();
    NameFields::ALL
        .iter()
        .flat_map(|f| entry.names.get(*f))
        .any(|form| {
            [form.season, form.part, form.sequence].contains(&Some(number))
                || form.latin.contains(&digits)
        })
}

/// The entry whose episode the title's number is, when entry `i` holds
/// the number only by another way of counting than the one the two share.
/// `None` when nothing says so, or when the title tells entry `i` apart
/// (`S4 Part 2 - 05` is the second cour's own fifth).
fn holder(
    franchise: &Franchise,
    view: &TitleView,
    names: &[&ExactName],
    all: &[Evidence],
    i: usize,
) -> Option<usize> {
    let numbers = view.claims.episodes?;
    let entries = franchise.entries();
    let entry = &entries[i];
    let spans: Vec<&Span> = entry
        .frames
        .spans
        .iter()
        .filter(|span| match span.shared {
            Shared::Season { season, .. } => view.claims.season.is_none_or(|s| s == season),
            // Only a title that carries the source's name counts from it.
            Shared::From(source) => {
                source == entry.id
                    || all
                        .iter()
                        .any(|s| s.entry.id == source && carries_name(s, entry, view))
            }
        })
        .collect();
    if spans.is_empty()
        || spans.iter().any(|span| span.holds(numbers))
        || counts_every_season(franchise, view, &all[i], numbers)
    {
        return None;
    }
    // With an episode 0 counted as 1, the entry's last has the number of the
    // next one's first: `The Cross - 13 END` is no first.
    let finale =
        view.claims.finale && [entry.episodes, entry.counted_with_zero].contains(&Some(numbers.1));
    entries.iter().enumerate().position(|(j, other)| {
        j != i
            && all[j].fits.confirmed()
            && spans.iter().any(|span| {
                other.frames.spans.iter().any(|theirs| {
                    theirs.holds(numbers)
                        && !(finale && theirs.first == numbers.1)
                        && theirs.beside(span)
                        && one_season(span, theirs, entry, other)
                        && !names_another(view, entry, other)
                        && !told_apart(view, names, entry, other, theirs.first < span.first)
                })
            })
    })
}

/// Whether the two entries are parts of one season. A TVDB season says
/// so itself. A curated rule also joins whole seasons, whose releases
/// number each from 1 or count every season, so it takes the entries' own
/// seasons: one in common to read a number as the earlier entry's, no
/// contradiction to read it as the later one's.
fn one_season(span: &Span, theirs: &Span, entry: &EntryCard, other: &EntryCard) -> bool {
    if matches!(span.shared, Shared::Season { .. }) {
        return true;
    }
    let common = entry.seasons.iter().any(|s| other.seasons.contains(s));
    let unknown = entry.seasons.is_empty() || other.seasons.is_empty();
    common || unknown && theirs.first > span.first
}

/// Whether the title carries `source`'s name as much as `entry`'s, and
/// claims nothing but a number that rules `source` out.
fn carries_name(source: &Evidence, entry: &EntryCard, view: &TitleView) -> bool {
    let fits = &source.fits;
    [fits.season, fits.part, fits.year, fits.format]
        .iter()
        .all(|f| *f != Some(Fit::No))
        && Evidence::against(source.entry, entry, view)
            .said
            .is_superset(&Evidence::against(entry, source.entry, view).said)
}

/// Whether the number is one that counts every season before the entry:
/// the title names no season and carries the franchise's name, which an
/// earlier entry has as well, and not the entry's own (`JoJo's Bizarre
/// Adventure - 27` for Stardust Crusaders).
fn counts_every_season(
    franchise: &Franchise,
    view: &TitleView,
    evidence: &Evidence,
    (first, last): (i32, i32),
) -> bool {
    let entry = evidence.entry;
    let before = entry.frames.absolute;
    before > 0
        && first > before
        && entry.episodes.is_none_or(|count| last <= before + count)
        && view.claims.season.is_none()
        && evidence.unsaid_marked != Some(0)
        && franchise.entries().iter().any(|earlier| {
            earlier.id != entry.id
                && earlier.is_tv()
                && earlier.frames.absolute < before
                && !shares_a_numbering(earlier, entry)
                && Evidence::against(earlier, entry, view)
                    .said
                    .is_superset(&Evidence::against(entry, earlier, view).said)
        })
}

fn shares_a_numbering(a: &EntryCard, b: &EntryCard) -> bool {
    let theirs = &b.frames.spans;
    a.frames
        .spans
        .iter()
        .any(|s| theirs.iter().any(|o| o.shared == s.shared))
}

/// Whether the title's name has a number neither entry's names do: the
/// `3` of `Spy x Family 3 - 01`, a season the parser doesn't read as one.
fn names_another(view: &TitleView, entry: &EntryCard, other: &EntryCard) -> bool {
    view.numbers
        .iter()
        .filter_map(|n| n.parse::<i32>().ok())
        .filter(|n| Some(*n) != view.lone_number)
        .any(|n| !in_a_name(entry, n) && !in_a_name(other, n))
}

/// Whether the title says it is `entry` and not `other`: a word, a
/// season or part marker, or a name that runs on from `other`'s; for the
/// later of the two (`after`), also its name in the notes or a note that
/// finishes it.
fn told_apart(
    view: &TitleView,
    names: &[&ExactName],
    entry: &EntryCard,
    other: &EntryCard,
    after: bool,
) -> bool {
    let ours = Evidence::against(entry, other, view).said;
    // Named by a field `other`'s data lacks: only a season tag says that
    // the number is one of the season both are in.
    if ours.is_empty() && view.claims.season.is_none() {
        return true;
    }
    let theirs = Evidence::against(other, entry, view).said;
    !ours.is_subset(&theirs)
        || [view.claims.part, view.part_word]
            .iter()
            .flatten()
            .any(|p| part_of(entry, *p) && !part_of(other, *p))
        || states_marker_of(view, entry, other)
        || TitleView::names_past(names, entry, other)
        || after
            && (view.notes_name(entry) && !view.notes_name(other)
                || view.note_completes(entry, other).is_some())
}

fn part_of(entry: &EntryCard, part: i32) -> bool {
    NameFields::ALL
        .iter()
        .flat_map(|f| entry.names.get(*f))
        .any(|form| form.part == Some(part))
}

/// Whether the title says one of `entry`'s names in full, its season and
/// part markers included, and no name of `other` has those markers:
/// `Stardust Crusaders S2 - 05` is AniList's synonym "Stardust Crusaders
/// 2nd Season", Egypt-hen's. A number left in the name can be the season
/// (`White Album 2 - 07`).
fn states_marker_of(view: &TitleView, entry: &EntryCard, other: &EntryCard) -> bool {
    let forms = |e: &EntryCard| {
        NameFields::ALL
            .iter()
            .flat_map(|f| e.names.get(*f))
            .cloned()
            .collect::<Vec<_>>()
    };
    let theirs = forms(other);
    forms(entry).iter().any(|form| {
        form.sequel_marker().is_some()
            && form.season.is_none_or(|s| {
                view.claims.season == Some(s)
                    || view.claims.season.is_none() && view.numbers.contains(&s.to_string())
            })
            && form.part.is_none_or(|p| view.claims.part == Some(p))
            && unsaid_in(form, view) == Some(0)
            && !theirs.iter().any(|t| {
                (form.season.is_none() || t.season == form.season)
                    && (form.part.is_none() || t.part == form.part)
            })
    })
}
