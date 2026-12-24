//! Which entries a request for seasons of a TVDB show is about, and which
//! of their episodes.
//!
//! Seerr names the show by its TVDB id and the seasons by number, and does
//! not say whose numbers they are. They are TMDB's, unless its metadata
//! provider was switched to TheTVDB (Settings → Connections → Season
//! numbers says which). The two sites cut a long show differently: Bleach
//! is one season of 366 episodes on TMDB and sixteen on TVDB, so "season 2"
//! is Thousand-Year Blood War on the one and episodes 21 to 41 of the
//! first series on the other.
//!
//! - The seasons are read from each entry's own record (`anilist:<id>`),
//!   the only ones that say which of its episodes sit where.
//! - TMDB's numbers need the TMDB show behind the TVDB id. It is taken
//!   only when each is the other's best match and nothing says their first
//!   seasons begin with different entries ([`SeasonIndex::linked_show`]).
//!   Otherwise the season is TVDB's, and so are its episodes.
//! - A season can be part of an entry (One Piece is one entry and 23
//!   seasons, and one of its episodes is a special on TVDB). The part goes
//!   with the entry ([`AskedEpisodes`]), so the rest of it isn't monitored.

use std::collections::{HashMap, HashSet};

use super::{
    AnimeIds, CACHE, MappingCache, lookup_show, lookup_show_seasons, parse_provider_id,
    parse_show_id,
};

/// Whose season numbers a request carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SeasonNumbers {
    Tmdb,
    Tvdb,
}

impl SeasonNumbers {
    pub const ALL: [Self; 2] = [Self::Tmdb, Self::Tvdb];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tmdb => "tmdb",
            Self::Tvdb => "tvdb",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|n| n.as_str() == slug.trim())
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Tmdb => "TMDB",
            Self::Tvdb => "TheTVDB",
        }
    }
}

/// Some of an entry's episodes, in its own numbers: ranges in order, the
/// last one open (`None`) when the episodes still to come are among them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodePart {
    ranges: Vec<(i32, Option<i32>)>,
}

impl EpisodePart {
    pub fn new(ranges: Vec<(i32, Option<i32>)>) -> Self {
        Self { ranges }
    }

    pub fn contains(&self, episode: i32) -> bool {
        self.ranges
            .iter()
            .any(|&(first, last)| first <= episode && last.is_none_or(|last| episode <= last))
    }

    /// Whether every episode after [`Self::last_bound`] is in it.
    pub fn takes_later(&self) -> bool {
        self.ranges.iter().any(|(_, last)| last.is_none())
    }

    /// The last episode number it names.
    pub fn last_bound(&self) -> i32 {
        self.ranges
            .iter()
            .map(|&(first, last)| last.unwrap_or(first))
            .max()
            .unwrap_or(0)
    }
}

/// Which episodes of an entry a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskedEpisodes {
    All,
    Part(EpisodePart),
    /// The entry is meant, and nothing says which of its episodes. Not the
    /// same as all of them: it is no reason to monitor more of a series
    /// than an earlier request asked for.
    Unknown,
}

/// An entry the requested seasons cover.
#[derive(Debug, Clone)]
pub struct RequestedEntry {
    pub ids: AnimeIds,
    /// The lowest requested season it was found under.
    pub season: i32,
    pub episodes: AskedEpisodes,
}

/// What a request's seasons resolve to.
#[derive(Debug, Default)]
pub struct RequestedSeasons {
    pub entries: Vec<RequestedEntry>,
    /// Seasons the mappings lack.
    pub unmapped: Vec<i32>,
    /// Seasons asked for by TMDB's numbers that only TVDB has, with
    /// entries TMDB files under another season: a sign that the numbers
    /// are TVDB's.
    pub read_as_tvdb: Vec<i32>,
}

/// The entries that `seasons` of a TVDB show cover.
pub async fn entries_of_seasons(
    tvdb_id: i64,
    seasons: &[i32],
    numbers: SeasonNumbers,
) -> RequestedSeasons {
    let cache = CACHE.read().await;
    match cache.as_ref() {
        Some(c) => resolve(&c.data, tvdb_id, seasons, numbers),
        None => RequestedSeasons::default(),
    }
}

