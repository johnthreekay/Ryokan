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
//! - **Own**: no season in its name, season 1 (Ryokan's own naming), or a
//!   season known to be the series'.
//! - **Another season's**: any other tag, once the series' season is
//!   known. A series is known to be a first season when nothing comes
//!   before it ([`is_first_season`]).
//! - **Unclear**: a later season's tag where that is not known, or where
//!   the season is shared with an earlier part, whose episodes it may
//!   number (`S03E05` beside "Season 3 Part 2").
//!
//! The pages show the own files ([`SeriesFiles::shown_episodes`]). What
//! Ryokan does by itself counts an unclear file as on disk
//! ([`SeriesFiles::present_episodes`]): not knowing whose it is must not
//! download the episode again. And it is never replaced: an import only
//! takes the place of an own file.
//!
//! **While the mappings are not loaded** (the first seconds after a
//! start, and for as long as their download fails with no copy on disk)
//! what they would say is not known, and they can take any season away.
//! Every later season's tag is then unclear: neither replaced as the
//! series' own nor dropped as another's, which downloaded its episode
//! again. A season the series' names or stored ids give it is still on
//! the pages for that time ([`OwnSeason::unconfirmed`]), so a library
//! kept under season folders does not lose its files there at every
//! start.

use std::collections::{BTreeSet, HashMap, HashSet};

use sqlx::SqlitePool;

