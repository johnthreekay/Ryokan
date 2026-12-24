//! Which of the files in a series' folder are its own.
//!
//! Ryokan names every import `S01Exx`, whatever season the entry is. A
//! folder it did not name can hold other tags: a sequel kept as
//! `S02E05` by Sonarr or its owner, or a second season merged into the
//! first one's folder. The two look alike and are opposites. In the one
//! the file is the series' episode 5, in the other it is another series'.
//!
//! [`OwnSeason`] is the one answer, worked out from what is on record:
//! the season the series' own names give, the TVDB season it was added
//! under, and the season a split part counts in
//! (`series.cumulative_offset_season`). A file is then one of three:
//!
//! - Own: no season on it, season 1 (Ryokan's own naming), or a
//!   season known to be the series'.
//! - Another season's: any other tag, once the series' season is
//!   known. A series is known to be a first season when nothing comes
//!   before it ([`is_first_season`]).
//! - Unclear: a later season's tag where that is not known, or where
//!   the season is shared with an earlier part, whose episodes it may
//!   number (`S03E05` beside "Season 3 Part 2").
//!
//! A file with no tag has the season its folder names (the library scan
//! reads it: `Season 2`, `K-ON! Season 2 (2010)`). When that is not known
//! to be the series' own, the folder's name can still say so: `K-ON!
//! Season 2` is K-ON!!'s English title ([`OwnSeason::whose`]).
//! And a file whose folder says no season but goes by another entry's name
//! (`K-On!!` in K-ON!'s folder) is taken for that entry's
//! ([`SeriesFiles::another_entrys`]).
//!
//! Before all that, a file with no tag is read by its own name ([`names`]): in
//! a flat folder `Special 01`, `Picture Drama 01` and another series' `- 01`
//! carry episode 1's number too ([`SeriesFiles::named_otherwise`]). A file
//! that is like none of the series' names is shown and left alone
//! ([`SeriesFiles::is_unplaced`]), and one in a folder named for another
//! library series is that series'.
//!
//! The pages show the own files ([`SeriesFiles::shown_episodes`]). What
//! Ryokan does by itself counts an unclear file, one in another entry's
//! folder and one named otherwise as on disk
//! ([`SeriesFiles::present_episodes`]): not knowing whose it is must not
//! download the episode again. And none of them is ever replaced: an
//! import only takes the place of an own file.
//!
//! A sequel's files can also count on from the entries before it, as its
//! releases do: `Kusuriya no Hitorigoto - 55` is season 3's episode 7,
//! and `S01E13` is episode 2 of a second part TVDB keeps in season 1. One
//! name does not say which numbering it is in (`S01E12` can be either),
//! so files named alike are read together ([`OwnSeason::whose`]): they
//! count on when one of their numbers is past the series' own count and
//! is one of its episodes counted on, and none is a number only the
//! series' own numbering or an earlier entry has. Otherwise every file
//! keeps its number, and so it does where a number is the next part's or
//! an OVA's (`Hataraku Maou-sama!! 15` after 12 episodes). Where that
//! cannot be ruled out, the file is read as its name says (shown and
//! deleted under that number only), and the episode it may hold is not
//! downloaded by itself ([`SeriesFiles::maybe`]). An import does not
//! replace it ([`TakenNames`]).
//!
//! A file that Ryokan's own import left has the number of its episode, and
//! never counts on. A template without the series' name gives it the name of
//! an old file's kind: `S01E12` is episode 12 beside an `S01E13` that is
//! episode 2 ([`OwnSeason::imports`]).
//!
//! Several files can read as one episode, and one of them by mistake
//! (`Show - 23 The Origin of Blind Obedience - 2` is episode 23). The one
//! whose name or import says it best is shown and deleted for it
//! ([`surest_first`]), and Delete leaves a file in doubt ([`Doubts`]).
//!
//! An unclear season can also be one that is not known yet. A new series'
//! relations arrive minutes after its row, and until then nothing says it
//! is a first season ([`SeriesFiles::undecided_episodes`]). What is
//! written down from such a file is written to be decided again.
//!
//! While the mappings are not loaded (the first seconds after a
//! start, or while their download fails with no copy on disk) they could
//! take any season away, so every later season's tag is unclear: neither
//! replaced as the series' own nor dropped as another's (which would
//! download its episode again). A season the series' names or stored ids
//! give is still shown meanwhile ([`OwnSeason::unconfirmed`]), so a
//! library kept under season folders keeps its files on the pages.

mod names;
mod taken;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use sqlx::SqlitePool;

use crate::models::{local_metadata, series};
use crate::services::anilist::{AnimeEntry, plausible_episode_count};
use crate::services::anime_relations::{self, EpisodeRange};
use crate::services::grab_commit::{GrabSeries, series_anchors, series_names};
use crate::services::identify::{self, Franchise, SeasonName, clean_title};
use crate::services::manual_import::parse::folder_season;
use crate::services::media::{self, EpisodeFile, folder_names_season, is_library_file};
use crate::services::numbering::{OtherSeasons, Reading, TagSeason};
use crate::services::post_processing::{self, ReleaseNames, franchise_of, single_entry};
use crate::services::release_title::SeriesAnchors;
use crate::services::source::UpgradeRejection;
use crate::services::{anibridge, grab_commit, monitoring, release_title};

pub(crate) use taken::TakenNames;

/// A series' season as the tags of its files are read by it. The default
/// knows nothing: a later season's tag is unclear.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnSeason {
    /// Later seasons (above 1) whose tags number the series' own
    /// episodes.
    own: BTreeSet<i32>,
    /// Later seasons whose tags may be the series' or not.
    unclear: BTreeSet<i32>,
    /// Later seasons that would be `own` once the mappings bear them
    /// out, while they are not loaded. Unclear, and still shown.
    unconfirmed: BTreeSet<i32>,
    /// A split part's season and the episodes of the earlier parts in it
    /// (`Numbering::tag_season`): `S06E07` is Steel Ball Run 2nd - 3rd
    /// STAGE's episode 6.
    split: Option<(i32, i32)>,
    /// The series' season is known, so a tag that is none of the above is
    /// another season's.
    known: bool,
    /// The series' names that say a later season.
    titles: Vec<SeasonName>,
    /// Unclear seasons the mappings give to this entry and no other (One
    /// Piece is most of its show's seasons).
    alone: BTreeSet<i32>,
    /// The series' names or stored ids put it in a later season.
    later: bool,
    /// The series is a season's second part or later.
    later_part: bool,
    /// More will be known: the mappings or the series' relations are not
    /// in yet, and may make an unclear tag another season's.
    undecided: bool,
    /// How many episodes the series has, 0 when nothing says: no file is
    /// then read as counting on.
    count: i32,
    /// The episodes before the entry that a number outside a tag may
    /// count on from (`Numbering::absolute_offset`).
    offset: i32,
    /// Seasons the entry starts partway into, with the episodes before it
    /// there: a tag of one may count on from them.
    placed: BTreeMap<i32, i32>,
    /// The numbers of later seasons that are another entry's, as
    /// `(season, first, last)`. `None` when the mappings cannot say.
    others: Option<Vec<(i32, i32, i32)>>,
    /// The numbers the relation rules give to another entry, whatever the
    /// season (`anime_relations::numbers_elsewhere`).
    elsewhere: &'static [EpisodeRange],
    /// The files of the folder that Ryokan's imports left, by their path
    /// (`taken::standing_imports`). Only looked up for a folder with files
    /// that count on.
    imports: HashSet<String>,
}

/// Whose a file is and the episodes it holds, numbered as the series'
/// are as far as its name can be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Whose {
    pub owner: Owner,
    pub season: Option<i32>,
    pub first: i32,
    pub last: i32,
    /// The episodes it holds if its number counts on from the earlier
    /// entries, where that is not certain.
    pub maybe: Option<(i32, i32)>,
}

/// How many episodes a run of files counts on from. Not `sure`: the
/// numbers may be something else.
#[derive(Debug, Clone, Copy)]
struct CountsOn {
    offset: i32,
    season: Option<i32>,
    sure: bool,
}

/// Whose a file is, by its season tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// The series' own, with the episodes it holds in the series'
    /// numbering.
    Series {
        first: i32,
        last: i32,
    },
    OtherSeason,
    Unclear,
}

impl OwnSeason {
    /// A series known to be a first season, for tests of a reader that has
    /// no database.
    #[cfg(test)]
    pub(crate) fn first() -> Self {
        Self {
            known: true,
            ..Self::default()
        }
    }

    /// What is on record for a series. Reads the database and the loaded
    /// mappings, never the network.
    pub async fn load(db: &SqlitePool, series_id: i64) -> Self {
        match series::get_by_id(db, series_id).await {
            Ok(Some(row)) => Self::of(db, &row).await,
            _ => Self::default(),
        }
    }

    async fn of(db: &SqlitePool, row: &series::Series) -> Self {
        let placements = anibridge::tvdb_placements_if_loaded(row.anilist_id).await;
        Self::of_placed(db, row, placements).await
    }

    /// `placements` is where the mappings put the entry, `None` while
    /// they are not loaded.
    async fn of_placed(
        db: &SqlitePool,
        row: &series::Series,
        placements: Option<Vec<anibridge::TvdbPlacement>>,
    ) -> Self {
        let mut names = vec![
            row.title.clone(),
            row.title_romaji.clone(),
            row.title_english.clone(),
            row.title_native.clone(),
        ];
        names.extend(row.alternate_title_list());
        let named: BTreeSet<i32> = names
            .iter()
            .filter_map(|name| release_title::named_season(name))
            .collect();
        let later_part = names.iter().any(|name| names_a_later_part(name));
        let titles: Vec<SeasonName> = names.iter().filter_map(|n| SeasonName::of(n)).collect();
        let tvdb = series::tvdb_ids(db, row.id).await.ok().flatten();
        let tvdb_season = tvdb.map(|(_, season)| season).filter(|s| *s > 0);

        let mut own: BTreeSet<i32> = named
            .iter()
            .copied()
            .chain(tvdb_season)
            .filter(|s| *s > 1)
            .collect();
        let mut unclear = BTreeSet::new();
        let mut shared = false;
        // A later part starts past its season's first episode, so the
        // season's tags number the earlier part's episodes too.
        if later_part {
            unclear.append(&mut own);
        }
        if let Some((tvdb_id, season)) = tvdb
            && own.contains(&season)
            && shares_tvdb_season(db, row.id, tvdb_id, season).await
        {
            own.remove(&season);
            unclear.insert(season);
            shared = true;
        }
        let numbering = row.numbering();
        let count = monitoring::known_episode_count(db, row, None).await;
        let offset = numbering.absolute_offset();
        let split = numbering
            .tag_season
            .filter(|tag| tag.season > 1 && numbering.reading == Reading::Absolute)
            .map(|tag| (tag.season, tag.prior));
        let later = split.is_some() || !own.is_empty() || !unclear.is_empty();
        // The mappings only take certainty away: an entry they place in a
        // later season (Suzumiya Haruhi (2009) is in two) may well have
        // that tag on its files. Not loaded, they may take any of it.
        let Some(placements) = placements else {
            return Self {
                own: BTreeSet::new(),
                unclear,
                unconfirmed: own,
                split,
                known: false,
                alone: BTreeSet::new(),
                later,
                later_part,
                undecided: true,
                count,
                offset,
                // Checked against the mappings when it was stored.
                placed: numbering
                    .tag_season
                    .map(|tag| (tag.season, tag.prior))
                    .into_iter()
                    .collect(),
                others: None,
                elsewhere: anime_relations::numbers_elsewhere(row.anilist_id, offset),
                imports: HashSet::new(),
                titles,
            };
        };
        let placements: Vec<_> = placements.into_iter().filter(|p| p.season > 0).collect();
        // A stored season comes from a Seerr request, whose numbers are
        // usually TMDB's. One the mappings don't place the entry in is not
        // TVDB's, and its tag on a file may be another entry's.
        if let Some(season) = tvdb_season
            && !placements.is_empty()
            && placements.iter().all(|p| p.season != season)
            && !named.contains(&season)
            && own.remove(&season)
        {
            unclear.insert(season);
        }
        let alone_in = |season: i32| placements.iter().filter(|p| p.season == season).count() == 1;
        for placed in placements.iter().filter(|p| p.season > 1) {
            let from_its_start = placed.episode_offset.unwrap_or(0) == 0 && alone_in(placed.season);
            if !(from_its_start && own.contains(&placed.season)) {
                own.remove(&placed.season);
                unclear.insert(placed.season);
            }
        }
        let placed = placed_partway(&placements, offset);
        let others = others_in(row.anilist_id, &placements, own.iter().chain(&unclear)).await;
        let mut alone = BTreeSet::new();
        if !later_part && !shared {
            for &season in &unclear {
                if alone_in_season(row.anilist_id, season, &placements).await {
                    alone.insert(season);
                }
            }
        }
        let has_season = split.is_some() || tvdb_season.is_some() || !named.is_empty();
        let first = if has_season || later_part {
            Some(false)
        } else {
            is_first_season(db, row, &placements).await
        };
        Self {
            own,
            unclear,
            unconfirmed: BTreeSet::new(),
            split,
            known: has_season || first == Some(true),
            alone,
            later,
            later_part,
            undecided: first.is_none(),
            count,
            offset,
            placed,
            others,
            elsewhere: anime_relations::numbers_elsewhere(row.anilist_id, offset),
            imports: HashSet::new(),
            titles,
        }
    }

    /// Whose a file is that holds `first` to `last` of `season`, by itself:
    /// a folder's files are read by [`OwnSeason::whose`].
    pub fn owner(&self, season: Option<i32>, first: i32, last: i32) -> Owner {
        let as_numbered = Owner::Series { first, last };
        match season {
            None | Some(1) => as_numbered,
            // Specials, which the scan leaves out already.
            Some(season) if season < 1 => Owner::OtherSeason,
            Some(season) => match self.split {
                Some((split, offset)) if split == season && first > offset => Owner::Series {
                    first: first - offset,
                    last: last - offset,
                },
                Some((split, _)) if split == season => Owner::Unclear,
                _ if self.unclear.contains(&season) => Owner::Unclear,
                _ if self.own.contains(&season) => as_numbered,
                _ if self.known => Owner::OtherSeason,
                _ => Owner::Unclear,
            },
        }
    }

    /// Whether the file goes when the series is deleted with its files. A
    /// wrong yes destroys another season's episode, so this asks more than
    /// [`OwnSeason::owner`]. For a folder numbered by the show's seasons:
    /// there `S01E05` is the episode TVDB calls that, unless the file is
    /// [`Known`] to be the series'.
    ///
    /// A number that surely counts on from the earlier entries
    /// ([`OwnSeason::whose`]) is no first season's, and neither is one in a
    /// folder under this season's whole name. Such a file only stays when the
    /// mappings give its episode to another entry all the same.
    fn deletes(&self, file: &EpisodeFile, whose: &Whose, shares: &Shares, known: &Known) -> bool {
        let season = season_of_name(file);
        let counts_on =
            matches!(whose.owner, Owner::Series { .. }) && whose.first != file.episode_number;
        if counts_on || self.titles_its_folder(file) {
            return known.is_the_series(file) || !shares.gives_away(season.unwrap_or(1), file);
        }
        let has_it = shares.has(season.unwrap_or(1), file);
        self.deletes_of(file, season, has_it, known)
    }

    /// [`OwnSeason::deletes`] for a file of `season`, by its own name or the
    /// `Season N` folder it is in. `has_it` is the mappings' word on whether
    /// the series, and no other entry, has what is in it.
    fn deletes_of(
        &self,
        file: &EpisodeFile,
        season: Option<i32>,
        has_it: Option<bool>,
        known: &Known,
    ) -> bool {
        match self.owner(season, file.episode_number, file.episode_last) {
            Owner::Series { .. } => {
                let first_seasons = self.later && season.is_none_or(|season| season == 1);
                known.is_the_series(file)
                    || has_it.unwrap_or(!first_seasons || self.names_its_season(file))
            }
            Owner::Unclear => season.is_some_and(|season| {
                self.has_alone(season, has_it)
                    || file.season_number.is_none() && self.is_this_part(season, base_name(file))
            }),
            Owner::OtherSeason => false,
        }
    }

    /// Whether what is in the release folder `name`, named for `season`,
    /// goes with the series. The folder's name alone says: a file in it that
    /// is called otherwise (`Show S1 [BDMV]/Show II - PV.mkv`) is no word on
    /// the disc beside it. `number` is an episode's that is tagged with the
    /// season, 0 for any other file, and `has_it` as in
    /// [`OwnSeason::deletes_of`].
    fn deletes_folder(&self, season: i32, name: &str, number: i32, has_it: Option<bool>) -> bool {
        let own = match self.owner(Some(season), number, number) {
            Owner::Series { .. } => has_it != Some(false) && !self.is_the_first_ones(season),
            Owner::Unclear => self.has_alone(season, has_it) || self.is_this_part(season, name),
            Owner::OtherSeason => false,
        };
        own && !self.is_another_part(season, name)
    }

    /// Whether the mappings give an unclear `season` to this entry alone.
    fn has_alone(&self, season: i32, has_it: Option<bool>) -> bool {
        self.alone.contains(&season) && has_it != Some(false)
    }

    /// Whether a release folder named for `season` is the first season's,
    /// and the series is a later one.
    fn is_the_first_ones(&self, season: i32) -> bool {
        self.later && season == 1
    }

    /// Whether `name`, of a season the series shares with an earlier part,
    /// is that of a later part, as the series is.
    fn is_this_part(&self, season: i32, name: &str) -> bool {
        self.later_part && self.unclear.contains(&season) && names_a_later_part(name)
    }

    /// Whether the series is known to be a later season. A file that says
    /// no season, or season 1, can then be an earlier one's.
    pub fn is_later(&self) -> bool {
        self.later
    }

    /// Whether the later `season` is, or may be, the series' own.
    fn may_be_its_own(&self, season: i32) -> bool {
        [&self.own, &self.unclear, &self.unconfirmed]
            .iter()
            .any(|seasons| seasons.contains(&season))
    }

    /// Whether a file whose name gives `season` outside a tag (`Show S2 -
    /// 05`) is another season's, or may still turn out to be. A season that
    /// is unclear for good is not: a split part's own files say it too. And
    /// `S1` is the first season's, where a tag's `S01` is only how Ryokan
    /// names every import.
    fn is_another_ones(&self, season: i32, first: i32, last: i32) -> bool {
        match self.owner(Some(season), first, last) {
            Owner::Series { .. } => season == 1 && self.later,
            Owner::OtherSeason => true,
            Owner::Unclear => self.undecided && !self.may_be_its_own(season),
        }
    }

    /// Whether the show's name in the file ends in the series' own later
    /// season: `Mob Psycho 100 II - S01E03.mkv` is under Ryokan's naming,
    /// which tags every series `S01`, and not the first season's. With more
    /// after the season (`Mob Psycho 100 II - The First Spirits`) it can be
    /// a film's or an OVA's, an entry of its own.
    fn names_its_season(&self, file: &EpisodeFile) -> bool {
        release_title::parse(base_name(file))
            .series_title
            .is_some_and(|show| {
                season_at_the_end(&show).is_some_and(|s| self.own.contains(&s))
                    && !names_a_later_part(&show)
            })
    }

    /// Whether `name`, of a disc of the series' own season, is that of a
    /// later part (`Show Season 3 Part 2`) which is another entry's. Discs
    /// are sold in parts too, so not when the series is known to be the
    /// whole season.
    fn is_another_part(&self, season: i32, name: &str) -> bool {
        let shared = self
            .others
            .as_ref()
            .is_none_or(|others| others.iter().any(|(of, ..)| *of == season));
        !self.later_part && shared && names_a_later_part(name)
    }

    /// The reading for an entry that need not be in the library, `offset`
    /// episodes after the ones before it: for the numbers of its files,
    /// not for whose a tag is.
    pub async fn of_entry(entry: &AnimeEntry, offset: i32) -> Self {
        let placements: Vec<_> = anibridge::tvdb_placements(entry.id)
            .await
            .into_iter()
            .filter(|p| p.season > 0)
            .collect();
        let own: BTreeSet<i32> = [
            &entry.title_romaji,
            &entry.title_english,
            &entry.title_native,
        ]
        .into_iter()
        .filter_map(|name| release_title::named_season(name))
        .chain(placements.iter().map(|p| p.season))
        .filter(|season| *season > 1)
        .collect();
        let count = entry.episodes.unwrap_or(0);
        Self {
            count,
            offset,
            placed: placed_partway(&placements, offset),
            others: others_in(entry.id, &placements, own.iter()).await,
            elsewhere: anime_relations::numbers_elsewhere(entry.id, offset),
            own,
            ..Self::default()
        }
    }

    /// Whose each of a folder's files is, in their order. Files named
    /// alike are read together, so a file that is on its own ambiguous
    /// (`S01E12` in a second part of 12 episodes) is read as the ones
    /// beside it are.
    pub fn whose(&self, files: &[EpisodeFile]) -> Vec<Whose> {
        let counts_on = self.runs_counting_on(files);
        files
            .iter()
            .map(|file| {
                let (first, last) = (file.episode_number, file.episode_last);
                let mut maybe = None;
                if let Some(run) = counts_on.get(run_of(file))
                    && !self.imports.contains(&file.filename)
                    && self.is_own_counted_on(run.offset, first, last)
                {
                    let (first, last) = (first - run.offset, last - run.offset);
                    if run.sure {
                        return Whose {
                            owner: Owner::Series { first, last },
                            season: run.season,
                            first,
                            last,
                            maybe,
                        };
                    }
                    maybe = Some((first, last));
                }
                let owner = match self.owner(file.season_number, first, last) {
                    Owner::OtherSeason | Owner::Unclear if self.titles_its_folder(file) => {
                        Owner::Series { first, last }
                    }
                    owner => owner,
                };
                let (first, last) = match owner {
                    Owner::Series { first, last } => (first, last),
                    Owner::OtherSeason | Owner::Unclear => (first, last),
                };
                Whose {
                    owner,
                    season: file.season_number,
                    first,
                    last,
                    maybe,
                }
            })
            .collect()
    }

