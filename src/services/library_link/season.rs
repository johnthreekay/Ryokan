//! Which AniList entry a release of a later season is.
//!
//! AniList lists every season as an entry of its own, and a search for the
//! show's name answers with the first. A release says the season in one of
//! two ways, and each is read by whoever counts that way:
//!
//! - A tag (`S03E13`, a pack's `S03`) is TVDB's season. The mappings say
//!   which entry holds that episode, the one way to tell the parts of
//!   `Dr Stone S04E37` apart.
//! - A name (`Show 2nd Season - 05`, `Show S2 - 05`) is the entry AniList
//!   calls that. The mappings stand in where it names its seasons otherwise.
//!
//! The two disagree for a few shows (TVDB's season 2 of Bungou Stray Dogs is
//! AniList's third). Then, and wherever nothing says which entry it is, there
//! is no answer: the import lands a person's pick over any file, so a guess
//! costs an episode.

use crate::services::anibridge::{self, TvdbPlacement};
use crate::services::anilist::{self, AnimeEntry};
use crate::services::anime_relations;
use crate::services::cour_tags::last_in_season;
use crate::services::manual_import::mapping::entry_from_detail;
use crate::services::manual_import::matching::{
    build_query, is_called, is_called_spaces_aside, title_slots,
};
use crate::services::manual_import::parse::split_season_marker;
use crate::services::numbering;
use crate::services::release_title::{self, ParsedTitle, SeriesAnchors};

/// The entry a release is.
pub(super) struct Found {
    pub(super) entry: AnimeEntry,
    /// The last of its episodes the release can hold.
    pub(super) last: i32,
    /// The release has the show's whole name, not only words of it.
    pub(super) by_name: bool,
}

impl Found {
    /// The release can hold all of `entry`.
    pub(super) fn whole(entry: &AnimeEntry) -> Self {
        Self {
            entry: entry.clone(),
            last: i32::MAX,
            by_name: false,
        }
    }

    /// The first of `hits`, for a release that names no later season. It is
    /// found by its name when it alone is called that, spaces aside.
    pub(super) fn show(name: &str, hits: &[AnimeEntry]) -> Option<Self> {
        let top = hits.first()?;
        let mut called = hits
            .iter()
            .filter(|hit| is_called_spaces_aside(name, title_slots(hit)));
        let by_name = called.next().is_some_and(|hit| hit.id == top.id) && called.next().is_none();
        Some(Self {
            by_name,
            ..Self::whole(top)
        })
    }

    fn by_name(entry: &AnimeEntry) -> Self {
        Self {
            by_name: true,
            ..Self::whole(entry)
        }
    }
}

/// A release that names one season after the first.
pub(super) struct LaterSeason {
    number: i32,
    /// The show's name as the release writes it, season marker included.
    name: String,
    /// The name without the marker, the one AniList can be searched by: it
    /// finds nothing for `Hotel Inhumans S2`.
    pub(super) bare_name: String,
    /// The season is written as a tag, TVDB's way.
    tagged: bool,
    /// The episode is a real tag's (`S04E25`), which the import counts from
    /// the start of the season.
    counts_through: bool,
    /// The first episode the release names.
    first: Option<i32>,
    /// `Part 2` of the season.
    names_a_part: bool,
}

impl LaterSeason {
    /// `None` when the title names no season, the first, or several.
    pub(super) fn of(release: &ParsedTitle) -> Option<Self> {
        let number = release.season_hint().filter(|season| *season > 1)?;
        if release.seasons.hint_only {
            return None;
        }
        let name = release.name_zones().names.into_iter().next()?;
        // The `II` of `The Prince of Tennis II S05E03` is the show's own.
        let bare_name = match split_season_marker(&name) {
            (bare, Some(marked)) if marked == number => bare,
            _ => name.clone(),
        };
        let counts_through = numbering::season_tag(release).is_some();
        Some(Self {
            number,
            tagged: counts_through || release.episodes.is_none() && ends_in_a_tag(&name),
            counts_through,
            first: release.episodes.as_ref().map(|claim| claim.first.max(1)),
            // Beside a tag it is a title's: `S03E11 … Part 5`.
            names_a_part: release.seasons.part.is_some()
                && !release.seasons.part_is_volume
                && !counts_through,
            name,
            bare_name,
        })
    }

