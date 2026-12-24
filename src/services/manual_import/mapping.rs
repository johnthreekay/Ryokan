//! Which entry of a franchise a season's files belong to, and their
//! numbers in that entry's numbering, for the manual-import matcher.
//!
//! The anibridge mappings tie every AniList entry to a season and episode
//! range on TMDB, which is how a `Season 3` folder in a Jellyfin or Plex
//! library numbers it, and on TVDB, which is how Sonarr does. So
//! `Show/Season 3/Show - 18.mkv` resolves by id, whatever AniList calls the
//! sequel. The ranges also handle a season AniList splits in two (episodes
//! 13 to 24 go to the second entry as 1 to 12) and an AniList entry split
//! across seasons (`S02E05` as its E17). Files no span covers keep their
//! numbers and the search's pick.
//!
//! The two sites often cut a show differently ([`read_season`] tells which
//! one a library follows): Bleach's `S02E01` is Thousand-Year Blood War's
//! first episode on TMDB and the 2004 show's 21st on TVDB. A later season
//! that neither explains is not guessed at: the search's pick is mostly the
//! show's first season, whose episodes the files would replace.
//!
//! Season 1 is the exception. A library with one series per AniList entry,
//! Ryokan's own included, writes `S01` for every one of them
//! (`Cyberpunk Edgerunners 2 - S01E05`), and season 1 on either site is the
//! franchise's first entry. A title that names a later entry keeps it.
//!
//! [`apply_absolute_numbering`] handles a folder with no season and
//! absolute numbers (`Jujutsu Kaisen - 55.mkv`): when the numbers run past
//! the matched entry's count, it follows the TV `SEQUEL` chain and routes
//! each file to the entry whose cumulative range holds it, renumbered. A
//! number or two past a season's end is no such run: disc releases number
//! their extra episode on (`Durarara!! - 25` after 24), and that is not
//! the sequel's episode 1.
//!
//! [`apply_season_offset`] handles the same numbers under a folder or a
//! title that does name the season (`Season 03/Kusuriya no Hitorigoto -
//! 55.mkv`), which the mapping has no place for: they count on from the
//! seasons before the matched entry.
//!
//! All run on the automatic pass only. An entry the user picked, or found by
//! the title they typed, is taken as given, and [`number_for_pick`] reads a
//! later season's numbers as that entry's.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::{CandidateFile, Doubt, SeriesGroup, entry_anchors, matching, parse};
use crate::models::{local_metadata, series};
use crate::services::anibridge::{self, EpisodeSpan, map_tmdb_episode};
use crate::services::anilist::{self, AnimeDetail, AnimeEntry};
use crate::services::anime_relations;
use crate::services::media::{self, EpisodeFile};
use crate::services::own_season::{OwnSeason, Owner};
use crate::services::post_processing::OVERFLOW_ALLOWANCE;
use crate::services::release_title;
use crate::services::source::{self, Source};

/// A search-style entry from a by-id detail fetch, for a mapped
/// AniList id the title search didn't return.
pub fn entry_from_detail(d: &AnimeDetail) -> AnimeEntry {
    AnimeEntry {
        id: d.id,
        id_mal: d.id_mal,
        title_romaji: d.title_romaji.clone(),
        title_english: d.title_english.clone(),
        title_native: d.title_native.clone(),
        cover_url: d.cover_url.clone(),
        format: d.format.clone(),
        status: d.status.clone(),
        status_display: d.status_display.clone(),
        episodes: d.episodes,
        season_year: d.season_year,
        source: "anilist".to_string(),
        average_score: d.average_score,
    }
}

/// Whose season numbers a library follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Site {
    Tmdb,
    Tvdb,
}

impl Site {
    fn name(self) -> &'static str {
        match self {
            Self::Tmdb => "TMDB",
            Self::Tvdb => "TVDB",
        }
    }
}

/// A show's id on each site, where the mappings know it.
#[derive(Clone, Copy, Debug)]
struct Show {
    tmdb: Option<i64>,
    tvdb: Option<i64>,
}

impl Show {
    async fn of(entry: &AnimeEntry) -> Option<Self> {
        if entry.id <= 0 {
            return None;
        }
        let tmdb = anibridge::lookup_tmdb_by_anilist(entry.id).await;
        let tvdb = anibridge::resolve_tvdb(entry.id, entry.id_mal)
            .await
            .map(|(show, _)| show);
        (tmdb.is_some() || tvdb.is_some()).then_some(Self { tmdb, tvdb })
    }

    /// The show the mappings place the entry's episodes in. [`Show::of`]
    /// also names one that holds none of them.
    async fn holding(entry: &AnimeEntry) -> Option<Self> {
        if entry.id <= 0 {
            return None;
        }
        let place = anibridge::tmdb_place(entry.id, entry.id_mal).await;
        let tmdb = place.flatten().map(|place| place.show);
        let tvdb = anibridge::tvdb_placements(entry.id).await;
        let tvdb = tvdb.iter().find(|p| p.season > 0).map(|p| p.tvdb_id);
        (tmdb.is_some() || tvdb.is_some()).then_some(Self { tmdb, tvdb })
    }

    fn is(&self, other: &Self) -> bool {
        self.tmdb.is_some() && self.tmdb == other.tmdb
            || self.tvdb.is_some() && self.tvdb == other.tvdb
    }
}

/// The different shows the entries are of, in their order. An entry known to
/// one site only gets the other's id from another entry of its show.
async fn shows_of(entries: Vec<&AnimeEntry>) -> Vec<Show> {
    let mut shows: Vec<Show> = Vec::new();
    for e in entries {
        let Some(show) = Show::of(e).await else {
            continue;
        };
        match shows.iter_mut().find(|s| s.is(&show)) {
            Some(known) => {
                known.tmdb = known.tmdb.or(show.tmdb);
                known.tvdb = known.tvdb.or(show.tvdb);
            }
            None => shows.push(show),
        }
    }
    shows
}

/// What each site has for one season of a show.
#[derive(Default)]
struct SeasonSpans {
    tmdb: Vec<EpisodeSpan>,
    tvdb: Vec<EpisodeSpan>,
    /// The mappings know the show on one site only, so what the other has
    /// for the season is unknown, not nothing.
    one_site: bool,
}

impl SeasonSpans {
    async fn load(mut show: Show, season: i32) -> Self {
        let mut spans = Self::default();
        if let Some(id) = show.tmdb {
            spans.tmdb = anibridge::tmdb_episode_spans(id, season).await;
        }
        if show.tvdb.is_none() {
            for s in &spans.tmdb {
                let found = anibridge::resolve_tvdb(s.anilist_id, None).await;
                show.tvdb = show.tvdb.or(found.map(|(id, _)| id));
            }
        }
        if let Some(id) = show.tvdb {
            spans.tvdb = anibridge::tvdb_episode_spans(id, season).await;
        }
        if show.tmdb.is_none() {
            for s in &spans.tvdb {
                let found = anibridge::lookup_tmdb_by_anilist(s.anilist_id).await;
                show.tmdb = show.tmdb.or(found);
            }
            if let Some(id) = show.tmdb {
                spans.tmdb = anibridge::tmdb_episode_spans(id, season).await;
            }
        }
        spans.one_site = show.tmdb.is_none() || show.tvdb.is_none();
        spans
    }

    fn of(&self, site: Site) -> &[EpisodeSpan] {
        match site {
            Site::Tmdb => &self.tmdb,
            Site::Tvdb => &self.tvdb,
        }
    }

    /// How many of the group's numbers the season has, on the site that has
    /// more of them.
    fn listed(&self, group: &SeriesGroup, season: i32) -> usize {
        let on = |spans: &[EpisodeSpan]| {
            group
                .files
                .iter()
                .filter_map(|f| season_episode(f, season))
                .filter(|ep| map_tmdb_episode(spans, *ep).is_some())
                .count()
        };
        on(&self.tmdb).max(on(&self.tvdb))
    }
}

/// How a group's season numbers read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reading {
    /// Neither site has an episode of it.
    Unknown,
    /// Both put every file at the same episode.
    Same,
    /// The files fit this site's season and not the other's.
    Only(Site),
    /// Both have it, as different episodes.
    Unclear,
}

/// Only a file of the group's own season takes its numbering. A special or
/// another season's file shares the group key (season 0, 1 and none are one
/// key), but a special's `13` is no episode 13.
fn season_episode(f: &CandidateFile, season: i32) -> Option<i32> {
    f.episode
        .filter(|_| !f.special && !f.special_by_place && f.season.is_none_or(|s| s == season))
}

/// Which site's season the files are numbered in. The one that has more of
/// their episodes, since a library never holds an episode its own site does
/// not list. Else the one whose reading equals the absolute numbers in the
/// names, and TVDB for names that Sonarr gave.
async fn read_season(group: &SeriesGroup, spans: &SeasonSpans) -> Reading {
    let Some(season) = group.tmdb_season else {
        return Reading::Unknown;
    };
    let (mut on_tmdb, mut on_tvdb) = (0, 0);
    let (mut absolute_tmdb, mut absolute_tvdb) = (0, 0);
    let mut same = true;
    let mut by_sonarr = true;
    for f in &group.files {
        let Some(ep) = season_episode(f, season) else {
            continue;
        };
        by_sonarr &= parse::is_named_by_sonarr(&f.file_name);
        let tmdb = map_tmdb_episode(&spans.tmdb, ep);
        let tvdb = map_tmdb_episode(&spans.tvdb, ep);
        on_tmdb += usize::from(tmdb.is_some());
        on_tvdb += usize::from(tvdb.is_some());
        same &= tmdb == tvdb;
        if let Some(absolute) = parse::absolute_after_tag(&f.file_name) {
            absolute_tmdb += usize::from(tmdb.is_some_and(|(_, e)| e == absolute));
            absolute_tvdb += usize::from(tvdb.is_some_and(|(_, e)| e == absolute));
        }
    }
    match on_tmdb.cmp(&on_tvdb) {
        std::cmp::Ordering::Greater => Reading::Only(Site::Tmdb),
        std::cmp::Ordering::Less => Reading::Only(Site::Tvdb),
        _ if on_tmdb == 0 => Reading::Unknown,
        _ if same => Reading::Same,
        _ if absolute_tmdb > 0 && absolute_tvdb == 0 => Reading::Only(Site::Tmdb),
        _ if absolute_tvdb > 0 && absolute_tmdb == 0 => Reading::Only(Site::Tvdb),
        _ if by_sonarr => Reading::Only(Site::Tvdb),
        _ => {
            let site = match site_of_pick(group, season, spans) {
                Some(site) => Some(site),
                None => site_of_what_aired(group, season, spans).await,
            };
            site.map_or(Reading::Unclear, Reading::Only)
        }
    }
}

/// The one site that reads the numbers as episodes that have aired. A season
/// the mappings leave open takes any number: One Piece's `S23E1181` is
/// TMDB's, and TVDB's would be episode 2336.
async fn site_of_what_aired(group: &SeriesGroup, season: i32, spans: &SeasonSpans) -> Option<Site> {
    let tmdb = is_past_what_aired(group, season, &spans.tmdb).await;
    let tvdb = is_past_what_aired(group, season, &spans.tvdb).await;
    match (tmdb, tvdb) {
        (false, true) => Some(Site::Tmdb),
        (true, false) => Some(Site::Tvdb),
        _ => None,
    }
}