/// Every season number of a TVDB show that can be asked for: TVDB's own,
/// and TMDB's when its show is known. In order, 0 for the Specials.
pub async fn season_numbers(tvdb_id: i64) -> Vec<i32> {
    let cache = CACHE.read().await;
    let Some(c) = cache.as_ref() else {
        return Vec::new();
    };
    let index = &c.data.seasons;
    let mut numbers: Vec<i32> = lookup_show_seasons(&c.data.tvdb_to_anime, tvdb_id)
        .into_iter()
        .map(|(season, _)| season)
        .collect();
    if let Some(&show) = index.tmdb_show.get(&tvdb_id) {
        numbers.extend(index.regular_seasons((SeasonNumbers::Tmdb, show)));
    }
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

/// A show in one of the two numberings.
type Show = (SeasonNumbers, i64);

/// A run of an entry's episodes that sit in one season.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Run {
    show: Show,
    season: i32,
    first: i32,
    /// `None` when it goes on (`"1156-"`).
    last: Option<i32>,
    /// The season's episode number of `first`.
    at: i32,
}

impl Run {
    fn holds(&self, episode: i32) -> bool {
        self.first <= episode && self.last.is_none_or(|last| episode <= last)
    }
}

/// Where a requested season has an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In this season of a show, as the entry's own record has it.
    Season(Show, i32),
    /// Under the Specials.
    Specials,
    /// It is the season, whatever its record numbers.
    Whole,
    /// Only in the table of a season's entries, which has no episodes.
    Listed,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Entry {
    mal_id: Option<i64>,
    runs: Vec<Run>,
}

impl Entry {
    fn on(&self, numbers: SeasonNumbers) -> bool {
        self.runs.iter().any(|r| r.show.0 == numbers)
    }

    fn in_regular_season_on(&self, numbers: SeasonNumbers) -> bool {
        self.runs
            .iter()
            .any(|r| r.show.0 == numbers && r.season > 0)
    }

    fn in_season(&self, show: Show, season: i32) -> bool {
        self.runs
            .iter()
            .any(|r| r.show == show && r.season == season)
    }
}

/// Where each AniList entry's episodes sit on TMDB and TVDB.
#[derive(Debug, Default)]
#[cfg_attr(test, derive(PartialEq))]
pub(super) struct SeasonIndex {
    /// By AniList id.
    entries: HashMap<i64, Entry>,
    /// The entries with a run in a regular season of the show.
    shows: HashMap<Show, Vec<i64>>,
    /// TVDB show → the TMDB show it is ([`Self::linked_show`]).
    tmdb_show: HashMap<i64, i64>,
}

impl SeasonIndex {
    /// Read one top-level record of the mappings. Only an entry's own says
    /// anything here.
    pub(super) fn add(
        &mut self,
        source_key: &str,
        targets: &serde_json::Map<String, serde_json::Value>,
    ) {
        let Some(anilist_id) = parse_provider_id(source_key, "anilist") else {
            return;
        };
        let mut mal_ids: Vec<i64> = targets
            .keys()
            .filter_map(|key| parse_provider_id(key, "mal"))
            .collect();
        let mut runs: Vec<Run> = Vec::new();
        for (key, ranges) in targets {
            let (numbers, (show, season)) = if let Some(id) = parse_show_id(key, "tmdb_show") {
                (SeasonNumbers::Tmdb, id)
            } else if let Some(id) = parse_show_id(key, "tvdb_show") {
                (SeasonNumbers::Tvdb, id)
            } else {
                continue;
            };
            for (own, theirs) in ranges.as_object().into_iter().flatten() {
                let (Some((first, last)), Some(at)) = (
                    parse_own_range(own),
                    theirs.as_str().and_then(leading_number),
                ) else {
                    continue;
                };
                runs.push(Run {
                    show: (numbers, show),
                    season,
                    first,
                    last,
                    at,
                });
            }
        }
        runs.sort_by_key(|r| (r.first, r.season));
        for run in runs.iter().filter(|r| r.season > 0) {
            let entries = self.shows.entry(run.show).or_default();
            if !entries.contains(&anilist_id) {
                entries.push(anilist_id);
            }
        }
        self.entries.insert(
            anilist_id,
            Entry {
                // Several: AniList has as one what MAL splits, and none of
                // them is the entry.
                mal_id: mal_ids.pop().filter(|_| mal_ids.is_empty()),
                runs,
            },
        );
    }