    /// Whether `entry` is called this season of the show, word for word.
    fn is_the_name_of(&self, entry: &AnimeEntry, show: Option<&AnimeEntry>) -> bool {
        // `The Eminence in Shadow (Season 2)`: the marker is beside the name.
        let written = match release_title::season_marker(&self.name) {
            Some(marked) if marked == self.number => self.name.clone(),
            _ => build_query(&self.name, Some(self.number)),
        };
        // The show's name in another language: `Enen no Shouboutai S2` is
        // `Fire Force Season 2` to AniList.
        let translated = show
            .into_iter()
            .flat_map(title_slots)
            .map(|title| build_query(title, Some(self.number)));
        std::iter::once(written)
            .chain(translated)
            .any(|name| is_called(&name, title_slots(entry)))
            && self.fits_the_count_of(entry)
    }

    /// Whether `entry` can hold the release's episode, as far as its count
    /// is known.
    fn fits_the_count_of(&self, entry: &AnimeEntry) -> bool {
        match (self.first, entry.episodes) {
            (Some(first), Some(count)) if count > 0 => first <= count,
            _ => true,
        }
    }

    /// The hit called what the release calls the show, else the only one
    /// called so spaces aside: `Ao Ashi` is AniList's `Aoashi`.
    fn show_among<'a>(&self, hits: &'a [AnimeEntry]) -> Option<&'a AnimeEntry> {
        let mut respaced = hits
            .iter()
            .filter(|hit| is_called_spaces_aside(&self.bare_name, title_slots(hit)));
        hits.iter()
            .find(|hit| is_called(&self.bare_name, title_slots(hit)))
            .or_else(|| respaced.next().filter(|_| respaced.next().is_none()))
    }

    /// The entry the release is, out of `hits`, what AniList answered for
    /// the show's name, or one the mappings add. `Err` names an entry that
    /// could not be looked up.
    pub(super) async fn entry(&self, hits: &[AnimeEntry]) -> Result<Option<Found>, (i64, String)> {
        let show = self.show_among(hits);
        let mut named = hits.iter().filter(|hit| self.is_the_name_of(hit, show));
        // Two entries of one name: neither is the answer.
        let named = named.next().filter(|_| named.next().is_none());
        if !self.tagged && named.is_some() {
            return Ok(named.map(Found::by_name));
        }

        for base in hits.first().into_iter().chain(show) {
            let by_name = show.is_some_and(|show| show.id == base.id);
            let (id, start) = match self.place_from(base, by_name).await {
                Place::At { id, start } => (id, start),
                Place::Nowhere => return Ok(None),
                Place::Unknown => continue,
            };
            if named.is_some_and(|named| named.id != id) {
                return Ok(None);
            }
            let Some(last) = self.last_held_of(id).await else {
                return Ok(None);
            };
            let entry = match hits.iter().find(|hit| hit.id == id) {
                Some(hit) => hit.clone(),
                None => entry_from_detail(
                    &anilist::get_anime_detail(id)
                        .await
                        .map_err(|error| (id, error))?,
                ),
            };
            // AniList's third season in TVDB's second: its own second is
            // some other entry.
            let named_later = title_slots(&entry)
                .filter_map(release_title::named_season)
                .any(|season| season > self.number);
            let taken = !named_later && self.is_read_from(start, &entry);
            return Ok(taken.then_some(Found {
                entry,
                last,
                by_name,
            }));
        }

        // Nothing places the show, so the names decide. The `II` of
        // `Ace of the Diamond act II S2` is the show's own, not its S2.
        let says_the_season = |hit: &&AnimeEntry| {
            release_title::named_season(&self.bare_name).is_none()
                && super::al_entry_shares_token(&self.bare_name, hit)
                && title_slots(hit)
                    .filter_map(release_title::named_season)
                    .any(|season| season == self.number)
                && (self.names_a_part || self.fits_the_count_of(hit))
        };
        let first = || hits.first().filter(says_the_season).map(Found::whole);
        Ok(named.map(Found::by_name).or_else(first))
    }

    /// The last episode of `entry` the release can hold
    /// (`cour_tags::last_in_season`).
    async fn last_held_of(&self, entry: i64) -> Option<i32> {
        match self.first {
            Some(_) => Some(i32::MAX),
            None => last_in_season(&anibridge::tvdb_placements(entry).await, self.number),
        }
    }

    /// Whether the import reads the release's number as an episode of
    /// `entry`, which starts `start` episodes into the season. A tag counts
    /// from the start of the season for it. The 25 of `Show S4 - 25` does
    /// only where a curated rule numbers the entry on from the same place,
    /// and it is no episode the entry has itself.
    fn is_read_from(&self, start: i32, entry: &AnimeEntry) -> bool {
        let Some(first) = self.first.filter(|_| start > 0 && !self.counts_through) else {
            return true;
        };
        anime_relations::offset_for(entry.id, entry.id_mal).is_some_and(|o| o.episodes == start)
            && entry.episodes.is_some_and(|count| first > count)
    }

    /// Where the mappings put the release, `base` being the show it names:
    /// `by_name` when it has the whole name.
    async fn place_from(&self, base: &AnimeEntry, by_name: bool) -> Place {
        // An entry whose names lack a word of the release's is another show,
        // or an earlier part of this one: `Ace of Diamond Act II S2` is not
        // the second season of Ace of Diamond.
        let names: Vec<&str> = title_slots(base).collect();
        let is_named = by_name || SeriesAnchors::new(&names).knows_every_word_of(&self.bare_name);
        if base.id <= 0 || !is_named {
            return Place::Unknown;
        }
        let placed = anibridge::tvdb_placements(base.id).await;
        let is_in = |season: i32| move |p: &&TvdbPlacement| p.season == season;
        // Seasons count from the show's first. From a later entry `S2` may
        // be its own second season.
        let Some(show) = placed
            .iter()
            .find(is_in(self.number))
            .or_else(|| placed.iter().find(is_in(1)))
        else {
            return Place::Unknown;
        };
        if self.names_a_part {
            // `Season 3 Part 2 - 05` counts within the part. The caller's
            // own check tells the parts apart.
            return if show.season == self.number {
                Place::At {
                    id: base.id,
                    start: 0,
                }
            } else {
                Place::Unknown
            };
        }

        let parts = season_parts(show.tvdb_id, self.number).await;
        // One entry over every season (`One Piece S21E1100`): the number may
        // be the show's own, and there is no other entry to mistake it for.
        let runs_through =
            placed.iter().any(|p| p.season == 1) && parts.iter().all(|(id, _)| *id == base.id);
        match self.part_of(&parts) {
            Place::Nowhere if runs_through && self.fits_the_count_of(base) => Place::At {
                id: base.id,
                start: 0,
            },
            Place::Unknown if parts.is_empty() && self.is_the_shows_number(base, &placed).await => {
                Place::At {
                    id: base.id,
                    start: 0,
                }
            }
            place => place,
        }
    }

    /// Whether the number behind a season TVDB does not have counts the
    /// whole show, `base` being one entry over all of its seasons (`One Piece
    /// S31E1156`): when it is past the longest of them.
    async fn is_the_shows_number(&self, base: &AnimeEntry, placed: &[TvdbPlacement]) -> bool {
        let mut seasons = placed.iter().filter(|p| p.season > 0);
        let longest = seasons.clone().filter_map(|p| p.last).max();
        let (Some(first), Some(longest), Some(show)) = (self.first, longest, seasons.next()) else {
            return false;
        };
        first > longest
            && seasons.next().is_some()
            && self.fits_the_count_of(base)
            && anibridge::lookup_tvdb_seasons(show.tvdb_id)
                .await
                .iter()
                .filter(|(season, _)| *season > 0)
                .all(|(_, ids)| ids.anilist_id == Some(base.id))
    }

    /// The entry of one TVDB season that holds the release, `parts` being
    /// where each entry's episodes fall in it.
    fn part_of(&self, parts: &[(i64, TvdbPlacement)]) -> Place {
        let Some((only, _)) = parts.first() else {
            return Place::Unknown;
        };
        let start = |p: &TvdbPlacement| p.episode_offset.unwrap_or(0).max(0);
        let holding: Vec<(i64, i32)> = match self.first {
            Some(first) => parts
                .iter()
                .filter(|(_, p)| {
                    p.episode_offset.is_some_and(|offset| offset < first)
                        && p.last.is_none_or(|last| first <= last)
                })
                .map(|(id, p)| (*id, start(p)))
                .collect(),
            // A pack of the season goes to its first part, as a pack of the
            // show does. Auto-expand hands the others theirs.
            None => {
                let first_start = parts.iter().map(|(_, p)| start(p)).min();
                parts
                    .iter()
                    .map(|(id, p)| (*id, start(p)))
                    .filter(|(_, at)| Some(*at) == first_start)
                    .collect()
            }
        };
        match holding.as_slice() {
            &[(id, start)] => Place::At { id, start },
            // The season's one entry, placed with no range to judge by.
            [] if parts.len() == 1 && parts[0].1.episode_offset.is_none() => Place::At {
                id: *only,
                start: 0,
            },
            _ => Place::Nowhere,
        }
    }
}