/// Whether a number in an open run is far past its entry's last episode.
/// `false` when AniList gives no count.
async fn is_past_what_aired(group: &SeriesGroup, season: i32, spans: &[EpisodeSpan]) -> bool {
    let in_an_open_run = |ep: i32| {
        let run = spans.iter().find(|s| s.anilist_episode(ep).is_some())?;
        let its = run.anilist_episode(ep)?;
        run.is_open().then_some((run.anilist_id, its))
    };
    let highest = group
        .files
        .iter()
        .filter_map(|f| in_an_open_run(season_episode(f, season)?))
        .max_by_key(|(_, its)| *its);
    let Some((entry, its)) = highest else {
        return false;
    };
    let aired = anilist::get_anime_detail(entry)
        .await
        .map_or(0, |d| d.effective_episode_count());
    aired > 0 && its > aired + OVERFLOW_ALLOWANCE as i32
}

/// Whether the season is one the names only mark (`Show S2 - 05`) and the
/// pick is called. It counts as its release group does, mostly AniList's
/// way, where `S02E05` is a site's.
fn pick_is_marked_season(group: &SeriesGroup, season: i32) -> bool {
    group
        .picked()
        .is_some_and(|pick| matching::states_season(pick, season))
        && !group
            .files
            .iter()
            .any(|f| parse::has_episode_tag(&f.file_name))
}

/// The one site whose season has the pick, for a season the names only mark.
fn site_of_pick(group: &SeriesGroup, season: i32, spans: &SeasonSpans) -> Option<Site> {
    let pick = group.picked()?.id;
    if !pick_is_marked_season(group, season) {
        return None;
    }
    let has_pick = |site| spans.of(site).iter().any(|s| s.anilist_id == pick);
    match (has_pick(Site::Tmdb), has_pick(Site::Tvdb)) {
        (true, false) => Some(Site::Tmdb),
        (false, true) => Some(Site::Tvdb),
        _ => None,
    }
}

/// A group with its season as the sites have it.
struct Read {
    /// Under the candidates of the show the season is read from.
    group: SeriesGroup,
    spans: SeasonSpans,
    reading: Reading,
    /// Nothing confirms that the season is that show's.
    guessed: bool,
}

/// The group with the show's bare title searched instead of `Show season 2`,
/// which finds entries AniList calls that and not always the show.
async fn under_bare_title(group: &SeriesGroup) -> Option<SeriesGroup> {
    let hits = anilist::search_anime(&group.parsed_title).await.ok()?;
    let mut found = group.clone();
    found.candidates = super::ranked(group, None, hits);
    found.pick = (!found.candidates.is_empty()).then_some(0);
    found.pick.is_some().then_some(found)
}

/// Whether an entry came out in the year files give a show.
fn is_of(entry: &AnimeEntry, year: i32) -> bool {
    entry
        .season_year
        .is_some_and(|y| matching::same_year(y, year))
}

/// The shows a group's bare title may mean, and whether that is known.
///
/// Every entry called by the title counts, since a remake has seasons too.
/// An OVA or a film gives way to a series of the same name (`JoJo's Bizarre
/// Adventure`, 1993 and 2012). The year in the files tells them apart, and
/// so does one beside them, which leaves the other show: Sonarr puts it on
/// the newer one alone. A title AniList has only as a synonym, or in part, is
/// known when the season's search and the bare title's find one show.
async fn shows_named(
    group: &SeriesGroup,
    found: &SeriesGroup,
    others_years: &[i32],
) -> (Vec<Show>, bool) {
    let mut named: Vec<&AnimeEntry> = found
        .candidates
        .iter()
        .filter(|e| matching::goes_by(&group.parsed_title, e))
        .collect();
    if named.iter().any(|e| matching::is_series(e)) {
        named.retain(|e| matching::is_series(e));
    }
    let year = super::show_year(group);
    match year {
        Some(year) => named.retain(|e| is_of(e, year)),
        None => {
            let is_others = |e: &AnimeEntry| others_years.iter().any(|y| is_of(e, *y));
            if named.iter().any(|e| !is_others(e)) {
                named.retain(|e| !is_others(e));
            }
        }
    }
    let known = shows_of(found.candidates.iter().chain(&group.candidates).collect()).await;
    let complete = |show: Show| known.iter().find(|k| k.is(&show)).copied().unwrap_or(show);
    if !named.is_empty() {
        let shows = shows_of(named).await;
        return (shows.into_iter().map(complete).collect(), true);
    }

    let by_season = shows_of(group.candidates.iter().collect())
        .await
        .into_iter()
        .next();
    let by_title = match found.picked() {
        Some(pick)
            if !matching::is_low_confidence(&group.parsed_title, pick)
                && year.is_none_or(|y| is_of(pick, y)) =>
        {
            shows_of(found.candidates.iter().collect())
                .await
                .into_iter()
                .next()
        }
        _ => None,
    };
    let agree = by_season
        .zip(by_title)
        .is_some_and(|(season, title)| season.is(&title));
    let shows = by_season
        .into_iter()
        .chain(by_title.filter(|_| !agree))
        .map(complete)
        .collect();
    (shows, agree)
}

/// Read a later season's numbers as those of the show the title names.
///
/// The season's own search is no proof of it: AniList answers `Naruto season
/// 5` with a film of Naruto: Shippuuden, whose season 5 is another one. Only
/// an answer named by the title and the season is.
///
/// `others_years` are the years other groups of the title give.
///
/// A match from the MAL fallback has no season. Its id is no AniList
/// entry's, so an entry over the same episodes would take its files.
async fn read_group(mut group: SeriesGroup, others_years: &[i32]) -> Read {
    if group.picked().is_some_and(|pick| pick.id <= 0) {
        return Read {
            group,
            spans: SeasonSpans::default(),
            reading: Reading::Unknown,
            guessed: false,
        };
    }
    let Some(season) = group.tmdb_season.filter(|s| *s > 1) else {
        let show = match group.tmdb_season {
            Some(_) => first_season_show(&group).await,
            None => Ok(None),
        };
        let show = show.unwrap_or_else(|(al, error)| {
            group = left_as_parsed(group.clone(), al, 1, &error);
            None
        });
        let spans = match show.zip(group.tmdb_season) {
            Some((show, season)) => SeasonSpans::load(show, season).await,
            None => SeasonSpans::default(),
        };
        let reading = read_season(&group, &spans).await;
        return Read {
            group,
            spans,
            reading,
            guessed: false,
        };
    };

    let year = super::show_year(&group);
    let named_pick = group.picked().filter(|e| {
        matching::goes_by_season(&group.parsed_title, season, e) && year.is_none_or(|y| is_of(e, y))
    });
    let picks_show = match group.picked() {
        Some(e) => Show::of(e).await,
        None => None,
    };
    let named_show = match named_pick {
        Some(e) => Show::holding(e).await,
        None => None,
    };
    let (shows, known, found) = match (named_pick, named_show) {
        (Some(_), Some(show)) => (vec![show], true, None),
        _ => match under_bare_title(&group).await {
            Some(found) => {
                let (shows, known) = shows_named(&group, &found, others_years).await;
                // An entry the mappings do not know yet has the season's name,
                // so a season they do have is an earlier entry's.
                (shows, known && named_pick.is_none(), Some(found))
            }
            None => (
                shows_of(group.candidates.iter().collect()).await,
                false,
                None,
            ),
        },
    };
    let stranger = found.is_some()
        && known
        && picks_show.is_some_and(|show| !shows.iter().any(|s| s.is(&show)));

    // As between the sites, the show that has more of the numbers.
    let mut best: Option<(usize, Show, SeasonSpans)> = None;
    let mut tied = false;
    for show in shows {
        let spans = SeasonSpans::load(show, season).await;
        let listed = spans.listed(&group, season);
        let most = best.as_ref().map_or(0, |(n, ..)| *n);
        tied = listed == most && listed > 0 || tied && listed <= most;
        if listed > most {
            best = Some((listed, show, spans));
        }
    }
    let Some((_, show, spans)) = best else {
        // Neither site has the season. The pick may still be it.
        let is_it = !stranger
            && match group.picked() {
                Some(pick) => is_that_season(pick, season, last_episode(&group, season)).await,
                None => false,
            };
        let group = match found {
            Some(found) if !is_it && year.is_some() => found,
            _ => group,
        };
        return Read {
            group,
            spans: SeasonSpans::default(),
            reading: Reading::Unknown,
            guessed: stranger,
        };
    };
    let group = match found {
        Some(found) if !picks_show.is_some_and(|s| s.is(&show)) => found,
        _ => group,
    };
    let reading = read_season(&group, &spans).await;
    let guessed = !known || tied || spans.one_site && !leaves_pick_alone(&group, season, &spans);
    Read {
        group,
        spans,
        reading,
        guessed,
    }
}

/// The highest number the group has in its season.
fn last_episode(group: &SeriesGroup, season: i32) -> Option<i32> {
    group
        .files
        .iter()
        .filter_map(|f| season_episode(f, season))
        .max()
}

/// Whether the one site that has the season gives every file to the pick
/// under the number it has.
fn leaves_pick_alone(group: &SeriesGroup, season: i32, spans: &SeasonSpans) -> bool {
    let Some(pick) = group.picked() else {
        return false;
    };
    group
        .files
        .iter()
        .filter_map(|f| season_episode(f, season))
        .all(|ep| {
            [&spans.tmdb, &spans.tvdb]
                .into_iter()
                .filter_map(|s| map_tmdb_episode(s, ep))
                .all(|to| to == (pick.id, ep))
        })
}

/// The folders a group's files are kept in, `None` when one is loose.
fn library_folders(group: &SeriesGroup) -> Option<Vec<PathBuf>> {
    group
        .files
        .iter()
        .map(|f| {
            parse::library_folder(Path::new(&f.rel_path), &group.parsed_title)
                .map(Path::to_path_buf)
        })
        .collect()
}

/// The site each library folder is numbered by, from the seasons that fit
/// one site only. `None` for a folder that has both.
fn sites_by_folder(read: &[Read]) -> HashMap<PathBuf, Option<Site>> {
    let mut sites: HashMap<PathBuf, Option<Site>> = HashMap::new();
    for r in read.iter().filter(|r| !r.guessed) {
        let Reading::Only(site) = r.reading else {
            continue;
        };
        for folder in library_folders(&r.group).into_iter().flatten() {
            sites
                .entry(folder)
                .and_modify(|known| *known = known.filter(|k| *k == site))
                .or_insert(Some(site));
        }
    }
    sites
}

/// Whether the pick can keep a later season's numbers as they are: it is
/// that season by its name or by TVDB's list, and has that many episodes.
async fn is_that_season(pick: &AnimeEntry, season: i32, last: Option<i32>) -> bool {
    last.zip(pick.episodes)
        .is_none_or(|(last, count)| last <= count)
        && (matching::states_season(pick, season)
            || anibridge::tvdb_placements(pick.id)
                .await
                .iter()
                .any(|p| p.season == season && p.episode_offset.is_none_or(|o| o == 0)))
}

/// Flag and untick a group of a later season's files whose pick is not
/// known to be that season.
async fn check_unplaced(mut group: SeriesGroup, guessed: bool) -> SeriesGroup {
    let Some(season) = group.tmdb_season.filter(|s| *s > 1) else {
        return group;
    };
    let last = last_episode(&group, season);
    if let Some(pick) = group.picked()
        && last.is_some()
        && (guessed || !is_that_season(pick, season, last).await)
    {
        group.low_confidence = true;
        group.skipped = true;
    }
    group
}