    /// Number these entries as `CacheBuilder::leave_out_episode_zero` does,
    /// from their episode 1: the episode 0 that AniList counts before it is
    /// none of the entry's, so a request for the Specials doesn't mean
    /// episode 1.
    pub(super) fn leave_out_episode_zero(&mut self, entries: impl Iterator<Item = i64>) {
        for id in entries {
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            entry.runs.retain_mut(|run| {
                if run.first > 1 {
                    run.first -= 1;
                } else {
                    run.at += 1;
                }
                run.last = run.last.map(|last| last - 1);
                run.last.is_none_or(|last| last >= run.first)
            });
        }
    }

    /// Whether the entry's own record puts any of it under Specials.
    pub(super) fn has_specials(&self, anilist_id: i64) -> bool {
        let entry = self.entries.get(&anilist_id);
        entry.is_some_and(|e| e.runs.iter().any(|r| r.season == 0))
    }

    /// Pair the shows, once every record is in.
    pub(super) fn finish(mut self) -> Self {
        for entries in self.shows.values_mut() {
            entries.sort_unstable();
        }
        self.tmdb_show = self
            .shows
            .keys()
            .filter_map(|&show| match show {
                (SeasonNumbers::Tvdb, tvdb) => Some((tvdb, self.linked_show(tvdb)?)),
                (SeasonNumbers::Tmdb, _) => None,
            })
            .collect();
        self
    }

    /// The TMDB show a TVDB show is, when that is beyond doubt.
    ///
    /// The mappings pair entries, not shows, so it is the TMDB show that
    /// shares the most entries, if the TVDB show is also that one's best
    /// match. The two can still count from different shows (one site keeps
    /// a remake as season 2, the other as its own show), and then one
    /// number means two things: they have to begin with the same entry, or
    /// where only one names its first, the other must not begin a later
    /// season with it.
    fn linked_show(&self, tvdb: i64) -> Option<i64> {
        let tvdb = (SeasonNumbers::Tvdb, tvdb);
        let tmdb = self.best_match(tvdb, SeasonNumbers::Tmdb)?;
        if self.best_match(tmdb, SeasonNumbers::Tvdb)? != tvdb {
            return None;
        }
        let begins_later_season = |show: Show, entries: &HashSet<i64>| {
            entries.iter().any(|id| {
                self.entries[id]
                    .runs
                    .iter()
                    .any(|r| r.show == show && r.season > 1 && r.first == 1)
            })
        };
        let (on_tvdb, on_tmdb) = (self.first_entries(tvdb), self.first_entries(tmdb));
        let same = match (on_tvdb.is_empty(), on_tmdb.is_empty()) {
            (false, false) => !on_tvdb.is_disjoint(&on_tmdb),
            (false, true) => !begins_later_season(tmdb, &on_tvdb),
            (true, false) => !begins_later_season(tvdb, &on_tmdb),
            (true, true) => false,
        };
        same.then_some(tmdb.1)
    }

    /// The show in the other numbering that shares the most entries with
    /// `show`, `None` on a tie.
    fn best_match(&self, show: Show, other: SeasonNumbers) -> Option<Show> {
        let mut shared: HashMap<Show, HashSet<i64>> = HashMap::new();
        for id in self.shows.get(&show)? {
            for run in &self.entries[id].runs {
                if run.show.0 == other && run.season > 0 {
                    shared.entry(run.show).or_default().insert(*id);
                }
            }
        }
        let most = shared.values().map(HashSet::len).max()?;
        let mut best = shared.iter().filter(|(_, ids)| ids.len() == most);
        match (best.next(), best.next()) {
            (Some((&show, _)), None) => Some(show),
            _ => None,
        }
    }

