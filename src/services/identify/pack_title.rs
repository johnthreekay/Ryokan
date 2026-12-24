//! Packs across entries: which entries an episode range runs through when
//! no single one holds it.
//!
//! An entry's numbers can overlap a range it has no part in: `Stardust
//! Crusaders (1-48)` is two cours of one TVDB season, and the six OVAs of
//! 1993 count from 1 as well. So the range is laid out in one numbering at
//! a time ([`runs`]), and the target is covered only when it is one of the
//! entries a layout goes through.
//!
//! - The numberings are the seasons along `SEQUEL` edges, a TVDB season or
//!   curated rule the entries share, and the own one of an entry with no
//!   count yet, when the title names it in full.
//! - A target in a layout is vetoed too when every entry of another says
//!   more of the title (the 2012 JoJo series, whose 26 the range overlaps).
//! - A layout through two entries or more counts as far as it goes:
//!   AniList's counts can be off, and Stone Ocean's later parts are ONAs
//!   nothing counts on to. With no layout at all, an entry the range reaches
//!   keeps `Spans`.
//! - Several seasons (`Season 1 + Season 2`) are another show's of the
//!   target's name when only that show has them all: the 1983 "Cat's Eye",
//!   for the one season of the remake.
//! - Specials (`S00E07-E12`) and an OVA under a pack that brings specials
//!   (`01-24 + OVA`) keep it too: their numbers are not laid out this way.

use std::cmp::Reverse;

use super::graph::{EntryCard, Franchise};
use super::shared::Shared;
use super::structure::{self, Fit};
use super::{Evidence, TitleView, names_as_well};

/// Whose episodes a pack across entries holds.
#[derive(Debug, Clone, Copy)]
pub(super) enum Pack<'a> {
    /// The target's among them.
    Spans,
    /// Others' only, from this entry on.
    Others(&'a EntryCard),
}

/// The pack across entries the title is: several seasons, or an episode
/// range no single entry holds that two or more entries' numberings
/// overlap. `None` for any other title. Several seasons that leave the
/// target's out are a pack of the others: `Mob Psycho 100 (Seasons 1-2)`
/// holds nothing of the third.
pub(super) fn of<'a>(
    franchise: &'a Franchise,
    view: &TitleView,
    t: &Evidence,
    all: &[Evidence],
) -> Option<Pack<'a>> {
    if view.claims.multi_season {
        if t.fits.season == Some(Fit::No) {
            return None;
        }
        let whose = whose_seasons(franchise, view, t, all);
        return Some(whose.map_or(Pack::Spans, Pack::Others));
    }
    let (first, last) = view.claims.episodes.filter(|(f, l)| l > f)?;
    if all.iter().any(|e| e.fits.episode == Some(Fit::Yes)) {
        return None;
    }
    let entries = franchise.entries();
    let overlaps = |e: &EntryCard| {
        structure::episode_frames(e)
            .iter()
            .any(|&(lo, hi)| lo <= last && hi.is_none_or(|hi| first <= hi))
    };
    if entries.iter().filter(|e| overlaps(e)).count() < 2 {
        return None;
    }

    // Specials are numbered on their own, over several entries' OVAs.
    if view.claims.special {
        return Some(Pack::Spans);
    }

    let runs = runs(franchise, view, all, (first, last));
    // `S01` is also what a group writes on every entry (`judge`).
    let later_season = view.claims.season.is_some_and(|s| s > 1);
    let ruled_out = |e: &Evidence| {
        later_season && e.fits.season == Some(Fit::No)
            || [e.fits.format, e.fits.final_season].contains(&Some(Fit::No))
    };
    // A run of other entries, each named by the title as well as the
    // target is. One with no episode count yet holds any range, so it has
    // to be said in full. A year is one entry's of the run.
    let others = |run: &[usize]| -> Option<Vec<Evidence<'a>>> {
        let run: Vec<Evidence> = run
            .iter()
            .map(|&i| Evidence::against(&entries[i], franchise.target(), view))
            .collect();
        let named = run.iter().all(|r| {
            r.entry.id != franchise.target().id
                && !ruled_out(r)
                && !r.said.is_empty()
                && r.said.is_superset(&t.said)
                && (r.entry.episodes.is_some() || r.unsaid_marked == Some(0))
        });
        let of_the_year = run.iter().any(|r| r.fits.year != Some(Fit::No));
        (named && of_the_year).then_some(run)
    };
    let named_more = |r: &Evidence| {
        r.said.len() > t.said.len() || r.names_stated_marker && !t.names_stated_marker
    };
    // The one the title says the most of: RSS hands it the release.
    let best = |runs: &[Vec<usize>], fits: &dyn Fn(&[Evidence]) -> bool| {
        runs.iter()
            .filter_map(|run| others(run))
            .filter(|run| fits(run))
            .min_by_key(|run| {
                let r = &run[0];
                let unsaid = r.unsaid_marked.unwrap_or(usize::MAX);
                (Reverse(r.said.len()), !r.names_stated_marker, unsaid)
            })
            .map(|run| Pack::Others(run[0].entry))
    };
    if let Some(pack) = best(&runs, &|run| run.iter().all(named_more)) {
        return Some(pack);
    }
    let brought = view.claims.brings_specials && structure::is_special_format(franchise.target());
    if !ruled_out(t) && (brought || runs.iter().any(|run| run.contains(&franchise.target))) {
        return Some(Pack::Spans);
    }
    if let Some(pack) = best(&runs, &|_| true) {
        return Some(pack);
    }
    // No layout where a count is off: whichever entries the range reaches.
    if !ruled_out(t) && overlaps(franchise.target()) {
        return Some(Pack::Spans);
    }
    let reached = (0..entries.len()).filter(|&i| overlaps(&entries[i]));
    best(&reached.map(|i| vec![i]).collect::<Vec<_>>(), &|_| true)
}