/// The same after its numbers were tried as the pick's, counted on from the
/// earlier seasons. Where they are, they say it is the pick's season.
async fn unplaced(db: &SqlitePool, group: SeriesGroup, guessed: bool) -> SeriesGroup {
    let before = group.files.iter().filter(|f| f.source_episode.is_some());
    let before = before.count();
    let group = apply_season_offset(db, group).await;
    let after = group.files.iter().filter(|f| f.source_episode.is_some());
    if !guessed && after.count() > before {
        return group;
    }
    check_unplaced(group, guessed).await
}

/// The show a first season's numbers count in.
///
/// It is the pick's show. The mappings place no episodes of many entries,
/// and another candidate's show then stands in only if the title is that
/// show's name: a title search lists namesakes too (`Duel Masters` of 2002
/// beside `Duel Masters!` of 2018), and each has a season 1 that would take
/// the pick's files.
///
/// `Err` is the entry that could not be looked up.
async fn first_season_show(group: &SeriesGroup) -> Result<Option<Show>, (i64, String)> {
    let Some(pick) = group.picked() else {
        return Ok(None);
    };
    if let Some(show) = Show::holding(pick).await {
        return Ok(Some(show));
    }
    let title = &group.parsed_title;
    if matching::is_called(title, matching::title_slots(pick)) {
        return Ok(None);
    }
    for show in shows_of(group.candidates.iter().collect()).await {
        let Some(first) = first_entry(show).await else {
            continue;
        };
        let detail = anilist::get_anime_detail(first)
            .await
            .map_err(|e| (first, e))?;
        if matching::is_called(title, every_name(&detail)) {
            return Ok(Some(show));
        }
    }
    Ok(None)
}

/// The entry a show starts with.
async fn first_entry(show: Show) -> Option<i64> {
    let spans = SeasonSpans::load(show, 1).await;
    let first = spans.tmdb.first().or(spans.tvdb.first())?;
    Some(first.anilist_id)
}

/// An entry's titles and synonyms.
pub fn every_name(d: &AnimeDetail) -> Vec<&str> {
    [&d.title_romaji, &d.title_english, &d.title_native]
        .into_iter()
        .chain(&d.synonyms)
        .map(String::as_str)
        .filter(|n| !n.is_empty())
        .collect()
}

/// True when the files give the show `pick`'s year and not the first
/// entry's (`FAIRY TAIL (2014) - S01E05`).
fn has_year_over(group: &SeriesGroup, pick: &AnimeEntry, first_year: Option<i32>) -> bool {
    super::show_year(group).is_some_and(|year| {
        pick.season_year == Some(year)
            && first_year.is_some_and(|first| !matching::same_year(first, year))
    })
}

/// The group as it was, flagged, noting the mapped entry that could not be
/// looked up.
fn left_as_parsed(mut group: SeriesGroup, al: i64, season: i32, error: &str) -> SeriesGroup {
    group.low_confidence = true;
    group.mapping_note = Some(format!(
        "The mapping names AniList entry {al} for season {season}, but the lookup failed: {error}"
    ));
    group
}

/// Whether the group matched an OVA or the like, whose own files its name
/// says (`Show OAD - 08`), and `entry` is a TV season that file is only a
/// special of. The number then counts the match's episodes, and neither the
/// season of the folder nor the sequel chain makes it one of `entry`'s.
fn is_only_a_special_of(f: &CandidateFile, pick: Option<&AnimeEntry>, entry: &AnimeEntry) -> bool {
    pick.is_some_and(|p| !media::is_tv_format(&p.format))
        && media::is_tv_format(&entry.format)
        && release_title::parse(&f.file_name).is_special_for(&entry_anchors(entry))
}

/// Resolve the groups of one title through the mappings into the groups
/// that replace them: one per AniList entry their files map to, then the
/// uncovered files under the search's pick, unticked when it has no such
/// episode.
///
/// They come together because a season both sites could mean is settled by
/// the other seasons of its library: Sonarr's `Season 17` of Bleach says how
/// the `Season 2` beside it counts. Unsettled, it keeps TMDB's reading,
/// flagged and unticked.
///
/// A season no mapping places can still hold numbers that count on from the
/// earlier ones ([`apply_season_offset`]).
pub async fn apply_season_mapping(db: &SqlitePool, groups: Vec<SeriesGroup>) -> Vec<SeriesGroup> {
    let years: Vec<i32> = groups.iter().filter_map(super::show_year).collect();
    let mut read = Vec::with_capacity(groups.len());
    for group in groups {
        read.push(read_group(group, &years).await);
    }
    let sites = sites_by_folder(&read);
    let mut out = Vec::new();
    for mut r in read {
        if r.reading == Reading::Unclear
            && let Some(folders) = library_folders(&r.group)
        {
            let of_folders: Vec<_> = folders
                .iter()
                .map(|f| sites.get(f).copied().flatten())
                .collect();
            if let Some(Some(site)) = of_folders.first()
                && of_folders.iter().all(|s| *s == Some(*site))
            {
                r.reading = Reading::Only(*site);
            }
        }
        out.extend(map_group(db, r).await);
    }
    out
}

/// Whether TVDB's reading must give way to the search's pick.
///
/// A season 1 is mostly the pick's own, in its own numbers, and TVDB counts
/// a prologue as `S01E01` for some shows (Fate/stay night: Unlimited Blade
/// Works), so it is used only where it leaves the pick's numbers alone. And
/// TVDB's season 2 of Fairy Tail is no `Fairy Tail S2 - 05`, which is the
/// later series.
fn keeps_pick_over_tvdb(group: &SeriesGroup, season: i32, tvdb: &[EpisodeSpan]) -> bool {
    let Some(pick) = group.picked() else {
        return false;
    };
    if season > 1 {
        return !tvdb.iter().any(|s| s.anilist_id == pick.id)
            && pick_is_marked_season(group, season);
    }
    let mut picks_own = group.files.iter().filter_map(|f| {
        let ep = season_episode(f, season)?;
        let (al, al_ep) = map_tmdb_episode(tvdb, ep)?;
        (al == pick.id).then_some(al_ep == ep)
    });
    picks_own.next() != Some(true) || picks_own.any(|kept| !kept)
}

/// Whether the mappings give episode `ep` of a season two places, which they
/// do for some shows (InuYasha's season 7 on TVDB is the first series' last
/// episodes and all of The Final Act).
fn has_two_places(spans: &[EpisodeSpan], ep: i32) -> bool {
    let mut places = spans
        .iter()
        .filter_map(|s| s.anilist_episode(ep).map(|e| (s.anilist_id, e)));
    places
        .next()
        .is_some_and(|first| places.any(|p| p != first))
}

/// One group through its season as it was read.
async fn map_group(db: &SqlitePool, read: Read) -> Vec<SeriesGroup> {
    let Read {
        group,
        spans,
        reading,
        guessed,
    } = read;
    let Some(season) = group.tmdb_season else {
        return vec![group];
    };
    let mut site = match reading {
        Reading::Unknown => return vec![unplaced(db, group, guessed).await],
        Reading::Only(site) => site,
        Reading::Same | Reading::Unclear => Site::Tmdb,
    };
    if site == Site::Tvdb && keeps_pick_over_tvdb(&group, season, &spans.tvdb) {
        site = Site::Tmdb;
    }
    let spans = spans.of(site);
    // The mappings have K-ON!!'s season under two counts. The pick is called
    // that season, so a number that stays as it is needs no such row.
    let named = group
        .picked()
        .filter(|pick| matching::states_season(pick, season));
    let is_its_own =
        |ep: i32| named.is_some_and(|pick| map_tmdb_episode(spans, ep) == Some((pick.id, ep)));
    let unclear = season > 1
        && (guessed
            || reading == Reading::Unclear
            || site == Site::Tvdb
                && group
                    .files
                    .iter()
                    .filter_map(|f| season_episode(f, season))
                    .any(|ep| has_two_places(spans, ep) && !is_its_own(ep)));

    // Two entries can hold the same episodes: Saint Seiya's 114 and its Hades
    // OVA's 12 both start at TMDB's `S01E01`. The pick's own row wins if it
    // holds every file the season does.
    let mut spans = spans.to_vec();
    if let Some(pick) = group.picked() {
        let own: Vec<_> = spans
            .iter()
            .filter(|s| s.anilist_id == pick.id)
            .cloned()
            .collect();
        let held = |spans: &[EpisodeSpan]| {
            let numbers = group.files.iter().filter_map(|f| season_episode(f, season));
            numbers
                .filter(|e| map_tmdb_episode(spans, *e).is_some())
                .count()
        };
        if held(&own) == held(&spans) {
            spans = own;
        }
    }

    // Bucket files by the AniList entry their episode maps to, in span
    // order; renumber into that entry's numbering.
    let mut order: Vec<i64> = Vec::new();
    for s in &spans {
        if !order.contains(&s.anilist_id) {
            order.push(s.anilist_id);
        }
    }
    let mut mapped: BTreeMap<usize, Vec<CandidateFile>> = BTreeMap::new();
    let mut unmapped: Vec<CandidateFile> = Vec::new();
    for f in &group.files {
        match season_episode(f, season).and_then(|e| map_tmdb_episode(&spans, e).map(|m| (e, m))) {
            Some((e, (al, al_ep))) => {
                let mut nf = f.clone();
                nf.episode = Some(al_ep);
                nf.source_episode = (al_ep != e).then_some(e);
                let idx = order.iter().position(|id| *id == al).unwrap_or(0);
                mapped.entry(idx).or_default().push(nf);
            }
            None => unmapped.push(f.clone()),
        }
    }
    if mapped.is_empty() {
        return vec![unplaced(db, group, guessed).await];
    }

    // `S01` may be the pick's own when the site's season 1 starts with
    // another entry and the mapping would take files from the pick.
    let first = order[0];
    if season == 1
        && let Some(pick) = group.picked()
        && pick.id != first
        && mapped.keys().any(|idx| order[*idx] != pick.id)
    {
        match anilist::get_anime_detail(first).await {
            Ok(d)
                if matching::names_over(&group.name(), pick, &every_name(&d))
                    || has_year_over(&group, pick, d.season_year) =>
            {
                let mut g = group;
                // The number counts within the entry, as in a folder with
                // no season.
                g.tmdb_season = None;
                g.mapping_note = Some("Season 1 is the matched entry's own".to_string());
                return vec![g];
            }
            Ok(_) => {}
            Err(e) => return vec![left_as_parsed(group, first, season, &e)],
        }
    }

    // Fetch the mapped entries the title search left out. If AniList can't
    // answer, keep the group as it was rather than renumber against the
    // wrong entry.
    let mut candidates = group.candidates.clone();
    for idx in mapped.keys() {
        let al = order[*idx];
        if candidates.iter().any(|e| e.id == al) {
            continue;
        }
        match anilist::get_anime_detail(al).await {
            Ok(d) => candidates.push(entry_from_detail(&d)),
            Err(e) => {
                let g = left_as_parsed(group, al, season, &e);
                return vec![unplaced(db, g, guessed).await];
            }
        }
    }

    // The mappings leave the newest cour open (`"41-"`), so its end is the
    // entry's own count. A file past it is not the entry's.
    for (idx, files) in mapped.iter_mut() {
        let al = order[*idx];
        let Some(count) = candidates
            .iter()
            .find(|e| e.id == al)
            .and_then(|e| e.episodes)
            .filter(|n| *n > 0)
        else {
            continue;
        };
        if spans.iter().any(|s| s.anilist_id == al && s.is_open()) {
            let (own, past): (Vec<_>, Vec<_>) = std::mem::take(files)
                .into_iter()
                .partition(|f| f.episode.is_none_or(|e| e <= count));
            *files = own;
            unmapped.extend(past.into_iter().map(|mut f| {
                f.episode = f.source_episode.take().or(f.episode);
                f
            }));
        }
    }
    // `Season 04/Show OAD - 08` is not the fourth season's episode 8.
    for (idx, files) in &mut mapped {
        let Some(entry) = candidates.iter().find(|e| e.id == order[*idx]) else {
            continue;
        };
        let (specials, own): (Vec<_>, Vec<_>) = std::mem::take(files)
            .into_iter()
            .partition(|f| is_only_a_special_of(f, group.picked(), entry));
        *files = own;
        unmapped.extend(specials.into_iter().map(|mut f| {
            f.episode = f.source_episode.take().or(f.episode);
            f
        }));
    }
    mapped.retain(|_, files| !files.is_empty());
    if mapped.is_empty() {
        return vec![group];
    }

    let split = mapped.len() > 1 || !unmapped.is_empty();
    let site = site.name();
    let mut out: Vec<SeriesGroup> = Vec::new();
    for (idx, files) in mapped {
        let al = order[idx];
        let pick = candidates.iter().position(|e| e.id == al);
        let (lo, hi) = files
            .iter()
            .filter_map(|f| f.source_episode.or(f.episode))
            .fold((i32::MAX, i32::MIN), |(lo, hi), e| (lo.min(e), hi.max(e)));
        let mut g = group.clone();
        g.files = files;
        g.candidates = candidates.clone();
        g.pick = pick;
        // A mapped pick is not a guess, unless the title says a season the
        // entry is not, or the other site has the season as something else.
        g.skipped |= unclear;
        g.low_confidence = g.skipped
            || g.picked()
                .is_some_and(|e| matching::lacks_stated_season(&g.parsed_title, e));
        g.search_error = None;
        g.resolved_by_id = true;
        g.mapping_note = Some(if split && lo <= hi {
            format!("Season {season}, episodes {lo} to {hi}, through the {site} mapping")
        } else {
            format!("Season {season} through the {site} mapping")
        });
        out.push(apply_season_offset(db, g).await);
    }
    if !unmapped.is_empty() {
        let mut g = group;
        // The pick is the search's guess for the season. A number it can't
        // hold is some other entry's episode, so that file isn't ticked.
        if let Some(pick) = g.picked().cloned()
            && let Some(count) = pick.episodes.filter(|n| *n > 0)
        {
            for f in unmapped.iter_mut().filter(|f| !counts_specials(f, &pick)) {
                if f.episode.is_some_and(|ep| ep > count) {
                    f.untick_for(&pick, Doubt::PastTheEnd);
                }
            }
        }
        g.files = unmapped;
        g.resolved_by_id = true;
        g.mapping_note = Some(format!(
            "Outside the {site} mapping for season {season}. Kept as parsed"
        ));
        out.push(unplaced(db, g, guessed).await);
    }
    out
}