    /// The runs of `files` named alike ([`run_of`]) that count on.
    fn runs_counting_on<'a>(&self, files: &'a [EpisodeFile]) -> HashMap<&'a str, CountsOn> {
        let mut runs: HashMap<&str, Vec<&EpisodeFile>> = HashMap::new();
        for file in files {
            runs.entry(run_of(file)).or_default().push(file);
        }
        runs.into_iter()
            .filter_map(|(run, files)| Some((run, self.counts_on(&files)?)))
            .collect()
    }

    /// The episodes before the series that a run of files named alike
    /// counts on from. `None` when it does not, or when two readings of it
    /// disagree.
    fn counts_on(&self, run: &[&EpisodeFile]) -> Option<CountsOn> {
        if self.count <= 0 {
            return None;
        }
        let past = run.iter().find(|f| f.episode_last > self.count)?;
        let tag = past.tag_season();
        let season = match tag {
            Some(season) => Some(season),
            None => marked_season(&past.filename)?.or(past.season_number),
        };
        let placed = season
            .and_then(|season| self.placed.get(&season))
            .map(|offset| CountsOn {
                offset: *offset,
                season,
                sure: true,
            });
        // A tag counts within its season, never from the first one.
        let bare = match tag {
            Some(_) => None,
            None => self.bare_counts_on(season, run),
        };
        let mut fitting = placed
            .into_iter()
            .chain(bare)
            .filter(|c| c.offset > 0 && self.run_counts_on(c.offset, run));
        let found = fitting.next()?;
        fitting.all(|c| c.offset == found.offset).then_some(found)
    }

    /// Bare numbers read as counted from the first season on. Under a
    /// later season's marker or folder that season has to be the series'
    /// (`S2 - 13` in a first season's second part is season 2's).
    ///
    /// None may be another entry's: in season 2's first part `- 13` is the
    /// second part's episode 1, whose releases need not name the season.
    ///
    /// Not sure of a run when nothing can tell that, or when its one
    /// number past the count is the next one: a disc release numbers an
    /// OVA so (`- 13` after 12 episodes), and taken for episode 1 an
    /// upgrade of that would delete it.
    fn bare_counts_on(&self, season: Option<i32>, run: &[&EpisodeFile]) -> Option<CountsOn> {
        let further = run
            .iter()
            .any(|f| f.episode_last > self.count.saturating_add(1));
        let later = season.filter(|s| *s != 1);
        if later.is_some_and(|season| !self.may_be_its_own(season)) {
            return None;
        }
        let holds = |first: i32, last: i32| {
            run.iter().any(|f| {
                f.episode_last > self.count && f.episode_number <= last && f.episode_last >= first
            })
        };
        // A name with no season can be in any of the series' seasons.
        let another_part = self.others.iter().flatten().any(|(season, first, last)| {
            later.is_none_or(|later| later == *season) && holds(*first, *last)
        });
        let by_a_rule = self
            .elsewhere
            .iter()
            .any(|range| holds(range.start, range.end.unwrap_or(i32::MAX)));
        if another_part || by_a_rule {
            return None;
        }
        Some(CountsOn {
            offset: self.offset,
            season,
            sure: self.others.is_some() && further,
        })
    }

    /// Whether `first` to `last` are the series' episodes, counted on from
    /// `offset`.
    fn is_own_counted_on(&self, offset: i32, first: i32, last: i32) -> bool {
        first > offset && last <= offset.saturating_add(self.count)
    }

    /// Whether a run's numbers count on from `offset`: one is past the
    /// series' own count, and none is one of its first episodes, which
    /// would be an earlier entry's.
    fn run_counts_on(&self, offset: i32, run: &[&EpisodeFile]) -> bool {
        let below = self.count.min(offset);
        run.iter().any(|f| {
            f.episode_last > self.count
                && self.is_own_counted_on(offset, f.episode_number, f.episode_last)
        }) && !run
            .iter()
            .any(|f| f.episode_number <= below && f.episode_last > 0)
    }

    /// Whether the file's season is its folder's, and that folder goes by
    /// the series' whole name. A season that is not the series' own, or may
    /// not be, is then: `Season 2` may number an earlier part's episodes, and
    /// `K-ON! Season 2 (2010)` is K-ON!!'s English title.
    fn titles_its_folder(&self, file: &EpisodeFile) -> bool {
        if self.titles.is_empty() || file.tag_season().is_some() {
            return false;
        }
        folders_of(&file.filename)
            .find(|dir| folder_names_season(dir).is_some())
            .and_then(SeasonName::of)
            .is_some_and(|name| self.titles.contains(&name))
    }

    /// A folder scan read by the series' season. With no episode count
    /// (`known_total` 0) every file is shown and counts, but only an own
    /// file is ever replaced.
    pub fn read(&self, files: Vec<EpisodeFile>, known_total: i64) -> SeriesFiles {
        let mut read = SeriesFiles {
            shows_all: known_total <= 0,
            ..Default::default()
        };
        let whose = self.whose(&files);
        for (mut file, whose) in files.into_iter().zip(whose) {
            if let Some((first, last)) = whose.maybe {
                let held = EpisodeFile {
                    episode_number: first,
                    episode_last: last,
                    ..file.clone()
                };
                if self.undecided {
                    read.undecided.push(held.clone());
                }
                read.maybe.push(held);
            }
            (file.episode_number, file.episode_last) = (whose.first, whose.last);
            match whose.owner {
                Owner::Series { .. } => read.own.push(file),
                Owner::Unclear => {
                    if whose
                        .season
                        .is_some_and(|season| self.unconfirmed.contains(&season))
                    {
                        read.unconfirmed.push(file.clone());
                    } else if self.undecided {
                        read.undecided.push(file.clone());
                    }
                    read.unclear.push(file);
                }
                Owner::OtherSeason if read.shows_all => read.unclear.push(file),
                Owner::OtherSeason => {}
            }
        }
        read
    }
}

/// The folders a file of the scan is in below the series' own, the nearest
/// first.
fn folders_of(filename: &str) -> impl Iterator<Item = &str> {
    filename.rsplit('/').skip(1)
}

/// Whether the mappings give `season` to this entry and no other, in every
/// show they place it in.
async fn alone_in_season(
    anilist_id: i64,
    season: i32,
    placements: &[anibridge::TvdbPlacement],
) -> bool {
    let mut alone = false;
    for placed in placements.iter().filter(|p| p.season == season) {
        let entries = anibridge::lookup_by_tvdb(placed.tvdb_id, Some(season)).await;
        if entries.is_empty() || entries.iter().any(|e| e.anilist_id != Some(anilist_id)) {
            return false;
        }
        alone = true;
    }
    alone
}

/// A file's path up to its episode number: the files named alike share
/// it. The whole path when the number is not found as the name writes it.
fn run_of(file: &EpisodeFile) -> &str {
    let path = file.filename.as_str();
    let bytes = path.as_bytes();
    let start = path.rfind('/').map_or(0, |slash| slash + 1);
    let mut at = start;
    while at < bytes.len() {
        let digits = bytes[at..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        // `E12`, `Ep12` and `1x12`, but not the `1` of `S1`.
        let opens = at == start
            || !bytes[at - 1].is_ascii_alphanumeric()
            || matches!(bytes[at - 1].to_ascii_lowercase(), b'e' | b'p' | b'x');
        if digits > 0 && opens && path[at..at + digits].parse() == Ok(file.episode_number) {
            return &path[..at];
        }
        at += digits.max(1);
    }
    path
}

/// The season a file's own name gives outside a tag (`S2 - 13`):
/// `Some(None)` when it gives none, `None` when it gives several.
fn marked_season(path: &str) -> Option<Option<i32>> {
    let base = path.rsplit('/').next().unwrap_or(path);
    let seasons = release_title::parse(base).seasons;
    match seasons.numbers.as_slice() {
        _ if seasons.hint_only => Some(None),
        [] => Some(None),
        [season] => Some(Some(*season)),
        _ => None,
    }
}

/// The seasons `placements` start the entry partway into, with the
/// episodes before it there. None for an entry nothing counts on to.
fn placed_partway(placements: &[anibridge::TvdbPlacement], offset: i32) -> BTreeMap<i32, i32> {
    placements
        .iter()
        .filter(|p| offset > 0 && placements.iter().filter(|q| q.season == p.season).count() == 1)
        .filter_map(|p| Some((p.season, p.episode_offset.filter(|before| *before > 0)?)))
        .collect()
}

/// The numbers of `seasons` the mappings give to an entry other than
/// `anilist_id`. `None` when they do not know the show, or name another
/// entry in one of the seasons and not where it is there.
async fn others_in(
    anilist_id: i64,
    placements: &[anibridge::TvdbPlacement],
    seasons: impl Iterator<Item = &i32>,
) -> Option<Vec<(i32, i32, i32)>> {
    let tmdb = anibridge::lookup_tmdb_by_anilist(anilist_id).await;
    let tvdb = placements.first().map(|p| p.tvdb_id);
    if tmdb.is_none() && tvdb.is_none() {
        return None;
    }
    let mut others = Vec::new();
    for &season in seasons {
        if let Some(tmdb) = tmdb {
            for span in anibridge::tmdb_episode_spans(tmdb, season).await {
                if span.anilist_id != anilist_id {
                    others.push((season, span.tmdb_start, span.tmdb_end));
                }
            }
        }
        // TMDB can keep in one season what TVDB splits.
        let Some(tvdb) = tvdb else { continue };
        for other in anibridge::lookup_by_tvdb(tvdb, Some(season)).await {
            let Some(id) = other.anilist_id.filter(|id| *id != anilist_id) else {
                continue;
            };
            for placed in anibridge::tvdb_placements(id).await {
                if (placed.tvdb_id, placed.season) == (tvdb, season) {
                    let first = placed.episode_offset?.saturating_add(1);
                    others.push((season, first, placed.last.unwrap_or(i32::MAX)));
                }
            }
        }
    }
    Some(others)
}

/// Whether another library series is stored under the same TVDB season:
/// two parts of it, and the season's tags number both.
async fn shares_tvdb_season(db: &SqlitePool, series_id: i64, tvdb_id: i64, season: i32) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM series WHERE tvdb_id = ? AND tvdb_season = ? AND id != ?",
    )
    .bind(tvdb_id)
    .bind(season)
    .bind(series_id)
    .fetch_one(db)
    .await
    .is_ok_and(|others| others > 0)
}

/// The lowest and the highest episode some files hold, `None` for no file.
type Run = Option<(i32, i32)>;

fn joined(a: Run, b: Run) -> Run {
    match (a, b) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
        _ => a.or(b),
    }
}

/// The files of one season in a download, by how they say that they are of
/// it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeasonRun {
    /// `S02E05`.
    tagged: Run,
    /// `Show S2 - 05`.
    marked: Run,
    /// By their folder or the show's name alone (`Season 2/Show - 05`).
    unmarked: Run,
}

impl SeasonRun {
    pub fn add(&mut self, season: i32, span: &media::EpisodeSpan) {
        let run = if span.season == Some(season) {
            &mut self.tagged
        } else if span.marked_season == Some(season) {
            &mut self.marked
        } else {
            &mut self.unmarked
        };
        *run = joined(*run, Some((span.first, span.last)));
    }

    fn untagged(&self) -> Run {
        joined(self.marked, self.unmarked)
    }

    fn whole(&self) -> Run {
        joined(self.tagged, self.untagged())
    }

    fn last(&self) -> i32 {
        self.whole().map_or(0, |(_, last)| last)
    }
}

/// The seasons of a download that are other entries' of the show than
/// `row`. `held` is every season its files name.
///
/// Only a download that names several says so. One with nothing but
/// `S01Exx` can be a later season's own, numbered from 1 as AniList has it.
///
/// - A first season's download: the later ones. Not a folder that only
///   numbers on inside the series' own episodes: AniList keeps Naruto as one
///   entry of 220, and groups put it in `Season 01` to `Season 05`.
/// - Where the series' own season is there and certain: all the others.
///   Its names give it (`Season 2`), or it is the TVDB season the series
///   starts part-way into and the files run to the series' last episode.
/// - Where only the mappings give it: season 1. Groups count the later
///   seasons of some shows another way than TVDB. Not where season 2's files
///   would then be the only ones to read as the series' episodes.
///
/// A series whose season is not in the download is left alone: its cours
/// may be what the download calls `S01` and `S02`. So is one whose names and
/// TVDB disagree on its season, when only the names' is there.
///
/// Leaving a season out takes away the clash of two files for one episode,
/// which is what stops the import from filing an earlier part's episodes as
/// a later part's. So a later part is left alone as well where its own
/// season's files can be that part's ([`counts_from_an_earlier_part`]).
pub async fn other_seasons(
    db: &SqlitePool,
    row: &series::Series,
    held: &BTreeMap<i32, SeasonRun>,
) -> OtherSeasons {
    if held.len() < 2 || single_entry::has_one_slot(row) {
        return OtherSeasons::default();
    }
    // Not in yet, the mappings can't say that TVDB's season is another than
    // the names'.
    let Some(placements) = anibridge::tvdb_placements_if_loaded(row.anilist_id).await else {
        return OtherSeasons::default();
    };
    // TVDB keeps it with the specials, so none of the show's seasons is its
    // own, whatever number its name has (Re:Zero's Break Time 2nd Season).
    if !placements.is_empty() && placements.iter().all(|p| p.season == 0) {
        return OtherSeasons::default();
    }
    if post_processing::first_season_only(db, row).await {
        let later = held.keys().copied().filter(|season| *season > 1);
        return OtherSeasons {
            by_tag: later.clone().collect(),
            by_name: later
                .filter(|season| !numbers_on(row, *season, held))
                .collect(),
            ..OtherSeasons::default()
        };
    }
    let names = grab_commit::series_names(row);
    let by_name: BTreeSet<i32> = names
        .iter()
        .filter_map(|name| release_title::named_season(name))
        .collect();
    let mut own: BTreeSet<i32> = row.tag_season().map(|tag| tag.season).into_iter().collect();
    // A season TVDB's id was stored without reads as 1.
    let stored = series::tvdb_ids(db, row.id).await.ok().flatten();
    own.extend(stored.map(|(_, season)| season).filter(|s| *s > 1));
    own.extend(placements.iter().map(|p| p.season).filter(|s| *s > 0));

    // Whose the season is that the names give is not certain.
    let is_there = |season: &i32| held.contains_key(season);
    if !own.is_empty()
        && !by_name.is_empty()
        && own.is_disjoint(&by_name)
        && !own.iter().any(is_there)
    {
        return OtherSeasons::default();
    }
    own.extend(&by_name);

    let starts = row.numbering().tag_season;
    // A later part whose start is not on record, or the user has its
    // releases count from 1.
    let is_a_part = || {
        row.tag_season().is_some()
            || placements
                .iter()
                .any(|p| p.season > 0 && p.episode_offset > Some(0))
            || names.iter().any(|name| {
                let part = release_title::parse(name).seasons.part;
                part.is_some_and(|part| part > 1)
            })
    };
    let starts_a_season = placements
        .iter()
        .any(|p| p.season > 0 && p.episode_offset == Some(0));
    if starts.is_none() && !starts_a_season && is_a_part() {
        return OtherSeasons::default();
    }
    let Ok(from_an_earlier_part) = counts_from_an_earlier_part(row, held) else {
        return OtherSeasons::default();
    };

    let runs_to_its_end = starts.is_some_and(|tag| {
        let run = held.get(&tag.season);
        run.is_some_and(|run| reaches_the_end(row, tag, run.last()))
    });
    let named_so = by_name.len() == 1 && by_name.iter().all(is_there);
    let mut others: Vec<i32> = held.keys().copied().filter(|s| !own.contains(s)).collect();
    if !(named_so || runs_to_its_end) {
        // Season 2's files stay in, and would pass for the series' own with
        // season 1's gone and none of its own beside them.
        let holds_its_own = own.iter().any(|season| {
            let prior = starts.filter(|tag| tag.season == *season);
            let prior = prior.map_or(0, |tag| tag.prior);
            let run = held.get(season).and_then(SeasonRun::whole);
            run.is_some_and(|(first, last)| last > prior && !is_past_the_end(row, prior, first))
        });
        let is_alone = others.len() == 1 && own.iter().any(is_there);
        others.retain(|season| *season == 1 && (is_alone || holds_its_own));
    }
    OtherSeasons {
        from_an_earlier_part: from_an_earlier_part.into_iter().collect(),
        ..OtherSeasons::all(others)
    }
}

/// Whether a run of TVDB's season `tag` up to `last` holds the last episode
/// of `row`, which starts part-way into it.
fn reaches_the_end(row: &series::Series, tag: TagSeason, last: i32) -> bool {
    is_past_the_end(row, tag.prior, last.saturating_add(1))
}

/// Whether `number` of a season comes after the last episode of `row`, which
/// has `prior` before it there. False when its count is not known.
fn is_past_the_end(row: &series::Series, prior: i32, number: i32) -> bool {
    let count = row.episodes.filter(|n| *n > 0);
    count.is_some_and(|count| number > prior.saturating_add(count))
}

/// The season `row` starts part-way into, when the files of it with no tag
/// count from the first episode of an earlier part and would be read as the
/// series' own: `Season 2/Show - 01` to `25`, for a second part of twelve
/// after thirteen.
///
/// `Err` where nothing says whose they are. They stop before the season does,
/// and a folder of the part alone can go by the season. Or they are numbered
/// straight through the show, and would be read from the season's start.
fn counts_from_an_earlier_part(
    row: &series::Series,
    held: &BTreeMap<i32, SeasonRun>,
) -> Result<Option<i32>, ()> {
    let numbering = row.numbering();
    let Some(tag) = numbering.tag_season else {
        return Ok(None);
    };
    let run = held.get(&tag.season).copied().unwrap_or_default();
    // Numbered straight through the show (`Season 2/Show - 25` after 24),
    // where the series' own bare numbers count from its season's start.
    let before = held.range(..tag.season).map(|(_, run)| run.last()).max();
    if numbering.absolute_offset() == tag.prior
        && let (Some((first, _)), Some(before)) = (run.untagged(), before)
        && first == before.saturating_add(1)
    {
        return Err(());
    }
    let Some((_, last)) = run.untagged().filter(|(first, _)| *first <= tag.prior) else {
        return Ok(None);
    };
    // A split part reads every number from there by itself.
    if numbering.run_offset(1) == tag.prior {
        return Ok(None);
    }
    // Beside `S02E14` they are extras in the season's folder.
    if reaches_the_end(row, tag, last) || run.tagged.is_some() {
        return Ok(Some(tag.season));
    }
    Err(())
}

/// Whether the files of `season` that have no tag of it may be episodes of
/// `row`, a first season, all the same: they number on from the seasons
/// before in the download, and the series has that many. With no count known
/// it may have.
fn numbers_on(row: &series::Series, season: i32, held: &BTreeMap<i32, SeasonRun>) -> bool {
    let Some((first, last)) = held.get(&season).and_then(SeasonRun::untagged) else {
        return false;
    };
    let before = held.range(..season).map(|(_, run)| run.last()).max();
    let follows = first > before.unwrap_or(1);
    let count = row
        .episodes
        .and_then(|n| plausible_episode_count(n.into()))
        .unwrap_or(i32::MAX);
    // A bundled OVA is numbered on, and a disc splits an episode in two.
    let end = count.saturating_add(post_processing::OVERFLOW_ALLOWANCE as i32);
    follows && first <= count && last <= end
}

/// Whether everything that could say whose a file in the series' folder is
/// has come in. A season can be unclear all the same.
pub async fn is_settled(db: &SqlitePool, row: &series::Series) -> bool {
    !OwnSeason::of(db, row).await.undecided
}

/// Whether a series whose names and stored ids say nothing can only be a
/// first season: its offset was worked out and is 0, and the mappings
/// have it in TVDB's season 1 or, where they do not place it, it has no
/// prequel of any kind. The offset alone is not enough: it counts TV
/// seasons, and a season can follow a film. `None` while the offset is not
/// known.
async fn is_first_season(
    db: &SqlitePool,
    row: &series::Series,
    placements: &[anibridge::TvdbPlacement],
) -> Option<bool> {
    if !placements.is_empty() && !placements.iter().any(|p| p.season == 1) {
        return Some(false);
    }
    match series::absolute_offset_if_known(db, row.id).await {
        Ok(Some(0)) => Some(
            !placements.is_empty() || !local_metadata::has_earlier_entry(db, row.anilist_id).await,
        ),
        Ok(Some(_)) => Some(false),
        _ => None,
    }
}

/// A series' folder scan, read by [`OwnSeason::read`].
#[derive(Debug, Clone, Default)]
pub struct SeriesFiles {
    /// The series' own files, numbered as its episodes are.
    pub own: Vec<EpisodeFile>,
    /// Files whose season may be the series' or another's.
    pub unclear: Vec<EpisodeFile>,
    /// Files in a folder that goes by another entry's name (`K-On!!` in
    /// K-ON!'s folder). A name alone is less than a season, so they still
    /// count as on disk: read wrongly, it must not download the series'
    /// episodes again. Never deleted and never replaced.
    pub another_entrys: Vec<EpisodeFile>,
    /// Files whose own name says they are something else: a special or an
    /// extra numbered beside the episodes, another series' of the
    /// franchise or of the library (or, where it names no show, its folder's
    /// name). Never shown as the episode, deleted for it or replaced.
    /// They count as on disk: a name read wrongly must not download the
    /// episode again.
    pub named_otherwise: Vec<EpisodeFile>,
    /// The unclear files whose name says nothing the series goes by: a
    /// short form or another language's title of it, or another show. No
    /// delete takes one, whatever its season.
    unplaced: Vec<EpisodeFile>,
    /// Those of them the pages show, since only a person can tell: like any
    /// other file, one of an unclear season is not.
    unplaced_shown: Vec<EpisodeFile>,
    /// The unclear files that are the series' own by its names or stored
    /// ids, read while the mappings were not loaded: shown as before.
    unconfirmed: Vec<EpisodeFile>,
    /// The other unclear files, and copies as in `maybe`, while more is
    /// still to come that could say whose they are or what they hold.
    undecided: Vec<EpisodeFile>,
    /// Copies of the files whose number may count on from the earlier
    /// entries, under the episode they would then hold. The file itself is
    /// above under the number in its name, and only the readers that keep
    /// an episode from being downloaded take these for it.
    maybe: Vec<EpisodeFile>,
    shows_all: bool,
}

/// Whether `file` is a commentary and one of `files` that is none holds an
/// episode of it.
fn is_commentary_among<'a>(
    file: &EpisodeFile,
    mut files: impl Iterator<Item = &'a EpisodeFile>,
) -> bool {
    file.is_commentary()
        && files.any(|f| !f.is_commentary() && f.episodes().any(|episode| file.holds(episode)))
}

impl SeriesFiles {
    /// The files the pages show.
    pub fn shown(&self) -> impl Iterator<Item = &EpisodeFile> {
        self.own
            .iter()
            .chain(
                self.unclear
                    .iter()
                    .chain(&self.another_entrys)
                    .filter(|_| self.shows_all),
            )
            .chain(
                self.unconfirmed
                    .iter()
                    .chain(&self.unplaced_shown)
                    .filter(|_| !self.shows_all),
            )
    }

    /// The episodes the pages call on disk: the series page, the library
    /// card, the calendar, the Sonarr shim's counts.
    pub fn shown_episodes(&self) -> HashSet<i32> {
        episodes(self.shown())
    }

    /// The files that are the series' own or may be, the own ones first and
    /// the [`Self::is_unplaced`] ones last: what a person's delete, the tags
    /// and the bookkeeping of an import go by.
    pub fn held(&self) -> impl Iterator<Item = &EpisodeFile> {
        self.own.iter().chain(&self.unclear)
    }