/// The entries of one TVDB season, and where each one's episodes fall in it.
pub(super) async fn season_parts(tvdb_id: i64, season: i32) -> Vec<(i64, TvdbPlacement)> {
    let mut parts = Vec::new();
    for ids in anibridge::lookup_by_tvdb(tvdb_id, Some(season)).await {
        let Some(id) = ids.anilist_id else {
            continue;
        };
        parts.extend(
            anibridge::tvdb_placements(id)
                .await
                .into_iter()
                .filter(|p| p.tvdb_id == tvdb_id && p.season == season)
                .map(|p| (id, p)),
        );
    }
    parts
}

/// What the mappings say of a release.
#[derive(Debug, PartialEq, Eq)]
enum Place {
    /// An entry that starts `start` episodes into the season.
    At { id: i64, start: i32 },
    /// They know the season, and no entry of it is the release's for sure.
    Nowhere,
    /// They do not know the show or the season.
    Unknown,
}

/// `Show S02`.
fn ends_in_a_tag(name: &str) -> bool {
    name.split_whitespace().last().is_some_and(|word| {
        word.strip_prefix(['s', 'S'])
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::anibridge::{TEST_CACHE_LOCK, seed_tvdb_ranges_for_tests};
    use rstest::rstest;

    fn hit(id: i64, romaji: &str, english: &str, episodes: i32) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: romaji.to_string(),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".to_string(),
            status: "FINISHED".to_string(),
            status_display: String::new(),
            episodes: (episodes > 0).then_some(episodes),
            season_year: None,
            source: "anilist".to_string(),
            average_score: None,
        }
    }

    /// AniList's entries of the shows below, first seasons first, with the
    /// titles and counts it gives them.
    fn entries() -> Vec<AnimeEntry> {
        vec![
            hit(140960, "SPY×FAMILY", "SPY x FAMILY", 12),
            hit(142838, "SPY×FAMILY Part 2", "SPY x FAMILY Cour 2", 13),
            hit(158927, "SPY×FAMILY Season 2", "SPY x FAMILY Season 2", 12),
            hit(177937, "SPY×FAMILY Season 3", "SPY x FAMILY Season 3", 13),
            hit(105333, "Dr. STONE", "Dr. STONE", 24),
            hit(
                172019,
                "Dr. STONE: SCIENCE FUTURE",
                "Dr. STONE SCIENCE FUTURE",
                12,
            ),
            hit(
                189117,
                "Dr. STONE: SCIENCE FUTURE Part 2",
                "Dr. STONE SCIENCE FUTURE Cour 2",
                12,
            ),
            hit(
                199221,
                "Dr. STONE: SCIENCE FUTURE Part 3",
                "Dr. STONE SCIENCE FUTURE Cour 3",
                13,
            ),
            hit(150672, "[Oshi no Ko]", "OSHI NO KO", 11),
            hit(166531, "[Oshi no Ko] 2nd Season", "OSHI NO KO Season 2", 13),
            hit(182587, "[Oshi no Ko] 3rd Season", "OSHI NO KO Season 3", 11),
            hit(
                161645,
                "Kusuriya no Hitorigoto",
                "The Apothecary Diaries",
                24,
            ),
            hit(
                195516,
                "Kusuriya no Hitorigoto 3rd Season",
                "The Apothecary Diaries Season 3",
                12,
            ),
            hit(
                200927,
                "Kusuriya no Hitorigoto 3rd Season Part 2",
                "The Apothecary Diaries Season 3 Cour 2",
                12,
            ),
            hit(
                130298,
                "Kage no Jitsuryokusha ni Naritakute!",
                "The Eminence in Shadow",
                20,
            ),
            hit(
                161964,
                "Kage no Jitsuryokusha ni Naritakute! 2nd Season",
                "The Eminence in Shadow Season 2",
                12,
            ),
            hit(101348, "Vinland Saga", "Vinland Saga", 24),
            hit(136430, "Vinland Saga Season 2", "Vinland Saga Season 2", 24),
            hit(184034, "Hotel Inhumans", "Hotel Inhumans", 13),
            hit(199426, "Hotel Inhumans 2nd Season", "", 13),
            hit(
                108465,
                "Mushoku Tensei: Isekai Ittara Honki Dasu",
                "Mushoku Tensei: Jobless Reincarnation",
                11,
            ),
            hit(
                146065,
                "Mushoku Tensei II: Isekai Ittara Honki Dasu",
                "Mushoku Tensei: Jobless Reincarnation Season 2",
                12,
            ),
            hit(
                166873,
                "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
                "Mushoku Tensei: Jobless Reincarnation Season 2 Part 2",
                12,
            ),
            hit(21311, "Bungou Stray Dogs", "Bungo Stray Dogs", 12),
            hit(
                21679,
                "Bungou Stray Dogs 2nd Season",
                "Bungo Stray Dogs 2",
                12,
            ),
            hit(
                103223,
                "Bungou Stray Dogs 3rd Season",
                "Bungo Stray Dogs 3",
                12,
            ),
            hit(18689, "Diamond no Ace", "Ace of the Diamond", 75),
            hit(21085, "Diamond no Ace: Second Season", "", 51),
            hit(
                105749,
                "Diamond no Ace act II",
                "Ace of the Diamond act II",
                52,
            ),
            hit(134732, "Aoashi", "Aoashi", 24),
            hit(191788, "Aoashi 2nd Season", "Aoashi Season 2", 12),
            hit(900001, "Neutral Show", "", 12),
            hit(900002, "Neutral Show: Return", "", 4),
            hit(900003, "Neutral Show: Farther", "", 12),
            hit(900004, "Neutralshow", "", 12),
            hit(900005, "Neutralshow 2nd Season", "", 12),
            hit(900006, "Neu Tralshow", "", 12),
            hit(21, "ONE PIECE", "ONE PIECE", 0),
        ]
    }

    /// Their places on TVDB, as the mappings give them.
    async fn seed() {
        seed_tvdb_ranges_for_tests(&[
            (140960, 405920, 1, 1, 12),
            (142838, 405920, 1, 13, 25),
            (158927, 405920, 2, 1, 12),
            (177937, 405920, 3, 1, 13),
            (105333, 355774, 1, 1, 24),
            (172019, 355774, 4, 1, 12),
            (189117, 355774, 4, 13, 24),
            (199221, 355774, 4, 25, 37),
            (150672, 421069, 1, 1, 11),
            (166531, 421069, 2, 1, 13),
            (182587, 421069, 3, 1, 11),
            (161645, 431162, 1, 1, 24),
            (195516, 431162, 3, 1, 12),
            (200927, 431162, 4, 1, 12),
            (130298, 407520, 1, 1, 20),
            (161964, 407520, 2, 1, 12),
            (101348, 359274, 1, 1, 24),
            (136430, 359274, 2, 1, 24),
            (184034, 456463, 1, 1, 13),
            (108465, 371310, 1, 1, 11),
            (146065, 371310, 2, 1, 12),
            (166873, 371310, 2, 13, 24),
            (21311, 305075, 1, 1, 12),
            (21679, 305075, 1, 13, 24),
            (103223, 305075, 2, 1, 12),
            (18689, 273005, 1, 1, 75),
            (21085, 273005, 2, 1, 51),
            (105749, 273005, 3, 1, 52),
            (134732, 407840, 1, 1, 24),
            (191788, 407840, 2, 1, 12),
            (900001, 990001, 1, 1, 12),
            (900002, 990001, 2, 1, 4),
            (900003, 990001, 2, 5, 16),
            (900004, 990004, 1, 1, 12),
            (900005, 990004, 2, 1, 12),
            (21, 81797, 1, 1, 8),
            (21, 81797, 21, 1, 194),
        ])
        .await;
    }

    /// The show's entries, as AniList lists them for its name.
    fn hits_for(first: i64) -> Vec<AnimeEntry> {
        let shows: &[&[i64]] = &[
            &[140960, 142838, 158927, 177937],
            &[105333, 172019, 189117, 199221],
            &[150672, 166531, 182587],
            &[161645, 195516, 200927],
            &[130298, 161964],
            &[101348, 136430],
            &[184034, 199426],
            &[108465, 146065, 166873],
            &[21311, 21679, 103223],
            &[18689, 21085],
            &[105749, 18689, 21085],
            &[134732, 191788],
            &[900001, 900002, 900003],
            &[900004, 900005, 900001, 900002, 900003],
            &[900006, 900004, 900005],
            &[21],
        ];
        let show = shows.iter().find(|ids| ids[0] == first).unwrap();
        let entries = entries();
        show.iter()
            .map(|id| entries.iter().find(|e| e.id == *id).unwrap().clone())
            .collect()
    }

    async fn found_in(title: &str, hits: &[AnimeEntry]) -> Option<Found> {
        let release = release_title::parse(title);
        let season = LaterSeason::of(&release).expect("a later season");
        season.entry(hits).await.unwrap()
    }

    async fn entry_of(title: &str, hits: &[AnimeEntry]) -> Option<i64> {
        found_in(title, hits).await.map(|found| found.entry.id)
    }

    #[rstest]
    #[case::the_season_it_is_tagged(
        "[ToonsHub] SPY x FAMILY S03E13 1080p CR WEB-DL DUAL AAC2.0 H.264 (SPY×FAMILY, Dual-Audio, Multi-Subs)",
        140960,
        Some(177937)
    )]
    #[case::the_part_that_holds_the_episode("[ToonsHub] Dr Stone S04E37", 105333, Some(199221))]
    #[case::the_part_before("[ToonsHub] Dr Stone S04E24", 105333, Some(189117))]
    #[case::a_name_in_brackets("[ToonsHub] OSHI NO KO S03E11", 150672, Some(182587))]
    #[case::the_other_title("[Half-Baked] The Apothecary Diaries - S03E12", 161645, Some(195516))]
    #[case::tvdbs_own_season("[Half-Baked] The Apothecary Diaries - S04E01", 161645, Some(200927))]
    #[case::an_absolute_number_beside_it(
        "[ToonsHub] The Eminence in Shadow - S02E12 (32) END",
        130298,
        Some(161964)
    )]
    #[case::a_pack_in_words(
        "[EMBER] The Eminence in Shadow (2023) (Season 2) [BDRip] (Batch)",
        130298,
        Some(161964)
    )]
    // TVDB has no season 2 of it yet.
    #[case::a_season_only_anilist_has(
        "[SubsPlease] Hotel Inhumans S2 - 12 (480p) [D1AEBDF5].mkv",
        184034,
        Some(199426)
    )]
    #[case::a_pack_with_its_range(
        "[SubsPlease] Vinland Saga S2 (01-24) (480p) [Batch]",
        101348,
        Some(136430)
    )]
    #[case::a_season_named_otherwise(
        "[SubsPlease] Mushoku Tensei S2 - 12 (1080p)",
        108465,
        Some(146065)
    )]
    #[case::one_entry_over_all_seasons("[Group] One Piece S21E05", 21, Some(21))]
    #[case::counted_through_them("[Group] One Piece S21E1100", 21, Some(21))]
    // A curated rule numbers these parts on from the ones before.
    #[case::a_bare_number_past_the_first_part(
        "[SubsPlease] Mushoku Tensei S2 - 13 (1080p)",
        108465,
        Some(166873)
    )]
    #[case::and_past_the_second("[SubsPlease] Dr. Stone S4 - 25 (1080p)", 105333, Some(199221))]
    // No rule does here, so the import would read the 5 as the part's own.
    #[case::no_rule_for_the_part("[Group] Neutral Show S2 - 05", 900001, None)]
    #[case::but_a_tag_counts_on("[Group] Neutral Show S02E05", 900001, Some(900003))]
    #[case::past_every_part("[Half-Baked] The Apothecary Diaries - S03E13", 161645, None)]
    // TVDB's season 2 is AniList's third.
    #[case::two_second_seasons("[Group] Bungou Stray Dogs S02E05 [1080p]", 21311, None)]
    #[case::named_as_anilist_does(
        "[Group] Bungou Stray Dogs 2nd Season - 05 [1080p]",
        21311,
        Some(21679)
    )]
    #[case::a_name_written_apart(
        "[ASW] Ao Ashi S2 - 12 [1080p HEVC x265 10Bit][AAC]",
        134732,
        Some(191788)
    )]
    #[case::and_tagged("Ao.Ashi.S02E11.VOSTFR.1080p.WEBRiP.x265-KAF", 134732, Some(191788))]
    #[case::more_than_the_name("[Group] Ao Ashi Gaiden S02E05", 134732, None)]
    // `Neutralshow` comes first, and another entry has the name to the letter.
    #[case::the_show_written_so_before_it("[Group] Neutral Show S02E06", 900004, Some(900003))]
    #[case::two_shows_run_together("[Group] Neut Ral Show S02E05", 900006, None)]
    #[case::the_second_of_a_sequel("[Group] Ace of the Diamond act II S2 - 05", 18689, None)]
    #[case::the_second_of_a_sequel_first("[Group] Ace of the Diamond act II S2 - 05", 105749, None)]
    #[tokio::test]
    async fn a_release_is_the_entry_of_the_season_it_names(
        #[case] title: &str,
        #[case] first: i64,
        #[case] expected: Option<i64>,
    ) {
        let _guard = TEST_CACHE_LOCK.lock().await;
        seed().await;
        let found = entry_of(title, &hits_for(first)).await;
        crate::services::anibridge::clear_cache_for_tests().await;
        assert_eq!(found, expected, "{title}");
    }

    /// Web rips write One Piece's own number behind a season of their own
    /// site's. TVDB has no season 31, and none of its seasons 1,156 episodes.
    #[tokio::test]
    async fn a_shows_own_number_behind_a_season_tvdb_has_not_is_the_shows() {
        let _guard = TEST_CACHE_LOCK.lock().await;
        let seasons = [
            (21, 81797, 1, 1, 8),
            (21, 81797, 21, -890, 194),
            (21, 81797, 22, -1084, 70),
        ];
        let hits = [
            hit(21, "ONE PIECE", "ONE PIECE", 0),
            hit(900, "ONE PIECE Next", "", 200),
        ];
        let elbaph = "One Piece S31E1156 The Long-sought Elbaph The Big Reunion Banquet 1080p CR WEB-DL DUAL AAC2.0 H.264-VARYG (Dual-Audio, Multi-Subs)";
        // Another entry in one of the show's seasons can be the one meant.
        let shared: Vec<_> = seasons
            .into_iter()
            .chain([(900, 81797, 23, 1, 200)])
            .collect();
        for (seasons, title, expected) in [
            (&seasons[..], elbaph, Some(21)),
            (&seasons, "[Group] One Piece S31E16 (1080p)", None),
            (&seasons, "[Group] One Piece S31 (1080p)", None),
            (&shared, elbaph, None),
        ] {
            seed_tvdb_ranges_for_tests(seasons).await;
            assert_eq!(entry_of(title, &hits).await, expected, "{title}");
        }
        crate::services::anibridge::clear_cache_for_tests().await;
    }

    /// A pack of one TVDB season, for entries that are more than that season.
    /// `S02E01` is episode 33 of Naruto Shippuden, and Fairy Tail's `S05E01`
    /// the first of the 2014 series, which goes on to the end of `S07`.
    #[rstest]
    #[case(
        "Naruto Shippuden S02 480p NF WEB-DL AAC2.0 H 264 MULTi-Emmid",
        1735,
        None
    )]
    #[case(
        "[BlackRabbit] Naruto Shippuden (2007) - S02 [DVD-480p][Opus 2.0][Dual Audio][AV1]",
        1735,
        None
    )]
    #[case("[Group] Naruto Shippuden (Season 2) [1080p]", 1735, None)]
    #[case(
        "[Group] Naruto Shippuden S02 (033-053) [1080p]",
        1735,
        Some((1735, i32::MAX))
    )]
    #[case("[Group] Fairy Tail (2009) - S05 [1080p]", 6702, Some((20626, 51)))]
    #[case("[Group] Fairy Tail (2009) - S06 [1080p]", 6702, None)]
    #[case("[Group] Fairy Tail (2009) - S08 [1080p]", 6702, Some((99749, i32::MAX)))]
    #[tokio::test]
    async fn a_pack_of_a_season_holds_no_more_than_the_season(
        #[case] title: &str,
        #[case] first: i64,
        #[case] expected: Option<(i64, i32)>,
    ) {
        let _guard = TEST_CACHE_LOCK.lock().await;
        seed_tvdb_ranges_for_tests(&[
            (1735, 79824, 1, 1, 32),
            (1735, 79824, 2, -31, 21),
            (1735, 79824, 3, -52, 18),
            (6702, 114801, 1, 1, 48),
            (6702, 114801, 4, -149, 25),
            (20626, 114801, 5, 1, 51),
            (20626, 114801, 6, -50, 39),
            (20626, 114801, 7, -89, 12),
            (99749, 114801, 8, 1, 51),
        ])
        .await;
        let hits = [
            hit(1735, "NARUTO: Shippuuden", "Naruto: Shippuden", 500),
            hit(6702, "FAIRY TAIL", "Fairy Tail", 175),
            hit(20626, "FAIRY TAIL (2014)", "Fairy Tail Series 2", 102),
            hit(99749, "FAIRY TAIL: Final Series", "", 51),
        ];
        let start = hits.iter().position(|hit| hit.id == first).unwrap();
        let found = found_in(title, &hits[start..]).await;
        crate::services::anibridge::clear_cache_for_tests().await;
        assert_eq!(found.map(|f| (f.entry.id, f.last)), expected, "{title}");
    }

    /// Before the mappings are in, or for a show they lack.
    #[rstest]
    #[case("[ToonsHub] SPY x FAMILY S03E13", 140960, Some(177937))]
    #[case("[SubsPlease] Oshi no Ko S3 - 11 (1080p)", 150672, Some(182587))]
    #[case(
        "[ASW] Ao Ashi S2 - 12 [1080p HEVC x265 10Bit][AAC]",
        134732,
        Some(191788)
    )]
    // No entry is called Season 4, and the first is not it.
    #[case("[ToonsHub] Dr Stone S04E37", 105333, None)]
    #[case("[Half-Baked] The Apothecary Diaries - S03E13", 161645, None)]
    #[tokio::test]
    async fn without_the_mappings_only_a_name_says_the_season(
        #[case] title: &str,
        #[case] first: i64,
        #[case] expected: Option<i64>,
    ) {
        let _guard = TEST_CACHE_LOCK.lock().await;
        crate::services::anibridge::clear_cache_for_tests().await;
        assert_eq!(entry_of(title, &hits_for(first)).await, expected, "{title}");
    }

    #[test]
    fn a_first_season_or_a_part_alone_is_no_later_season() {
        for title in [
            "[SubsPlease] Hotel Inhumans - 12 (480p).mkv",
            "[Group] Ousama Ranking S01 (BDRip 1080p HEVC FLAC) [Dual-Audio]",
            "[Group] Spy x Family Part 2 - 13",
            "[Group] Show S01-S03 [1080p] (Batch)",
        ] {
            let release = release_title::parse(title);
            assert!(LaterSeason::of(&release).is_none(), "{title}");
        }
    }
}