/// Read a later season's numbers as those of the entry the user picked, where
/// a site has the season in it: Bleach picked for `S02E01` gets its 21st
/// episode, not its first. Nothing is changed where neither site does.
///
/// The row is left unticked when the numbers stay unclear: the sites disagree
/// on them, or some of the files are not in the entry.
pub async fn number_for_pick(group: &mut SeriesGroup) {
    let Some(season) = group.tmdb_season.filter(|s| *s > 1) else {
        return;
    };
    let Some(pick) = group.picked().cloned() else {
        return;
    };
    let Some(show) = Show::of(&pick).await else {
        return;
    };
    let mut spans = SeasonSpans::load(show, season).await;
    spans.tmdb.retain(|s| s.anilist_id == pick.id);
    spans.tvdb.retain(|s| s.anilist_id == pick.id);
    let reading = read_season(group, &spans).await;
    let site = match reading {
        Reading::Unknown => return,
        Reading::Only(site) => site,
        Reading::Same | Reading::Unclear => Site::Tmdb,
    };
    let on_site = spans.of(site);
    let numbers: Vec<i32> = group
        .files
        .iter()
        .filter_map(|f| season_episode(f, season))
        .collect();
    // The newest cour's span has no end, and the entry does.
    let last = pick
        .episodes
        .filter(|n| *n > 0 && on_site.iter().any(EpisodeSpan::is_open))
        .unwrap_or(i32::MAX);
    let all_in_it = numbers
        .iter()
        .all(|ep| map_tmdb_episode(on_site, *ep).is_some_and(|(_, its)| its <= last));
    let unclear = !all_in_it
        || reading == Reading::Unclear
        || numbers.iter().any(|ep| has_two_places(on_site, *ep))
        || spans.one_site && !leaves_pick_alone(group, season, &spans);
    if all_in_it {
        for f in &mut group.files {
            if let Some(ep) = season_episode(f, season)
                && let Some((_, its)) = map_tmdb_episode(on_site, ep)
            {
                f.episode = Some(its);
                f.source_episode = (its != ep).then_some(ep);
            }
        }
        group.mapping_note = Some(format!(
            "Season {season} through the {} mapping",
            site.name()
        ));
    }
    group.low_confidence |= unclear;
    group.skipped |= unclear;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::anibridge::{
        add_tvdb_episode_spans_for_tests, clear_cache_for_tests, seed_mal_ids_for_tests,
        seed_tmdb_episode_spans_for_tests,
    };
    use crate::services::manual_import::parse::TitleSource;
    use std::path::PathBuf;

    async fn season_mapped(groups: Vec<SeriesGroup>) -> Vec<SeriesGroup> {
        let db = crate::test_support::in_memory_pool().await;
        apply_season_mapping(&db, groups).await
    }

    fn entry(id: i64, english: &str) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: english.to_string(),
            title_english: english.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes: Some(12),
            season_year: Some(2020),
            source: "anilist".into(),
            average_score: None,
        }
    }

    /// An entry AniList calls the title's season `n` in English, so its show
    /// is known without a search for the bare title.
    fn season_entry(id: i64, romaji: &str, n: i32) -> AnimeEntry {
        let mut e = entry(id, romaji);
        e.title_english = format!("Show Season {n}");
        e
    }

    fn file(ep: Option<i32>) -> CandidateFile {
        CandidateFile {
            path: PathBuf::from("x"),
            rel_path: format!("Show/Season 2/Show - {:?}.mkv", ep),
            file_name: "x.mkv".into(),
            size_bytes: 1,
            parsed_title: Some("Show".into()),
            title_source: TitleSource::Filename,
            season: Some(2),
            episode: ep,
            year: None,
            group: None,
            quality_label: "Unknown".into(),
            selected: true,
            unticked_for: None,
            episode_count: 1,
            special: false,
            special_by_place: false,
            source_episode: None,
        }
    }

    fn group(files: Vec<CandidateFile>, candidates: Vec<AnimeEntry>) -> SeriesGroup {
        SeriesGroup {
            key: "show|s2".into(),
            parsed_title: "Show".into(),
            season: Some(2),
            tmdb_season: Some(2),
            year: None,
            query: "Show season 2".into(),
            files,
            candidates,
            pick: Some(0),
            picked_by_hand: false,
            low_confidence: true,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        }
    }

    #[tokio::test]
    async fn merged_entry_renumbers_into_anilist_numbering() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // AniList 55 covers TMDB s1 (1-12) and s2 (1-12) as its 1-24.
        // TVDB has them as one season, so the files count TMDB's way.
        seed_tmdb_episode_spans_for_tests(&[(9, 1, 1, 12, 55, 1), (9, 2, 1, 12, 55, 13)]).await;
        add_tvdb_episode_spans_for_tests(&[(7, 1, 1, 24, 55, 1)]).await;
        let g = group(
            vec![file(Some(5)), file(Some(12))],
            vec![season_entry(55, "Show", 2)],
        );
        let out = season_mapped(vec![g]).await;
        assert_eq!(out.len(), 1);
        let g = &out[0];
        assert_eq!(g.picked().map(|e| e.id), Some(55));
        assert_eq!(g.files[0].episode, Some(17));
        assert_eq!(g.files[0].source_episode, Some(5));
        assert_eq!(g.files[1].episode, Some(24));
        assert!(!g.low_confidence, "a mapped pick is not a guess");
        assert_eq!(
            g.mapping_note.as_deref(),
            Some("Season 2 through the TMDB mapping")
        );
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn an_overlapped_season_is_the_picks_where_it_holds_every_file() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // An OVA's 1-3 over the show's 1-12, whichever id sorts first.
        for (show, ova) in [(55, 56), (56, 55)] {
            seed_tmdb_episode_spans_for_tests(&[(9, 2, 1, 12, show, 1), (9, 2, 1, 3, ova, 1)])
                .await;
            let picks = |pick: i64, eps: &[i32]| {
                let files = eps.iter().map(|e| file(Some(*e))).collect();
                group(files, vec![entry(pick, "Show"), entry(111 - pick, "Show")])
            };
            for (g, want) in [
                (picks(show, &[2, 9]), show),
                (picks(ova, &[2, 3]), ova),
                // Past every row, as a file no entry holds is.
                (picks(show, &[2, 30]), show),
            ] {
                let out = season_mapped(vec![g]).await;
                assert_eq!(out[0].picked().map(|e| e.id), Some(want), "{show} {ova}");
            }
        }
        // The OVA does not hold 9, so the show has both files.
        seed_tmdb_episode_spans_for_tests(&[(9, 2, 1, 12, 55, 1), (9, 2, 1, 3, 56, 1)]).await;
        let files = vec![file(Some(2)), file(Some(9))];
        let g = group(files, vec![entry(56, "Show"), entry(55, "Show")]);
        let out = season_mapped(vec![g]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].picked().map(|e| e.id), Some(55));
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_mal_pick_stays_as_the_search_left_it() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // The mappings know the pick by its MAL id. Entry 55 holds the same
        // episodes, sorts first, and needs no lookup.
        seed_tmdb_episode_spans_for_tests(&[(9, 2, 1, 12, 55, 1), (9, 2, 1, 114, 56, 1)]).await;
        seed_mal_ids_for_tests(&[(7, 56)]).await;
        let mut pick = entry(-7, "Show");
        pick.id_mal = Some(7);
        let mut g = group(vec![file(Some(3))], vec![pick, entry(55, "Show OVA")]);
        g.low_confidence = false;

        let out = season_mapped(vec![g]).await;

        assert_eq!(out.len(), 1);
        assert_eq!(out[0].picked().map(|e| e.id), Some(-7));
        assert_eq!(out[0].files[0].episode, Some(3));
        assert_eq!(out[0].mapping_note, None);
        // Season 2 of what: the show's first season has a third episode too.
        assert!(out[0].low_confidence && out[0].skipped);

        let mut pick = entry(-7, "Show 2nd Season");
        pick.id_mal = Some(7);
        let mut g = group(vec![file(Some(3))], vec![pick, entry(55, "Show OVA")]);
        g.low_confidence = false;
        let out = season_mapped(vec![g]).await;
        assert_eq!(out[0].files[0].episode, Some(3));
        assert!(!out[0].low_confidence && !out[0].skipped);
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_later_season_no_name_settles_is_flagged_and_unticked() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // The mappings know another candidate's show and not the pick's.
        seed_tmdb_episode_spans_for_tests(&[(9, 3, 1, 12, 2, 1)]).await;
        for (pick, open) in [
            ("Show", true),
            ("Show 2nd Season", false),
            ("Show: The Journey Season 2", false),
        ] {
            let mut g = group(vec![file(Some(5))], vec![entry(1, pick), entry(2, "Shows")]);
            g.low_confidence = false;
            let out = season_mapped(vec![g]).await;
            assert_eq!(out[0].picked().map(|e| e.id), Some(1), "{pick}");
            assert_eq!(
                (out[0].low_confidence, out[0].skipped),
                (open, open),
                "{pick}"
            );
        }
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn split_cour_season_splits_the_group_and_keeps_unmapped_files() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // TMDB s2: 1-12 are AniList 55 e1-12, 13-24 are AniList 56 e1-12.
        let spans = [(9, 2, 1, 12, 55, 1), (9, 2, 13, 24, 56, 1)];
        seed_tmdb_episode_spans_for_tests(&spans).await;
        add_tvdb_episode_spans_for_tests(&spans).await;
        let g = group(
            vec![file(Some(20)), file(Some(3)), file(Some(30)), file(None)],
            vec![season_entry(56, "Show Part 2", 2), entry(55, "Show")],
        );
        let out = season_mapped(vec![g]).await;
        assert_eq!(
            out.len(),
            3,
            "{:?}",
            out.iter().map(|g| &g.mapping_note).collect::<Vec<_>>()
        );
        // Span order: entry 55 first, then 56, then the leftovers.
        assert_eq!(out[0].picked().map(|e| e.id), Some(55));
        assert_eq!(out[0].files.len(), 1);
        assert_eq!(out[0].files[0].episode, Some(3));
        assert_eq!(
            out[0].files[0].source_episode, None,
            "identity numbering carries no note"
        );
        assert_eq!(
            out[0].mapping_note.as_deref(),
            Some("Season 2, episodes 3 to 3, through the TMDB mapping")
        );
        assert_eq!(out[1].picked().map(|e| e.id), Some(56));
        assert_eq!(out[1].files[0].episode, Some(8));
        assert_eq!(out[1].files[0].source_episode, Some(20));
        assert_eq!(out[2].files.len(), 2, "episode 30 and the unnumbered file");
        assert!(
            !out[2].files[0].selected,
            "the pick has 12 episodes, so 30 is none of them"
        );
        assert_eq!(
            out[2].files[0].unticked_for,
            Some(super::super::Unticked {
                entry: 56,
                why: Doubt::PastTheEnd
            }),
            "another match ticks it again"
        );
        assert!(out[2].files[1].selected);
        assert_eq!(
            out[2].picked().map(|e| e.id),
            Some(56),
            "leftovers keep the search's pick"
        );
        assert!(
            out[2]
                .mapping_note
                .as_deref()
                .unwrap()
                .starts_with("Outside the TMDB mapping")
        );
        clear_cache_for_tests().await;
    }

    /// `Bleach (2004)/Season 02`: TMDB's season 2 is all of Thousand-Year
    /// Blood War, whose newest cour (The Calamity) the mappings leave open
    /// from episode 41. The title search picked The Separation.
    #[tokio::test]
    async fn the_newest_cour_takes_its_files_up_to_its_episode_count() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        seed_tmdb_episode_spans_for_tests(&[
            (30984, 2, 14, 26, 159322, 1),
            (30984, 2, 27, 40, 169755, 1),
            (30984, 2, 41, i32::MAX / 2, 185874, 1),
        ])
        .await;
        let mut separation = entry(159322, "BLEACH: Thousand-Year Blood War - The Separation");
        separation.episodes = Some(13);
        let mut calamity = entry(185874, "BLEACH: Thousand-Year Blood War - The Calamity");
        calamity.episodes = Some(10);
        let g = group(
            vec![file(Some(41)), file(Some(42)), file(Some(51))],
            vec![separation.clone(), calamity.clone()],
        );
        let out = season_mapped(vec![g]).await;
        let read = |g: &SeriesGroup| -> Vec<(Option<i32>, Option<i32>, bool)> {
            g.files
                .iter()
                .map(|f| (f.episode, f.source_episode, f.selected))
                .collect()
        };
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].picked().map(|e| e.id), Some(185874));
        assert_eq!(
            read(&out[0]),
            [(Some(1), Some(41), true), (Some(2), Some(42), true)]
        );
        // The Calamity has ten episodes and The Separation thirteen: 51 is
        // neither's, and one click on Import must not file it.
        assert_eq!(out[1].picked().map(|e| e.id), Some(159322));
        assert_eq!(read(&out[1]), [(Some(51), None, false)]);

        // Still airing, with no count: every file from 41 on is the cour's.
        calamity.episodes = None;
        let g = group(vec![file(Some(51))], vec![separation, calamity]);
        let out = season_mapped(vec![g]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(read(&out[0]), [(Some(11), Some(51), true)]);
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_file_of_another_season_is_not_mapped_through_the_groups() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // TMDB s2: 1-12 are AniList 55, 13-24 are AniList 56. A special
        // numbered 13 stays out of the second entry.
        let spans = [(9, 2, 1, 12, 55, 1), (9, 2, 13, 24, 56, 1)];
        seed_tmdb_episode_spans_for_tests(&spans).await;
        add_tvdb_episode_spans_for_tests(&spans).await;
        let mut special = file(Some(13));
        special.season = Some(0);
        special.special = true;
        let mut other_season = file(Some(14));
        other_season.season = Some(3);
        let g = group(
            vec![file(Some(3)), special, other_season],
            vec![season_entry(55, "Show", 2), entry(56, "Show Part 2")],
        );
        let out = season_mapped(vec![g]).await;
        assert_eq!(
            out.len(),
            2,
            "{:?}",
            out.iter().map(|g| &g.mapping_note).collect::<Vec<_>>()
        );
        assert_eq!(out[0].picked().map(|e| e.id), Some(55));
        assert_eq!(out[0].files.len(), 1);
        assert_eq!(out[0].files[0].episode, Some(3));
        let kept = &out[1];
        assert!(
            kept.mapping_note
                .as_deref()
                .unwrap()
                .starts_with("Outside the TMDB mapping")
        );
        assert_eq!(kept.picked().map(|e| e.id), Some(55), "the search's pick");
        let numbers: Vec<_> = kept
            .files
            .iter()
            .map(|f| (f.season, f.episode, f.source_episode))
            .collect();
        assert_eq!(
            numbers,
            vec![(Some(0), Some(13), None), (Some(3), Some(14), None)]
        );
        clear_cache_for_tests().await;
    }

    /// `(entry, episode, skipped)` of every file, in the order the groups
    /// come back.
    async fn read(groups: Vec<SeriesGroup>) -> Vec<(i64, i32, bool)> {
        season_mapped(groups)
            .await
            .iter()
            .flat_map(|g| {
                let id = g.picked().map(|e| e.id).unwrap_or_default();
                g.files
                    .iter()
                    .map(move |f| (id, f.episode.unwrap_or_default(), g.skipped))
            })
            .collect()
    }

    fn at(rel_path: &str, season: i32, ep: i32) -> CandidateFile {
        let mut f = file(Some(ep));
        f.rel_path = rel_path.to_string();
        f.file_name = rel_path.rsplit('/').next().unwrap().to_string();
        f.season = Some(season);
        f
    }

    fn of_season(season: i32, files: Vec<CandidateFile>) -> SeriesGroup {
        let mut g = group(
            files,
            vec![
                season_entry(55, "Show", season),
                entry(56, "Show: The Return"),
            ],
        );
        g.season = (season > 1).then_some(season);
        g.tmdb_season = Some(season);
        g
    }

    /// One Piece's season 23 (AniList 21) begins at 1156 on TMDB and at 1 on
    /// TVDB, and the mappings give neither an end.
    #[tokio::test]
    async fn a_number_far_past_what_has_aired_is_not_that_sites() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        const OPEN: i32 = i32::MAX / 2;
        seed_tmdb_episode_spans_for_tests(&[(9, 23, 1156, OPEN, 55, 1156)]).await;
        add_tvdb_episode_spans_for_tests(&[(7, 23, 1, OPEN, 55, 1156)]).await;
        let season = |ep: i32| {
            let path = format!("Show/Season 23/Show - S23E{ep}.mkv");
            let mut group = of_season(23, vec![at(&path, 23, ep)]);
            group.candidates[0].episodes = None;
            group
        };
        let next_is = async |episode: Option<i32>| {
            let airing = AnimeDetail {
                episodes: None,
                next_airing_episode: episode,
                ..detail()
            };
            anilist::seed_detail_cache_for_tests(55, airing).await;
        };

        next_is(Some(1182)).await;
        assert_eq!(read(vec![season(1181)]).await, [(55, 1181, false)]);
        assert_eq!(read(vec![season(26)]).await, [(55, 1181, false)]);
        // Nothing says how far it has aired.
        next_is(None).await;
        assert_eq!(read(vec![season(1181)]).await, [(55, 1181, true)]);
        anilist::clear_detail_cache_for_tests().await;
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn an_unclear_season_follows_the_rest_of_its_library() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // TMDB: one long season, then the return. TVDB: the first show in
        // tens, then the return as season 3.
        seed_tmdb_episode_spans_for_tests(&[(9, 1, 1, 20, 55, 1), (9, 2, 1, 12, 56, 1)]).await;
        add_tvdb_episode_spans_for_tests(&[
            (7, 1, 1, 10, 55, 1),
            (7, 2, 1, 10, 55, 11),
            (7, 3, 1, 12, 56, 1),
        ])
        .await;
        let second = || at("Show/Season 2/Show - S02E01.mkv", 2, 1);

        // The first ten are the same on both and settle nothing.
        let first = || of_season(1, vec![at("Show/Season 1/Show - S01E10.mkv", 1, 10)]);
        assert_eq!(
            read(vec![first(), of_season(2, vec![second()])]).await,
            [(55, 10, false), (56, 1, true)]
        );
        // An eleventh is TMDB's, a third season TVDB's.
        let long_first = of_season(1, vec![at("Show/Season 1/Show - S01E11.mkv", 1, 11)]);
        assert_eq!(
            read(vec![long_first.clone(), of_season(2, vec![second()])]).await,
            [(55, 11, false), (56, 1, false)]
        );
        let third = of_season(3, vec![at("Show/Season 3/Show - S03E02.mkv", 3, 2)]);
        assert_eq!(
            read(vec![of_season(2, vec![second()]), third.clone()]).await,
            [(55, 11, false), (56, 2, false)]
        );
        // Both in one folder, or a neighbor kept elsewhere, settle nothing.
        assert_eq!(
            read(vec![
                long_first,
                of_season(2, vec![second()]),
                third.clone()
            ])
            .await,
            [(55, 11, false), (56, 1, true), (56, 2, false)]
        );
        let loose = of_season(2, vec![at("Show - S02E01.mkv", 2, 1)]);
        assert_eq!(
            read(vec![loose, third]).await,
            [(56, 1, true), (56, 2, false)]
        );
        // A release that ran past TVDB's season is not in TVDB's numbers.
        let long_second = of_season(2, vec![second(), at("Show - S02E12.mkv", 2, 12)]);
        assert_eq!(
            read(vec![long_second]).await,
            [(56, 1, false), (56, 12, false)]
        );
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn tvdbs_first_season_leaves_the_picks_numbers_alone() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // The mappings' K-ON! rows: TMDB's season 1 lacks the 13th episode.
        seed_tmdb_episode_spans_for_tests(&[(9, 1, 1, 12, 55, 2)]).await;
        add_tvdb_episode_spans_for_tests(&[(7, 1, 1, 13, 55, 1), (8, 1, 1, 12, 57, 1)]).await;
        let files = vec![
            at("Show/Show - S01E01.mkv", 1, 1),
            at("Show/Show - S01E13.mkv", 1, 13),
        ];
        assert_eq!(
            read(vec![of_season(1, files)]).await,
            [(55, 1, false), (55, 13, false)]
        );

        // TVDB counts a prologue as episode 1, and the files are one more
        // than TMDB has. They count as the entry does.
        seed_tmdb_episode_spans_for_tests(&[(9, 1, 1, 12, 55, 1)]).await;
        add_tvdb_episode_spans_for_tests(&[(7, 1, 1, 13, 55, 2)]).await;
        let files = vec![
            at("Show/Show - S01E01.mkv", 1, 1),
            at("Show/Show - S01E13.mkv", 1, 13),
        ];
        assert_eq!(
            read(vec![of_season(1, files)]).await,
            [(55, 1, false), (55, 13, false)]
        );

        // The mappings put this one in two places.
        add_tvdb_episode_spans_for_tests(&[(7, 7, 1, 8, 55, 160), (7, 7, 1, 26, 56, 1)]).await;
        let seventh = of_season(7, vec![at("Show/Show - S07E01.mkv", 7, 1)]);
        assert_eq!(read(vec![seventh]).await, [(55, 160, true)]);

        // K-ON!!'s rows. AniList calls it `K-ON! Season 2`, and the first
        // place is the number it has. An entry with another name is not
        // known to be that season.
        add_tvdb_episode_spans_for_tests(&[(6, 2, 1, 26, 59, 1), (6, 2, 1, 24, 59, 3)]).await;
        for (pick, unsure) in [
            (season_entry(59, "Show!!", 2), false),
            (entry(59, "Show"), true),
        ] {
            let files = [1, 26].map(|n| at(&format!("Show!!_Ep{n:02}.mkv"), 2, n));
            let mut g = of_season(2, files.to_vec());
            g.candidates = vec![pick];
            assert_eq!(read(vec![g]).await, [(59, 1, unsure), (59, 26, unsure)]);
        }

        // An entry TVDB files under another show's specials: `S01` is its own.
        add_tvdb_episode_spans_for_tests(&[(8, 1, 1, 12, 57, 1)]).await;
        let mut g = of_season(1, vec![at("Extra/Extra - S01E03.mkv", 1, 3)]);
        g.candidates = vec![entry(58, "Extra")];
        add_tvdb_episode_spans_for_tests(&[(8, 0, 1, 6, 58, 1)]).await;
        assert_eq!(read(vec![g]).await, [(58, 3, false)]);
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn a_picked_entry_gets_the_seasons_numbers_as_its_own() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        // TMDB's season 2 is the return, TVDB's the first show's second ten.
        // Season 3 is the first show's on both, at different episodes.
        seed_tmdb_episode_spans_for_tests(&[
            (9, 1, 1, 20, 55, 1),
            (9, 2, 1, 12, 56, 1),
            (9, 3, 1, 10, 55, 31),
        ])
        .await;
        add_tvdb_episode_spans_for_tests(&[
            (7, 2, 1, 10, 55, 11),
            (7, 3, 1, 10, 55, 21),
            (7, 4, 1, 12, 56, 1),
        ])
        .await;
        let picked = async |season: i32, episodes: &[i32], pick: usize| {
            let files = episodes
                .iter()
                .map(|ep| {
                    let name = format!("Show/Season {season}/Show - S0{season}E{ep:02}.mkv");
                    at(&name, season, *ep)
                })
                .collect();
            let mut g = of_season(season, files);
            g.pick = Some(pick);
            g.low_confidence = false;
            number_for_pick(&mut g).await;
            let numbers: Vec<_> = g
                .files
                .iter()
                .map(|f| (f.episode, f.source_episode))
                .collect();
            (numbers, g.skipped)
        };
        let (first, second) = (0, 1);
        assert_eq!(
            picked(2, &[1], first).await,
            (vec![(Some(11), Some(1))], false)
        );
        assert_eq!(
            picked(2, &[1], second).await,
            (vec![(Some(1), None)], false)
        );
        // The sites disagree, and the pick does not say which is right.
        assert_eq!(
            picked(3, &[1], first).await,
            (vec![(Some(31), Some(1))], true)
        );
        // Part of the files is not in the entry.
        assert_eq!(
            picked(2, &[1, 12], first).await,
            (vec![(Some(1), None), (Some(12), None)], true)
        );
        // Neither site has the season there: the numbers are the user's.
        assert_eq!(
            picked(3, &[1], second).await,
            (vec![(Some(1), None)], false)
        );
        // The mappings give a running cour no end. The entry has twelve.
        seed_tmdb_episode_spans_for_tests(&[(9, 4, 14, i32::MAX / 2, 56, 1)]).await;
        add_tvdb_episode_spans_for_tests(&[(7, 4, 14, i32::MAX / 2, 56, 1)]).await;
        assert_eq!(
            picked(4, &[25], second).await,
            (vec![(Some(12), Some(25))], false)
        );
        assert_eq!(
            picked(4, &[25, 26], second).await,
            (vec![(Some(25), None), (Some(26), None)], true)
        );
        clear_cache_for_tests().await;
    }

    #[tokio::test]
    async fn untouched_without_a_season_or_a_known_show() {
        let _mappings = crate::services::anibridge::TEST_CACHE_LOCK.lock().await;
        seed_tmdb_episode_spans_for_tests(&[(9, 2, 1, 12, 55, 1)]).await;
        let mut g = group(vec![file(Some(5))], vec![entry(55, "Show")]);
        g.tmdb_season = None;
        let out = season_mapped(vec![g.clone()]).await;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].files[0].episode, Some(5));
        assert!(out[0].mapping_note.is_none());

        let mut g = group(vec![file(Some(5))], vec![entry(999, "Unknown Show")]);
        g.tmdb_season = Some(1);
        let out = season_mapped(vec![g]).await;
        assert_eq!(out.len(), 1);
        assert!(out[0].mapping_note.is_none());
        assert!(out[0].low_confidence, "the search's own verdict stands");
        clear_cache_for_tests().await;
    }

    fn detail() -> AnimeDetail {
        AnimeDetail {
            is_adult: false,
            id: 7,
            id_mal: Some(8),
            title_romaji: "R".into(),
            title_english: "E".into(),
            title_native: "N".into(),
            cover_url: "c".into(),
            banner_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: "Finished".into(),
            episodes: Some(12),
            duration: None,
            season: String::new(),
            season_year: Some(2021),
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: Some(80),
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        }
    }

    #[test]
    fn entry_from_detail_carries_the_search_fields() {
        let d = detail();
        let e = entry_from_detail(&d);
        assert_eq!(
            (e.id, e.id_mal, e.title_english.as_str(), e.episodes),
            (7, Some(8), "E", Some(12))
        );
        assert_eq!(e.source, "anilist");
    }
}