    /// Whether the file's name says nothing the series goes by, so that
    /// nothing may delete or replace it as the series' episode.
    pub fn is_unplaced(&self, file: &EpisodeFile) -> bool {
        self.unplaced.iter().any(|f| f.filename == file.filename)
    }

    /// Whether `file` is a commentary ([`EpisodeFile::is_commentary`]) kept
    /// beside its episode. An import that replaces the episode leaves it
    /// where it is. One with no such file beside it is the episode's file
    /// and is replaced as any other. The file beside it need not be known
    /// to be the series', since a copy kept for nothing costs less than one
    /// deleted.
    pub fn is_commentary_beside(&self, file: &EpisodeFile) -> bool {
        is_commentary_among(file, self.held())
    }

    /// Adds the files whose name says nothing the series goes by, as `read`
    /// by its season. Another season's are left out, as ever.
    fn add_unplaced(&mut self, read: SeriesFiles) {
        self.unplaced_shown = read.shown().cloned().collect();
        self.unplaced = read.held().cloned().collect();
        self.unclear.extend(read.own);
        self.unclear.extend(read.unclear);
        self.maybe.extend(read.maybe);
        self.undecided.extend(read.undecided);
    }

    /// The same with the episodes they may hold instead: what the record of
    /// an episode as downloaded can rest on.
    pub fn own_or_maybe(&self) -> Vec<EpisodeFile> {
        self.held().chain(&self.maybe).cloned().collect()
    }

    /// The files that are not, or may not be, the series' own.
    fn not_own(&self) -> impl Iterator<Item = &EpisodeFile> {
        self.unclear
            .iter()
            .chain(&self.another_entrys)
            .chain(&self.named_otherwise)
    }

    /// Every file that keeps an episode from being downloaded by itself,
    /// the own ones first.
    pub fn present(&self) -> Vec<EpisodeFile> {
        self.own
            .iter()
            .chain(self.not_own())
            .chain(&self.maybe)
            .cloned()
            .collect()
    }

    /// The episodes nothing automatic takes for missing: monitoring,
    /// Wanted, the searches, RSS.
    pub fn present_episodes(&self) -> HashSet<i32> {
        episodes(self.own.iter().chain(self.not_own()).chain(&self.maybe))
    }

    /// Count `episodes` as on disk though no file of theirs was seen, for a
    /// folder that could not be read (`library_root::held_files`). Unclear
    /// ones, so none is replaced unseen.
    pub fn hold(&mut self, episodes: impl IntoIterator<Item = i32>) {
        self.unclear
            .extend(episodes.into_iter().map(|episode| EpisodeFile {
                filename: String::new(),
                episode_number: episode,
                episode_last: episode,
                season_number: None,
                quality: String::new(),
                size_bytes: 0,
                size_display: String::new(),
                modified_secs: None,
                is_special: false,
            }));
    }

    /// Why nothing replaces `file`, one of the unclear ones.
    pub fn refusal(file: &EpisodeFile) -> UpgradeRejection {
        if file.filename.is_empty() {
            UpgradeRejection::FileNotSeen
        } else {
            UpgradeRejection::SeasonUnclear
        }
    }

    /// The episodes of the files that are still in `left`, a later scan.
    /// Each is the one its file was read as here, beside all the others:
    /// what is left of a run may no longer say.
    pub fn episodes_left(&self, left: &[EpisodeFile]) -> HashSet<i32> {
        episodes(
            self.held()
                .filter(|file| left.iter().any(|f| f.filename == file.filename)),
        )
    }

    /// The episodes held only by a file that is not, or may not be, the
    /// series' own, or that may hold another. Nothing automatic takes a
    /// release for one: the import would leave the file where it is, and
    /// the release would be an extra copy of it, again for each better one.
    pub fn unclear_episodes(&self) -> HashSet<i32> {
        let own = episodes(self.own.iter());
        episodes(self.not_own().chain(&self.maybe))
            .difference(&own)
            .copied()
            .collect()
    }

    /// The episodes held only by a file that may yet turn out to be
    /// another season's.
    pub fn undecided_episodes(&self) -> HashSet<i32> {
        let settled = self
            .own
            .iter()
            .chain(self.unclear.iter().filter(|file| !self.is_undecided(file)));
        let settled = episodes(settled);
        episodes(self.undecided.iter())
            .difference(&settled)
            .copied()
            .collect()
    }

    /// Whether the file may yet turn out to be another season's.
    pub fn is_undecided(&self, file: &EpisodeFile) -> bool {
        self.undecided.iter().any(|f| f.filename == file.filename)
    }
}

/// The episodes of `files`, every one of a multi-episode file's. A file
/// numbered 0 or below holds none.
fn episodes<'a>(files: impl Iterator<Item = &'a EpisodeFile>) -> HashSet<i32> {
    files
        .filter(|f| f.episode_number > 0)
        .flat_map(|f| f.episodes())
        .collect()
}

/// The files whose episode the series' names settle, read again with them.
fn read_by_names(row: &series::Series, files: &mut [EpisodeFile]) {
    if files.iter().any(media::names_settle) {
        media::read_by_names(files, &series_anchors(row));
    }
}

/// Whether the nearest folder of `filename` whose name says whose it is
/// goes by another entry's (`identify::folder_is_another_entrys`).
fn in_another_entrys_folder(franchise: &Franchise, filename: &str) -> bool {
    folders_of(filename)
        .find_map(|dir| identify::folder_is_another_entrys(franchise, dir))
        .unwrap_or(false)
}

/// The files kept in a folder of another entry's name taken out of
/// `files`, and those files. Only a file that no tag and no folder gives
/// a season is asked about: a tag is [`OwnSeason::owner`]'s to judge, and
/// Ryokan's own imports carry one. With no cached metadata there is no
/// other entry to know of.
async fn split_by_folder_name(
    db: &SqlitePool,
    row: &series::Series,
    files: Vec<EpisodeFile>,
) -> (Vec<EpisodeFile>, Vec<EpisodeFile>) {
    let folder = |file: &EpisodeFile| {
        let (dirs, _) = file.filename.rsplit_once('/')?;
        file.season_number.is_none().then(|| dirs.to_string())
    };
    // One file for each folder.
    let asked: HashMap<String, String> = files
        .iter()
        .filter_map(|file| Some((folder(file)?, file.filename.clone())))
        .collect();
    if asked.is_empty() {
        return (files, Vec::new());
    }
    let Some(franchise) = franchise_of(db, row).await else {
        return (files, Vec::new());
    };
    let others: HashSet<String> = asked
        .into_iter()
        .filter(|(_, filename)| in_another_entrys_folder(&franchise, filename))
        .map(|(dirs, _)| dirs)
        .collect();
    files
        .into_iter()
        .partition(|file| !folder(file).is_some_and(|dirs| others.contains(&dirs)))
}

/// A series' folder scan, read by its files' names, their folders' and its
/// season. What its season is, is only looked up for a file tagged with a
/// later one or numbered past the series' last episode.
pub async fn read_files(
    db: &SqlitePool,
    series_id: i64,
    known_total: i64,
    files: Vec<EpisodeFile>,
) -> SeriesFiles {
    let row = if files.is_empty() {
        None
    } else {
        series::get_by_id(db, series_id).await.ok().flatten()
    };
    let library = names::Library::default();
    let row = row.as_ref();
    read_for(db, series_id, row, known_total, files, &library, false).await
}

/// [`read_files`], for a row and a library that are at hand. `strangers`: none
/// of the files is an import of Ryokan's, though one can seem to be by its name
/// (`taken::named_by_mistake`).
async fn read_for(
    db: &SqlitePool,
    series_id: i64,
    row: Option<&series::Series>,
    known_total: i64,
    mut files: Vec<EpisodeFile>,
    library: &names::Library,
    strangers: bool,
) -> SeriesFiles {
    let (mut named_otherwise, mut another_entrys) = (Vec::new(), Vec::new());
    let mut unplaced = Vec::new();
    if let Some(row) = row {
        read_by_names(row, &mut files);
        let by_name = names::split(db, row, files, library).await;
        named_otherwise = [by_name.extras, by_name.others].concat();
        unplaced = by_name.unplaced;
        files = by_name.episodes;
        (files, another_entrys) = split_by_folder_name(db, row, files).await;
    }
    let needs_season = files
        .iter()
        .chain(&unplaced)
        .any(|f| f.season_number.is_some_and(|s| s > 1) || i64::from(f.episode_last) > known_total);
    let mut season = if needs_season {
        OwnSeason::load(db, series_id).await
    } else {
        OwnSeason::default()
    };
    let counts_on = |files: &[EpisodeFile]| !season.runs_counting_on(files).is_empty();
    if !strangers && (counts_on(&files) || counts_on(&unplaced)) {
        let lists = [&files, &unplaced, &named_otherwise, &another_entrys];
        let scanned = lists.map(Vec::as_slice).concat();
        let history = ReleaseNames::load(db, series_id).await;
        season.imports = taken::standing_imports(&scanned, &history);
    }
    let mut read = SeriesFiles {
        another_entrys,
        named_otherwise,
        ..season.read(files, known_total)
    };
    if !unplaced.is_empty() {
        read.add_unplaced(season.read(unplaced, known_total));
    }
    read
}

/// Which files of a series leave open what episode they are, for a delete
/// and for the choice between two files of one episode.
pub struct Doubts {
    names: Vec<String>,
    anchors: SeriesAnchors,
    specials_are_episodes: bool,
    season: OwnSeason,
    imports: ReleaseNames,
}

impl Doubts {
    pub async fn load(db: &SqlitePool, row: &series::Series) -> Self {
        Self {
            names: series_names(row),
            anchors: series_anchors(row),
            specials_are_episodes: post_processing::specials_are_episodes(row),
            season: OwnSeason::of(db, row).await,
            imports: ReleaseNames::load(db, row.id).await,
        }
    }

    /// Whether the number `file` is read by may not be its episode's, or
    /// its name gives another season, and no import of Ryokan's left it
    /// there for that episode.
    pub fn about(&self, file: &EpisodeFile) -> bool {
        (self.is_another_seasons(file) || self.may_be_another_episode(file))
            && !self.imports.imported_for_sure(file)
    }

    /// `Show S2 - 05` beside season 1's episodes. A tag is judged with the
    /// scan ([`OwnSeason::owner`]).
    fn is_another_seasons(&self, file: &EpisodeFile) -> bool {
        file.tag_season().is_none()
            && marked_season(&file.filename)
                .flatten()
                .is_some_and(|season| {
                    let (first, last) = (file.episode_number, file.episode_last);
                    self.season.is_another_ones(season, first, last)
                })
    }

    /// [`post_processing::episode_is_in_doubt`], where the second number is
    /// not the series' own season.
    fn may_be_another_episode(&self, file: &EpisodeFile) -> bool {
        let in_doubt = |anchors: &SeriesAnchors| {
            post_processing::episode_is_in_doubt(
                &file.filename,
                anchors,
                self.specials_are_episodes,
            )
        };
        in_doubt(&self.anchors)
            && self
                .with_the_season_as_written(file)
                .is_none_or(|anchors| in_doubt(&anchors))
    }

    /// The series' names and the one `file` goes by, where that is the show
    /// and the number of the season the series' names give: `Overlord 2 - 01`
    /// in Overlord II's folder. The number has to end the show's name, so
    /// the `02` of `Overlord - 02 The Dark Warrior - 1` stays an episode's.
    fn with_the_season_as_written(&self, file: &EpisodeFile) -> Option<SeriesAnchors> {
        let written = release_title::parse(base_name(file)).series_title?;
        let (show, number) = written.rsplit_once(' ')?;
        let is_its_season = self
            .names
            .iter()
            .filter_map(|name| release_title::named_season(name))
            .any(|season| season > 1 && season.to_string() == number);
        if !is_its_season || !self.anchors.knows_every_word_of(show) {
            return None;
        }
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        Some(
            SeriesAnchors::new(&[names, vec![&written]].concat())
                .with_specials_as_episodes(self.anchors.specials_are_episodes()),
        )
    }
}

/// `files` with those that read as one episode in the order they are to be
/// taken for it: first the one Ryokan's import left
/// ([`ReleaseNames::is_the_import`]), then the ones known to be the series'
/// by their name, whose number can still be another episode's
/// ([`TakenNames`]), then the ones not known to be, then a commentary kept
/// beside its episode ([`EpisodeFile::is_commentary`]), last the ones in
/// doubt ([`Doubts`]). The scan's own order says nothing, and the page,
/// Reclassify, Delete and the classify scan each take the first.
pub async fn surest_first(db: &SqlitePool, series_id: i64, mut files: SeriesFiles) -> SeriesFiles {
    let mut copies: HashMap<i32, usize> = HashMap::new();
    for episode in files.held().flat_map(|f| f.episodes()) {
        *copies.entry(episode).or_default() += 1;
    }
    let shared: Vec<EpisodeFile> = files
        .held()
        .filter(|f| f.episodes().any(|episode| copies[&episode] > 1))
        .cloned()
        .collect();
    if shared.is_empty() {
        return files;
    }
    let Ok(Some(row)) = series::get_by_id(db, series_id).await else {
        return files;
    };
    let doubts = Doubts::load(db, &row).await;
    let (in_doubt, clear): (Vec<_>, Vec<_>) = shared.into_iter().partition(|f| doubts.about(f));
    let (commentary, clear): (Vec<_>, Vec<_>) =
        clear.into_iter().partition(EpisodeFile::is_commentary);
    let (named, others) = post_processing::split_by_own_name(db, &row, clear).await;
    let ranked = |f: EpisodeFile, known: bool| {
        let imports = &doubts.imports;
        let rank = if imports.is_the_import(&f.filename, f.episode_number) {
            0
        } else if known || imports.imported_for_sure(&f) {
            1
        } else {
            2
        };
        (f.filename, rank)
    };
    let rank: HashMap<String, u8> = (named.into_iter().map(|f| ranked(f, true)))
        .chain(others.into_iter().map(|f| ranked(f, false)))
        .chain(commentary.into_iter().map(|f| (f.filename, 3)))
        .chain(in_doubt.into_iter().map(|f| (f.filename, 4)))
        .collect();
    for list in [
        &mut files.own,
        &mut files.unclear,
        &mut files.unconfirmed,
        &mut files.unplaced_shown,
    ] {
        list.sort_by_key(|f| rank.get(&f.filename).copied().unwrap_or(0));
    }
    // The page leaves most unclear files out. The ones it shows go first, so
    // that Delete takes the file the page names.
    let shown: HashMap<String, usize> = files
        .shown()
        .enumerate()
        .map(|(at, f)| (f.filename.clone(), at))
        .collect();
    files
        .unclear
        .sort_by_key(|f| shown.get(&f.filename).copied().unwrap_or(usize::MAX));
    files
}

/// The season a file is of by its tag or folder, else by the show's name
/// in it (`[Group] Show S2 - 05.mkv`), which the scan does not read.
fn season_of_name(file: &EpisodeFile) -> Option<i32> {
    file.season_number
        .or_else(|| release_title::named_season(base_name(file)))
}

fn base_name(file: &EpisodeFile) -> &str {
    last_segment(&file.filename)
}

/// The name a path ends in, a folder's `/` left out.
fn last_segment(path: &str) -> &str {
    let path = path.strip_suffix('/').unwrap_or(path);
    path.rsplit('/').next().unwrap_or(path)
}

/// The path of the `Season N` folder a file is in, with its `/`. Empty when
/// it is in none.
fn season_folder(path: &str) -> &str {
    path.rmatch_indices('/')
        .map(|(slash, _)| &path[..=slash])
        .find(|folder| folder_season(last_segment(folder)).is_some())
        .unwrap_or_default()
}

/// The season a show's name ends in: 2 for `Show II` and `Show 2nd Season`,
/// none for `Show II - Subtitle`.
fn season_at_the_end(show: &str) -> Option<i32> {
    let season = release_title::named_season(show)?;
    let before = show.trim_end().rsplit_once(char::is_whitespace);
    before
        .is_none_or(|(before, _)| release_title::named_season(before) != Some(season))
        .then_some(season)
}

/// `Show Season 3 Part 2`: a name or file of a season's second part or
/// later. A volume is not a part (`Show Season 3 Vol.2`).
fn names_a_later_part(name: &str) -> bool {
    let seasons = release_title::parse(name).seasons;
    !seasons.part_is_volume && seasons.part.is_some_and(|part| part > 1)
}

/// Whose the episodes of a show's TVDB seasons are, by the mappings. One
/// season can be several entries: SPY x FAMILY's two cours are both in
/// season 1.
#[derive(Debug, Default)]
struct Shares {
    /// By show and season, what each entry has of it.
    seasons: HashMap<(i64, i32), Vec<Share>>,
    /// The mappings are not in yet, so any episode may be another entry's.
    unknown: bool,
    /// The series' last episode, where a sequel can go on from it that the
    /// mappings leave out ([`has_unplaced_sequel`]).
    goes_on_after: Option<i32>,
}

#[derive(Debug)]
struct Share {
    first: i32,
    last: i32,
    /// The entry is the series.
    own: bool,
}

impl Shares {
    async fn load(anilist_id: i64, seasons: &BTreeSet<i32>) -> Self {
        let Some(placements) = anibridge::tvdb_placements_if_loaded(anilist_id).await else {
            return Self {
                unknown: true,
                ..Self::default()
            };
        };
        let mut shares = Self::default();
        let shows: BTreeSet<i64> = placements.iter().map(|p| p.tvdb_id).collect();
        for show in shows {
            for &season in seasons {
                let mut held = Vec::new();
                for entry in anibridge::lookup_by_tvdb(show, Some(season)).await {
                    let Some(id) = entry.anilist_id else { continue };
                    for placed in anibridge::tvdb_placements(id).await {
                        if (placed.tvdb_id, placed.season) == (show, season)
                            && let Some(before) = placed.episode_offset
                        {
                            held.push(Share {
                                first: before.saturating_add(1),
                                last: placed.last.unwrap_or(i32::MAX),
                                own: id == anilist_id,
                            });
                        }
                    }
                }
                if !held.is_empty() {
                    shares.seasons.insert((show, season), held);
                }
            }
        }
        shares
    }

    /// Whether the series, and no other entry, has every episode of a file
    /// numbered by `season`, in every show it is listed in. `None` where the
    /// mappings name nobody.
    fn has(&self, season: i32, file: &EpisodeFile) -> Option<bool> {
        if self.unknown {
            return Some(false);
        }
        self.seasons
            .iter()
            .filter(|((_, of), _)| *of == season)
            .map(|(_, held)| {
                file.episodes()
                    .all(|episode| is_own(held, episode, self.goes_on_after.is_some()))
            })
            .reduce(|a, b| a && b)
            .or_else(|| {
                let end = self.goes_on_after?;
                (file.episode_last > end).then_some(false)
            })
    }

    /// The same for a disc of the season, which has all of it.
    fn has_all_of(&self, season: i32) -> Option<bool> {
        if self.unknown {
            return Some(false);
        }
        self.seasons
            .iter()
            .filter(|((_, of), _)| *of == season)
            .map(|(_, held)| held.iter().all(|share| share.own))
            .reduce(|a, b| a && b)
    }

    /// Whether another entry has an episode of a file numbered by `season`.
    /// Not for one that no entry has, which [`Shares::has`] guesses at.
    fn gives_away(&self, season: i32, file: &EpisodeFile) -> bool {
        self.unknown
            || self
                .seasons
                .iter()
                .filter(|((_, of), _)| *of == season)
                .flat_map(|(_, held)| held)
                .any(|share| {
                    !share.own
                        && share.first <= file.episode_last
                        && file.episode_number <= share.last
                })
    }

    /// The episodes before the series' first one in season 1.
    fn starts_after(&self) -> Option<i32> {
        self.seasons
            .iter()
            .filter(|((_, season), _)| *season == 1)
            .flat_map(|(_, held)| held)
            .filter(|share| share.own)
            .map(|share| share.first - 1)
            .min()
    }
}

/// An episode no entry has (a bonus one TVDB counts in the season) goes
/// with the entry that ends last before it, and an episode 0 with the
/// first. Not where the series `goes_on` in an entry that is not listed.
fn is_own(held: &[Share], episode: i32, goes_on: bool) -> bool {
    let episode = episode.max(1);
    let mut has_it = held
        .iter()
        .filter(|share| (share.first..=share.last).contains(&episode))
        .peekable();
    if has_it.peek().is_some() {
        return has_it.all(|share| share.own);
    }
    held.iter()
        .filter(|share| share.first <= episode)
        .max_by_key(|share| (share.last, !share.own))
        .is_some_and(|share| share.own && !goes_on)
}

/// Whether a season that follows the entry has no place in the mappings, as
/// Bungo Stray Dogs' second part has none: TVDB can have it in the entry's
/// own season, after its last episode.
async fn has_unplaced_sequel(db: &SqlitePool, anilist_id: i64) -> bool {
    let related = local_metadata::get_relations_for_provider(db, anilist_id).await;
    for next in related.unwrap_or_default() {
        if local_metadata::normalize_relation_type(next.relation_type.trim()) == "SEQUEL"
            && matches!(next.format.trim(), "TV" | "TV_SHORT" | "ONA" | "")
            && anibridge::tvdb_placements(next.id).await.is_empty()
        {
            return true;
        }
    }
    false
}

/// What says that a file is the series' own, whatever number it has.
struct Known {
    imports: ReleaseNames,
    /// The titles the providers give the series and no entry before it, not
    /// the alternate ones, which can be the whole show's. Empty while the
    /// earlier entries' are not cached.
    titles: HashSet<String>,
    count: i32,
}

impl Known {
    /// `count` is how many episodes the series has, 0 when nothing says.
    async fn load(
        db: &SqlitePool,
        series_id: i64,
        row: Option<&series::Series>,
        count: i32,
    ) -> Self {
        let mut titles = HashSet::new();
        if let Some(row) = row {
            let earlier = local_metadata::resolve_franchise_aliases(db, row.anilist_id).await;
            let earlier: HashSet<String> = earlier.iter().map(|name| clean_title(name)).collect();
            if !earlier.is_empty() {
                titles = [&row.title_romaji, &row.title_english, &row.title_native]
                    .map(|name| clean_title(name))
                    .into();
                titles.retain(|name| !name.is_empty() && !earlier.contains(name));
            }
        }
        Self {
            imports: ReleaseNames::load(db, series_id).await,
            titles,
            count,
        }
    }

    fn is_the_series(&self, file: &EpisodeFile) -> bool {
        self.imports.is_the_series(file) || self.goes_by_its_title(file)
    }

    /// Whether the file is called what the series is, word for word, under
    /// no season but Ryokan's own `S01`: `Sengoku Youko The Thousandfold
    /// Chaos Arc - S01E05`. An OVA's name goes on after its show's, and a
    /// number past the last episode can be the next part's.
    fn goes_by_its_title(&self, file: &EpisodeFile) -> bool {
        !self.titles.is_empty()
            && matches!(file.season_number, None | Some(1))
            && file.episode_last <= self.count
            && release_title::parse(base_name(file))
                .series_title
                .is_some_and(|show| self.titles.contains(&clean_title(&show)))
    }
}