use crate::models::{local_metadata, series};
use crate::services::media::{EpisodeFile, EpisodeSpan};
use crate::services::numbering::Reading;
use crate::services::{anibridge, release_title};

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
        let later_part = names.iter().any(|name| {
            release_title::parse(name)
                .seasons
                .part
                .is_some_and(|part| part > 1)
        });
        let tvdb = series::tvdb_ids(db, row.id).await.ok().flatten();
        let tvdb_season = tvdb.map(|(_, season)| season).filter(|s| *s > 0);

        let mut own: BTreeSet<i32> = named
            .iter()
            .copied()
            .chain(tvdb_season)
            .filter(|s| *s > 1)
            .collect();
        let mut unclear = BTreeSet::new();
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
        }
        let numbering = row.numbering();
        let split = numbering
            .tag_season
            .filter(|season| *season > 1 && numbering.reading == Reading::Absolute)
            .map(|season| (season, numbering.offset));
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
            };
        };
        let placements: Vec<_> = placements.into_iter().filter(|p| p.season > 0).collect();
        for placed in placements.iter().filter(|p| p.season > 1) {
            let from_its_start = placed.episode_offset.unwrap_or(0) == 0
                && placements
                    .iter()
                    .filter(|p| p.season == placed.season)
                    .count()
                    == 1;
            if !(from_its_start && own.contains(&placed.season)) {
                own.remove(&placed.season);
                unclear.insert(placed.season);
            }
        }
        let known = split.is_some()
            || tvdb_season.is_some()
            || !named.is_empty()
            || (!later_part && is_first_season(db, row, &placements).await);
        Self {
            own,
            unclear,
            unconfirmed: BTreeSet::new(),
            split,
            known,
        }
    }

    /// Whose the file is that holds `first` to `last` of `season`.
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

    pub fn owner_of(&self, span: &EpisodeSpan) -> Owner {
        self.owner(span.season, span.first, span.last)
    }

    /// A folder scan read by the series' season. With no episode count
    /// (`known_total` 0) there is no list to hold a file against: every
    /// file is shown and counts, as before there was any rule, but only
    /// an own file is ever replaced.
    pub fn read(&self, files: Vec<EpisodeFile>, known_total: i64) -> SeriesFiles {
        let mut read = SeriesFiles {
            shows_all: known_total <= 0,
            ..Default::default()
        };
        for mut file in files {
            match self.owner(file.season_number, file.episode_number, file.episode_last) {
                Owner::Series { first, last } => {
                    file.episode_number = first;
                    file.episode_last = last;
                    read.own.push(file);
                }
                Owner::Unclear => {
                    if file
                        .season_number
                        .is_some_and(|season| self.unconfirmed.contains(&season))
                    {
                        read.unconfirmed.push(file.clone());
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

/// Whether a series whose names and stored ids say nothing can only be a
/// first season: its offset was worked out and is 0, and the mappings
/// have it in TVDB's season 1 or, where they do not place it, it has no
/// prequel of any kind. The offset alone is not enough: it counts TV
/// seasons, and a season can follow a film.
async fn is_first_season(
    db: &SqlitePool,
    row: &series::Series,
    placements: &[anibridge::TvdbPlacement],
) -> bool {
    if !matches!(
        series::absolute_offset_if_known(db, row.id).await,
        Ok(Some(0))
    ) {
        return false;
    }
    if placements.is_empty() {
        !local_metadata::has_earlier_entry(db, row.anilist_id).await
    } else {
        placements.iter().any(|p| p.season == 1)
    }
}

/// A series' folder scan, read by [`OwnSeason::read`].
#[derive(Debug, Clone, Default)]
pub struct SeriesFiles {
    /// The series' own files, numbered as its episodes are.
    pub own: Vec<EpisodeFile>,
    /// Files whose season may be the series' or another's.
    pub unclear: Vec<EpisodeFile>,
    /// The unclear files that are the series' own by its names or stored
    /// ids, read while the mappings were not loaded: shown as before.
    unconfirmed: Vec<EpisodeFile>,
    shows_all: bool,
}

impl SeriesFiles {
    /// The files the pages show.
    pub fn shown(&self) -> impl Iterator<Item = &EpisodeFile> {
        self.own
            .iter()
            .chain(self.unclear.iter().filter(|_| self.shows_all))
            .chain(self.unconfirmed.iter().filter(|_| !self.shows_all))
    }

    /// The episodes the pages call on disk: the series page, the library
    /// card, the calendar, the Sonarr shim's counts.
    pub fn shown_episodes(&self) -> HashSet<i32> {
        episodes(self.shown())
    }

    /// Every file that keeps an episode from being downloaded by itself,
    /// the own ones first.
    pub fn present(&self) -> Vec<EpisodeFile> {
        self.own.iter().chain(&self.unclear).cloned().collect()
    }

    /// The episodes nothing automatic takes for missing: monitoring,
    /// Wanted, the searches, RSS.
    pub fn present_episodes(&self) -> HashSet<i32> {
        episodes(self.own.iter().chain(&self.unclear))
    }

    /// The episodes only an unclear file holds. Nothing automatic takes a
    /// release for one: the import would leave the file where it is, and
    /// the release would be an extra copy of it, again for each better
    /// one.
    pub fn unclear_episodes(&self) -> HashSet<i32> {
        let own = episodes(self.own.iter());
        episodes(self.unclear.iter())
            .difference(&own)
            .copied()
            .collect()
    }
}

/// The episodes of `files`, every one of a multi-episode file's (#246). A
/// file numbered 0 or below holds none.
fn episodes<'a>(files: impl Iterator<Item = &'a EpisodeFile>) -> HashSet<i32> {
    files
        .filter(|f| f.episode_number > 0)
        .flat_map(|f| f.episodes())
        .collect()
}

/// A series' folder scan, read by its season. What the season is only
/// matters, and is only looked up, when a file is tagged with a later one.
pub async fn read_files(
    db: &SqlitePool,
    series_id: i64,
    known_total: i64,
    files: Vec<EpisodeFile>,
) -> SeriesFiles {
    let tagged_later = files.iter().any(|f| f.season_number.is_some_and(|s| s > 1));
    let season = if tagged_later {
        OwnSeason::load(db, series_id).await
    } else {
        OwnSeason::default()
    };
    season.read(files, known_total)
}

/// [`read_files`] for a batch scan (`media::scan_series_folders_batch`),
/// with each series' episode count from `known_total`.
pub async fn read_batch(
    db: &SqlitePool,
    scans: HashMap<i64, Vec<EpisodeFile>>,
    known_total: impl Fn(i64) -> i64,
) -> HashMap<i64, SeriesFiles> {
    let mut read = HashMap::with_capacity(scans.len());
    for (id, files) in scans {
        read.insert(id, read_files(db, id, known_total(id), files).await);
    }
    read
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};

    fn file(season: Option<i32>, first: i32, last: i32) -> EpisodeFile {
        EpisodeFile {
            filename: format!("Show - {season:?} {first}-{last}.mkv"),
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

    /// The mappings are not in for the first seconds after a start, and
    /// for as long as their download fails with no copy on disk. What
    /// they would say was read as "the entry is not in them": a sequel
    /// TVDB has seven episodes into its season 2 had `S02E05` as its own
    /// episode 5 (an upgrade target, replaced by an import), and one TVDB
    /// files as season 4 had `S04E05` as another season's, so its
    /// episode 5 was missing and downloaded again.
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
}