    /// The entries season 1 begins with (S01E01).
    fn first_entries(&self, show: Show) -> HashSet<i64> {
        let begins = |r: &Run| r.show == show && r.season == 1 && r.at == 1;
        self.shows
            .get(&show)
            .into_iter()
            .flatten()
            .copied()
            .filter(|id| self.entries[id].runs.iter().any(begins))
            .collect()
    }

    fn regular_seasons(&self, show: Show) -> impl Iterator<Item = i32> {
        self.shows
            .get(&show)
            .into_iter()
            .flatten()
            .flat_map(|id| &self.entries[id].runs)
            .filter(move |r| r.show == show && r.season > 0)
            .map(|r| r.season)
    }

    fn in_season(&self, show: Show, season: i32) -> Vec<i64> {
        self.shows
            .get(&show)
            .into_iter()
            .flatten()
            .copied()
            .filter(|id| self.entries[id].in_season(show, season))
            .collect()
    }

    fn ids(&self, anilist_id: i64) -> AnimeIds {
        AnimeIds {
            anilist_id: Some(anilist_id),
            mal_id: self.entries.get(&anilist_id).and_then(|e| e.mal_id),
        }
    }

    /// The entries of one season and where it has them. `listed` is what
    /// the table that has no episode numbers says.
    fn season(
        &self,
        tvdb_id: i64,
        season: i32,
        numbers: SeasonNumbers,
        listed: Vec<AnimeIds>,
    ) -> Vec<(AnimeIds, Place)> {
        let all_at = |ids: Vec<AnimeIds>, place| ids.into_iter().map(|ids| (ids, place)).collect();
        // The Specials are the same season on both sites.
        if season <= 0 {
            return all_at(listed, Place::Specials);
        }
        let tvdb = (SeasonNumbers::Tvdb, tvdb_id);
        let tmdb = self
            .tmdb_show
            .get(&tvdb_id)
            .map(|show| (SeasonNumbers::Tmdb, *show));
        let on_tvdb = self.in_season(tvdb, season);
        let on_tmdb = tmdb.map_or_else(Vec::new, |show| self.in_season(show, season));
        // An entry whose own record names no show (a second cour the
        // mappings only list beside the first) is in no numbering.
        let unplaced: Vec<AnimeIds> = listed
            .iter()
            .filter(|ids| {
                ids.anilist_id
                    .is_some_and(|al| self.entries.get(&al).is_none_or(|e| e.runs.is_empty()))
            })
            .cloned()
            .collect();

        let by_tmdb = || {
            let show = tmdb.filter(|_| !on_tmdb.is_empty())?;
            let mut found: Vec<_> = on_tmdb
                .iter()
                .map(|&al| (self.ids(al), Place::Season(show, season)))
                .collect();
            // TVDB's season of the same number is the same season when it
            // shares an entry with TMDB's. It then adds what TMDB places
            // nowhere. When TMDB's first season doesn't begin at episode
            // 1, that beginning is TVDB's first season, whole, even where
            // TMDB files it under the Specials.
            let gap = season == 1 && self.first_entries(show).is_empty();
            let place = match gap {
                true => Place::Whole,
                false => Place::Season(tvdb, season),
            };
            if season == 1 || on_tvdb.iter().any(|al| on_tmdb.contains(al)) {
                let elsewhere = |entry: &Entry| match gap {
                    true => entry.in_regular_season_on(SeasonNumbers::Tmdb),
                    false => entry.on(SeasonNumbers::Tmdb),
                };
                found.extend(
                    on_tvdb
                        .iter()
                        .filter(|al| !on_tmdb.contains(al) && !elsewhere(&self.entries[al]))
                        .map(|&al| (self.ids(al), place)),
                );
                found.extend(unplaced.iter().map(|ids| (ids.clone(), Place::Listed)));
            }
            Some(found)
        };
        let by_tvdb = || {
            if on_tvdb.is_empty() {
                return None;
            }
            let place = Place::Season(tvdb, season);
            let placed = on_tvdb.iter().map(|&al| (self.ids(al), place));
            let unplaced = unplaced.iter().map(|ids| (ids.clone(), Place::Listed));
            Some(placed.chain(unplaced).collect())
        };
        let found = match numbers {
            SeasonNumbers::Tvdb => by_tvdb().or_else(by_tmdb),
            SeasonNumbers::Tmdb if tmdb.is_some() => by_tmdb().or_else(by_tvdb),
            // Which TMDB show it is isn't known.
            SeasonNumbers::Tmdb => None,
        };
        // Looked up as TVDB's season, so of an entry TVDB has there it is
        // that season's episodes, not every one. One that TMDB cuts too, on
        // a show that may be another, stays without an answer.
        found.unwrap_or_else(|| {
            let with_place = |ids: AnimeIds| {
                let there = ids.anilist_id.is_some_and(|al| {
                    on_tvdb.contains(&al)
                        && !self.entries[&al].in_regular_season_on(SeasonNumbers::Tmdb)
                });
                let place = match there {
                    true => Place::Season(tvdb, season),
                    false => Place::Listed,
                };
                (ids, place)
            };
            listed.into_iter().map(with_place).collect()
        })
    }