/// Whether the folder of a series with something before it can hold that as
/// well, though no season in it says so: files that go only by the earlier
/// entries' name (`Overlord - 05.mkv` in Overlord II's). By their paths, the
/// files that may be an earlier entry's.
///
/// Where the series' folder has its name (`Overlord II/`), such files are
/// taken for its own until one of them shares its episode with another file.
async fn of_an_earlier_entry(
    db: &SqlitePool,
    row: &series::Series,
    season: &OwnSeason,
    known: &Known,
    files: &[EpisodeFile],
) -> HashSet<String> {
    if !(season.later || season.later_part || season.offset > 0) {
        return HashSet::new();
    }
    let names = GrabSeries::for_file_names(db, row).await;
    let is_earlier = |name: &str| names.goes_by_an_earlier_name(&release_title::parse(name));
    let folder = is_earlier(&row.folder_name);
    let theirs: Vec<&EpisodeFile> = files
        .iter()
        .filter(|file| {
            let show = taken::show_named_in(file);
            !known.is_the_series(file) && show.map_or(folder, is_earlier)
        })
        .collect();
    let has_a_twin = |file: &EpisodeFile| {
        !file.is_commentary()
            && files.iter().any(|f| {
                f.filename != file.filename
                    && !f.is_commentary()
                    && f.episodes().any(|episode| file.holds(episode))
            })
    };
    if folder || theirs.iter().any(|file| has_a_twin(file)) {
        theirs.iter().map(|f| f.filename.clone()).collect()
    } else {
        HashSet::new()
    }
}

/// What a delete of a series with its files takes from its folder.
pub struct ToDelete {
    /// The episode files that go.
    pub files: Vec<EpisodeFile>,
    /// How many episode files stay.
    pub stay: usize,
    /// A video that no page lists is another season's.
    pub foreign_others: bool,
}

/// Reads a series folder's episode files, its `specials` and `others`, the
/// videos in it no page lists (`media::FolderScan`).
///
/// Ryokan numbers every import from 1 in the series' own numbering, so a
/// folder is the series' alone unless something in it is numbered by the
/// show: a later season's tag, or for an entry in season 1 a number past
/// its own last episode. Without one, a file that goes by an earlier entry's
/// name can still be that entry's ([`of_an_earlier_entry`]). A file under
/// another series' name stays whatever its number, and so does one whose
/// name says nothing the series goes by. A special goes only with everything
/// else.
pub async fn files_to_delete(
    db: &SqlitePool,
    series_id: i64,
    mut files: Vec<EpisodeFile>,
    specials: &[EpisodeFile],
    others: &[EpisodeFile],
) -> ToDelete {
    let row = series::get_by_id(db, series_id).await.ok().flatten();
    let mut others = others.to_vec();
    let mut extras = Vec::new();
    let mut another_entrys = 0;
    let mut foreign_others = false;
    if let Some(row) = &row {
        read_by_names(row, &mut files);
        let library = names::Library::default();
        let by_name = names::split(db, row, files, &library).await;
        extras = by_name.extras;
        let (kept, in_their_folder) = split_by_folder_name(db, row, by_name.episodes).await;
        files = kept;
        another_entrys = by_name.others.len() + by_name.unplaced.len() + in_their_folder.len();
        let (kept, in_their_folder) = split_by_folder_name(db, row, others).await;
        others = kept;
        let unlisted = others.iter().chain(specials).cloned().collect();
        foreign_others = !in_their_folder.is_empty()
            || names::any_of_another_show(db, row, unlisted, &library).await;
    }
    let mut left = episodes_to_delete(db, series_id, row.as_ref(), files, &others).await;
    left.stay += another_entrys;
    left.foreign_others |= foreign_others;
    if left.stay > 0 || left.foreign_others {
        left.stay += extras.len();
    } else {
        left.files.extend(extras);
    }
    left
}

async fn episodes_to_delete(
    db: &SqlitePool,
    series_id: i64,
    row: Option<&series::Series>,
    files: Vec<EpisodeFile>,
    others: &[EpisodeFile],
) -> ToDelete {
    let others = seasons_of_others(others);
    let seasons: BTreeSet<i32> = files
        .iter()
        .map(|file| season_of_name(file).unwrap_or(1))
        .chain(others.iter().map(|other| other.season))
        .collect();
    let anilist_id = row.map_or(0, |row| row.anilist_id);
    let mut shares = Shares::load(anilist_id, &seasons).await;
    let count = row.and_then(|row| row.episodes).filter(|count| *count > 0);
    if has_unplaced_sequel(db, anilist_id).await {
        shares.goes_on_after = Some(count.unwrap_or(i32::MAX));
    }
    let last = match shares.starts_after() {
        None if !shares.unknown => shares.goes_on_after,
        start => count.or(start),
    };
    let by_the_show = seasons.iter().any(|season| *season > 1)
        || files
            .iter()
            .any(|file| last.is_some_and(|last| file.episode_last > last));
    let season = OwnSeason::load(db, series_id).await;
    let known = Known::load(db, series_id, row, season.count).await;
    if !by_the_show {
        let theirs = match row {
            Some(row) => of_an_earlier_entry(db, row, &season, &known, &files).await,
            None => HashSet::new(),
        };
        // `Show S1 [BDMV]` beside a later season's own files, which Ryokan
        // tags `S01` as well.
        let names_the_first = others.iter().any(|other| other.named);
        return ToDelete {
            files: (files.into_iter())
                .filter(|file| !theirs.contains(&file.filename))
                .collect(),
            stay: theirs.len(),
            foreign_others: names_the_first && season.later,
        };
    }
    let whose = season.whose(&files);
    let (mut go, mut stay) = (Vec::new(), 0);
    for (file, whose) in files.into_iter().zip(&whose) {
        if season.deletes(&file, whose, &shares, &known) {
            go.push(file);
        } else {
            stay += 1;
        }
    }
    let foreign_others = others.iter().any(|other| {
        let OtherSeason {
            file,
            season: of,
            folder,
            named,
        } = *other;
        let release = !folder.is_empty();
        let within = if release {
            folder
        } else {
            season_folder(&file.filename)
        };
        // A season's NCOP goes where its episodes go.
        let beside_own = file.episode_number <= 0
            && !(named && season.is_the_first_ones(of))
            && go
                .iter()
                .any(|f| season_of_name(f) == Some(of) && f.filename.starts_with(within));
        // A disc has all of its season, and only an episode's tag says less.
        let tagged = file.tag_season() == Some(of);
        let number = if release && !tagged {
            0
        } else {
            file.episode_number
        };
        let has_it = if number > 0 {
            shares.has(of, file)
        } else {
            shares.has_all_of(of)
        };
        let goes = if release {
            season.deletes_folder(of, last_segment(folder), number, has_it)
        } else {
            season.deletes_of(file, Some(of), has_it, &known)
                && !season.is_another_part(of, base_name(file))
        };
        !beside_own && !goes
    });
    ToDelete {
        files: go,
        stay,
        foreign_others,
    }
}

/// A season that a video no page lists is of.
#[derive(Clone, Copy)]
struct OtherSeason<'a> {
    file: &'a EpisodeFile,
    season: i32,
    /// The path of the release folder that names it, with its `/`. Empty
    /// when the file or a `Season N` folder does.
    folder: &'a str,
    /// The name of a release folder or a disc image says the season, not a
    /// `Season N` folder, which every series of Ryokan's has (`Season 01`).
    named: bool,
}

/// The seasons the videos no page lists are of. The files of a disc are
/// called alike on every disc, so the folder it was put in as released
/// (`Show S2 [BDMV]/BDMV/STREAM/00001.m2ts`) is often all that says one.
/// Every name on the way counts, not only the nearest, and every season in
/// it (`Show S1+S2 [BDMV]`): a wrong guess here deletes a season, so where
/// two disagree the video is neither's to take. A special says nothing.
fn seasons_of_others(others: &[EpisodeFile]) -> Vec<OtherSeason<'_>> {
    let mut read: HashMap<&str, BTreeSet<i32>> = HashMap::new();
    let mut asked: HashSet<(&str, bool)> = HashSet::new();
    let mut found = Vec::new();
    for file in others.iter().filter(|file| !file.is_special) {
        let path = file.filename.as_str();
        let of = |season, folder, named| OtherSeason {
            file,
            season,
            folder,
            named,
        };
        let tagged = file.tag_season().is_some();
        for (slash, _) in path.match_indices('/') {
            let folder = &path[..=slash];
            // One of a disc's many files answers for its folder, and one of
            // the extras in it.
            if !tagged && !asked.insert((folder, file.episode_number > 0)) {
                continue;
            }
            let seasons = read
                .entry(folder)
                .or_insert_with(|| seasons_of_folder(last_segment(folder)));
            found.extend(seasons.iter().map(|&season| of(season, folder, true)));
        }
        // An extra's own name is not asked. A disc image is a season or a
        // volume and has no number (`Show S2.iso`), so its name counts.
        let image = if is_library_file(Path::new(path)) {
            BTreeSet::new()
        } else {
            release_title::disc_seasons(base_name(file))
        };
        if let Some(season) = file.season_number.filter(|season| !image.contains(season)) {
            found.push(of(season, "", false));
        }
        let numbered = file.episode_number > 0;
        found.extend(image.into_iter().map(|season| of(season, "", !numbered)));
    }
    found
}

/// The seasons a folder named as a release is named for (`Show S2 [BDMV]`).
/// The scan has read a plain `Season 2` (`EpisodeFile::season_number`).
fn seasons_of_folder(name: &str) -> BTreeSet<i32> {
    match folder_season(name) {
        Some(_) => BTreeSet::new(),
        None => release_title::disc_seasons(name),
    }
}