/// Longest sequel chain the absolute walk follows; enough for any
/// franchise with a plausible single absolute numbering.
pub const MAX_SEQUEL_HOPS: usize = 8;

/// Forward chain from `start_id`: the entry, then each TV `SEQUEL`, until
/// one has none, a fetch fails, or the hop cap. The flag says whether it is
/// known to end there, which a failed fetch leaves open.
async fn sequel_chain(start_id: i64) -> (Vec<AnimeEntry>, bool) {
    let mut chain: Vec<AnimeEntry> = Vec::new();
    let mut next = Some(start_id);
    while let Some(id) = next {
        if chain.len() > MAX_SEQUEL_HOPS || chain.iter().any(|e| e.id == id) {
            break;
        }
        let Ok(d) = anilist::get_anime_detail(id).await else {
            return (chain, false);
        };
        let start_format = chain
            .first()
            .map(|e| e.format.clone())
            .unwrap_or_else(|| d.format.clone());
        next = d
            .relations
            .iter()
            .filter(|r| {
                r.relation_type == "SEQUEL"
                    && r.media_type == "ANIME"
                    && (r.format == "TV" || r.format == start_format)
            })
            .min_by_key(|r| r.season_year.unwrap_or(i32::MAX))
            .map(|r| r.id);
        chain.push(entry_from_detail(&d));
    }
    (chain, true)
}

