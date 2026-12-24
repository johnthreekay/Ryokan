//! Whether a season tag of a show AniList keeps as one entry is TVDB's.
//!
//! TVDB's `One Piece S23E01` is episode 1156 ([`later_season`]), but not
//! every site counts seasons as TVDB does. Crunchyroll's `S14E16` is a recap
//! of 2024, where TVDB has episode 497, and some groups give an arc a season
//! of its own. Filed by TVDB's word alone, such a file replaces an episode it
//! has nothing to do with. So a tag is translated only when something else in
//! the release says the same episode, and is otherwise left unread.

use std::collections::{BTreeSet, HashMap, HashSet};

use sqlx::SqlitePool;
use time::Date;

use super::{NEAR_THE_END, later_season, placements_of};
use crate::models::local_metadata;
use crate::models::series::Series;
use crate::services::anibridge::TvdbPlacement;
use crate::services::numbering::{AirDates, TagSeason};
use crate::services::release_title;
use crate::services::scoring;

/// How long before its episode airs a release can be posted: the dates are
/// Japan's, and a streaming site can be hours early.
const DAYS_AHEAD: i64 = 2;
/// How long after. Web releases come within days, a slower group's within
/// weeks.
const DAYS_AFTER: i64 = 90;
/// The same for a dub, which a season can be two years behind.
const DUB_DAYS_AFTER: i64 = 2 * 365;

/// Words any title can have, which say nothing of which episode it is.
const LITTLE_WORDS: &[&str] = &[
    "a", "an", "and", "at", "for", "from", "in", "is", "of", "on", "the", "to", "with",
];

/// What a season tag of a one-entry show says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TagReading {
    /// It is read as for any series: the season is no later one of the
    /// entry, or its numbers are the entry's own.
    AsEver,
    /// TVDB's season, or the release's own by the numbers it gives beside
    /// the tags. It counts on from the entry's start.
    CountsOn(TagSeason),
    /// It may be TVDB's or another site's: no number can be read from it.
    Unsure,
}

/// A name with a season tag, and the numbers in the tag.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tagged<'a> {
    pub(crate) name: &'a str,
    pub(crate) first: i32,
    pub(crate) last: i32,
}

/// What else is known of a release of one episode. A pack's episodes aired
/// over months, and its grab is for all of them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Single<'a> {
    pub(crate) title: &'a str,
    /// The episodes the grab is for.
    pub(crate) claimed: &'a [i32],
    pub(crate) posted: Option<Date>,
}

/// A show AniList keeps as one entry over several TVDB seasons, with what
/// tells its episodes apart.
#[derive(Debug, Clone)]
pub(crate) struct OneEntry {
    placements: Vec<TvdbPlacement>,
    /// Each episode's titles, by their words.
    titles: HashMap<i32, Vec<HashSet<String>>>,
    aired: AirDates,
    /// How many episodes come before the entry in its franchise.
    earlier: i32,
    count: Option<i32>,
}

impl OneEntry {
    /// `None` for a series no TVDB season starts part-way into.
    pub(crate) async fn of(db: &SqlitePool, row: &Series) -> Option<Self> {
        let placements = placements_of(row).await;
        if !placements
            .iter()
            .any(|p| restart_in(&placements, p.season).is_some())
        {
            return None;
        }
        let episodes = local_metadata::get_episode_map_compact_for_series(db, row.id)
            .await
            .unwrap_or_default();
        let titles = episodes
            .into_iter()
            .map(|(number, episode)| {
                let titles = [episode.title, episode.title_english, episode.title_romaji]
                    .iter()
                    .map(|title| title_words(title))
                    .filter(|words| !words.is_empty())
                    .collect();
                (number, titles)
            })
            .collect();
        Some(Self {
            placements,
            titles,
            aired: local_metadata::episode_air_dates(db, row.id)
                .await
                .unwrap_or_default(),
            earlier: row.numbering().offset,
            count: row.episodes.filter(|n| *n > 0),
        })
    }