    /// Which episodes of an entry a request asks for that found it at
    /// `places`.
    fn asked(&self, anilist_id: Option<i64>, places: &[Place]) -> AskedEpisodes {
        let entry = anilist_id.and_then(|al| self.entries.get(&al));
        match entry {
            _ if places.contains(&Place::Whole) => AskedEpisodes::All,
            Some(entry) if !places.contains(&Place::Listed) => entry.asked(places),
            Some(entry) if entry.is_one_season() => AskedEpisodes::All,
            _ => AskedEpisodes::Unknown,
        }
    }
}

impl Entry {
    /// Whether neither site cuts it into several seasons: whichever one is
    /// asked for, it is all of the entry.
    fn is_one_season(&self) -> bool {
        SeasonNumbers::ALL.iter().all(|numbers| {
            let of_site = |r: &&Run| r.show.0 == *numbers && r.season > 0;
            let mut seasons = self.runs.iter().filter(of_site);
            seasons.next().is_none_or(|first| {
                seasons.all(|r| r.show == first.show && r.season == first.season)
            })
        })
    }

    /// The episodes that the seasons in `places` hold.
    ///
    /// Every episode counts, also one the mappings leave out: it goes with
    /// the run before it (a season's last episodes, announced later), or
    /// with the first run. A run under Specials is no season of its own
    /// here, or an episode 0 would make a part of nearly every show.
    ///
    /// A request for the Specials is for exactly the episodes there. An
    /// entry with no others is one, whole.
    fn asked(&self, places: &[Place]) -> AskedEpisodes {
        let runs: Vec<&Run> = self.runs.iter().filter(|r| r.season > 0).collect();
        if runs.is_empty() {
            return AskedEpisodes::All;
        }
        let in_season = |episode: i32, show: Show, season: i32| {
            let runs = || runs.iter().filter(move |r| r.show.0 == show.0);
            let is = |r: &&&Run| r.show == show && r.season == season;
            if runs().any(|r| r.holds(episode)) {
                return runs().filter(|r| r.holds(episode)).any(|r| is(&r));
            }
            let before = runs().filter_map(|r| r.last.filter(|last| *last < episode));
            match before.max() {
                Some(end) => runs().filter(|r| r.last == Some(end)).any(|r| is(&r)),
                None => runs().next().is_some_and(|r| is(&r)),
            }
        };
        let special = |episode: i32| {
            let mut specials = self.runs.iter().filter(|r| r.season == 0);
            specials.any(|r| r.holds(episode))
        };
        let wanted = |episode: i32| {
            places.iter().any(|place| match *place {
                Place::Season(show, season) => in_season(episode, show, season),
                Place::Specials => special(episode),
                Place::Whole | Place::Listed => false,
            })
        };
        // Past the last number any run names, every episode is alike.
        let bound = self
            .runs
            .iter()
            .map(|r| r.last.unwrap_or(r.first))
            .max()
            .unwrap_or(0);
        if (1..=bound).all(wanted) {
            return AskedEpisodes::All;
        }
        let mut ranges: Vec<(i32, Option<i32>)> = Vec::new();
        for episode in (1..=bound + 1).filter(|n| wanted(*n)) {
            match ranges.last_mut() {
                Some((_, Some(last))) if *last == episode - 1 => *last = episode,
                _ => ranges.push((episode, Some(episode))),
            }
        }
        match ranges.last_mut() {
            // Under Specials, and its record doesn't number it there.
            None => return AskedEpisodes::Unknown,
            Some((_, last)) => *last = last.filter(|last| *last <= bound),
        }
        AskedEpisodes::Part(EpisodePart { ranges })
    }
}