/// How far past an entry's last episode a number still reads as the
/// entry's own extra. A post-processing pack has the same allowance; an
/// entry of a few episodes (a one-episode "1st STAGE") has less.
fn extras_allowed(count: i32) -> i32 {
    (OVERFLOW_ALLOWANCE as i32).min(count / 4)
}

/// How many entries of `chain` a folder numbered up to `last` reaches: all
/// up to the one that holds `last`, as an episode or as an extra.
fn entries_reached(last: i32, chain: &[AnimeEntry]) -> usize {
    let mut end = 0;
    for (idx, e) in chain.iter().enumerate() {
        let Some(count) = e.episodes.filter(|n| *n > 0) else {
            return idx + 1;
        };
        end += count;
        if last <= end + extras_allowed(count) {
            return idx + 1;
        }
    }
    chain.len()
}

/// Whether the file's number counts the show's specials. Past the entry's
/// count it is then no sequel's episode.
fn counts_specials(f: &CandidateFile, entry: &AnimeEntry) -> bool {
    f.special_by_place || f.is_special_of(entry)
}

/// Untick the files numbered past the last episode of `group`'s entry when
/// a later entry could hold them too: one release's extra is another's
/// first episode of the next season. A disc release beside the season's own
/// episodes is an extra, as far as [`extras_allowed`]. A film's number is
/// its place among the films. Returns whether it unticked any.
fn untick_unplaced(group: &mut SeriesGroup) -> bool {
    let Some(entry) = group.picked().cloned() else {
        return false;
    };
    untick_past(group, &entry, entry.episodes.filter(|n| *n > 0))
}

/// [`untick_unplaced`] for an entry of `count` episodes, none of them past
/// an unknown count.
fn untick_past(group: &mut SeriesGroup, entry: &AnimeEntry, count: Option<i32>) -> bool {
    let Some(count) = count else {
        return false;
    };
    let numbers = |f: &CandidateFile| f.episode.filter(|_| !counts_specials(f, entry));
    let with_its_season = entry.format != "MOVIE"
        && group
            .files
            .iter()
            .filter_map(numbers)
            .any(|e| (1..=count).contains(&e));
    let mut unticked = false;
    for f in &mut group.files {
        let Some(number) = numbers(f).filter(|e| *e > count) else {
            continue;
        };
        let an_extra = with_its_season
            && number <= count + extras_allowed(count)
            && is_from_a_disc(&f.file_name);
        if !an_extra {
            f.untick_for(entry, Doubt::PastTheEnd);
            unticked = true;
        }
    }
    unticked
}

/// Whether a file is numbered further past the end of the group's entry than
/// its extras go, so the number is another entry's or the match is wrong. A
/// film's number is its place among the films and says neither.
pub(super) fn runs_past_the_end(group: &SeriesGroup) -> bool {
    let Some(entry) = group.picked().filter(|e| e.format != "MOVIE") else {
        return false;
    };
    let Some(count) = entry.episodes.filter(|n| *n > 0) else {
        return false;
    };
    group
        .files
        .iter()
        .filter(|f| !counts_specials(f, entry))
        .filter_map(|f| f.episode)
        .any(|number| number > count + extras_allowed(count))
}