    /// Whether `season` starts part-way into the entry.
    pub(crate) fn starts_again_in(&self, season: i32) -> bool {
        restart_in(&self.placements, season).is_some()
    }

    /// How the tags of `season` in `run` are read. `run` is every file of
    /// that season the release has, the ones left out of the download too,
    /// or its title.
    pub(crate) fn read(
        &self,
        season: i32,
        run: &[Tagged<'_>],
        single: Option<Single<'_>>,
    ) -> TagReading {
        let numbers = || run.iter().flat_map(|t| [t.first, t.last]);
        let (Some(first), Some(last)) = (numbers().min(), numbers().max()) else {
            return TagReading::AsEver;
        };
        let Some(here) = restart_in(&self.placements, season) else {
            return TagReading::AsEver;
        };
        let by_tvdb = later_season(&self.placements, season, first, last);

        // How far the number beside each tag is past the tag's.
        let beside: BTreeSet<i32> = run
            .iter()
            .filter_map(|t| Some(release_title::beside_tag(t.name).number? - t.first))
            .filter(|before| *before > 0)
            .collect();
        let tags = match beside.first() {
            None => by_tvdb,
            Some(before) if beside.len() == 1 => {
                self.own_before(*before, last, by_tvdb)
                    .map(|before| TagSeason {
                        season,
                        prior: -before,
                    })
            }
            Some(_) => None,
        };
        let picked = single.filter(|single| !single.claimed.is_empty());
        let Some(tags) = tags else {
            // From the season's first episode on, the number can be the
            // entry's own (`S25E1216`). Below it, it is neither.
            let start = here.episode_offset.map_or(1, |offset| 1 - offset);
            return if picked.is_some() || beside.is_empty() && first >= start {
                TagReading::AsEver
            } else {
                TagReading::Unsure
            };
        };

        let own = |t: &Tagged<'_>| t.first - tags.prior;
        if let Some(single) = picked {
            // Picked for this episode, or for another: a file picked for
            // episode 5 is not filed as the season's.
            return if run.iter().all(|t| single.claimed.contains(&own(t))) {
                TagReading::CountsOn(tags)
            } else {
                TagReading::AsEver
            };
        }
        let agrees = !beside.is_empty()
            || self
                .titles_agree(tags, run, single.is_some())
                .unwrap_or_else(|| match single {
                    Some(single) => run.iter().all(|t| self.posted_for(own(t), t.name, single)),
                    None => {
                        let held: BTreeSet<i32> =
                            run.iter().flat_map(|t| t.first..=t.last).collect();
                        here.last.is_some_and(|last| held.into_iter().eq(1..=last))
                    }
                });
        if agrees {
            TagReading::CountsOn(tags)
        } else {
            TagReading::Unsure
        }
    }

    /// How many of the entry's episodes come before a season whose files
    /// give another number too, `before` more than their tag's
    /// (`S02E27 (052)`). That number counts the entry's episodes, or with
    /// others before the entry perhaps theirs as well: then only TVDB's word
    /// can say which.
    fn own_before(&self, before: i32, last: i32, by_tvdb: Option<TagSeason>) -> Option<i32> {
        if self.earlier > 0 {
            let tvdbs = -by_tvdb?.prior;
            return (tvdbs == before || tvdbs == before - self.earlier).then_some(tvdbs);
        }
        self.count
            .is_none_or(|count| last + before <= count + NEAR_THE_END)
            .then_some(before)
    }

    /// Whether the titles beside the tags are those of the episodes the
    /// tags would make them. `None` when they don't say: there are none, or
    /// too few of a pack's are known by the words it uses.
    fn titles_agree(&self, tags: TagSeason, run: &[Tagged<'_>], single: bool) -> Option<bool> {
        let (mut own, mut others, mut unknown) = (0, 0, 0);
        for tagged in run {
            let words = title_words(&release_title::beside_tag(tagged.name).title);
            let is_titled = |number: &i32| {
                self.titles
                    .get(number)
                    .is_some_and(|titles| titles.iter().any(|title| is_the_title(&words, title)))
            };
            let mut numbers = tagged.first - tags.prior..=tagged.last - tags.prior;
            if words.is_empty() {
                continue;
            } else if numbers.any(|number| is_titled(&number)) {
                own += 1;
            } else if self.titles.keys().any(is_titled) {
                others += 1;
            } else if words.len() > 1 && self.titles.contains_key(&(tagged.first - tags.prior)) {
                unknown += 1;
            }
        }
        if single {
            // One title that is not the episode's outweighs a date.
            return (own + others + unknown > 0).then_some(own > 0);
        }
        if others > own {
            return Some(false);
        }
        (own > others && own >= run.len().min(2)).then_some(true)
    }

    /// Whether the release was posted when `episode` was new, or when its
    /// dub can have been.
    fn posted_for(&self, episode: i32, name: &str, single: Single<'_>) -> bool {
        let is_dub = [name, single.title]
            .iter()
            .any(|name| scoring::dub_marker(name).is_some());
        let latest = if is_dub { DUB_DAYS_AFTER } else { DAYS_AFTER };
        single
            .posted
            .zip(self.aired.of(episode))
            .is_some_and(|(posted, aired)| {
                (-DAYS_AHEAD..=latest).contains(&(posted - aired).whole_days())
            })
    }
}

/// The entry's place in `season` when TVDB starts it again at 1 part-way into
/// the entry, which then has an earlier season of the show too. A season the
/// entry begins is its own:
/// - however many places it has there (Clannad After Story has two in
///   season 2).
/// - when only AniList counts its episode 0, which TVDB has as a special: the
///   first of High School DxD Hero's season 4 is AniList's second.
fn restart_in(placements: &[TvdbPlacement], season: i32) -> Option<&TvdbPlacement> {
    let here = || placements.iter().filter(move |p| p.season == season);
    let is_part_way = |p: &TvdbPlacement| p.episode_offset.is_some_and(|offset| offset < 0);
    let begins_earlier = |p: &TvdbPlacement| {
        placements
            .iter()
            .any(|e| e.tvdb_id == p.tvdb_id && (1..season).contains(&e.season))
    };
    here()
        .all(|p| is_part_way(p) && begins_earlier(p))
        .then(|| here().next())?
}

/// The words of an episode's title that can tell it from another's.
fn title_words(title: &str) -> HashSet<String> {
    release_title::fold(title)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty() && !LITTLE_WORDS.contains(word))
        .map(str::to_string)
        .collect()
}

/// Whether a file with `words` behind its tag names the episode called
/// `title`. Sites translate a title each their own way, and shorten it.
fn is_the_title(words: &HashSet<String>, title: &HashSet<String>) -> bool {
    let shared = words.intersection(title).count();
    words == title || (shared > 1 && (shared * 3 >= words.len() * 2 || shared == title.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed<const N: usize>(seasons: [(i32, i32); N]) -> [TvdbPlacement; N] {
        seasons.map(|(season, offset)| TvdbPlacement {
            tvdb_id: 9,
            season,
            episode_offset: Some(offset),
            last: None,
        })
    }

    #[test]
    fn a_season_the_entry_begins_is_its_own_however_often_it_is_placed_there() {
        let placements = placed([
            // Clannad After Story: its own season 2, and a part of it again.
            (2, -2),
            (2, 0),
            // One Piece's season 9 has two places, both part-way in.
            (9, -143),
            (9, -142),
        ]);
        assert!(restart_in(&placements, 2).is_none());
        assert!(restart_in(&placements, 9).is_some());
        assert!(restart_in(&placements, 3).is_none());
        // High School DxD Hero, its episode 0 with the show's specials.
        let hero = placed([(0, 17), (4, -1)]);
        assert!(restart_in(&hero, 4).is_none());
        // Another show's season comes before none of this one's.
        let mut elsewhere = placed([(1, 0), (2, -12)]);
        assert!(restart_in(&elsewhere, 2).is_some());
        elsewhere[0].tvdb_id = 10;
        assert!(restart_in(&elsewhere, 2).is_none());
    }
}