/// [`read_files`] for a batch scan (`media::scan_series_folders_batch`),
/// with each series' episode count from `known_total`.
pub async fn read_batch(
    db: &SqlitePool,
    scans: HashMap<i64, Vec<EpisodeFile>>,
    known_total: impl Fn(i64) -> i64,
) -> HashMap<i64, SeriesFiles> {
    let rows: HashMap<i64, series::Series> = if scans.values().all(Vec::is_empty) {
        HashMap::new()
    } else {
        let rows = series::get_all(db).await.unwrap_or_default();
        rows.into_iter().map(|row| (row.id, row)).collect()
    };
    let library = names::Library::default();
    let mut read = HashMap::with_capacity(scans.len());
    for (id, files) in scans {
        let (row, total) = (rows.get(&id), known_total(id));
        let files = read_for(db, id, row, total, files, &library, false).await;
        read.insert(id, files);
    }
    read
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    fn file(season: Option<i32>, first: i32, last: i32) -> EpisodeFile {
        // No show is named, so the file is the one of any row.
        let tag = season.map(|s| format!("{s}x")).unwrap_or_default();
        EpisodeFile {
            filename: format!("{tag}{first}-{last}.mkv"),
            episode_number: first,
            episode_last: last,
            season_number: season,
            quality: String::new(),
            size_bytes: 1,
            size_display: String::new(),
            modified_secs: None,
            is_special: false,
        }
    }

    async fn set(db: &SqlitePool, id: i64, sql: &str) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE series SET {sql} WHERE id = {id}"
        )))
        .execute(db)
        .await
        .unwrap();
    }

    async fn prequel(db: &SqlitePool, of: i64, id: i64, format: &str) {
        sqlx::query(
            "INSERT INTO provider_relations_cache \
             (provider_id, related_provider_id, episodes, format, relation_type, media_type) \
             VALUES (?, ?, 12, ?, 'PREQUEL', 'ANIME')",
        )
        .bind(of)
        .bind(id)
        .bind(format)
        .execute(db)
        .await
        .unwrap();
    }

    const OWN: Owner = Owner::Series { first: 5, last: 5 };

    async fn fifth_of(db: &SqlitePool, id: i64, season: i32) -> Owner {
        OwnSeason::load(db, id).await.owner(Some(season), 5, 5)
    }

    /// A folder scan knows no series: `One Piece 151 - 100 Million Man!` is
    /// 100 to it, and `Mob Psycho 100 - 12 Title`, the same shape, is 12.
    #[tokio::test]
    async fn the_series_names_settle_which_number_is_the_episode() {
        let db = in_memory_pool().await;
        let named = |series: i64, name: &'static str| {
            let db = db.clone();
            async move {
                let (_, read) = {
                    let tmp = tempfile::tempdir().unwrap();
                    let dir = tmp.path().join("Show/Season 01");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join(name), b"video").unwrap();
                    let root = tmp.path().to_string_lossy().to_string();
                    let files = media::scan_series_folder(&root, "Show").await;
                    (tmp, read_files(&db, series, 2000, files).await)
                };
                let mut shown: Vec<i32> = read.shown_episodes().into_iter().collect();
                shown.sort_unstable();
                shown
            }
        };
        let one_piece = seed_series(&db, 7_100_051, "ONE PIECE").await;
        let jjk = seed_series(&db, 7_100_052, "JUJUTSU KAISEN").await;
        let mob = seed_series(&db, 7_100_053, "Mob Psycho 100").await;
        let digimon = seed_series(&db, 7_100_054, "Digimon Adventure").await;
        for (series, name, want) in [
            (one_piece, "One Piece 151 - 100 Million Man!.mkv", 151),
            (
                one_piece,
                "1075 - 20 Years Worth of Prayers! Take Back the Land of Wano.mkv",
                1075,
            ),
            (
                jjk,
                "Jujutsu Kaisen 23 - The Origin of Blind Obedience - 2.mkv",
                23,
            ),
            (
                jjk,
                "Jujutsu Kaisen - Episode 23 - The Origin of Blind Obedience - 2.mkv",
                23,
            ),
            (mob, "Mob Psycho 100 - 12 Some Title.mkv", 12),
            (
                digimon,
                "Digimon Adventure 02 - 13 His Master's Voice.mkv",
                13,
            ),
        ] {
            assert_eq!(named(series, name).await, [want], "{name}");
        }
    }

    #[tokio::test]
    async fn a_sequel_s_own_tag_is_its_episode_and_any_other_is_not() {
        let db = in_memory_pool().await;
        let named = seed_series(&db, 7_100_001, "Jujutsu Kaisen Season 2").await;
        let roman = seed_series(&db, 7_100_002, "Mob Psycho 100 II").await;
        let stored = seed_series(&db, 7_100_003, "Vinland Saga: Farmland").await;
        set(&db, stored, "tvdb_id = 900, tvdb_season = 2").await;
        for id in [named, roman, stored] {
            assert_eq!(fifth_of(&db, id, 2).await, OWN);
            assert_eq!(fifth_of(&db, id, 3).await, Owner::OtherSeason);
            // Ryokan's own naming, whatever the entry's season.
            assert_eq!(fifth_of(&db, id, 1).await, OWN);
            assert_eq!(OwnSeason::load(&db, id).await.owner(None, 5, 5), OWN);
        }
    }

    #[tokio::test]
    async fn a_later_season_s_tag_is_another_s_in_a_first_season() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_011, "Frieren").await;
        // Nothing has been worked out yet.
        assert_eq!(fifth_of(&db, id, 2).await, Owner::Unclear);
        set(&db, id, "cumulative_offset_known = 1").await;
        assert_eq!(fifth_of(&db, id, 2).await, Owner::OtherSeason);
        // Stored under TVDB's season 1: the same, prequel or not.
        let stored = seed_series(&db, 7_100_012, "Frieren Again").await;
        prequel(&db, 7_100_012, 1, "MOVIE").await;
        set(&db, stored, "tvdb_id = 901, tvdb_season = 1").await;
        assert_eq!(fifth_of(&db, stored, 2).await, Owner::OtherSeason);
    }

    #[tokio::test]
    async fn a_season_that_follows_a_film_is_unclear() {
        // Made in Abyss: Retsujitsu no Ougonkyou: no season in its names,
        // an offset of 0, and a film before it.
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_021, "Made in Abyss: Retsujitsu no Ougonkyou").await;
        set(&db, id, "cumulative_offset_known = 1").await;
        prequel(&db, 7_100_021, 2, "MOVIE").await;
        assert_eq!(fifth_of(&db, id, 2).await, Owner::Unclear);
    }

    #[tokio::test]
    async fn a_season_shared_with_an_earlier_part_is_unclear() {
        // `S03E05` in "Season 3 Part 2"'s folder may be Part 1's.
        let db = in_memory_pool().await;
        let part = seed_series(&db, 7_100_031, "Shingeki no Kyojin Season 3 Part 2").await;
        assert_eq!(fifth_of(&db, part, 3).await, Owner::Unclear);
        assert_eq!(fifth_of(&db, part, 2).await, Owner::OtherSeason);
        // Two rows stored under one TVDB season, neither named a part.
        let first = seed_series(&db, 7_100_032, "BLEACH: Thousand-Year Blood War").await;
        set(&db, first, "tvdb_id = 902, tvdb_season = 17").await;
        assert_eq!(fifth_of(&db, first, 17).await, OWN);
        let second = seed_series(&db, 7_100_033, "BLEACH: Ketsubetsu-tan").await;
        set(&db, second, "tvdb_id = 902, tvdb_season = 17").await;
        assert_eq!(fifth_of(&db, second, 17).await, Owner::Unclear);
    }

    #[tokio::test]
    async fn the_mappings_only_take_certainty_away() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let later = seed_series(&db, 7_100_041, "Show 2nd Season").await;
        let whole = seed_series(&db, 7_100_042, "Other Show 2nd Season").await;
        // One entry over two TVDB seasons, as Suzumiya Haruhi (2009) is.
        let spread = seed_series(&db, 7_100_043, "Spread Show").await;
        set(&db, spread, "cumulative_offset_known = 1").await;
        anibridge::seed_tvdb_placements_for_tests(&[
            (7_100_041, 903, 2, Some(12)),
            (7_100_042, 904, 2, Some(0)),
            (7_100_043, 905, 1, Some(0)),
            (7_100_043, 905, 2, Some(-10)),
        ])
        .await;
        assert_eq!(fifth_of(&db, later, 2).await, Owner::Unclear);
        assert_eq!(fifth_of(&db, whole, 2).await, OWN);
        assert_eq!(fifth_of(&db, spread, 2).await, Owner::Unclear);
        assert_eq!(fifth_of(&db, spread, 3).await, Owner::OtherSeason);
        anibridge::clear_cache_for_tests().await;
    }

    /// Seerr's season 2 of Bleach is TMDB's: Thousand-Year Blood War, which
    /// is season 17 on TVDB. `S02E05` is the first series' episode 25.
    #[tokio::test]
    async fn a_requested_season_that_is_not_tvdbs_is_unclear() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let asked = seed_series(&db, 7_100_051, "BLEACH: Thousand-Year Blood War").await;
        set(&db, asked, "tvdb_id = 906, tvdb_season = 2").await;
        // Its own names say season 2, whatever TVDB does.
        let named = seed_series(&db, 7_100_052, "Medarot Season 2").await;
        set(&db, named, "tvdb_id = 907, tvdb_season = 2").await;
        anibridge::seed_tvdb_placements_for_tests(&[
            (7_100_051, 906, 17, Some(0)),
            (7_100_052, 907, 3, Some(0)),
        ])
        .await;
        assert_eq!(fifth_of(&db, asked, 2).await, Owner::Unclear);
        assert_eq!(fifth_of(&db, asked, 17).await, Owner::Unclear);
        assert_eq!(fifth_of(&db, asked, 3).await, Owner::OtherSeason);
        assert_eq!(fifth_of(&db, named, 2).await, OWN);
        anibridge::clear_cache_for_tests().await;
    }

    /// Mappings not loaded must not read as "the entry is not in them":
    /// `S02E05` would be taken as the series' own (and replaced), or
    /// `S04E05` as another season's (and downloaded again).
    #[tokio::test]
    async fn until_the_mappings_load_a_later_season_s_tag_is_unclear() {
        let db = in_memory_pool().await;
        let part_way = seed_series(&db, 7_100_071, "Demon Show Season 2").await;
        let filed_as_four = seed_series(&db, 7_100_072, "Ghoul Show:re 2nd Season").await;
        let first = seed_series(&db, 7_100_073, "Frieren").await;
        set(&db, first, "cumulative_offset_known = 1").await;
        let placed = |season, offset| {
            Some(vec![anibridge::TvdbPlacement {
                tvdb_id: 910,
                season,
                episode_offset: Some(offset),
                last: Some(offset + 12),
            }])
        };
        let read = |id: i64, placements| {
            let db = db.clone();
            async move {
                let row = series::get_by_id(&db, id).await.unwrap().unwrap();
                OwnSeason::of_placed(&db, &row, placements).await
            }
        };
        // With the mappings in.
        assert_eq!(
            read(part_way, placed(2, 7)).await.owner(Some(2), 5, 5),
            Owner::Unclear
        );
        assert_eq!(
            read(filed_as_four, placed(4, 0)).await.owner(Some(4), 5, 5),
            Owner::Unclear
        );
        assert_eq!(
            read(first, Some(Vec::new())).await.owner(Some(2), 5, 5),
            Owner::OtherSeason
        );
        // Before they are: no later season's tag is the series' own, and
        // none is another's.
        for (id, season) in [(part_way, 2), (filed_as_four, 4), (first, 2)] {
            let unloaded = read(id, None).await;
            assert_eq!(unloaded.owner(Some(season), 5, 5), Owner::Unclear, "{id}");
            // Ryokan's own naming is the series' either way.
            assert_eq!(unloaded.owner(Some(1), 5, 5), OWN);
            assert_eq!(unloaded.owner(None, 5, 5), OWN);
        }
    }

    /// A library kept under season folders is still on its pages while
    /// the mappings load: a season the series' own names give it is
    /// shown, and is neither replaced nor counted as missing. A season
    /// its names do not give stays off the page, as it is once they are
    /// in.
    #[tokio::test]
    async fn until_the_mappings_load_a_named_season_s_files_stay_on_the_page() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_081, "Jujutsu Kaisen Season 2").await;
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let files = vec![
            file(Some(1), 1, 1),
            file(Some(2), 2, 3),
            file(Some(3), 4, 4),
        ];
        let read = OwnSeason::of_placed(&db, &row, None)
            .await
            .read(files.clone(), 12);
        assert_eq!(read.shown_episodes(), HashSet::from([1, 2, 3]));
        assert_eq!(read.present_episodes(), HashSet::from([1, 2, 3, 4]));
        // Only the file Ryokan named itself may be replaced.
        assert_eq!(read.own.len(), 1);
        assert_eq!(read.unclear_episodes(), HashSet::from([2, 3, 4]));

        // Once they are in and do not place the entry elsewhere.
        let read = OwnSeason::of_placed(&db, &row, Some(Vec::new()))
            .await
            .read(files, 12);
        assert_eq!(read.shown_episodes(), HashSet::from([1, 2, 3]));
        assert_eq!(read.present_episodes(), HashSet::from([1, 2, 3]));
        assert_eq!(read.own.len(), 2);
    }

    #[tokio::test]
    async fn a_split_part_s_tags_count_on_from_the_earlier_parts() {
        // Steel Ball Run 2nd - 3rd STAGE is TVDB's season 6 from its
        // episode 2 on.
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_051, "Steel Ball Run: 2nd & 3rd STAGE").await;
        set(
            &db,
            id,
            "cumulative_prior_episodes = 1, cumulative_offset_known = 1, \
             cumulative_offset_source = 'split', cumulative_offset_season = 6",
        )
        .await;
        let season = OwnSeason::load(&db, id).await;
        assert_eq!(
            season.owner(Some(6), 7, 8),
            Owner::Series { first: 6, last: 7 }
        );
        assert_eq!(season.owner(Some(6), 1, 1), Owner::Unclear);
    }

    #[tokio::test]
    async fn a_scan_is_split_by_whose_the_files_are() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_061, "Jujutsu Kaisen Season 2").await;
        let files = || {
            vec![
                file(Some(1), 1, 1),
                file(Some(2), 2, 3),
                file(Some(3), 4, 4),
                file(Some(2), 0, 0),
            ]
        };
        let read = read_files(&db, id, 12, files()).await;
        assert_eq!(read.shown_episodes(), HashSet::from([1, 2, 3]));
        assert_eq!(read.present_episodes(), HashSet::from([1, 2, 3]));
        assert!(read.unclear.is_empty());
        // With no episode count every file is shown, and only the own
        // ones are ever replaced.
        let read = read_files(&db, id, 0, files()).await;
        assert_eq!(read.shown_episodes(), HashSet::from([1, 2, 3, 4]));
        assert_eq!(read.unclear_episodes(), HashSet::from([4]));

        // Nothing known: on disk for whatever Ryokan does by itself, and
        // not on the page.
        let unknown = seed_series(&db, 7_100_062, "Unrefreshed").await;
        let read = read_files(&db, unknown, 12, files()).await;
        assert_eq!(read.shown_episodes(), HashSet::from([1]));
        assert_eq!(read.present_episodes(), HashSet::from([1, 2, 3, 4]));
        assert_eq!(read.unclear_episodes(), HashSet::from([2, 3, 4]));
    }

    async fn deleted(db: &SqlitePool, id: i64, files: &[(Option<i32>, i32)]) -> Vec<String> {
        let files = files.iter().map(|(s, e)| file(*s, *e, *e)).collect();
        let go = files_to_delete(db, id, files, &[], &[]).await.files;
        go.into_iter()
            .map(|f| format!("{}x{}", f.season_number.unwrap_or(0), f.episode_number))
            .collect()
    }

    /// Whether a series folder that holds `others` beside `files` goes
    /// whole with the series.
    async fn goes_whole(db: &SqlitePool, id: i64, files: &[&str], others: &[&str]) -> bool {
        let at = |path: &&str| {
            EpisodeFile::at(path).unwrap_or_else(|| EpisodeFile {
                filename: path.to_string(),
                season_number: path.rsplit('/').skip(1).find_map(folder_season),
                ..file(None, 0, 0)
            })
        };
        let files = files.iter().filter_map(|path| EpisodeFile::at(path));
        let others: Vec<_> = others.iter().map(at).collect();
        let delete = files_to_delete(db, id, files.collect(), &[], &others).await;
        delete.stay == 0 && !delete.foreign_others
    }

    /// A season sold in two parts is two entries here, and the discs of
    /// the second are not the first one's. One that names no part can hold
    /// both.
    #[tokio::test]
    async fn a_disc_named_for_another_part_is_not_this_ones() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let first = (3, 900, 3, Some(0));
        let later = (4, 900, 3, Some(12));
        let disc = |folder: &str| format!("{folder}/BDMV/STREAM/00001.m2ts");
        let whole = disc("Show Season 3 [BDMV]");
        let part = disc("Show Season 3 Part 2 [BDMV]");
        let db = in_memory_pool().await;
        let id = seed_series(&db, 3, "Show Season 3").await;
        let id_later = seed_series(&db, 4, "Show Season 3 Part 2").await;

        anibridge::seed_tvdb_placements_for_tests(&[first, later]).await;
        assert!(!goes_whole(&db, id, &[], &[&whole]).await);
        assert!(!goes_whole(&db, id, &[], &[&part]).await);
        assert!(!goes_whole(&db, id_later, &[], &[&whole]).await);
        assert!(goes_whole(&db, id_later, &[], &[&part]).await);
        assert!(!goes_whole(&db, id, &[], &["Show Season 3 Part 2.iso"]).await);
        let volume = disc("Show Season 3 Vol.2 [BDMV]");
        assert!(!goes_whole(&db, id, &[], &[&volume]).await);
        assert!(!goes_whole(&db, id_later, &[], &[&volume]).await);

        // Where the entry is the whole season, a part is a box of it.
        anibridge::seed_tvdb_placements_for_tests(&[first]).await;
        for own in [&whole, &volume, &part] {
            assert!(goes_whole(&db, id, &[], &[own]).await, "{own}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// A loose file in a folder of the first season's is called for the
    /// second: that is no word on the disc beside it, whichever is read
    /// first.
    #[tokio::test]
    async fn a_folder_that_names_its_season_is_judged_by_its_name() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(2, 900, 2, Some(0))]).await;
        let db = in_memory_pool().await;
        let id = seed_series(&db, 2, "Show II").await;
        let own = "Season 2/Show - S02E01.mkv";
        let disc = "Show S1 [BDMV]/VIDEO_TS/VTS_01_1.VOB";
        let loose = "Show S1 [BDMV]/Show II - PV.mkv";
        for others in [[loose, disc], [disc, loose]] {
            assert!(!goes_whole(&db, id, &[own], &others).await, "{others:?}");
        }
        let episode = "Show S1 [BDMV]/Show II - S01E03.mkv";
        assert!(!goes_whole(&db, id, &[own, episode], &[disc]).await);
        // In a folder of the series' own, the disc and the extra go.
        let others = [
            "Show S2 [BDMV]/Show - PV.mkv",
            "Show S2 [BDMV]/VIDEO_TS/VTS_01_1.VOB",
        ];
        assert!(goes_whole(&db, id, &[own], &others).await);
        anibridge::clear_cache_for_tests().await;
    }

    /// Ryokan tags a later season's files `S01` too, so nothing else in the
    /// folder need be named for a later season.
    #[tokio::test]
    async fn a_later_season_leaves_a_disc_named_for_the_first() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(1, 900, 1, Some(0)), (2, 900, 2, Some(0))])
            .await;
        let db = in_memory_pool().await;
        let second = seed_series(&db, 2, "Show II").await;
        let own = ["Season 01/Show II - S01E03.mkv"];
        for disc in [
            "Show S1 [BDMV]/BDMV/STREAM/00001.m2ts",
            "Show S01D01/BDMV/STREAM/00001.m2ts",
            "Season 01/Show S1 [BDMV]/BDMV/STREAM/00001.m2ts",
            "Show S1.iso",
            "Show S1+S2.iso",
            "Discs/Show S1 Disc 2.iso",
        ] {
            assert!(!goes_whole(&db, second, &own, &[disc]).await, "{disc}");
        }
        for disc in [
            "Season 01/BDMV/STREAM/00001.m2ts",
            "Show [BDMV]/BDMV/STREAM/00001.m2ts",
            "Season 01/Show II - S01E04.m2ts",
        ] {
            assert!(goes_whole(&db, second, &own, &[disc]).await, "{disc}");
        }
        // With a season 2 in it the folder is numbered by the show, where
        // `S01E03` is the first season's until the history says otherwise.
        let own_discs = [
            "Show S2 [BDMV]/BDMV/STREAM/00001.m2ts",
            "Season 01/Show S02D01/BDMV/STREAM/00001.m2ts",
            "Season 01/Show II Vol.1.iso",
            "Show II Vol.1.iso",
        ];
        for disc in own_discs {
            assert!(!goes_whole(&db, second, &own, &[disc]).await, "{disc}");
        }
        let unknown = crate::services::source::ClassificationResult::unknown();
        let release = "[Group] Show S2 - 03 [1080p]";
        crate::models::episode_tags::record_grab(&db, second, 3, &unknown, release, "", 1, false)
            .await
            .unwrap();
        crate::models::episode_tags::mark_grab_history_completed(&db, second, 3, own[0], 1)
            .await
            .unwrap();
        for disc in own_discs {
            assert!(goes_whole(&db, second, &own, &[disc]).await, "{disc}");
        }
        assert!(!goes_whole(&db, second, &own, &["Show S1.iso"]).await);
        let first = seed_series(&db, 1, "Show").await;
        set(&db, first, "cumulative_offset_known = 1").await;
        let own = ["Season 01/Show - S01E03.mkv"];
        for disc in ["Show S1 [BDMV]/BDMV/STREAM/00001.m2ts", "Show S1.iso"] {
            assert!(goes_whole(&db, first, &own, &[disc]).await, "{disc}");
        }
        for disc in [
            "[BDMV] Show {Season 1-2} (US)/Disc 4/BDMV/STREAM/00001.m2ts",
            "[DVD_ISO] Show {Season 1-3} (US)/Show Vol. 9.iso",
        ] {
            assert!(!goes_whole(&db, first, &own, &[disc]).await, "{disc}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// A folder of a season's extras goes with the episodes in it, and
    /// not with one kept elsewhere.
    #[tokio::test]
    async fn extras_in_a_release_folder_go_with_its_episodes() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(1, 900, 1, Some(0))]).await;
        let db = in_memory_pool().await;
        let id = seed_series(&db, 1, "Show").await;
        set(
            &db,
            id,
            "cumulative_prior_episodes = 1, cumulative_offset_source = 'split', \
             cumulative_offset_season = 6",
        )
        .await;
        let extra = ["Show S06 [BD]/Show - NCOP.mkv"];
        // An episode in another container is told by its own tag there.
        assert!(goes_whole(&db, id, &[], &["Show S06 [BD]/Show - S06E08.m2ts"]).await);
        assert!(!goes_whole(&db, id, &[], &["Show S06 [BD]/Show - S06E01.m2ts"]).await);
        // The folder's season is an untagged file's too.
        for beside in [
            "Show S06 [BD]/Show - S06E08.mkv",
            "Show S06 [BD]/Show - 08.mkv",
        ] {
            assert!(goes_whole(&db, id, &[beside], &extra).await, "{beside}");
        }
        assert!(!goes_whole(&db, id, &["Show - S06E08.mkv"], &extra).await);
        anibridge::clear_cache_for_tests().await;
    }

    /// A film or an OVA is named for the season it follows, and is an entry
    /// of its own.
    #[test]
    fn a_name_that_goes_on_after_its_season_is_not_the_season_s() {
        for (show, season) in [
            ("Mob Psycho 100 II", Some(2)),
            ("Mob Psycho 100 2nd Season", Some(2)),
            ("Mob Psycho 100 Season 2", Some(2)),
            ("Mob Psycho 100", None),
            (
                "Mob Psycho 100 II - The First Spirits and Such Company Trip",
                None,
            ),
            ("Mob Psycho 100 Season 2 OVA", None),
            ("Date A Live II - Kurumi Star Festival", None),
        ] {
            assert_eq!(season_at_the_end(show), season, "{show}");
        }
    }

    #[tokio::test]
    async fn a_delete_of_a_later_season_leaves_the_first_season_s_files() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_placements_for_tests(&[(2, 900, 2, Some(0)), (3, 900, 3, Some(12))])
            .await;
        let db = in_memory_pool().await;
        let folder = [(Some(1), 1), (Some(2), 1), (Some(3), 1), (None, 7)];

        let second = seed_series(&db, 2, "Show Season 2").await;
        assert_eq!(deleted(&db, second, &folder).await, ["2x1"]);
        // A folder with no later tag is under Ryokan's own naming.
        assert_eq!(
            deleted(&db, second, &[(Some(1), 1), (None, 7)]).await,
            ["1x1", "0x7"]
        );
        // The season's tags number the earlier part's episodes too.
        let part = seed_series(&db, 3, "Show Season 3 Part 2").await;
        assert_eq!(deleted(&db, part, &folder).await, Vec::<String>::new());
        // The show's name in a file is as good as a tag.
        let first = seed_series(&db, 1, "Show").await;
        for (name, takes_it) in [
            ("Season/Show S2 - 05.mkv", [false, true, false]),
            ("Show S3 - 05.mkv", [false, false, false]),
            ("Show S3 Part 2 - 05.mkv", [false, false, true]),
            ("Show - 05.mkv", [true, true, true]),
        ] {
            for (id, takes) in [first, second, part].into_iter().zip(takes_it) {
                let mut file = file(None, 5, 5);
                file.filename = name.to_string();
                let go = files_to_delete(&db, id, vec![file], &[], &[]).await.files;
                assert_eq!(go.len() == 1, takes, "{name}");
            }
        }

        // One Ryokan imported for the series is its own.
        let unknown = crate::services::source::ClassificationResult::unknown();
        let name = file(Some(1), 1, 1).filename;
        for release in [name.as_str(), "[Group] Show S2 - 01 [1080p]"] {
            crate::models::episode_tags::record_grab(
                &db, second, 1, &unknown, release, "", 1, false,
            )
            .await
            .unwrap();
            crate::models::episode_tags::mark_grab_history_completed(&db, second, 1, &name, 1)
                .await
                .unwrap();
            let expected: &[&str] = if release == name {
                &["2x1"]
            } else {
                &["1x1", "2x1"]
            };
            assert_eq!(deleted(&db, second, &folder).await, expected, "{release}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    async fn seed_counted(db: &SqlitePool, id: i64, title: &str, episodes: i32) -> i64 {
        let row = seed_series(db, id, title).await;
        set(db, row, &format!("episodes = {episodes}")).await;
        row
    }

    fn tagged(season: i32, episodes: std::ops::RangeInclusive<i32>) -> Vec<(Option<i32>, i32)> {
        episodes.map(|episode| (Some(season), episode)).collect()
    }

    fn tags_for(season: i32, episodes: std::ops::RangeInclusive<i32>) -> Vec<String> {
        episodes.map(|e| format!("{season}x{e}")).collect()
    }

    /// SPY x FAMILY's two cours, Fate/Zero's two seasons and both parts of
    /// Attack on Titan's third are each one TVDB season.
    #[tokio::test]
    async fn a_delete_leaves_the_other_cour_of_a_shared_season() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (140960, 405920, 1, 1, 12),
            (142838, 405920, 1, 13, 25),
            (158927, 405920, 2, 1, 12),
            (10087, 275798, 1, 1, 13),
            (11741, 275798, 1, 14, 25),
            (99147, 267440, 3, 1, 12),
            (104578, 267440, 3, 13, 22),
        ])
        .await;
        let db = in_memory_pool().await;
        let spy = seed_counted(&db, 140960, "SPY x FAMILY", 12).await;
        let second_cour = seed_counted(&db, 142838, "SPY x FAMILY Cour 2", 13).await;
        let both = tagged(1, 1..=25);
        assert_eq!(deleted(&db, spy, &both).await, tags_for(1, 1..=12));
        assert_eq!(deleted(&db, second_cour, &both).await, tags_for(1, 13..=25));
        // The same with a later season there, and with no season tag.
        let kept_by_season = [&both[..], &tagged(2, 1..=12)].concat();
        assert_eq!(
            deleted(&db, spy, &kept_by_season).await,
            tags_for(1, 1..=12)
        );
        let untagged: Vec<_> = (1..=25).map(|episode| (None, episode)).collect();
        assert_eq!(deleted(&db, spy, &untagged).await, tags_for(0, 1..=12));
        // A file with an episode of each stays.
        let left = files_to_delete(&db, spy, vec![file(Some(1), 12, 13)], &[], &[]).await;
        assert_eq!((left.files.len(), left.stay), (0, 1));

        // The second cour in a folder of its own, as Ryokan numbers it.
        let own = tagged(1, 1..=13);
        assert_eq!(deleted(&db, second_cour, &own).await, tags_for(1, 1..=13));
        // With no episode count, the season's numbers alone tell.
        set(&db, second_cour, "episodes = NULL").await;
        assert_eq!(deleted(&db, second_cour, &both).await, tags_for(1, 13..=25));
        assert_eq!(
            deleted(&db, second_cour, &tagged(1, 1..=3)).await,
            tags_for(1, 1..=3)
        );

        // Named as a second season, and in season 1 all the same.
        let fate = seed_counted(&db, 11741, "Fate/Zero 2nd Season", 12).await;
        assert_eq!(deleted(&db, fate, &both).await, tags_for(1, 14..=25));

        let titan = seed_counted(&db, 99147, "Attack on Titan Season 3", 12).await;
        assert_eq!(
            deleted(&db, titan, &tagged(3, 1..=22)).await,
            tags_for(3, 1..=12)
        );
        anibridge::clear_cache_for_tests().await;
    }

    /// Nothing in Railgun S's names or ids says it is season 2, and only
    /// the mappings know.
    #[tokio::test]
    async fn a_delete_leaves_the_first_season_of_one_only_the_mappings_call_later() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (6213, 114921, 1, 1, 24),
            (16049, 114921, 2, 1, 24),
            (104462, 114921, 3, 1, 25),
        ])
        .await;
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 16049, "Toaru Kagaku no Railgun S", 24).await;
        let show = [
            tagged(1, 1..=24),
            vec![(None, 3)],
            tagged(2, 1..=24),
            tagged(3, 1..=25),
        ]
        .concat();
        // Its own season 2 is not certain either, so it stays unless it is
        // the only entry there.
        assert_eq!(deleted(&db, id, &show).await, tags_for(2, 1..=24));
        // A folder of its own goes whole, counted on from the first season
        // or not.
        for own in [1..=24, 25..=48] {
            let files = tagged(1, own.clone());
            assert_eq!(deleted(&db, id, &files).await, tags_for(1, own));
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// An episode past the end that no other entry has is the series' own
    /// (a bonus episode TVDB counts in the season).
    #[tokio::test]
    async fn an_extra_episode_nobody_else_has_goes_with_the_series() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 21202, "KonoSuba", 10).await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (21202, 305089, 1, 1, 10),
            (21699, 305089, 2, 1, 10),
        ])
        .await;
        let files = tagged(1, 1..=11);
        assert_eq!(deleted(&db, id, &files).await, tags_for(1, 1..=11));
        anibridge::clear_cache_for_tests().await;
        assert_eq!(deleted(&db, id, &files).await, tags_for(1, 1..=11));
    }

    /// Bungo Stray Dogs' second part is episodes 13 to 24 of TVDB's season 1,
    /// and the mappings place the first part alone. The same where they know
    /// neither.
    #[tokio::test]
    async fn a_delete_leaves_the_numbers_a_sequel_nobody_placed_can_have() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 21311, "Bungou Stray Dogs", 12).await;
        set(&db, id, "format = 'TV'").await;
        let first = [(21311, 305075, 1, 1, 12)];
        let files = tagged(1, 1..=24);
        anibridge::seed_tvdb_ranges_for_tests(&first).await;
        assert_eq!(deleted(&db, id, &files).await, tags_for(1, 1..=24));

        let second = (
            21679,
            "Bungou Stray Dogs 2nd Season",
            "Bungo Stray Dogs 2",
            12,
        );
        crate::test_support::cache_sequel(&db, id, second).await;
        assert_eq!(deleted(&db, id, &files).await, tags_for(1, 1..=12));
        let untagged: Vec<_> = (1..=24).map(|episode| (None, episode)).collect();
        assert_eq!(deleted(&db, id, &untagged).await, tags_for(0, 1..=12));
        let own = tagged(1, 1..=12);
        assert_eq!(deleted(&db, id, &own).await, tags_for(1, 1..=12));
        // Placed in a season of its own, it has none of them.
        let placed = [first[0], (21679, 305075, 2, 1, 12)];
        anibridge::seed_tvdb_ranges_for_tests(&placed).await;
        assert_eq!(deleted(&db, id, &files).await, tags_for(1, 1..=24));

        anibridge::clear_cache_for_tests().await;
        assert_eq!(deleted(&db, id, &files).await, tags_for(1, 1..=12));
        assert_eq!(deleted(&db, id, &own).await, tags_for(1, 1..=12));
    }

    /// The mappings list an entry in the season of one show that another
    /// entry has in the next (long franchises have several), and do
    /// not say which of the two the folder follows.
    #[tokio::test]
    async fn a_delete_leaves_what_the_mappings_give_to_two_entries() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 2, "Show Again", 12).await;
        let files = [tagged(1, 1..=12), tagged(2, 1..=12)].concat();
        anibridge::seed_tvdb_ranges_for_tests(&[(2, 900, 2, 1, 12)]).await;
        assert_eq!(
            deleted(&db, id, &tagged(2, 1..=12)).await,
            tags_for(2, 1..=12)
        );
        let elsewhere = [(1, 901, 1, 1, 12), (3, 901, 2, 1, 12), (2, 901, 3, 1, 12)];
        let listed_twice = [&[(2, 900, 2, 1, 12)], &elsewhere[..]].concat();
        anibridge::seed_tvdb_ranges_for_tests(&listed_twice).await;
        assert_eq!(deleted(&db, id, &files).await, Vec::<String>::new());

        // A pilot that is the show's first episode as well.
        let pilot = seed_counted(&db, 4, "Pilot", 1).await;
        let show = seed_counted(&db, 5, "Show Entire", 12).await;
        anibridge::seed_tvdb_ranges_for_tests(&[(4, 902, 1, 1, 1), (5, 902, 1, 1, 12)]).await;
        let files = tagged(1, 1..=13);
        assert_eq!(deleted(&db, pilot, &files).await, Vec::<String>::new());
        assert_eq!(deleted(&db, show, &files).await, tags_for(1, 2..=13));
        anibridge::clear_cache_for_tests().await;
    }

    /// Diamond is Unbreakable kept in Egypt Arc's folder, with a special
    /// beside them.
    #[tokio::test]
    async fn a_delete_leaves_another_series_files_and_a_special_beside_them() {
        let db = in_memory_pool().await;
        let title = "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen";
        let id = seed_counted(&db, 20799, title, 24).await;
        set(&db, id, "format = 'TV'").await;
        let next = (
            21450,
            "JoJo no Kimyou na Bouken: Diamond wa Kudakenai",
            "JoJo's Bizarre Adventure: Diamond is Unbreakable",
            39,
        );
        crate::test_support::cache_sequel(&db, id, next).await;
        let own = "JoJo no Kimyou na Bouken - Stardust Crusaders Egypt-hen - 05.mkv";
        let special = "JoJo no Kimyou na Bouken - Stardust Crusaders - Special 01.mkv";
        let other = "JoJo no Kimyou na Bouken - Diamond wa Kudakenai - 30.mkv";
        let delete = |names: Vec<&str>| {
            let (db, files) = (db.clone(), named(&names));
            async move {
                let left = files_to_delete(&db, id, files, &[], &[]).await;
                let go: Vec<String> = left.files.into_iter().map(|file| file.filename).collect();
                (go, left.stay)
            }
        };
        assert_eq!(
            delete(vec![own, special, other]).await,
            (vec![own.to_string()], 2)
        );
        assert_eq!(
            delete(vec![own, special]).await,
            (vec![own.to_string(), special.to_string()], 0)
        );
    }

    #[test]
    fn until_the_mappings_load_a_number_of_the_show_s_may_be_anyone_s() {
        let shares = Shares {
            unknown: true,
            ..Shares::default()
        };
        assert_eq!(shares.has(1, &file(Some(1), 5, 5)), Some(false));
        assert_eq!(Shares::default().has(1, &file(Some(1), 5, 5)), None);
    }

    /// One Piece is one entry over most of its show's seasons, so a folder
    /// kept by season is still all its own.
    #[tokio::test]
    async fn seasons_the_mappings_give_to_one_entry_alone_go_with_it() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = seed_series(&db, 21, "Long Show").await;
        let folder = [(Some(1), 1), (Some(2), 1), (Some(3), 1)];
        let placements = [
            (21, 900, 1, Some(0)),
            (21, 900, 2, Some(-8)),
            (21, 900, 3, Some(-30)),
        ];
        anibridge::seed_tvdb_placements_for_tests(&placements).await;
        assert_eq!(deleted(&db, id, &folder).await, ["1x1", "2x1", "3x1"]);

        // Another entry in the third season.
        let shared = [&placements[..], &[(22, 900, 3, Some(0))]].concat();
        anibridge::seed_tvdb_placements_for_tests(&shared).await;
        assert_eq!(deleted(&db, id, &folder).await, ["1x1", "2x1"]);

        anibridge::clear_cache_for_tests().await;
        assert_eq!(deleted(&db, id, &folder).await, ["1x1"]);
    }

    /// The scan of a folder holding `names`.
    fn named(names: &[&str]) -> Vec<EpisodeFile> {
        names
            .iter()
            .map(|name| EpisodeFile::at(name).unwrap_or_else(|| panic!("{name}")))
            .collect()
    }

    /// The commentary of an episode kept beside it. The page, Reclassify and
    /// Delete take the plain file, in whatever order the scan lists the two.
    /// A copy that is all there is of its episode is the episode.
    #[tokio::test]
    async fn a_commentary_copy_never_stands_for_the_episode_beside_it() {
        let db = in_memory_pool().await;
        let mut wrong = Vec::new();
        for (at, (title, episode, copy)) in [
            // Named by a template of the number alone, or with a tag.
            (
                "YU-SANCHi! from YU-HACHi",
                "Season 01/10.mkv",
                "Season 01/10 [Commentary].mkv",
            ),
            (
                "YU-SANCHi! from YU-HACHi",
                "Season 01/10 [1080p WEB-DL].mkv",
                "Season 01/10 [Commentary].mkv",
            ),
            (
                "YU-SANCHi! from YU-HACHi",
                "Season 01/10 [Tsundere-Raws].mkv",
                "Season 01/10 [Commentary].mkv",
            ),
            // By the default template.
            (
                "Princess Principal",
                "Season 01/Princess Principal - S01E02.mkv",
                "Season 01/Princess Principal - S01E02 [Commentary].mkv",
            ),
            (
                "Princess Principal",
                "Season 01/Princess Principal - S01E02 - case1 Dancy Conspiracy.mkv",
                "Season 01/Princess Principal - S01E02 - Commentary.mkv",
            ),
            (
                "Princess Principal",
                "Season 01/Princess Principal - S01E02 - case1 Dancy Conspiracy.mkv",
                "Princess Principal - 02 (Audio Commentary) [BD].mkv",
            ),
            // The copy says the show, and the episode does not.
            (
                "Princess Principal",
                "02.mkv",
                "Princess Principal - 02 (Audio Commentary) [BD].mkv",
            ),
            // A name the series is not known to go by, which the page shows.
            (
                "Princess Principal",
                "[Group] Purinpuri - 02.mkv",
                "[Group] Purinpuri - 02 [Commentary].mkv",
            ),
            (
                "DARLING in the FRANXX",
                "[Beatrice-Raws] Darling in the Franxx 01 [BDRip 1920x1080 x264 FLAC].mkv",
                "Audio Commentary/[Beatrice-Raws] Darling in the Franxx 01 \
                 [BDRip 1920x1080 x264 FLAC].Audio Commentary.mp4",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let id = seed_series(&db, 7_441_000 + at as i64, title).await;
            set(
                &db,
                id,
                "format = 'TV', episodes = 24, cumulative_offset_known = 1",
            )
            .await;
            let first = |names: Vec<&'static str>| {
                let db = db.clone();
                async move {
                    let read = read_files(&db, id, 24, named(&names)).await;
                    let read = surest_first(&db, id, read).await;
                    let shown = read.shown().next().map(|f| f.filename.clone());
                    let held = read.held().next().map(|f| f.filename.clone());
                    (shown, held)
                }
            };
            for names in [vec![episode, copy], vec![copy, episode]] {
                let want = Some(episode.to_string());
                if first(names.clone()).await != (want.clone(), want) {
                    wrong.push(format!("{names:?}: {:?}", first(names.clone()).await));
                }
            }
            let alone = Some(copy.to_string());
            if first(vec![copy]).await != (alone.clone(), alone) {
                wrong.push(format!("alone {copy}: {:?}", first(vec![copy]).await));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// What an import that replaces the episode leaves: a commentary with
    /// another file of its episode in the folder, also when nothing says for
    /// sure that this one is the series'.
    #[tokio::test]
    async fn a_commentary_is_kept_beside_any_other_file_of_its_episode() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_441_100, "Princess Principal").await;
        set(&db, id, "format = 'TV', episodes = 12").await;
        const COPY: &str = "Princess Principal - S01E02 [Commentary].mkv";
        const LONG_COPY: &str = "Princess Principal - S01E01-E02 [Commentary].mkv";
        for (copy, beside, kept) in [
            (COPY, "Princess Principal - S01E02.mkv", true),
            (COPY, "Princess Principal - S01E02-E03.mkv", true),
            (LONG_COPY, "Princess Principal - S01E02.mkv", true),
            (COPY, "02.mkv", true),
            (COPY, "[Group] Purinpuri - 02.mkv", true),
            // Of a season that may be the series' or another's.
            (COPY, "Princess Principal - S02E02.mkv", true),
            // No file of its episode.
            (COPY, "Princess Principal - S01E03.mkv", false),
            (COPY, "Princess Principal - Special 02.mkv", false),
            (COPY, "Princess Principal - 02 (Commentary) [BD].mkv", false),
        ] {
            for names in [[copy, beside], [beside, copy]] {
                let read = read_files(&db, id, 12, named(&names)).await;
                let copy = named(&[copy]).remove(0);
                assert_eq!(read.is_commentary_beside(&copy), kept, "{names:?}");
                let beside = read.held().find(|f| f.filename == beside);
                assert!(!beside.is_some_and(|f| kept && read.is_commentary_beside(f)));
            }
        }
    }

    /// The episode each own file of `names` is read as, then the ones the
    /// other files only keep from being downloaded.
    async fn read_names(db: &SqlitePool, id: i64, names: &[&str]) -> (Vec<i32>, Vec<i32>) {
        let read = read_files(db, id, 12, named(names)).await;
        let numbers = |files: &[EpisodeFile]| files.iter().map(|f| f.episode_number).collect();
        let present = read.present();
        (numbers(&read.own), numbers(&present[read.own.len()..]))
    }

    /// `name` with each number of `episodes` for its `{}`.
    fn numbered(name: &str, episodes: std::ops::RangeInclusive<i32>) -> Vec<String> {
        episodes
            .map(|n| name.replace("{}", &format!("{n:02}")))
            .collect()
    }

    /// The Apothecary Diaries season 3 (12 episodes after 48), with the
    /// published mappings' TMDB rows for the show.
    async fn apothecary(db: &SqlitePool) -> i64 {
        anibridge::seed_tmdb_episode_spans_for_tests(&[
            (220542, 1, 1, 24, 161645, 1),
            (220542, 1, 25, 48, 176301, 1),
            (220542, 1, 49, i32::MAX, 195516, 1),
        ])
        .await;
        let id = seed_series(db, 195_516, "Kusuriya no Hitorigoto 3rd Season").await;
        set(
            db,
            id,
            "episodes = 12, cumulative_prior_episodes = 48, cumulative_offset_known = 1, \
             cumulative_offset_source = 'rule'",
        )
        .await;
        id
    }

    /// 86 Part 2 (12 episodes), which TVDB keeps in season 1 after the
    /// first part's 11.
    async fn eighty_six(db: &SqlitePool) -> i64 {
        anibridge::seed_tvdb_placements_for_tests(&[(131_586, 378_609, 1, Some(11))]).await;
        let id = seed_series(db, 131_586, "86: Eighty Six Part 2").await;
        set(
            db,
            id,
            "episodes = 12, cumulative_prior_episodes = 11, cumulative_offset_known = 1, \
             cumulative_offset_source = 'rule', cumulative_offset_season = 1",
        )
        .await;
        id
    }

    const ASW: [&str; 5] = [
        "[ASW] Kusuriya no Hitorigoto - 55 [1080p HEVC x265 10Bit][AAC].mkv",
        "[ASW] Kusuriya no Hitorigoto - 56 [1080p HEVC x265 10Bit][AAC].mkv",
        "[ASW] Kusuriya no Hitorigoto - 58 [1080p HEVC x265 10Bit][AAC].mkv",
        "[ASW] Kusuriya no Hitorigoto - 59 [1080p HEVC x265 10Bit][AAC].mkv",
        "[ASW] Kusuriya no Hitorigoto - 60 [1080p HEVC x265 10Bit][AAC].mkv",
    ];

    #[tokio::test]
    async fn a_later_season_s_absolute_numbers_are_its_episodes() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = apothecary(&db).await;
        let weekly = (vec![7, 8, 10, 11, 12], vec![]);
        assert_eq!(read_names(&db, id, &ASW).await, weekly);
        // The same files under the season's folder, or with its marker.
        for (from, to) in [
            ("[ASW]", "Season 03/[ASW]"),
            ("[ASW]", "Season 01/[ASW]"),
            ("Hitorigoto -", "Hitorigoto S3 -"),
        ] {
            let names: Vec<String> = ASW.iter().map(|n| n.replace(from, to)).collect();
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            assert_eq!(read_names(&db, id, &names).await, weekly, "{to}");
        }
        // Beside what Ryokan imported under its own name, and beside a
        // group that numbers the season from 1.
        let mixed = [
            ASW[0],
            "Season 01/Kusuriya no Hitorigoto 3rd Season - S01E03 - Title.mkv",
            "[Group] Kusuriya no Hitorigoto S3 - 05 [1080p].mkv",
        ];
        assert_eq!(read_names(&db, id, &mixed).await, (vec![7, 3, 5], vec![]));
        anibridge::clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn numbers_that_may_not_count_on_are_left_alone() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = apothecary(&db).await;
        // The whole show in one folder: the first seasons' numbers read as
        // this one's too, and one naming is one numbering.
        let whole_show = [
            "[Group] Kusuriya no Hitorigoto - 07 [1080p].mkv",
            "[Group] Kusuriya no Hitorigoto - 55 [1080p].mkv",
        ];
        assert_eq!(
            read_names(&db, id, &whole_show).await,
            (vec![7, 55], vec![])
        );
        // Earlier and later than the season's own.
        let around = [
            "[Group] Kusuriya no Hitorigoto - 48 [1080p].mkv",
            "[Group] Kusuriya no Hitorigoto - 61 [1080p].mkv",
        ];
        assert_eq!(read_names(&db, id, &around).await, (vec![48, 61], vec![]));
        // Another season's marker, and a tag, which counts in its season.
        let marked = ["[Group] Kusuriya no Hitorigoto S2 - 55 [1080p].mkv"];
        assert_eq!(read_names(&db, id, &marked).await, (vec![55], vec![]));
        let tagged = ["Kusuriya no Hitorigoto - S01E55 [1080p].mkv"];
        assert_eq!(read_names(&db, id, &tagged).await, (vec![55], vec![]));
        // The user says releases number it from 1.
        set(&db, id, "episode_numbering = 'anilist'").await;
        assert_eq!(
            read_names(&db, id, &ASW).await,
            (vec![55, 56, 58, 59, 60], vec![])
        );
        anibridge::clear_cache_for_tests().await;
    }

    /// In a folder with the second season's tags beside them, the third
    /// season's absolute numbers go with it when it is deleted, and an
    /// earlier season's do not.
    #[tokio::test]
    async fn a_delete_takes_the_season_s_absolute_numbers() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = apothecary(&db).await;
        let folder = |own: &str| {
            named(&[
                own,
                "[Group] Kusuriya no Hitorigoto - 07 [720p].mkv",
                "Season 02/Kusuriya no Hitorigoto - S02E07.mkv",
            ])
        };
        let ToDelete {
            files: go, stay, ..
        } = files_to_delete(&db, id, folder(ASW[0]), &[], &[]).await;
        assert_eq!(go.len(), 1);
        assert_eq!(go[0].filename, ASW[0]);
        assert_eq!(stay, 2);
        // The one number after the last episode may be an OVA's.
        let ova = "[Disc] Kusuriya no Hitorigoto - 13.mkv";
        assert!(
            files_to_delete(&db, id, folder(ova), &[], &[])
                .await
                .files
                .is_empty()
        );
        anibridge::clear_cache_for_tests().await;
    }

    /// `- 13` to `- 24` are season 2's episodes. When a delete leaves only
    /// `- 13`, which alone could be an extra after 12 episodes, it is still
    /// the file of episode 1. One that never was sure is of no episode the
    /// series has.
    #[tokio::test]
    async fn a_file_a_delete_left_is_still_the_episode_it_was() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_095, "Show Season 2").await;
        set(
            &db,
            id,
            "episodes = 12, cumulative_prior_episodes = 12, cumulative_offset_known = 1",
        )
        .await;
        anibridge::seed_tmdb_episode_spans_for_tests(&[(9, 2, 1, 12, 7_100_095, 1)]).await;
        let run = numbered("Season 2/[Group] Show - {}.mkv", 13..=24);
        let run: Vec<&str> = run.iter().map(String::as_str).collect();
        let left = named(&run[..1]);

        let before = read_files(&db, id, 12, named(&run)).await;
        assert_eq!(before.episodes_left(&named(&run)), (1..=12).collect());
        assert_eq!(before.episodes_left(&left), HashSet::from([1]));

        let alone = read_files(&db, id, 12, left.clone()).await;
        assert_eq!(alone.episodes_left(&left), HashSet::from([13]));
        anibridge::clear_cache_for_tests().await;
    }

    /// Season 2's first part, 12 episodes after a 12-episode season 1:
    /// `S2 - 14` is the second part's episode 2, not this one's.
    #[tokio::test]
    async fn a_later_part_s_numbers_are_not_the_first_part_s() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_091, "Show Season 2").await;
        set(
            &db,
            id,
            "episodes = 12, cumulative_prior_episodes = 12, cumulative_offset_known = 1",
        )
        .await;
        let names = ["[Group] Show S2 - 14.mkv", "Season 2/[Group] Show - 15.mkv"];
        // The second part's releases need not name the season.
        let bare = ["[Group] Show - 14.mkv", "[Group] Show - 15.mkv"];
        let spans = [(9, 2, 1, 12, 7_100_091, 1), (9, 2, 13, 24, 7_100_092, 1)];
        anibridge::seed_tmdb_episode_spans_for_tests(&spans).await;
        assert_eq!(read_names(&db, id, &names).await, (vec![14, 15], vec![]));
        assert_eq!(read_names(&db, id, &bare).await, (vec![14, 15], vec![]));
        // Split on TVDB only.
        let placed = [(7_100_091, 8, 2, Some(0)), (7_100_092, 8, 2, Some(12))];
        anibridge::seed_tvdb_placements_for_tests(&placed).await;
        assert_eq!(read_names(&db, id, &names).await, (vec![14, 15], vec![]));
        assert_eq!(read_names(&db, id, &bare).await, (vec![14, 15], vec![]));
        // A second part the mappings do not say the place of: nothing is
        // certain.
        let unplaced = [placed[0], (7_100_092, 8, 2, None)];
        anibridge::seed_tvdb_placements_for_tests(&unplaced).await;
        assert_eq!(read_names(&db, id, &bare).await, (vec![14, 15], vec![2, 3]));
        // A season of 12: the numbers can only count on.
        anibridge::seed_tvdb_placements_for_tests(&placed[..1]).await;
        assert_eq!(read_names(&db, id, &names).await, (vec![2, 3], vec![]));
        assert_eq!(read_names(&db, id, &bare).await, (vec![2, 3], vec![]));
        anibridge::seed_tmdb_episode_spans_for_tests(&spans[..1]).await;
        assert_eq!(read_names(&db, id, &names).await, (vec![2, 3], vec![]));
        // A disc release's OVA has the number after the last episode's:
        // read as named, and episode 1 is not downloaded beside it. The
        // one after that settles it.
        let ova = "[Disc] Show - 13.mkv";
        assert_eq!(read_names(&db, id, &[ova]).await, (vec![13], vec![1]));
        assert_eq!(
            read_names(&db, id, &[ova, "[Disc] Show - 14.mkv"]).await,
            (vec![1, 2], vec![])
        );
        // The same for numbers there is nothing to check with. The page
        // keeps the files under the numbers they have.
        anibridge::clear_cache_for_tests().await;
        for names in [names, bare] {
            assert_eq!(
                read_names(&db, id, &names).await,
                (vec![14, 15], vec![2, 3])
            );
            let read = read_files(&db, id, 12, named(&names)).await;
            assert_eq!(read.shown_episodes(), HashSet::from([14, 15]));
            assert_eq!(read.unclear_episodes(), HashSet::from([2, 3]));
            assert_eq!(read.held().count(), 2);
        }
    }

    /// Shows whose next part is another entry in the same TVDB season, as
    /// the published mappings and relation rules have them.
    #[tokio::test]
    async fn the_next_part_s_unmarked_numbers_are_not_the_season_s() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let read = async |anilist_id: i64, title: &str, (count, offset), names: Vec<String>| {
            let id = seed_series(&db, anilist_id, title).await;
            set(
                &db,
                id,
                &format!(
                    "episodes = {count}, cumulative_prior_episodes = {offset}, \
                     cumulative_offset_known = 1, cumulative_offset_source = 'walk'"
                ),
            )
            .await;
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            let read = read_names(&db, id, &names).await;
            series::remove(&db, id).await.unwrap();
            read
        };
        let as_named = |episodes| (Vec::from_iter(episodes), vec![]);

        let maou = (130_592, "Hataraku Maou-sama!!", (12, 13));
        let chihiro = numbered(
            "[Chihiro] Hataraku Maou-sama!! {} [1080p Hi10P AAC].mkv",
            13..=24,
        );
        let jojo = (
            20_474,
            "JoJo no Kimyou na Bouken: Stardust Crusaders",
            (24, 26),
        );
        let egypt = numbered(
            "[Group] Stardust Crusaders Egypt Arc - {} [720p].mkv",
            25..=48,
        );
        // By the mappings, and by the rules alone while those are not in.
        for loaded in [true, false] {
            if loaded {
                anibridge::seed_tvdb_ranges_for_tests(&[
                    (130_592, 267_441, 2, 1, 12),
                    (155_168, 267_441, 2, 13, 24),
                    (20_474, 262_954, 2, 1, 24),
                    (20_799, 262_954, 2, 25, 48),
                ])
                .await;
            } else {
                anibridge::clear_cache_for_tests().await;
            }
            assert_eq!(
                read(maou.0, maou.1, maou.2, chihiro.clone()).await,
                as_named(13..=24)
            );
            assert_eq!(
                read(jojo.0, jojo.1, jojo.2, egypt.clone()).await,
                as_named(25..=48)
            );
        }

        // Re:Zero's second season: its second part ends at 25 there, and
        // the first part's own absolute numbers start after that.
        anibridge::seed_tvdb_ranges_for_tests(&[
            (108_632, 305_089, 2, 1, 13),
            (119_661, 305_089, 2, 14, 25),
        ])
        .await;
        let title = "Re:Zero kara Hajimeru Isekai Seikatsu 2nd Season";
        let names = numbered(
            "[Group] Re Zero kara Hajimeru Isekai Seikatsu - {} [1080p].mkv",
            26..=38,
        );
        assert_eq!(
            read(108_632, title, (13, 25), names).await,
            (Vec::from_iter(1..=13), vec![])
        );

        // Extras numbered on from the last episode.
        anibridge::seed_tvdb_ranges_for_tests(&[(20_448, 173_271, 2, 1, 13)]).await;
        let extras = numbered(
            "[Group] Seitokai Yakuindomo Bleep - {} (BD 1080p).mkv",
            14..=22,
        );
        assert_eq!(
            read(20_448, "Seitokai Yakuindomo Season 2", (13, 13), extras).await,
            as_named(14..=22)
        );
        anibridge::clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_second_part_s_tags_count_on_in_tvdb_s_season() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = eighty_six(&db).await;
        // `S01E12` is on its own the part's last episode or its first.
        let trix = [
            "[Trix] 86 (Eighty-Six) S01E12 (AV1 1080p Opus).mkv",
            "[Trix] 86 (Eighty-Six) S01E13 (AV1 1080p Opus).mkv",
            "[Trix] 86 (Eighty-Six) S01E15 (AV1 1080p Opus).mkv",
            "[Trix] 86 (Eighty-Six) S01E18 (AV1 1080p Opus).mkv",
        ];
        assert_eq!(read_names(&db, id, &trix).await, (vec![1, 2, 4, 7], vec![]));
        let ember = [
            "S01E12- Welcome [F6C94ABF].mkv",
            "S01E13-Its too Late [C4F8F006].mkv",
            "S01E23-Handler One [EAE00624].mkv",
        ];
        assert_eq!(read_names(&db, id, &ember).await, (vec![1, 2, 12], vec![]));
        // Ryokan's own names beside them, the last episode's included.
        let own = "Season 01/86 EIGHTY-SIX Part 2 - S01E12 - Shin.mkv";
        assert_eq!(
            read_names(&db, id, &[trix[0], trix[1], own]).await,
            (vec![1, 2, 12], vec![])
        );
        // Nothing to tell by, and the whole show's files in one folder.
        assert_eq!(read_names(&db, id, &trix[..1]).await, (vec![12], vec![]));
        let whole = [
            "[Trix] 86 (Eighty-Six) S01E01 (AV1 1080p Opus).mkv",
            trix[1],
        ];
        assert_eq!(read_names(&db, id, &whole).await, (vec![1, 13], vec![]));
        anibridge::clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_second_part_of_a_later_season_counts_on_in_it() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        anibridge::seed_tvdb_placements_for_tests(&[
            (166_873, 371_310, 2, Some(12)),
            (131_681, 267_440, 4, Some(16)),
        ])
        .await;
        let id = seed_series(
            &db,
            166_873,
            "Mushoku Tensei II: Isekai Ittara Honki Dasu Part 2",
        )
        .await;
        set(
            &db,
            id,
            "episodes = 12, cumulative_prior_episodes = 12, cumulative_offset_known = 1, \
             cumulative_offset_source = 'rule', cumulative_offset_season = 2",
        )
        .await;
        for names in [
            [
                "[EMBER] Mushoku Tensei S2 - 13.mkv",
                "[EMBER] Mushoku Tensei S2 - 24.mkv",
            ],
            ["Mushoku Tensei S02E13.mkv", "Mushoku Tensei S02E24.mkv"],
        ] {
            assert_eq!(
                read_names(&db, id, &names).await,
                (vec![1, 12], vec![]),
                "{names:?}"
            );
        }
        // The first part's stay as they are: maybe the series' own.
        let first_part = ["Mushoku Tensei S02E05.mkv"];
        assert_eq!(read_names(&db, id, &first_part).await, (vec![], vec![5]));

        // A season's offset is not the show's: Attack on Titan's last
        // season, second part.
        let id = seed_series(&db, 131_681, "Shingeki no Kyojin: The Final Season Part 2").await;
        set(
            &db,
            id,
            "episodes = 12, cumulative_prior_episodes = 75, cumulative_offset_known = 1, \
             cumulative_offset_source = 'rule'",
        )
        .await;
        let names = [
            "Shingeki no Kyojin S04E17.mkv",
            "Season 4/Shingeki no Kyojin - 18.mkv",
            "Shingeki no Kyojin - 78.mkv",
        ];
        assert_eq!(read_names(&db, id, &names).await, (vec![1, 2, 3], vec![]));
        anibridge::clear_cache_for_tests().await;
    }

    /// In the first seconds after a start the season stored with the
    /// offset still says how a tag counts.
    #[tokio::test]
    async fn until_the_mappings_load_the_stored_season_s_tags_count_on() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        let db = in_memory_pool().await;
        let id = eighty_six(&db).await;
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let read = OwnSeason::of_placed(&db, &row, None).await.read(
            named(&[
                "[Trix] 86 (Eighty-Six) S01E12 (AV1 1080p Opus).mkv",
                "[Trix] 86 (Eighty-Six) S01E13 (AV1 1080p Opus).mkv",
            ]),
            12,
        );
        assert_eq!(read.shown_episodes(), HashSet::from([1, 2]));
        assert!(read.unclear.is_empty());

        // A season's folder over absolute numbers: on the page as named,
        // and their episodes not downloaded.
        let id = apothecary(&db).await;
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let read = OwnSeason::of_placed(&db, &row, None).await.read(
            named(&[
                "Season 03/[ASW] Kusuriya no Hitorigoto - 55 [1080p HEVC x265 10Bit][AAC].mkv",
            ]),
            12,
        );
        assert!(read.own.is_empty());
        assert_eq!(read.shown_episodes(), HashSet::from([55]));
        assert_eq!(read.present_episodes(), HashSet::from([7, 55]));
        // With no folder either: what is written down for episode 7 is
        // decided again once the mappings are in.
        let read = OwnSeason::of_placed(&db, &row, None)
            .await
            .read(named(&ASW), 12);
        assert_eq!(read.undecided_episodes(), HashSet::from([7, 8, 10, 11, 12]));
        assert!(read.held().all(|file| read.is_undecided(file)));
        let read = read_files(&db, id, 12, named(&ASW)).await;
        assert!(read.undecided_episodes().is_empty());
        anibridge::clear_cache_for_tests().await;
    }

    #[test]
    fn files_named_alike_share_a_run() {
        for (name, run) in [
            ("[G] Show - 55 [1080p].mkv", "[G] Show - "),
            ("Season 01/Show S01E12.mkv", "Season 01/Show S01E"),
            ("[G] Show S1 - 01 [1080p].mkv", "[G] Show S1 - "),
            ("S01E13-Its too Late [C4F8F006].mkv", "S01E"),
            (
                "[Trix] 86 (Eighty-Six) S01E12.mkv",
                "[Trix] 86 (Eighty-Six) S01E",
            ),
        ] {
            assert_eq!(run_of(&EpisodeFile::at(name).unwrap()), run, "{name}");
        }
    }

    fn another_entrys(franchise: &Franchise, dirs: &str) -> bool {
        in_another_entrys_folder(franchise, &format!("{dirs}/05.mkv"))
    }

    fn in_folder(dirs: &str) -> EpisodeFile {
        EpisodeFile {
            filename: format!("{dirs}/Ep 05.mkv"),
            ..file(None, 5, 5)
        }
    }

    #[tokio::test]
    async fn a_folder_of_another_entry_s_name_holds_that_entry_s_files() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 5680, "K-ON!").await;
        let own = |dirs: &str, total| {
            let (db, files) = (db.clone(), vec![in_folder(dirs)]);
            async move { read_files(&db, id, total, files).await }
        };
        // Nothing cached says there is a K-ON!!.
        assert_eq!(own("K-On!!", 13).await.own.len(), 1);

        crate::test_support::make_k_on(&db, id).await;
        for theirs in ["K-On!!", "K-On!!/Disc 1", "[Group] K-ON!! [BD 1080p]"] {
            // With no episode count every file is shown.
            for (total, shown) in [(13, HashSet::new()), (0, HashSet::from([5]))] {
                let read = own(theirs, total).await;
                assert_eq!(read.shown_episodes(), shown, "{theirs}");
                // A name alone downloads nothing: on disk, and no release
                // is taken for it.
                assert_eq!(read.present_episodes(), HashSet::from([5]), "{theirs}");
                assert_eq!(read.unclear_episodes(), HashSet::from([5]), "{theirs}");
                // Neither replaced nor deleted.
                assert!(read.held().next().is_none(), "{theirs}");
            }
        }
        for ours in [
            "K-On!",
            "K-ON",
            "[Group] K-ON! [BD 1080p]",
            "K-On!/Disc 2",
            "BD",
            "Disc 2",
            "Stuff",
        ] {
            assert_eq!(own(ours, 13).await.own.len(), 1, "{ours}");
        }
        // Ryokan's own naming is the series' wherever the file is.
        let tagged = EpisodeFile {
            filename: "K-On!!/K-ON! - S01E05.mkv".to_string(),
            ..file(Some(1), 5, 5)
        };
        assert_eq!(read_files(&db, id, 13, vec![tagged]).await.own.len(), 1);
    }

    /// A folder named short proves nothing: every name of the second
    /// season says so and its own release folder leaves it out, and a
    /// special's folder says only what kind of thing it holds.
    #[test]
    fn a_folder_named_short_is_not_another_entry_s() {
        use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};
        let node = |id: i64, title: &str, format: &str, episodes: i32| GraphNode {
            id,
            title_romaji: title.to_string(),
            format: format.to_string(),
            episodes: Some(episodes),
            ..Default::default()
        };
        let edge = |from, to, relation: &str| GraphEdge {
            from,
            to,
            relation: relation.to_string(),
        };
        let graph = FranchiseGraph {
            nodes: vec![
                node(4720, "WHITE ALBUM", "TV", 13),
                node(6165, "WHITE ALBUM 2nd Season", "TV", 13),
                node(355, "Shakugan no Shana", "TV", 24),
                node(
                    1531,
                    "Shakugan no Shana Special: Koi to Onsen no Kougai Gakushuu!",
                    "SPECIAL",
                    1,
                ),
                node(6572, "Shakugan no Shana S", "OVA", 4),
            ],
            edges: vec![
                edge(4720, 6165, "SEQUEL"),
                edge(355, 1531, "SIDE_STORY"),
                edge(355, 6572, "SIDE_STORY"),
            ],
            ..Default::default()
        };
        for (target, folder) in [
            (6165, "White Album"),
            (
                1531,
                "[Khaoklong] Shakugan no Shana Special (BD 1080p AV1 Opus)",
            ),
        ] {
            let franchise = graph.build(target, &[]).unwrap();
            assert!(identify::identify(&franchise, folder).is_veto(), "{folder}");
            assert!(!another_entrys(&franchise, folder), "{folder}");
        }
        // The rule still works for a series beside it.
        let first = graph.build(355, &[]).unwrap();
        assert!(another_entrys(
            &first,
            "[Khaoklong] Shakugan no Shana S (BD 1080p AV1 Opus)"
        ));
    }

    /// The first season goes with its files; the second's, in a folder that
    /// only its name tells apart, stay. In the second season's own folder
    /// the one under its whole name goes with it.
    #[tokio::test]
    async fn a_delete_goes_by_the_name_of_a_folder() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 5680, "K-ON!").await;
        crate::test_support::make_k_on(&db, id).await;
        let at = |path: &str| EpisodeFile::at(path).unwrap();
        let both = vec![at("K-On!/Ep 05.mkv"), at("K-On!!/Ep 05.mkv")];
        let ToDelete {
            files: go, stay, ..
        } = files_to_delete(&db, id, both, &[], &[]).await;
        assert_eq!((go.len(), stay), (1, 1));
        assert_eq!(go[0].filename, "K-On!/Ep 05.mkv");

        // The videos no page lists go by the same names.
        for (other, foreign) in [("K-On!/Disc 1.iso", false), ("K-On!!/Disc 1.iso", true)] {
            let other = EpisodeFile {
                filename: other.to_string(),
                ..file(None, 0, 0)
            };
            let read = files_to_delete(&db, id, vec![at("K-On!/Ep 05.mkv")], &[], &[other]).await;
            assert_eq!((read.files.len(), read.stay), (1, 0));
            assert_eq!(read.foreign_others, foreign);
        }

        set(
            &db,
            id,
            "anilist_id = 7791, title = 'K-ON!!', title_romaji = 'K-ON!!', \
             title_english = 'K-ON! Season 2', episodes = 26",
        )
        .await;
        let both = vec![
            at("K-ON! Season 2 (2010)/Ep 05.mkv"),
            at("K-ON! Season 3/Ep 05.mkv"),
        ];
        let ToDelete {
            files: go, stay, ..
        } = files_to_delete(&db, id, both, &[], &[]).await;
        assert_eq!((go.len(), stay), (1, 1), "{go:?}");
        assert_eq!(go[0].filename, "K-ON! Season 2 (2010)/Ep 05.mkv");
    }

    const K_ON_2_PLACED: &[(i32, Option<i32>)] = &[(2, Some(-2)), (2, Some(0))];

    /// K-ON!!'s own files in the folder `[ShafinKun]` ships them in, in
    /// K-ON!!'s library folder. The placements are the mappings' own.
    #[tokio::test]
    async fn a_sequel_s_folder_under_its_own_title_is_its_own() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7791, "K-ON!!").await;
        set(
            &db,
            id,
            "title_english = 'K-ON! Season 2', episodes = 26, format = 'TV', \
             cumulative_prior_episodes = 13, cumulative_offset_known = 1",
        )
        .await;
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let placed = K_ON_2_PLACED
            .iter()
            .map(|(season, offset)| anibridge::TvdbPlacement {
                tvdb_id: 87501,
                season: *season,
                episode_offset: *offset,
                last: None,
            })
            .collect();
        let own = OwnSeason::of_placed(&db, &row, Some(placed)).await;
        let read = |path: &str| own.read(vec![EpisodeFile::at(path).unwrap()], 26);
        for dir in ["K-ON! Season 2 (2010)", "K-ON! S2", "K-ON! Season 2/Disc 1"] {
            let read = read(&format!("{dir}/01. Seniors!.mkv"));
            assert_eq!(
                read.shown_episodes(),
                HashSet::from([1]),
                "{dir}: not on K-ON!!'s page"
            );
            assert_eq!(read.own.len(), 1, "{dir}: not K-ON!!'s own");
        }
        // The season alone, and a tag in the file's own name, still go by
        // the mappings: they may number the first part's episodes.
        for path in [
            "Season 2/01. Seniors!.mkv",
            "K-ON! Season 2 (2010)/K-ON! - S02E01.mkv",
        ] {
            assert_eq!(read(path).own.len(), 0, "{path}");
            assert_eq!(read(path).unclear.len(), 1, "{path}");
        }
    }

    /// Ryokan's own imports under templates its settings accept.
    #[tokio::test]
    async fn an_import_under_the_users_templates_is_the_series_own() {
        use crate::services::identify::{FranchiseGraph, GraphEdge, GraphNode};
        use crate::services::naming::{self, TemplateKind};
        for (kind, template) in [
            (TemplateKind::SeasonFolder, "{series.title}"),
            (
                TemplateKind::EpisodeFile,
                "{series.title} - {episode.number:00}.{ext}",
            ),
        ] {
            naming::validate(kind, template).unwrap();
        }
        let node = |id: i64, title: &str, episodes: i32| GraphNode {
            id,
            title_romaji: title.to_string(),
            title_english: title.to_string(),
            format: "TV".to_string(),
            episodes: Some(episodes),
            ..Default::default()
        };
        let graph = FranchiseGraph {
            nodes: vec![
                node(13601, "PSYCHO-PASS", 22),
                node(20513, "PSYCHO-PASS 2", 11),
            ],
            edges: vec![GraphEdge {
                from: 13601,
                to: 20513,
                relation: "SEQUEL".to_string(),
            }],
            ..Default::default()
        };
        let second = graph.build(20513, &[]).unwrap();
        assert!(!another_entrys(&second, "PSYCHO-PASS 2"));
    }

    /// The files of a scan, by the list they are in.
    async fn split(db: &SqlitePool, id: i64, names: &[&str]) -> [Vec<String>; 3] {
        let read = read_files(db, id, 13, named(names)).await;
        [read.own, read.unclear, read.named_otherwise]
            .map(|files| files.into_iter().map(|f| f.filename).collect())
    }

    #[tokio::test]
    async fn a_special_is_not_the_episode_it_is_numbered_as() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_091, "Amagi Brilliant Park").await;
        let episode = "[BlurayDesuYo] Amagi Brilliant Park - 01 (BD 1920x1080 10bit FLAC).mkv";
        let special =
            "[BlurayDesuYo] Amagi Brilliant Park - Special 1 (BD 1920x1080 10bit FLAC).mkv";
        let others = [
            "Amagi Brilliant Park - OVA 01.mkv",
            "Amagi Brilliant Park - SP01.mkv",
            "Amagi Brilliant Park - Picture Drama 01.mkv",
            "Season 1/Amagi Brilliant Park Picture Drama - 01.mkv",
        ];
        let files: Vec<&str> = [special, episode].into_iter().chain(others).collect();

        // With no format they may be an OVA entry's own episodes.
        assert_eq!(split(&db, id, &files).await[0].len(), files.len());

        set(&db, id, "format = 'TV', episodes = 13").await;
        let [own, unclear, otherwise] = split(&db, id, &files).await;
        assert_eq!(own, [episode]);
        assert!(unclear.is_empty());
        assert_eq!(otherwise.len(), files.len() - 1);

        // A tag is not read again, and neither is what the first Yu-Gi-Oh!
        // series goes by.
        for own in [
            "Amagi Brilliant Park - S01E01 - Special 1.mkv",
            "Amagi Brilliant Park [Season 0] [01].mkv",
        ] {
            assert_eq!(split(&db, id, &[own]).await[0], [own]);
        }

        // With only the special there the page shows no episode 1, whatever
        // the count, and nothing downloads it by itself.
        for total in [0, 13] {
            let read = read_files(&db, id, total, named(&[special])).await;
            assert!(read.shown_episodes().is_empty(), "{total}");
            assert!(read.held().next().is_none(), "{total}");
            assert_eq!(read.present_episodes(), HashSet::from([1]), "{total}");
            assert_eq!(read.unclear_episodes(), HashSet::from([1]), "{total}");
        }

        // The batch readers answer the same.
        let scans = HashMap::from([(id, named(&[special, episode]))]);
        let read = read_batch(&db, scans, |_| 13).await;
        assert_eq!(read[&id].own.len(), 1);
        assert_eq!(read[&id].own[0].filename, episode);
    }

    #[tokio::test]
    async fn an_ova_s_own_files_are_its_episodes() {
        let db = in_memory_pool().await;
        let id = seed_series(&db, 7_100_092, "High School Fleet OVA").await;
        let files = [
            "High School Fleet OVA - 01.mkv",
            "[Nep_Blanc] High School Fleet OVA 02.mkv",
        ];
        for format in ["OVA", "ONA", "SPECIAL"] {
            set(&db, id, &format!("format = '{format}'")).await;
            assert_eq!(split(&db, id, &files).await[0].len(), 2, "{format}");
        }
    }

    /// An arc's name on a long series' own file, where another entry retells
    /// the arc in 21 episodes: the page shows it and a delete takes it.
    #[tokio::test]
    async fn a_file_named_after_an_arc_is_the_series_own_by_its_number() {
        let db = in_memory_pool().await;
        let row = seed_counted(&db, 21, "ONE PIECE", 1155).await;
        set(&db, row, "format = 'TV', title_english = 'ONE PIECE'").await;
        let recut = (
            183423,
            "ONE PIECE: Gyojin Tou-hen",
            "One Piece Log: Fish-Man Island Saga",
            21,
        );
        crate::test_support::cache_sequel(&db, row, recut).await;
        let ours = "One Piece - Fish-Man Island - 523.mkv";
        let theirs = "One Piece - Fish-Man Island - 05.mkv";
        let read = read_files(&db, row, 1155, named(&[ours, theirs])).await;
        let of = |files: &[EpisodeFile]| -> Vec<String> {
            files.iter().map(|file| file.filename.clone()).collect()
        };
        assert_eq!(of(&read.own), [ours]);
        assert_eq!(of(&read.named_otherwise), [theirs]);
        let left = files_to_delete(&db, row, named(&[ours, theirs]), &[], &[]).await;
        assert_eq!(of(&left.files), [ours]);

        seed_series(&db, recut.0, recut.1).await;
        let left = files_to_delete(&db, row, named(&[ours, theirs]), &[], &[]).await;
        assert_eq!(of(&left.files), [ours]);
    }

    /// Fate/Zero 2nd Season's and Egypt Arc's folders with the next show's
    /// files in them. The names are the ones their releases carry.
    #[tokio::test]
    async fn another_series_of_the_franchise_is_not_the_one_whose_folder_it_is_in() {
        let db = in_memory_pool().await;
        for (id, romaji, english, episodes, next, theirs, ours) in [
            (
                20799,
                "JoJo no Kimyou na Bouken: Stardust Crusaders - Egypt-hen",
                "JoJo's Bizarre Adventure: Stardust Crusaders - Battle in Egypt",
                24,
                (
                    21450,
                    "JoJo no Kimyou na Bouken: Diamond wa Kudakenai",
                    "JoJo's Bizarre Adventure: Diamond is Unbreakable",
                    39,
                ),
                [
                    "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 05 [720p].mkv",
                    "JoJo no Kimyou na Bouken - Diamond wa Kudakenai - 05.mkv",
                ],
                [
                    "[HorribleSubs] JoJo's Bizarre Adventure - Stardust Crusaders Egypt Arc - 05 [720p].mkv",
                    "JoJo no Kimyou na Bouken - 05.mkv",
                    "Stardust Crusaders Egypt Arc - 05.mkv",
                    "05.mkv",
                ],
            ),
            (
                11741,
                "Fate/Zero 2nd Season",
                "Fate/Zero Season 2",
                12,
                (
                    19603,
                    "Fate/stay night: Unlimited Blade Works",
                    "Fate/stay night: Unlimited Blade Works",
                    13,
                ),
                [
                    "Fate Stay Night - Unlimited Blade Works - 05.mkv",
                    "[Group] Fate stay night [Unlimited Blade Works] - 05 [1080p].mkv",
                ],
                [
                    "Fate Zero - 05.mkv",
                    "[Group] Fate Zero 2nd Season - 05 [1080p].mkv",
                    "Fate Zero S2 - 05.mkv",
                    "FZ - 05.mkv",
                ],
            ),
        ] {
            let row = seed_series(&db, id, romaji).await;
            set(
                &db,
                row,
                &format!(
                    "title_english = '{}', format = 'TV', episodes = {episodes}",
                    english.replace('\'', "''")
                ),
            )
            .await;
            // Nothing cached says there is another show.
            assert!(split(&db, row, &theirs).await[2].is_empty());

            crate::test_support::cache_sequel(&db, row, next).await;
            let [own, unclear, otherwise] = split(&db, row, &theirs).await;
            assert!(own.is_empty() && unclear.is_empty(), "{own:?}");
            assert_eq!(otherwise, theirs);
            assert_eq!(split(&db, row, &ours).await[0], ours);
        }
    }

    /// Amagi Brilliant Park's row, with files of shows it has nothing to do
    /// with to put beside its own.
    async fn amagi(db: &SqlitePool, id: i64) -> i64 {
        let row = seed_counted(db, id, "Amagi Brilliant Park", 13).await;
        set(db, row, "format = 'TV'").await;
        row
    }

    const AMAGI_5: &str =
        "[BlurayDesuYo] Amagi Brilliant Park - 05 (BD 1920x1080 10bit FLAC) [9A75D129].mkv";
    const DIAMOND_5: &str =
        "[HorribleSubs] JoJo's Bizarre Adventure - Diamond is Unbreakable - 05 [720p].mkv";

    /// The files a removal takes and how many it leaves.
    async fn removal(db: &SqlitePool, id: i64, names: &[&str]) -> (Vec<String>, usize) {
        let delete = files_to_delete(db, id, named(names), &[], &[]).await;
        let go = delete.files.into_iter().map(|f| f.filename).collect();
        (go, delete.stay)
    }

    /// The name may be one nobody told Ryokan, so the page still shows the
    /// file. It is nobody's to delete or replace.
    #[tokio::test]
    async fn a_file_with_no_word_of_the_series_is_shown_and_left_alone() {
        let db = in_memory_pool().await;
        let id = amagi(&db, 7_100_376).await;
        let strangers = [
            DIAMOND_5,
            "JoJo's Bizarre Adventure - S01E05 [1080p].mkv",
            "Season 1/JoJo's Bizarre Adventure - S01E05 [1080p].mkv",
            "Bleach - 05.mkv",
            "進撃の巨人 - 05.mkv",
            // The series under a name AniList doesn't have.
            "[Group] Fairground Tales - 05 [1080p].mkv",
        ];
        for cached in [false, true] {
            if cached {
                let next = (7_100_377, "Show Entire", "Show Entire", 12);
                crate::test_support::cache_sequel(&db, id, next).await;
            }
            for stranger in strangers {
                let read = read_files(&db, id, 13, named(&[stranger])).await;
                assert!(read.own.is_empty(), "{stranger}");
                assert_eq!(read.shown_episodes(), HashSet::from([5]), "{stranger}");
                assert_eq!(read.present_episodes(), HashSet::from([5]), "{stranger}");
                assert!(read.held().all(|f| read.is_unplaced(f)), "{stranger}");
                assert_eq!(
                    removal(&db, id, &[stranger, AMAGI_5]).await,
                    (vec![AMAGI_5.to_string()], 1),
                    "{stranger}"
                );
                // The series' own file is the one held first.
                let read = read_files(&db, id, 13, named(&[stranger, AMAGI_5])).await;
                let first = read.held().next().unwrap();
                assert_eq!(first.filename, AMAGI_5);
                assert!(!read.is_unplaced(first));
            }
            // A later season's marker says no more whose it is.
            let marked = "[ASW] Yuru Camp S3 - 05 [1080p HEVC x265 10Bit][AAC].mkv";
            let read = read_files(&db, id, 13, named(&[marked])).await;
            assert!(read.own.is_empty());
            assert_eq!(removal(&db, id, &[marked]).await, (vec![], 1));
        }

        // Once the series has the name, the file is its own.
        set(&db, id, "alternate_titles = 'Fairground Tales'").await;
        let told = strangers[strangers.len() - 1];
        assert_eq!(removal(&db, id, &[told]).await, (vec![told.into()], 0));
    }

    /// A stranger whose name has a word of the series'. The series' own under
    /// a group's spelling go.
    #[tokio::test]
    async fn a_file_with_only_a_word_of_the_series_is_left_alone() {
        let db = in_memory_pool().await;
        let strangers = [
            "Season 1/Tokyo Ghoul - S01E05.mkv",
            "[BlurayDesuYo] Tokyo Ghoul - 05 (BD 1280x720 10bit AAC).mkv",
        ];
        for (id, title, count, own) in [
            (
                120_120,
                "Tokyo Revengers",
                24,
                [
                    "Season 1/Tokyo Revengers - S01E05.mkv",
                    "Tokyo Revengers (2021) - S01E06 [Bluray-1080p].mkv",
                ],
            ),
            (
                355,
                "Shakugan no Shana",
                24,
                [
                    "[Khaoklong] Shakuga no Shana S01E01 (BD 1080p AV1 Opus).mkv",
                    "Season 1/Shakugan no Shana - S01E02.mkv",
                ],
            ),
        ] {
            let id = seed_counted(&db, id, title, count).await;
            set(&db, id, "format = 'TV'").await;
            let files = [own, strangers].concat();
            assert_eq!(
                removal(&db, id, &files).await,
                (own.map(String::from).to_vec(), strangers.len()),
                "{title}"
            );
        }
    }

    /// A sequel whose names give no season: every later season's tag is
    /// unclear in its folder, and stays so. The page leaves such a file out,
    /// and it is no more the series' to delete.
    #[tokio::test]
    async fn a_stranger_under_an_unclear_season_is_left_alone() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (142_329, 348_545, 3, 1, 11),
            (101_922, 348_545, 1, 1, 26),
            (104_578, 267_440, 3, 13, 22),
            (99_147, 267_440, 3, 1, 12),
        ])
        .await;
        let db = in_memory_pool().await;
        for (id, title, count) in [
            (142_329, "Kimetsu no Yaiba: Yuukaku-hen", 11),
            (104_578, "Shingeki no Kyojin Season 3 Part 2", 10),
        ] {
            let id = seed_counted(&db, id, title, count).await;
            set(&db, id, "format = 'TV', cumulative_offset_known = 1").await;
            let own = format!("{title} - S03E02.mkv");
            for (stranger, shown) in [
                ("Laid-Back Camp - S03E02.mkv", false),
                ("Laid-Back Camp - S01E02.mkv", true),
                (
                    "[ASW] Yuru Camp S3 - 02 [1080p HEVC x265 10Bit][AAC].mkv",
                    true,
                ),
            ] {
                let read = read_files(&db, id, i64::from(count), named(&[stranger, &own])).await;
                let held: Vec<_> = read.held().map(|f| read.is_unplaced(f)).collect();
                assert_eq!(held, [false, true], "{title}: {stranger}");
                let on_page = read.shown().any(|f| f.filename == stranger);
                assert_eq!(on_page, shown, "{title}: {stranger}");
                assert_eq!(read.present_episodes(), HashSet::from([2]));
                // Nothing says how many episodes there are: all is shown.
                let read = read_files(&db, id, 0, named(&[stranger])).await;
                assert_eq!(read.shown().count(), 1);
                assert!(read.held().all(|f| read.is_unplaced(f)));
            }
        }
    }

    #[tokio::test]
    async fn a_file_that_names_no_show_or_that_ryokan_imported_is_the_series_own() {
        let db = in_memory_pool().await;
        let id = amagi(&db, 7_100_378).await;
        for own in [
            "05.mkv",
            "05 - The Day a Demon Awakens.mkv",
            "05v2.mkv",
            "05v2 - The Long Road.mkv",
            "05-06 - The Long Road.mkv",
            "05. 5 Days Left.mkv",
            "05,5 - Great Orcus Labyrinth.mkv",
            "Folge 05.mkv",
            "Capítulo 05.mkv",
            "Odcinek 05.mkv",
            "Серия 05.mkv",
            "Specials and more/05.mkv",
            "Ep-05 Secret Society of the Magic-Sealed City.mkv",
            "S01E05 - The Long Road.mkv",
            "Season 1/Episode 05 - The Long Road.mkv",
            "Disc 1 - 05.mkv",
            "Amagi - 05.mkv",
            "ABP - 05.mkv",
            "AmagiBrilliantPark - 05.mkv",
        ] {
            assert_eq!(
                removal(&db, id, &[own]).await,
                (vec![own.into()], 0),
                "{own}"
            );
        }
        // The number that opens these is the show's.
        for stranger in [
            "[Group] 5-toubun no Hanayome - 05 [1080p].mkv",
            "5-toubun no Hanayome - 05v2.mkv",
            "5-toubun no Hanayome - S01E05.mkv",
            "5-toubun no Hanayome Ep05.mkv",
        ] {
            assert_eq!(
                removal(&db, id, &[stranger]).await,
                (vec![], 1),
                "{stranger}"
            );
        }

        // Under a title the series no longer has, by Library Import's row,
        // which keeps the name the file came with, and by a grab's.
        let unknown = crate::services::source::ClassificationResult::unknown();
        for (episode, release, group) in [
            (5, "[Group] Fairground Tales - 05 [1080p].mkv", ""),
            (6, "[Group] Fairground Tales - 06 [1080p]", "Group"),
        ] {
            let imported = format!("Season 01/Fairground Tales - S01E{episode:02}.mkv");
            assert_eq!(removal(&db, id, &[&imported]).await, (vec![], 1));
            if !group.is_empty() {
                let eps = [episode];
                let grab =
                    crate::test_support::seed_grabbed_torrent(&db, id, "376", release, &eps).await;
                crate::test_support::mark_imported(&db, grab).await.unwrap();
            }
            crate::models::episode_tags::record_grab(
                &db, id, episode, &unknown, release, group, 1, false,
            )
            .await
            .unwrap();
            crate::models::episode_tags::mark_grab_history_completed(
                &db, id, episode, &imported, 1,
            )
            .await
            .unwrap();
            assert_eq!(removal(&db, id, &[&imported]).await, (vec![imported], 0));
        }
    }

    /// Tokyo Ghoul's name is like none of Tokyo Revengers', and only the
    /// library says whose it is.
    #[tokio::test]
    async fn a_file_with_another_library_series_name_is_that_series() {
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 7_100_379, "Tokyo Revengers", 24).await;
        set(&db, id, "format = 'TV'").await;
        let own = "Tokyo Revengers - 05.mkv";
        let ghoul = "[BlurayDesuYo] Tokyo Ghoul - 05 (BD 1920x1080 10bit FLAC).mkv";
        let film = [EpisodeFile {
            filename: "Tokyo Ghoul.mkv".to_string(),
            ..file(None, 0, 0)
        }];
        let whole = |others: Vec<EpisodeFile>| {
            let db = db.clone();
            async move {
                let delete = files_to_delete(&db, id, named(&[own]), &[], &others).await;
                (delete.stay, delete.foreign_others)
            }
        };
        let taken = (vec![own.to_string()], 1);
        assert_eq!(removal(&db, id, &[own, ghoul]).await, taken);
        assert_eq!(whole(film.to_vec()).await, (0, false));

        // It may be a relative as long as nothing says which those are.
        seed_series(&db, 7_100_380, "Tokyo Ghoul").await;
        assert_eq!(removal(&db, id, &[own, ghoul]).await, taken);
        let read = read_files(&db, id, 24, named(&[ghoul])).await;
        assert_eq!(read.shown_episodes(), HashSet::from([5]));

        let next = (
            7_100_381,
            "Tokyo Revengers: Seiya Kessen-hen",
            "Tokyo Revengers: Christmas Showdown",
            13,
        );
        crate::test_support::cache_sequel(&db, id, next).await;
        let read = read_files(&db, id, 24, named(&[ghoul])).await;
        assert!(read.shown_episodes().is_empty());
        assert!(read.held().next().is_none());
        assert_eq!(read.present_episodes(), HashSet::from([5]));
        assert_eq!(removal(&db, id, &[own, ghoul]).await, taken);
        assert_eq!(whole(film.to_vec()).await, (0, true));

        // By its folder's name, where its own says no show.
        let in_its_folder = [
            "Tokyo Ghoul/05.mkv",
            "[Group] Tokyo Ghoul (BD 1080p)/05 - The Long Road.mkv",
            "Tokyo Ghoul/Season 1/S01E05.mkv",
        ];
        for ghoul in in_its_folder {
            assert_eq!(removal(&db, id, &[own, ghoul]).await, taken, "{ghoul}");
            let read = read_files(&db, id, 24, named(&[ghoul])).await;
            assert!(read.held().next().is_none(), "{ghoul}");
            assert_eq!(read.present_episodes(), HashSet::from([5]), "{ghoul}");
        }
        let inside = "Tokyo Ghoul/Tokyo Revengers - 06.mkv";
        assert_eq!(removal(&db, id, &[own, inside]).await.1, 0);

        // Its specials keep the folder, and the series' own do not.
        for (special, stays) in [
            ("Tokyo Ghoul - S00E07.mkv", true),
            ("Specials/Tokyo Ghoul - S00E07.mkv", true),
            ("Tokyo Ghoul/Specials/07.mkv", true),
            ("Specials/Tokyo Revengers - S00E07.mkv", false),
            ("Specials/07.mkv", false),
            ("Specials/Chibi Theater 07.mkv", false),
        ] {
            let special = EpisodeFile {
                is_special: true,
                ..EpisodeFile::at(special).unwrap()
            };
            let specials = std::slice::from_ref(&special);
            let delete = files_to_delete(&db, id, named(&[own]), specials, &[]).await;
            assert_eq!(delete.foreign_others, stays, "{}", special.filename);
        }

        // Its own names and its relatives' are no other show's, in the
        // library or not.
        seed_series(&db, next.0, next.1).await;
        for own in [own, "Tokyo Revengers - S01E05.mkv", "TR - 05.mkv"] {
            assert_eq!(removal(&db, id, &[own]).await, (vec![own.into()], 0));
        }
    }

    /// AniList tells shows of one name apart by a bracket, and files leave it
    /// out. A name that two library shows then have is still not the series'.
    #[tokio::test]
    async fn a_library_show_is_known_without_the_bracket_its_title_has() {
        for (at, titles) in [
            &["JoJo's Bizarre Adventure (TV)"][..],
            &["Golgo 13 (TV)"],
            &["Kanon (2006)"],
            &["Fruits Basket (2019)"],
            &["Fruits Basket", "Fruits Basket (2019)"],
            &["Hunter x Hunter", "Hunter x Hunter (2011)"],
        ]
        .into_iter()
        .enumerate()
        {
            let db = in_memory_pool().await;
            let id = amagi(&db, 7_100_382).await;
            for (n, title) in titles.iter().enumerate() {
                seed_series(&db, 7_100_383 + (at * 10 + n) as i64, title).await;
            }
            let title = titles[titles.len() - 1];
            let plain = title.split(" (").next().unwrap();
            let theirs = [
                format!("{plain}/05.mkv"),
                format!("{title}/05.mkv"),
                format!("{title}/Season 1/S01E05.mkv"),
                format!("{plain} (1980)/05.mkv"),
                format!("{plain} - 05.mkv"),
                format!("[Group] {plain} - 05 [1080p].mkv"),
                format!("{plain} - S01E05.mkv"),
                format!("{title} - S01E05.mkv"),
            ];
            let next = (7_100_499, "Amagi Brilliant Park 2", "", 13);
            for cached in [false, true] {
                if cached {
                    crate::test_support::cache_sequel(&db, id, next).await;
                }
                for theirs in &theirs {
                    let says = format!("{titles:?}, franchise {cached}: {theirs}");
                    let left = removal(&db, id, &[AMAGI_5, theirs]).await;
                    assert_eq!(left, (vec![AMAGI_5.to_string()], 1), "{says}");
                    let read = read_files(&db, id, 13, named(&[theirs])).await;
                    assert!(read.held().all(|f| read.is_unplaced(f)), "{says}");
                    assert_eq!(read.held().count(), usize::from(!cached), "{says}");
                }
            }
        }
    }

    /// A second season's folder numbered by the show, where a file with no
    /// season in its name may be the first's. The person who matched it in
    /// Library Import said it is not.
    #[tokio::test]
    async fn a_file_matched_by_hand_goes_with_a_later_season() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (7_100_600, 294_002, 2, 1, 13),
            (7_100_601, 294_002, 1, 1, 13),
        ])
        .await;
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 7_100_600, "Overlord II", 13).await;
        set(&db, id, "format = 'TV'").await;
        let (tagged, plain) = ("Overlord - S02E01.mkv", "Overlord - 05.mkv");
        assert_eq!(
            removal(&db, id, &[tagged, plain]).await,
            (vec![tagged.to_string()], 1)
        );
        // The files `removal` makes up have no size.
        crate::models::episode_tags::record_picked_by_hand(&db, id, 5, "", plain, plain, 0)
            .await
            .unwrap();
        assert_eq!(removal(&db, id, &[tagged, plain]).await.1, 0);
    }

    /// The first season's file of the same name is not the one the person
    /// picked: beside it in another folder, or in its place later on.
    #[tokio::test]
    async fn a_match_picked_by_hand_is_no_word_on_another_file_of_its_name() {
        use crate::models::episode_tags::{
            file_records_for_series, mark_grab_history_removed, record_file_on_disk,
            record_picked_by_hand, record_restored_file,
        };
        const NAME: &str = "Overlord - 05.mkv";
        const PICKED: &str = "Season 01/Overlord - 05.mkv";
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (7_100_602, 294_003, 2, 1, 13),
            (7_100_603, 294_003, 1, 1, 13),
        ])
        .await;
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 7_100_602, "Overlord II", 13).await;
        set(&db, id, "format = 'TV'").await;
        record_picked_by_hand(&db, id, 5, "", NAME, NAME, 700)
            .await
            .unwrap();
        let taken = async |files: &[(&str, u64)]| -> Vec<(String, u64)> {
            let tagged = ("Overlord - S02E01.mkv", 600);
            let files = [&[tagged], files].concat().into_iter();
            let files = files.map(|(name, size_bytes)| EpisodeFile {
                size_bytes,
                ..EpisodeFile::at(name).unwrap()
            });
            let go = files_to_delete(&db, id, files.collect(), &[], &[]).await;
            let go = go.files.into_iter().skip(1);
            go.map(|f| (f.filename, f.size_bytes)).collect()
        };
        let picked = [(PICKED.to_string(), 700)];
        for theirs in [NAME, "Season 1/Overlord - 05.mkv"] {
            assert_eq!(taken(&[(PICKED, 700), (theirs, 900)]).await, picked);
            // A link whose drive is gone has no size.
            assert_eq!(taken(&[(PICKED, 700), (theirs, 0)]).await, picked);
        }
        let stub = "Season 1/Overlord - 05.strm";
        assert_eq!(taken(&[(PICKED, 700), (stub, 700)]).await, picked);
        // Another file in its place, which Reclassify then puts on record.
        assert_eq!(taken(&[(PICKED, 900)]).await, []);
        let unknown = crate::services::source::ClassificationResult::unknown();
        assert!(
            record_file_on_disk(&db, id, 5, &unknown, NAME, NAME, 900, false)
                .await
                .unwrap()
        );
        assert_eq!(taken(&[(PICKED, 900)]).await, []);
        assert_eq!(taken(&[(PICKED, 700)]).await, picked);
        let newest = async || {
            let rows = file_records_for_series(&db, id).await.unwrap();
            let row = &rows[&5][0];
            (row.size_bytes, row.picked_by_hand, row.state.clone())
        };
        assert_eq!(newest().await, (900, false, "completed".to_string()));
        // Deleted, and given back by Undo, which writes the row again.
        for _ in 0..2 {
            mark_grab_history_removed(&db, id, 5).await.unwrap();
        }
        assert_eq!(taken(&[(PICKED, 900)]).await, []);
        assert_eq!(taken(&[(PICKED, 700)]).await, picked);
        for (size, is_picked) in [(900, false), (700, true), (900, false)] {
            record_restored_file(&db, id, 5, NAME, NAME, size)
                .await
                .unwrap();
            assert_eq!(
                newest().await,
                (size, is_picked, "completed".to_string()),
                "{size}"
            );
            assert_eq!(taken(&[(PICKED, 900)]).await, []);
            assert_eq!(taken(&[(PICKED, 700)]).await, picked);
            mark_grab_history_removed(&db, id, 5).await.unwrap();
        }
    }

    /// No file in the folder says a season. One that goes by the show's name
    /// alone is the sequel's own in the sequel's folder, until a file beside
    /// it has the same episode.
    #[tokio::test]
    async fn a_first_season_s_files_stay_when_a_sequel_s_folder_holds_both() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (7_100_604, 294_004, 2, 1, 13),
            (7_100_605, 294_004, 1, 1, 13),
        ])
        .await;
        let db = in_memory_pool().await;
        let id = seed_counted(&db, 7_100_604, "Overlord II", 13).await;
        set(&db, id, "format = 'TV'").await;
        let goes = async |files: &[(&str, u64)]| -> Vec<String> {
            let files = files.iter().map(|(name, size_bytes)| EpisodeFile {
                size_bytes: *size_bytes,
                ..EpisodeFile::at(name).unwrap()
            });
            let go = files_to_delete(&db, id, files.collect(), &[], &[]).await;
            go.files.into_iter().map(|f| f.filename).collect()
        };
        let (five, six) = (("Overlord - 05.mkv", 900), ("Overlord - 06.mkv", 900));
        let imported = ("Season 01/Overlord II - S01E05.mkv", 700);
        let short = ("Season 01/S01E05.mkv", 700);
        let copy = ("Season 01/Overlord - 05.mkv", 700);
        for cached in [false, true] {
            if cached {
                let sequel = crate::test_support::Sequel {
                    anilist_id: 7_100_604,
                    romaji: "Overlord II",
                    english: "Overlord II",
                    episodes: 13,
                    prequel_id: 7_100_605,
                    prequel_romaji: "Overlord",
                    prequel_english: "Overlord",
                    prequel_episodes: 13,
                };
                crate::test_support::make_sequel(&db, id, &sequel).await;
            }
            assert_eq!(goes(&[five, six]).await, [five.0, six.0]);
            assert_eq!(goes(&[imported, six]).await, [imported.0, six.0]);
            for own in [imported, short] {
                assert_eq!(goes(&[own, five, six]).await, [own.0], "{cached}");
            }
            assert!(goes(&[copy, five, six]).await.is_empty(), "{cached}");
        }
        // A folder that has only the show's name says nothing either.
        set(&db, id, "folder_name = 'Overlord'").await;
        assert_eq!(goes(&[imported, six, short]).await, [imported.0]);
        crate::models::episode_tags::record_picked_by_hand(&db, id, 5, "", five.0, five.0, 700)
            .await
            .unwrap();
        for folder in ["Overlord", "Overlord II"] {
            set(&db, id, &format!("folder_name = '{folder}'")).await;
            assert_eq!(goes(&[copy, five]).await, [copy.0], "{folder}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// An older version's import of a pack left no word on who wrote its
    /// rows. Its files have the series' whole name, which no other season's
    /// have.
    #[tokio::test]
    async fn files_under_the_series_whole_name_go_from_a_folder_of_several_seasons() {
        let _guard = anibridge::TEST_CACHE_LOCK.lock().await;
        anibridge::seed_tvdb_ranges_for_tests(&[
            (7_100_610, 294_005, 1, 1, 13),
            (7_100_611, 294_005, 2, 1, 22),
        ])
        .await;
        let db = in_memory_pool().await;
        let sequel = crate::test_support::Sequel {
            anilist_id: 7_100_611,
            romaji: "Sengoku Youko: Senma Konton-hen",
            english: "Sengoku Youko: The Thousandfold Chaos Arc",
            episodes: 22,
            prequel_id: 7_100_610,
            prequel_romaji: "Sengoku Youko: Yonaoshi Kyoudai-hen",
            prequel_english: "Sengoku Youko",
            prequel_episodes: 13,
        };
        let id = crate::test_support::seed_sequel(&db, &sequel).await;
        set(&db, id, "alternate_titles = 'Thousandfold'").await;
        let own = "Season 01/Sengoku Youko The Thousandfold Chaos Arc - S01E05.mkv";
        for stays in [
            "Sengoku Youko - S03E05.mkv",
            "Season 01/Sengoku Youko - S01E05.mkv",
            "Season 01/S01E06.mkv",
            // A name a person typed in, which can be the whole show's.
            "Season 01/Thousandfold - S01E05.mkv",
            // Past the last episode, and an entry of its own.
            "Season 01/Sengoku Youko The Thousandfold Chaos Arc - S01E23.mkv",
            "Season 01/Sengoku Youko The Thousandfold Chaos Arc OVA - S01E01.mkv",
        ] {
            let another_season = "Sengoku Youko - S03E05.mkv";
            let mut files = vec![own, another_season];
            files.extend((stays != another_season).then_some(stays));
            let left = files.len() - 1;
            let expected = (vec![own.to_string()], left);
            assert_eq!(removal(&db, id, &files).await, expected, "{stays}");
        }
        anibridge::clear_cache_for_tests().await;
    }

    /// Two library shows a bracket apart: files hardly ever carry it, so in
    /// the folder of either the plain name is that show's.
    #[tokio::test]
    async fn a_plain_name_is_the_series_own_in_the_folder_of_either_of_a_pair() {
        for (one, other) in [
            ("Hunter x Hunter", "Hunter x Hunter (2011)"),
            ("Fruits Basket", "Fruits Basket (2019)"),
            ("JoJo's Bizarre Adventure", "JoJo's Bizarre Adventure (TV)"),
        ] {
            let db = in_memory_pool().await;
            for (anilist_id, title) in [(7_100_500, one), (7_100_501, other)] {
                let id = seed_counted(&db, anilist_id, title, 26).await;
                set(&db, id, "format = 'TV'").await;
            }
            let own = format!("[Group] {one} - 05 [1080p].mkv");
            for anilist_id in [7_100_500, 7_100_501] {
                let row = series::get_by_anilist_id(&db, anilist_id).await.unwrap();
                let id = row.unwrap().id;
                assert_eq!(removal(&db, id, &[&own]).await, (vec![own.clone()], 0));
            }
        }
    }
}