/// Check the numbers of a match from the MAL fallback, which AniList did not
/// answer for: no resolver can follow it to a later season (`Spy x Family -
/// 32` with the first season as the match), so the files past its last
/// episode are flagged and unticked.
///
/// Run once the library row is known. AniList splits some MAL entries, and
/// the row can be one part of this one: its count is then the one to go by.
pub(super) fn doubt_a_mal_match(group: &mut SeriesGroup) {
    let Some(entry) = group.picked().filter(|e| e.id <= 0).cloned() else {
        return;
    };
    let known = |count: Option<i32>| count.filter(|n| *n > 0);
    let held = group.existing.as_ref().and_then(|row| known(row.episodes));
    let of_mal = known(entry.episodes);
    if let (Some(held), Some(of_mal)) = (held, of_mal)
        && held < of_mal
    {
        group.low_confidence = true;
    }
    group.low_confidence |= untick_past(group, &entry, held.or(of_mal));
}

fn is_from_a_disc(file_name: &str) -> bool {
    matches!(
        source::classify_release_sync(file_name, None).source,
        Source::BluRay | Source::Dvd
    )
}

/// Whether [`apply_absolute_numbering`] renumbered the group into an entry
/// and only part of that entry is here. A whole season counted on can be
/// nothing else; a part may still be a long run of the last season's
/// extras.
pub(super) fn is_part_of_a_run(group: &SeriesGroup) -> bool {
    // A group the TMDB mapping renumbered carries its season.
    let counted_on =
        group.tmdb_season.is_none() && group.files.iter().any(|f| f.source_episode.is_some());
    let whole = || {
        let count = group.picked().and_then(|e| e.episodes).filter(|n| *n > 0);
        let held: HashSet<i32> = group
            .files
            .iter()
            .flat_map(CandidateFile::episodes)
            .collect();
        count.is_some_and(|n| (1..=n).all(|ep| held.contains(&ep)))
    };
    counted_on && !whole()
}

/// The episodes before `entry` that its releases may count on from: the
/// library row's offset under the user's numbering choice, else the one an
/// add would store, else a walk of AniList's own relations.
async fn episodes_before(db: &SqlitePool, entry: &AnimeEntry) -> i32 {
    if let Ok(Some(row)) = series::get_by_anilist_id(db, entry.id).await
        && row.cumulative_prior_episodes > 0
    {
        return row.numbering().absolute_offset();
    }
    match anime_relations::cumulative_prior_episodes(db, entry.id, entry.id_mal).await {
        Some((offset, _)) if offset > 0 => offset,
        _ => prequel_episodes(entry.id).await.unwrap_or(0),
    }
}

/// `local_metadata::compute_cumulative_prior_episodes` for an entry whose
/// relations are not cached yet. `None` when a lookup fails or an earlier
/// entry has no count, as a chain cut short is another number.
async fn prequel_episodes(start_id: i64) -> Option<i32> {
    let mut seen = vec![start_id];
    let mut before = 0i32;
    loop {
        let detail = anilist::get_anime_detail(*seen.last()?).await.ok()?;
        let previous = detail
            .relations
            .iter()
            .filter(|r| {
                r.relation_type == "PREQUEL"
                    && r.format == "TV"
                    && !local_metadata::aired_later(r.season_year, detail.season_year)
            })
            .max_by_key(|r| r.episodes.unwrap_or(0));
        let Some(previous) = previous else {
            return Some(before);
        };
        if seen.len() > MAX_SEQUEL_HOPS || seen.contains(&previous.id) {
            return None;
        }
        before = before.saturating_add(previous.episodes.filter(|n| *n > 0)?);
        seen.push(previous.id);
    }
}

/// Renumber the files of a group whose season is known and whose numbers
/// run past the matched entry's count, when they count on from the seasons
/// before it. Read as the library reads the same files
/// ([`OwnSeason::whose`]), so a number that may be another part's stays.
/// A tag (`S03E55`) counts within its season and is left to the mapping.
pub async fn apply_season_offset(db: &SqlitePool, mut group: SeriesGroup) -> SeriesGroup {
    let Some(pick) = group.picked().filter(|p| p.id > 0).cloned() else {
        return group;
    };
    let past = |f: &CandidateFile| {
        !f.special
            && !f.special_by_place
            && f.source_episode.is_none()
            && f.episode > pick.episodes.filter(|count| *count > 0)
    };
    if group.tmdb_season.is_none()
        || pick.episodes.is_none_or(|count| count <= 0)
        || !group.files.iter().any(past)
    {
        return group;
    }
    // The files as the library scan would list them, under the season the
    // import read off the title or the folder.
    let (at, files): (Vec<usize>, Vec<EpisodeFile>) = group
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.special && !f.special_by_place && f.source_episode.is_none())
        .filter_map(|(at, f)| {
            let mut file = EpisodeFile::at(&f.rel_path)?;
            if file.tag_season().is_some() {
                return None;
            }
            file.episode_number = f.episode?;
            file.episode_last = file.episode_number + f.episode_count.max(1) - 1;
            file.season_number = f.season.or(group.tmdb_season);
            Some((at, file))
        })
        .unzip();
    if files.is_empty() {
        return group;
    }
    let offset = episodes_before(db, &pick).await;
    if offset <= 0 {
        return group;
    }
    let whose = OwnSeason::of_entry(&pick, offset).await.whose(&files);
    let mut renumbered: Vec<i32> = Vec::new();
    for ((at, file), whose) in at.into_iter().zip(&files).zip(whose) {
        if whose.first != file.episode_number && matches!(whose.owner, Owner::Series { .. }) {
            group.files[at].episode = Some(whose.first);
            group.files[at].source_episode = Some(file.episode_number);
            // The season mapping unticked it for a number the entry lacks.
            group.files[at].set_selected(true);
            renumbered.push(file.episode_number);
        }
    }
    if let (Some(lo), Some(hi)) = (renumbered.iter().min(), renumbered.iter().max()) {
        group.resolved_by_id = true;
        // `- 13` and `- 14` after 12 episodes can also be the season's own
        // extras, so they take no episode another file holds.
        let count = pick.episodes.unwrap_or(0);
        group.low_confidence |= *hi <= count + extras_allowed(count);
        group.mapping_note = Some(format!(
            "Absolute numbering. Episodes {lo} to {hi} count on from the earlier seasons"
        ));
    }
    group
}

/// Route absolute-numbered files along `chain`. Returns `(chain index,
/// files)` buckets in chain order, each file renumbered relative to its
/// entry (`source_episode` keeps the absolute number when it changed),
/// plus the files no entry holds (unnumbered, or past the chain's end).
/// An entry with no known count is open-ended and takes every remaining
/// number. The last entry also takes its extras, numbered past its count.
pub fn route_absolute(
    files: &[CandidateFile],
    chain: &[AnimeEntry],
) -> (Vec<(usize, Vec<CandidateFile>)>, Vec<CandidateFile>) {
    // Cumulative episodes before each entry; `None` end = open.
    let mut ranges: Vec<(i32, Option<i32>)> = Vec::new();
    let mut cum = 0i32;
    for e in chain {
        match e.episodes.filter(|n| *n > 0) {
            Some(n) => {
                ranges.push((cum, Some(cum + n)));
                cum += n;
            }
            None => {
                ranges.push((cum, None));
                break;
            }
        }
    }
    if let Some((prior, Some(end))) = ranges.last_mut() {
        *end += extras_allowed(*end - *prior);
    }
    let mut buckets: BTreeMap<usize, Vec<CandidateFile>> = BTreeMap::new();
    let mut leftovers: Vec<CandidateFile> = Vec::new();
    for f in files {
        let Some(e) = f.episode.filter(|e| *e > 0) else {
            leftovers.push(f.clone());
            continue;
        };
        let hit = ranges
            .iter()
            .position(|(prior, end)| e > *prior && end.is_none_or(|end| e <= end));
        match hit {
            Some(idx) => {
                let prior = ranges[idx].0;
                let mut nf = f.clone();
                nf.episode = Some(e - prior);
                nf.source_episode = (prior > 0).then_some(e);
                buckets.entry(idx).or_default().push(nf);
            }
            None => leftovers.push(f.clone()),
        }
    }
    (buckets.into_iter().collect(), leftovers)
}

/// The highest episode number among the files `counted` takes, or 0.
fn highest(files: &[CandidateFile], counted: impl Fn(&CandidateFile) -> bool) -> i32 {
    let numbers = files
        .iter()
        .filter(|f| counted(f))
        .filter_map(|f| f.episode);
    numbers.max().unwrap_or(0)
}

/// Resolve absolute numbering for a seasonless group whose numbers run
/// past the matched entry's count. Groups the TMDB mapping shaped, groups
/// with a season, and groups that fit come back unchanged. The chain is
/// followed only as far as the highest number reaches past an entry's
/// extras; the last entry reached keeps its own.
pub async fn apply_absolute_numbering(group: SeriesGroup) -> Vec<SeriesGroup> {
    if group.tmdb_season.is_some() || group.resolved_by_id {
        return vec![group];
    }
    let Some(pick) = group.picked().cloned() else {
        return vec![group];
    };
    let Some(count) = pick.episodes.filter(|n| *n > 0) else {
        return vec![group];
    };
    let last = highest(&group.files, |f| !counts_specials(f, &pick));
    if pick.id <= 0 || last <= count {
        return vec![group];
    }
    let (chain, ends) = sequel_chain(pick.id).await;
    if chain.len() < 2 {
        let mut group = group;
        // Whether a next season holds the rest is not known.
        if !ends && untick_unplaced(&mut group) {
            group.low_confidence = true;
        }
        return vec![group];
    }
    // Neither a special nor an OVA's file is counted on to the sequel.
    let stays = |f: &CandidateFile| {
        counts_specials(f, &pick)
            || chain
                .iter()
                .any(|e| is_only_a_special_of(f, Some(&pick), e))
    };
    let last = highest(&group.files, |f| !stays(f));
    if last <= count {
        return vec![group];
    }
    let reached = if pick.format == "MOVIE" {
        1
    } else {
        entries_reached(last, &chain)
    };
    let (specials, episodes): (Vec<CandidateFile>, Vec<CandidateFile>) =
        group.files.iter().cloned().partition(|f| stays(f));
    let (mut buckets, leftovers) = route_absolute(&episodes, &chain[..reached]);
    if !buckets.iter().any(|(idx, _)| *idx > 0) {
        let mut group = group;
        untick_unplaced(&mut group);
        return vec![group];
    }
    // They stay with the matched entry.
    if !specials.is_empty() {
        match buckets.first_mut() {
            Some((0, files)) => files.extend(specials),
            _ => buckets.insert(0, (0, specials)),
        }
    }

    let mut candidates = group.candidates.clone();
    for e in &chain {
        if !candidates.iter().any(|c| c.id == e.id) {
            candidates.push(e.clone());
        }
    }
    let mut out: Vec<SeriesGroup> = Vec::new();
    for (idx, files) in buckets {
        let entry = &chain[idx];
        let (lo, hi) = files
            .iter()
            .filter_map(|f| f.source_episode.or(f.episode))
            .fold((i32::MAX, i32::MIN), |(lo, hi), e| (lo.min(e), hi.max(e)));
        let mut g = group.clone();
        g.files = files;
        g.candidates = candidates.clone();
        g.pick = candidates.iter().position(|c| c.id == entry.id);
        g.low_confidence = false;
        g.search_error = None;
        g.resolved_by_id = true;
        g.mapping_note = Some(if idx == 0 {
            "Absolute numbering. First entry of the sequel chain".to_string()
        } else {
            format!("Absolute numbering. Episodes {lo} to {hi} through the sequel chain")
        });
        if idx + 1 < chain.len() || !ends {
            untick_unplaced(&mut g);
        }
        out.push(g);
    }
    if !leftovers.is_empty() {
        let mut g = group;
        g.files = leftovers;
        g.resolved_by_id = true;
        g.mapping_note = Some("Beyond the sequel chain. Kept as parsed".to_string());
        if untick_unplaced(&mut g) {
            g.low_confidence = true;
        }
        out.push(g);
    }
    out
}