/// The first of the entries a pack of several seasons is of, when the
/// target's show lacks one of the seasons and another show, one the title
/// names as well as the target, has them all.
fn whose_seasons<'a>(
    franchise: &'a Franchise,
    view: &TitleView,
    t: &Evidence,
    all: &[Evidence],
) -> Option<&'a EntryCard> {
    let has = |e: &EntryCard, season: &i32| e.seasons_in_a_pack().contains(season);
    let (own, others): (Vec<_>, Vec<_>) = (franchise.entries().iter().zip(all))
        .partition(|(e, _)| e.on_chain || e.id == franchise.target().id);
    let seasons = &view.claims.seasons;
    if (seasons.iter()).all(|season| own.iter().any(|(e, _)| has(e, season))) {
        return None;
    }
    let named = |e: &Evidence| !e.said.is_empty() && e.said.is_superset(&t.said);
    let holders: Option<Vec<_>> = (seasons.iter())
        .map(|season| (others.iter()).find(|(e, said)| has(e, season) && named(said)))
        .collect();
    let holders = holders.filter(|held| held.iter().any(|(_, said)| names_as_well(t, said)))?;
    holders.first().map(|(e, _)| *e)
}

/// Every way to lay the range out over entries that follow each other in
/// one numbering, by the entries' places in the franchise: counted on
/// through the seasons, in a numbering entries share (`shared.rs`), or the
/// own one of an entry with no count, named in full. A range within an
/// entry's count never gets here.
fn runs(
    franchise: &Franchise,
    view: &TitleView,
    all: &[Evidence],
    (first, last): (i32, i32),
) -> Vec<Vec<usize>> {
    let entries = franchise.entries();
    let mut out = Vec::new();

    for (i, start) in entries.iter().enumerate() {
        let after: Vec<i64> = franchise
            .seasons_after(start)
            .iter()
            .map(|e| e.id)
            .collect();
        let frames = |j: usize| {
            let e = &entries[j];
            let counted = j == i || after.contains(&e.id);
            let before = e.frames.absolute;
            (counted && (before > 0 || e.is_series()))
                .then(|| (before + 1, e.episodes.map(|n| before + n)))
        };
        out.extend(lay_out(entries, Some(i), frames, (first, last)));
    }

    let mut numberings: Vec<Shared> = Vec::new();
    for span in entries.iter().flat_map(|e| &e.frames.spans) {
        if !numberings.contains(&span.shared) {
            numberings.push(span.shared);
        }
    }
    for numbering in numberings {
        let frames = |j: usize| {
            let span = entries[j].frames.spans.iter();
            let mut span = span.filter(|s| s.shared == numbering);
            span.next().map(|s| (s.first, s.last))
        };
        let Some(run) = lay_out(entries, None, frames, (first, last)) else {
            continue;
        };
        // `Show 01-24` is no third season's two cours.
        let said = match numbering {
            Shared::Season { season, .. } => match view.claims.season {
                Some(claimed) if claimed > 1 => claimed == season,
                _ => season == 1 || run.iter().any(|&j| all[j].unsaid_marked == Some(0)),
            },
            Shared::From(_) => true,
        };
        if said {
            out.push(run);
        }
    }

    let own = |i: &usize| entries[*i].episodes.is_none() && all[*i].unsaid_marked == Some(0);
    out.extend((0..entries.len()).filter(own).map(|i| vec![i]));
    out
}

/// The entries the range goes through, each starting where the one before
/// it ends, from `start` when given. `None` when that is a single entry,
/// which ends short. Two or more may: a count can be off, or a last entry
/// unknown.
fn lay_out(
    entries: &[EntryCard],
    start: Option<usize>,
    frame: impl Fn(usize) -> Option<(i32, Option<i32>)>,
    (first, last): (i32, i32),
) -> Option<Vec<usize>> {
    let holds =
        |j: usize| frame(j).is_some_and(|(lo, hi)| lo <= first && hi.is_none_or(|hi| first <= hi));
    let mut at = match start {
        Some(i) => holds(i).then_some(i)?,
        None => (0..entries.len()).find(|&j| holds(j))?,
    };
    let mut run = vec![at];
    while let Some(end) = frame(at)?.1.filter(|end| *end < last) {
        // A film between two seasons has the number the next one starts at.
        let next = (0..entries.len())
            .filter(|j| !run.contains(j) && frame(*j).is_some_and(|(lo, _)| lo == end + 1))
            .max_by_key(|&j| (entries[j].is_series(), entries[j].episodes));
        match next {
            Some(next) => at = next,
            None if run.len() > 1 => break,
            None => return None,
        }
        run.push(at);
    }
    Some(run)
}