fn resolve(
    data: &MappingCache,
    tvdb_id: i64,
    seasons: &[i32],
    numbers: SeasonNumbers,
) -> RequestedSeasons {
    let index = &data.seasons;
    let mut out = RequestedSeasons::default();
    // Where each of `out.entries` was found.
    let mut places: Vec<Vec<Place>> = Vec::new();
    for &season in seasons {
        let listed = lookup_show(&data.tvdb_to_anime, tvdb_id, Some(season));
        let found = index.season(tvdb_id, season, numbers, listed);
        if found.is_empty() {
            out.unmapped.push(season);
        }
        let moved = |(ids, place): &(AnimeIds, Place)| {
            matches!(place, Place::Season((SeasonNumbers::Tvdb, _), _))
                && ids
                    .anilist_id
                    .and_then(|al| index.entries.get(&al))
                    .is_some_and(|e| e.in_regular_season_on(SeasonNumbers::Tmdb))
        };
        // Only where TMDB's own seasons are known.
        let tmdb_known = index.tmdb_show.contains_key(&tvdb_id);
        if numbers == SeasonNumbers::Tmdb && tmdb_known && found.iter().any(moved) {
            out.read_as_tvdb.push(season);
        }
        for (ids, place) in found {
            let known = out.entries.iter().position(|e| match ids.anilist_id {
                Some(al) => e.ids.anilist_id == Some(al),
                None => e.ids.anilist_id.is_none() && e.ids.mal_id == ids.mal_id,
            });
            let at = known.unwrap_or_else(|| {
                out.entries.push(RequestedEntry {
                    ids,
                    season,
                    episodes: AskedEpisodes::Unknown,
                });
                places.push(Vec::new());
                places.len() - 1
            });
            places[at].push(place);
        }
    }
    for (entry, places) in out.entries.iter_mut().zip(&places) {
        entry.episodes = index.asked(entry.ids.anilist_id, places);
    }
    out
}

/// An entry's side of a range: `"1-61"`, `"5"`, or `"1156-"` for one that
/// goes on. Bounded, since a part is worked out episode by episode.
fn parse_own_range(s: &str) -> Option<(i32, Option<i32>)> {
    const MOST: i32 = 10_000;
    let (first, last) = match s.trim().split_once('-') {
        Some((first, "")) => (first.parse().ok()?, None),
        Some((first, last)) => (first.parse().ok()?, Some(last.parse().ok()?)),
        None => {
            let only = s.trim().parse().ok()?;
            (only, Some(only))
        }
    };
    (first >= 1 && last.unwrap_or(first) >= first && last.unwrap_or(first) <= MOST)
        .then_some((first, last))
}

/// Where a season's side of a range begins (`"25-47"`, `"1-26|2"`,
/// `"7,12-13"`).
fn leading_number(s: &str) -> Option<i32> {
    let digits = s.trim().split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

#[cfg(test)]
mod tests;