#[cfg(test)]
mod absolute_tests {
    use super::*;
    use crate::services::manual_import::parse::TitleSource;
    use std::path::PathBuf;

    fn entry(id: i64, episodes: Option<i32>) -> AnimeEntry {
        AnimeEntry {
            id,
            id_mal: None,
            title_romaji: format!("T{id}"),
            title_english: String::new(),
            title_native: String::new(),
            cover_url: String::new(),
            format: "TV".into(),
            status: "FINISHED".into(),
            status_display: String::new(),
            episodes,
            season_year: None,
            source: "anilist".into(),
            average_score: None,
        }
    }

    fn file(ep: Option<i32>) -> CandidateFile {
        CandidateFile {
            path: PathBuf::from("x"),
            rel_path: "x".into(),
            file_name: "x.mkv".into(),
            size_bytes: 1,
            parsed_title: Some("Show".into()),
            title_source: TitleSource::Filename,
            season: None,
            episode: ep,
            year: None,
            group: None,
            quality_label: "Unknown".into(),
            selected: true,
            unticked_for: None,
            episode_count: 1,
            special: false,
            special_by_place: false,
            source_episode: None,
        }
    }

    #[test]
    fn routes_absolute_numbers_along_the_chain() {
        // JJK: S1 24, S2 23, S3 24.
        let chain = vec![entry(1, Some(24)), entry(2, Some(23)), entry(3, Some(24))];
        let files = vec![
            file(Some(10)),
            file(Some(55)),
            file(Some(30)),
            file(Some(200)),
            file(None),
        ];
        let (buckets, leftovers) = route_absolute(&files, &chain);
        assert_eq!(buckets.len(), 3);
        assert_eq!(buckets[0].0, 0);
        assert_eq!(buckets[0].1[0].episode, Some(10));
        assert_eq!(
            buckets[0].1[0].source_episode, None,
            "in range: no renumbering"
        );
        assert_eq!(buckets[1].0, 1);
        assert_eq!(
            (buckets[1].1[0].episode, buckets[1].1[0].source_episode),
            (Some(6), Some(30))
        );
        assert_eq!(buckets[2].0, 2);
        assert_eq!(
            (buckets[2].1[0].episode, buckets[2].1[0].source_episode),
            (Some(8), Some(55))
        );
        assert_eq!(
            leftovers.len(),
            2,
            "200 is past the chain; None has no number"
        );
    }

    #[test]
    fn the_chain_is_followed_past_an_entrys_extras_only() {
        let jjk = [entry(1, Some(24)), entry(2, Some(23)), entry(3, Some(24))];
        let reached = |last| entries_reached(last, &jjk);
        assert_eq!([24, 25, 27, 28].map(reached), [1, 1, 1, 2]);
        // Nor past the second season's, a hop on.
        assert_eq!([47, 48, 50, 51].map(reached), [2, 2, 2, 3]);
        assert_eq!(reached(200), 3);
        // A one-episode entry has no extras, and an airing one no end.
        let short = [entry(1, Some(1)), entry(2, None), entry(3, Some(12))];
        assert_eq!([1, 2, 99].map(|n| entries_reached(n, &short)), [1, 2, 2]);
    }

    #[test]
    fn the_last_entry_reached_keeps_its_extra() {
        let chain = [entry(1, Some(24)), entry(2, Some(23))];
        let files: Vec<_> = [24, 25, 47, 48].map(|n| file(Some(n))).into();
        let (buckets, leftovers) = route_absolute(&files, &chain);
        assert!(leftovers.is_empty());
        let numbers = |b: usize| -> Vec<_> { buckets[b].1.iter().map(|f| f.episode).collect() };
        assert_eq!(numbers(0), [Some(24)]);
        assert_eq!(numbers(1), [Some(1), Some(23), Some(24)]);
    }

    fn picked(files: Vec<CandidateFile>, entry: AnimeEntry) -> SeriesGroup {
        SeriesGroup {
            key: "show".into(),
            parsed_title: "Show".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "Show".into(),
            files,
            candidates: vec![entry],
            pick: Some(0),
            picked_by_hand: false,
            low_confidence: false,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        }
    }

    #[test]
    fn a_number_past_the_end_is_ticked_only_for_a_seasons_disc_release() {
        let ticks = |names: &[(&str, i32)], format: &str| -> Vec<bool> {
            let files = names
                .iter()
                .map(|(name, ep)| CandidateFile {
                    file_name: name.to_string(),
                    ..file(Some(*ep))
                })
                .collect();
            let mut show = entry(1, Some(24));
            show.format = format.into();
            let mut g = picked(files, show);
            untick_unplaced(&mut g);
            // Another pick ticks it again.
            for f in &g.files {
                let unticked = f.unticked_for.map(|u| (u.entry, u.why));
                assert_eq!(unticked, (!f.selected).then_some((1, Doubt::PastTheEnd)));
            }
            g.files.iter().map(|f| f.selected).collect()
        };
        let disc = [("Show - 24 [BD].mkv", 24), ("Show - 25 [BD].mkv", 25)];
        assert_eq!(ticks(&disc, "TV"), [true, true]);
        assert_eq!(ticks(&disc[1..], "TV"), [false], "the season is not here");
        assert_eq!(ticks(&disc, "MOVIE"), [true, false]);
        let plain = [("Show - 24.mkv", 24), ("Show - 25.mkv", 25)];
        assert_eq!(ticks(&plain, "TV"), [true, false]);
    }

    /// Without AniList nothing can follow a MAL match to its later seasons.
    #[test]
    fn a_mal_matchs_files_past_its_end_are_flagged_and_unticked() {
        let checked = |names: &[(&str, i32)], id: i64| {
            let files = names
                .iter()
                .map(|(name, ep)| CandidateFile {
                    file_name: name.to_string(),
                    ..file(Some(*ep))
                })
                .collect();
            let mut g = picked(files, entry(id, Some(12)));
            doubt_a_mal_match(&mut g);
            let ticks: Vec<bool> = g.files.iter().map(|f| f.selected).collect();
            (g.low_confidence, ticks)
        };
        let weekly = [("Show - 12.mkv", 12), ("Show - 32.mkv", 32)];
        assert_eq!(checked(&weekly, -7), (true, vec![true, false]));
        assert_eq!(checked(&weekly[..1], -7), (false, vec![true]));
        // The season's own disc extra, and what is too far on to be one.
        let disc = [
            ("Show - 12 [BD].mkv", 12),
            ("Show - 13 [BD].mkv", 13),
            ("Show - 25 [BD].mkv", 25),
        ];
        assert_eq!(checked(&disc[..2], -7), (false, vec![true, true]));
        assert_eq!(checked(&disc, -7), (true, vec![true, true, false]));
        // An AniList match goes through the resolvers instead.
        assert_eq!(checked(&weekly, 7), (false, vec![true, true]));
    }

    #[test]
    fn a_number_further_past_the_end_than_an_extra_is_one_to_check() {
        let runs_past = |eps: &[i32], format: &str, count| {
            let mut show = entry(1, count);
            show.format = format.into();
            let files = eps.iter().map(|n| file(Some(*n))).collect();
            runs_past_the_end(&picked(files, show))
        };
        assert!(runs_past(&[1, 32], "TV", Some(12)));
        assert!(!runs_past(&[1, 12, 15], "TV", Some(12)));
        assert!(!runs_past(&[32], "TV", None), "still airing");
        assert!(!runs_past(&[3], "MOVIE", Some(1)), "the third film");
        assert!(runs_past(&[2], "ONA", Some(1)));
    }

    #[test]
    fn a_season_counted_on_is_sure_only_when_all_of_it_is_here() {
        let run = |episodes: std::ops::RangeInclusive<i32>, count| {
            let files = episodes
                .map(|n| CandidateFile {
                    source_episode: Some(n + 24),
                    ..file(Some(n))
                })
                .collect();
            picked(files, entry(2, count))
        };
        assert!(!is_part_of_a_run(&run(1..=12, Some(12))));
        assert!(is_part_of_a_run(&run(1..=6, Some(12))));
        assert!(is_part_of_a_run(&run(1..=12, None)), "still airing");
        // The TMDB mapping's renumbering is no guess.
        let mut mapped = run(1..=6, Some(12));
        mapped.tmdb_season = Some(2);
        assert!(!is_part_of_a_run(&mapped));
        assert!(!is_part_of_a_run(&picked(
            vec![file(Some(3))],
            entry(1, Some(12))
        )));
    }

    #[test]
    fn airing_entry_is_open_ended() {
        let chain = vec![entry(1, Some(12)), entry(2, None)];
        let files = vec![file(Some(13)), file(Some(99))];
        let (buckets, leftovers) = route_absolute(&files, &chain);
        assert!(leftovers.is_empty());
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0].0, 1);
        let eps: Vec<Option<i32>> = buckets[0].1.iter().map(|f| f.episode).collect();
        assert_eq!(eps, vec![Some(1), Some(87)]);
    }

    #[tokio::test]
    async fn untouched_when_numbers_fit_or_a_season_is_known() {
        let mut g = SeriesGroup {
            key: "show".into(),
            parsed_title: "Show".into(),
            season: None,
            tmdb_season: None,
            year: None,
            query: "Show".into(),
            files: vec![file(Some(5))],
            candidates: vec![entry(1, Some(24))],
            pick: Some(0),
            picked_by_hand: false,
            low_confidence: false,
            search_error: None,
            skipped: false,
            existing: None,
            resolved_by_id: false,
            mapping_note: None,
            search_results: Vec::new(),
            monitor: crate::services::manual_import::DEFAULT_MONITOR.to_string(),
        };
        // Fits: no change, and no fetch (which would hit the network).
        let out = apply_absolute_numbering(g.clone()).await;
        assert_eq!(out.len(), 1);
        assert!(out[0].mapping_note.is_none());
        // `S00E55` is the show's 55th special, not a sequel's episode.
        let mut special = file(Some(55));
        special.special = true;
        special.special_by_place = true;
        g.files = vec![file(Some(5)), special];
        g.candidates[0].format = "ONA".into();
        let out = apply_absolute_numbering(g.clone()).await;
        assert_eq!(out.len(), 1);
        assert!(out[0].mapping_note.is_none());
        g.files = vec![file(Some(55))];
        g.tmdb_season = Some(1);
        let out = apply_absolute_numbering(g).await;
        assert!(
            out[0].mapping_note.is_none(),
            "season groups belong to the TMDB path"
        );
    }
}
