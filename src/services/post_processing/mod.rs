use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use sqlx::SqlitePool;

use crate::AppState;
use crate::models::grabbed_torrents::gate_key;
use crate::models::log::LogCategory;
use crate::models::{
    config, episode_tags, grabbed_torrents, local_metadata, metadata_cache, series,
};
use crate::process_wide::ProcessWide;
use crate::services::download_client::DownloadClient;
use crate::services::jellyfin::MetadataFiles;
use crate::services::library_root::media_root_is_there;
use crate::services::numbering::Numbering;
use crate::services::source::{self, SeriesContext};
use crate::services::{cour_tags, grab_narrowing, logger, media, naming, nfo, plexmatch};

mod artwork_copy;
pub mod client_cleanup;
pub(crate) mod client_paths;
mod cut_short;
pub mod extras;
mod film;
mod hashless;
mod import;
pub mod library_refuses;
mod library_use;
mod lost_pick;
pub(crate) mod other_files;
mod playable;
mod retire;
pub(crate) mod retried;
mod seed_rules;
pub(crate) mod single_entry;
mod state;
pub mod temp_sweep;
pub(crate) mod unlabeled;
mod unticked;

use artwork_copy::{copy_series_and_season_poster, copy_series_banner_and_backdrop};
pub use client_cleanup::{
    remove_stamped_source_paths, sweep_finished_seeds, sweep_finished_seeds_now,
};
pub(crate) use hashless::download_of as hashless_download;
use import::{ImportError, ImportOutcome, import_torrent};
pub(crate) use state::{
    ReleaseNames, claimed_ep_offset, fallback_ep_offset, folder_is_known, folder_read_whole,
    release_of_library_file,
};
pub use state::{grab_is_stale, scan_library_for_unclassified, scan_series_for_unclassified};

/// `grabbed_torrents.failure_reason` written by the stall timer: the grab
/// never became importable.
pub const IMPORT_STALLED_REASON: &str = "import_stalled";

/// Why a replacement is searched for, in the log lines.
const FAILED_DOWNLOAD: &str = "a failed download";

/// `grabbed_torrents.failure_reason` for a grab Ryokan chose itself
/// whose files were all refused at import because none was an upgrade
/// over the file already on disk (see `automatic_replacement_refusal`).
/// Not when the user's settings changed in between
/// (`ImportOutcome::NotAnUpgrade`).
pub const NOT_AN_UPGRADE_REASON: &str = "not_an_upgrade";

/// `grabbed_torrents.failure_reason` for a grab none of whose files could
/// be the episode, by what is in them (`playable`).
pub const UNUSABLE_FILE_REASON: &str = "unusable_file";

/// How long after boot (`AppState.start_time`) the stall timer stays
/// quiet, in seconds. `completed_seen_at` is wall-clock, so a grab stamped
/// before a long shutdown would read as stalled on the first tick, before
/// this process retried it once (a download mount that comes up after
/// Ryokan).
pub const IMPORT_STALL_BOOT_GRACE_SECS: i64 = 15 * 60;

/// One import pass at a time, held for all of it.
pub(crate) static POST_PROC_LOCK: ProcessWide<tokio::sync::Mutex<()>> =
    ProcessWide::new(|| tokio::sync::Mutex::new(()));

/// One gate per series, by [`gate_key`]: held open by each download imported
/// into the series' folder, shut by a deletion of that folder and by
/// Library Import while it places files there. The download and the
/// deletion never wait for it ([`files_into`], [`deletes_files_of`]):
/// an import works from the folder it found when it began, and would make
/// a deleted folder again for its sidecars. Library Import does
/// ([`library_import_into`]): each importer looks for the episode's file
/// and then places its own, so two at once would put one over the other.
type FolderGates = HashMap<(usize, i64), std::sync::Arc<tokio::sync::RwLock<()>>>;
static SERIES_FOLDER_GATES: LazyLock<std::sync::Mutex<FolderGates>> =
    LazyLock::new(Default::default);

fn series_folder_gate(db: &SqlitePool, series_id: i64) -> std::sync::Arc<tokio::sync::RwLock<()>> {
    SERIES_FOLDER_GATES
        .lock()
        .unwrap()
        .entry(gate_key(db, series_id))
        .or_default()
        .clone()
}

/// Claim the series' folder for an import, until the guard drops.
/// `None` while its files are being deleted or Library Import is placing
/// files there: the import does not begin.
fn files_into(db: &SqlitePool, series_id: i64) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
    series_folder_gate(db, series_id).try_read_owned().ok()
}

/// Claim the series' folder for deleting it, until the guard drops.
/// `None` while a download or Library Import is filing into it.
pub(crate) fn deletes_files_of(
    db: &SqlitePool,
    series_id: i64,
) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
    series_folder_gate(db, series_id).try_write_owned().ok()
}

/// Claim the series' folder for Library Import, until the guard drops. Waits
/// for a download being imported into it, and keeps the next one out from
/// the moment it is asked for: that download is imported by a later pass.
pub(crate) async fn library_import_into(
    db: &SqlitePool,
    series_id: i64,
) -> tokio::sync::OwnedRwLockWriteGuard<()> {
    series_folder_gate(db, series_id).write_owned().await
}

/// Serializes `scan_library_for_unclassified`: the supervised sweep awaits
/// it, a manual Run now `try_lock`s it and answers "busy".
pub static LIBRARY_CLASSIFY_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Whether a walked file's parsed episode is one this grab should import.
///
/// SAB's `storage` can be the parent complete folder, so the walk can
/// sweep in other jobs' episodes, which would be imported and replace
/// unrelated grabs. A batch, a routed file and a grab with no episode list
/// (older rows) accept any episode; otherwise `raw_ep_num` must be on the
/// grab's list.
pub(crate) fn grab_claims_episode(
    is_batch: bool,
    file_in_routes: bool,
    grab_episode_numbers: &[i32],
    raw_ep_num: i32,
) -> bool {
    is_batch
        || file_in_routes
        || grab_episode_numbers.is_empty()
        || grab_episode_numbers.contains(&raw_ep_num)
}

/// The library slot(s) one file lands in: the first episode as parsed from
/// the name, then the first and last after the route or cumulative offset.
/// A multi-episode file (`S01E05-E06`) spans `episode..=episode_last`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedEpisode {
    raw_episode: i32,
    episode: i32,
    episode_last: i32,
}

impl ResolvedEpisode {
    fn episodes(&self) -> std::ops::RangeInclusive<i32> {
        self.episode..=self.episode_last
    }

    /// The same span in the file name's own numbering.
    fn raw_episodes(&self) -> std::ops::RangeInclusive<i32> {
        self.raw_episode..=self.raw_episode + (self.episode_last - self.episode)
    }

    fn is_multi(&self) -> bool {
        self.episode_last > self.episode
    }

    /// `S01E05` / `S01E05-E06`, for log lines.
    fn slot_label(&self, season: i32) -> String {
        if self.episode_last > self.episode {
            format!(
                "S{:02}E{:02}-E{:02}",
                season, self.episode, self.episode_last
            )
        } else {
            format!("S{:02}E{:02}", season, self.episode)
        }
    }
}

/// `claimed` is the grab's episode list for this series, or `&[]` when
/// there is none to go by (a pack's preflight, a routed sibling), and
/// `episode_count` the series' known episode count (0 = unknown); see
/// [`claimed_ep_offset`]. Under a split part's numbering a bare `- 01`
/// resolves to episode 0, an error, so the file is skipped as an earlier
/// entry's.
fn resolve_episode(
    span: media::EpisodeSpan,
    route_offset: Option<i32>,
    numbering: Numbering,
    claimed: &[i32],
    episode_count: i32,
) -> Result<ResolvedEpisode, String> {
    if numbering.is_unread(&span) {
        return Err(format!(
            "its season number doesn't say which episode {} is",
            span.first
        ));
    }
    // A pack's route has one offset, and each later season of a show in one
    // entry its own (`cour_tags::later_season`).
    let counts_inside = |season| numbering.tag_prior(season).is_some_and(|prior| prior < 0);
    let route_offset = route_offset.filter(|_| !span.season.is_some_and(counts_inside));
    let episode_offset = route_offset.unwrap_or_else(|| match numbering.season_of(&span) {
        // A tag counts within its season, unless it names the TVDB season
        // the entry starts part-way into (`Numbering::tag_season`).
        Some(season) => numbering.file_offset(Some(season), span.first),
        None => claimed_ep_offset(span.first, numbering, claimed, episode_count),
    });
    let episode = span.first - episode_offset;
    if episode <= 0 {
        return Err(format!(
            "episode {} minus offset {} is non-positive",
            span.first, episode_offset
        ));
    }
    Ok(ResolvedEpisode {
        raw_episode: span.first,
        episode,
        episode_last: span.last - episode_offset,
    })
}

/// The offset a routed file is read with. A route to the grab's own series
/// under the absolute reading (the parent route auto-expand writes for a
/// split part) uses the series' numbering instead of the route's fixed
/// offset, so a tag counts as the coverage rows read it.
pub(crate) fn route_offset_for(
    route: Option<(i64, i32)>,
    grab_series_id: i64,
    numbering: Numbering,
) -> Option<i32> {
    let (series_id, offset) = route?;
    if series_id == grab_series_id
        && numbering.reading == crate::services::numbering::Reading::Absolute
    {
        None
    } else {
        Some(offset)
    }
}

/// The span a lone video with an unparseable name takes from the grab's
/// episode list, when the list is one file's worth: one episode, or a
/// contiguous run of at most `MAX_FILE_SPAN` (a title's `05-06`). A
/// pack's list says nothing about which of its episodes one unnumbered
/// file is (a pack narrowed to its opening, or to a bundled film), so
/// it gives none.
pub(crate) fn span_from_grab_episodes(episode_numbers: &[i32]) -> Option<media::EpisodeSpan> {
    let mut sorted: Vec<i32> = episode_numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let (first, last) = (*sorted.first()?, *sorted.last()?);
    let contiguous = sorted.windows(2).all(|w| w[1] == w[0] + 1);
    (contiguous && last - first < media::MAX_FILE_SPAN).then_some(media::EpisodeSpan {
        season: None,
        first,
        last,
        special: false,
        marked_season: None,
    })
}

/// A film or part word right before a number (`Movie 3`, `Part.2`).
pub(crate) static FILM_NUMBER: LazyLock<regex_lite::Regex> = LazyLock::new(|| {
    regex_lite::Regex::new(
        r"(?i)\b(?:movie|film|gekijouban|gekijoban|part|chapter)[\s._-]*(\d{1,2})\b",
    )
    .unwrap()
});

/// Whether a one-episode entry's lone video carries `number` as a film's
/// or part's: the entry's own part number when its titles name one
/// (`Part 2`'s `S09E02`), else a number right after a film or part word.
fn film_number_explained(series: &series::Series, file_name: &str, number: i32) -> bool {
    let titles = [
        series.title.as_str(),
        series.title_romaji.as_str(),
        series.title_english.as_str(),
    ];
    match crate::services::auto_search::part_number_of_titles(&titles) {
        Some(part) => number == part,
        None => counted_as_a_film(file_name, number),
    }
}

/// Whether `number` follows a film or part word in `file_name`.
fn counted_as_a_film(file_name: &str, number: i32) -> bool {
    FILM_NUMBER
        .captures_iter(file_name)
        .any(|caps| caps[1].parse() == Ok(number))
}

/// Resolved batch plan from [`validate_batch_episode_map`].
#[derive(Debug, Default)]
pub(crate) struct BatchPlan {
    /// File index → destination slot for every file the loop imports.
    pub(crate) slots: HashMap<usize, ResolvedEpisode>,
    /// File index → index of the higher-version sibling that won the
    /// same slot. The loop skips these with an info log.
    pub(crate) superseded: HashMap<usize, usize>,
    /// Files whose name marks a special (`OVA 01`, `SP1`) of a TV
    /// series. They compete for no slot and land in the Specials
    /// folder, so `01` and `OVA 01` in one pack never collide.
    pub(crate) specials: HashSet<usize>,
    /// File index → why the file is no episode of its target series
    /// although its name reads as one (another season's tag, a run
    /// past the series' last episode). The loop skips these with a
    /// warning and never reads them again on its own.
    pub(crate) skipped: HashMap<usize, &'static str>,
    /// Files in `slots` by their name, as a film's or a one-episode
    /// entry's own (`single_entry`).
    pub(crate) named_entries: HashSet<usize>,
}

/// What the preflight knows about a target series besides its
/// numbering and its names.
#[derive(Clone, Debug, Default)]
pub(crate) struct PackSeries {
    /// The series' final episode count (`series.episodes`), 0 when the
    /// provider gives none. Not the aired bound: a count that can be
    /// behind is no ceiling.
    pub(crate) episode_count: i32,
    /// [`first_season_only`].
    pub(crate) first_season_only: bool,
    /// The lowest and highest episode a pack's title names for its own
    /// series, in the title's numbers and the series' together
    /// ([`release_title_span`]). `None` for a sibling, or a title that
    /// names no episode.
    pub(crate) release_span: Option<(i32, i32)>,
    /// The pack's files as a film or one-episode entry's; `None` for a
    /// series with numbered episodes.
    pub(crate) single: Option<single_entry::SingleEntryFiles>,
    /// None of the pack's season tags can be read for this series
    /// (`cour_tags::numbering_for`), so no tagged file is filed. One season
    /// that can't be is the numbering's to say (`Numbering::is_unread`).
    pub(crate) unread_tags: bool,
}

/// How many files past a series' last episode a pack may hold before
/// they read as another entry's run. A disc release splits an episode
/// in two, or numbers a bundled OVA on (`13` after twelve); a
/// following season is a dozen.
pub(crate) const OVERFLOW_ALLOWANCE: usize = 3;

const SKIP_OTHER_SEASON: &str = "its name gives a later season, and this series is a first season";
const SKIP_ANOTHER_ENTRYS_SEASON: &str =
    "the download holds several seasons of the show, and this file is or may be from another one";
const SKIP_UNREAD_TAG: &str =
    "its season number doesn't say which of the series' episodes it is, or that it is one of them";
const SKIP_PAST_THE_END: &str =
    "it is one of a run numbered past the series' last episode, another entry's";
const SKIP_APART_FROM_RELEASE: &str =
    "it sits in a folder apart from the release's episodes and is numbered outside them";
const SKIP_ANOTHER_WORK: &str = "it has another name than the series and sits in a folder apart from an episode of the same number";

/// [`PackSeries::release_span`] for a pack grabbed for `row`: what its
/// title names, read in the title's own numbers and in the series', so
/// that a file read either way counts as inside.
pub(crate) fn release_title_span(title: &str, row: &series::Series) -> Option<(i32, i32)> {
    use crate::services::grab_commit::{GrabSeries, relative_title_episodes, series_anchors};
    let own: Vec<i32> = crate::services::release_title::parse(title)
        .for_series(&series_anchors(row))
        .episodes
        .into_iter()
        .collect();
    let relative = relative_title_episodes(title, &GrabSeries::from_row(row), None);
    let all = own.iter().chain(relative.iter()).filter(|n| **n > 0);
    Some((*all.clone().min()?, *all.max()?))
}
const SKIP_SIDE_SPECIAL: &str =
    "it sits in the release's folder of shorts and specials, and its name doesn't say which it is";
const SKIP_FILM: &str = "its name calls it a film of the show, not one of its episodes";
const SKIP_LABELED_AS_AN_EXTRA: &str =
    "its name calls it an extra, and another file is the episode it is numbered as";
const SKIP_NOT_THE_SINGLE_ENTRY: &str =
    "its name does not say it is this film or single episode, and the download holds others";

/// Whether the series can only be a first season: an offset worked out as
/// 0, no season in any of its names, no later TVDB season on record, and
/// TVDB's first season by the mappings (or, where they do not place it, no
/// prequel of any format). A file tagged for a later season (`S02E01`) is
/// then another season's, never filed over this one's episodes. Anything
/// less sure counts tags within their season.
///
/// The offset alone is not enough: it counts TV seasons, and a season can
/// follow a film (Made in Abyss: Retsujitsu no Ougonkyou is TVDB season 2).
pub(crate) async fn first_season_only(db: &sqlx::SqlitePool, row: &series::Series) -> bool {
    if row.cumulative_prior_episodes > 0 || row.tag_season().is_some_and(|tag| tag.season > 1) {
        return false;
    }
    if !matches!(
        series::absolute_offset_if_known(db, row.id).await,
        Ok(Some(0))
    ) {
        return false;
    }
    let alternates = row.alternate_title_list();
    let names_a_season = [&row.title, &row.title_romaji, &row.title_english]
        .into_iter()
        .chain(alternates.iter())
        .any(|name| crate::services::release_title::season_marker(name).is_some_and(|s| s > 1));
    if names_a_season {
        return false;
    }
    if matches!(series::tvdb_ids(db, row.id).await, Ok(Some((_, season))) if season > 1) {
        return false;
    }
    match crate::services::anibridge::resolve_tvdb(row.anilist_id, row.mal_id).await {
        Some((_, season)) if season > 0 => season == 1,
        // No regular season to go by.
        _ => !local_metadata::has_earlier_entry(db, row.anilist_id).await,
    }
}

/// Resolve every wanted video in a batch to its slot before the import
/// loop changes anything. The loop consumes this plan with the same route
/// and offset inputs, so validation and execution cannot drift apart.
///
/// Unparseable and non-positive files (NCOP, NCED, PV, menus) are left out
/// of the plan rather than failing it; the loop warns about them. A numbered
/// film beside a TV series' episodes is `skipped`, which keeps the download.
///
/// Two files on one slot are compared by release version: `E05` + `E05v2`
/// keeps the v2 and lists the v1 under `superseded`. A tie on version fails
/// the whole batch before any mutation, since importing either could
/// destroy the other. Except between an episode and a file whose name may
/// call it an extra (`- 18` and `- 18 Storyboards`): the episode lands and
/// the other is left where it is.
///
/// A multi-episode file takes every slot in its span and is superseded
/// whole when it loses any one, freeing its slots for lower-ranked files
/// (`05-06v2` beside `05` and `06v3` imports episode 5 from `05`). At equal
/// version a single beats a range (`OVA 01-02` beside `01` and `02` skips
/// the range). Only equal version and equal shape on one slot fail closed.
///
/// `tv_series` holds the target series whose AniList format is TV: only
/// for those does a special marker mean "special".
#[cfg(test)]
pub(crate) fn validate_batch_episode_map<N: Into<Numbering> + Copy>(
    files: &[(usize, i64, Option<i32>, N, String)],
    tv_series: &HashSet<i64>,
) -> Result<BatchPlan, String> {
    validate_batch_episode_map_with_anchors(files, tv_series, &HashMap::new(), &HashMap::new())
}

/// [`validate_batch_episode_map`] reading each file with its target
/// series' names (`anchors`), so a number the name holds is never a
/// file's episode (`Mob Psycho 100 (BD).mkv`), and with what else is
/// known of each series (`facts`; none for a series not listed).
///
/// A pack with a season that can't be read files the others only where it
/// would be filed without that being known. With its tags as they stand,
/// seasons that each count from 1 are refused as two files for one episode,
/// and leaving some of them out is no reason to take what is left.
pub(crate) fn validate_batch_episode_map_with_anchors<N: Into<Numbering> + Copy>(
    files: &[(usize, i64, Option<i32>, N, String)],
    tv_series: &HashSet<i64>,
    anchors: &HashMap<i64, crate::services::release_title::SeriesAnchors>,
    facts: &HashMap<i64, PackSeries>,
) -> Result<BatchPlan, String> {
    let plan = plan_batch(files, tv_series, anchors, facts, SeasonTags::AsRead)?;
    if plan.skipped.values().any(|why| *why == SKIP_UNREAD_TAG) {
        plan_batch(files, tv_series, anchors, facts, SeasonTags::AsTheyStand)?;
    }
    Ok(plan)
}

/// How [`plan_batch`] takes the season tags of the grab's own files.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SeasonTags {
    /// As this download was read (`cour_tags::numbering_for`).
    AsRead,
    /// As the series' releases are, with nothing known of how this one
    /// numbers its seasons. Other entries' are left out all the same.
    AsTheyStand,
}

fn plan_batch<N: Into<Numbering> + Copy>(
    files: &[(usize, i64, Option<i32>, N, String)],
    tv_series: &HashSet<i64>,
    anchors: &HashMap<i64, crate::services::release_title::SeriesAnchors>,
    facts: &HashMap<i64, PackSeries>,
    tags: SeasonTags,
) -> Result<BatchPlan, String> {
    struct Entry<'a> {
        file_idx: usize,
        series_id: i64,
        version: u32,
        single: bool,
        /// Its name may call it an extra of its episode (`- 18
        /// Storyboards`), which another file for that episode settles.
        labeled: bool,
        resolved: ResolvedEpisode,
        name: &'a str,
        folder: &'a Path,
    }
    /// A file whose name reads as an episode, before its number is
    /// resolved: the pack is read as a whole first.
    struct Named<'a> {
        file_idx: usize,
        series_id: i64,
        route_offset: Option<i32>,
        numbering: Numbering,
        span: media::EpisodeSpan,
        path: &'a str,
        name: &'a str,
        folder: &'a Path,
        lower: String,
    }
    let mut named: Vec<Named<'_>> = Vec::new();
    let mut specials: HashSet<usize> = HashSet::new();
    let mut skipped: HashMap<usize, &'static str> = HashMap::new();
    let mut named_entries: HashSet<usize> = HashSet::new();
    let no_anchors = crate::services::release_title::SeriesAnchors::default();

    for (file_idx, series_id, route_offset, numbering, name) in files {
        let filename = Path::new(name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(name);
        let lower = filename.to_lowercase();
        let in_specials_folder = media::path_names_specials(Path::new(name));
        let parsed = match anchors.get(series_id) {
            Some(names) => media::parse_episode_span_for(&lower, names),
            None => media::parse_episode_span(&lower),
        };
        // A special of a TV series takes no slot: the name says so (`OVA
        // 01`, a bare `- OVA`), or it sits in a `Specials/` subfolder and
        // its name is no extra. Discs keep creditless openings and endings
        // in `Specials/` too, and those must not take the OVA's `S00E01`.
        if tv_series.contains(series_id)
            && (parsed.is_some_and(|s| s.special)
                || (parsed.is_none() && media::has_special_marker(&lower))
                || (in_specials_folder
                    && !name_is_an_extra(name, anchors.get(series_id).unwrap_or(&no_anchors))))
        {
            specials.insert(*file_idx);
            continue;
        }
        // A pack's `Extras/` (menus, previews, PVs) takes no slot, whatever
        // the files are called there; a special in it was set aside above.
        if media::path_names_extras(name) {
            continue;
        }
        let single = facts.get(series_id).and_then(|f| f.single.as_ref());
        // The file named as the film is its one episode, whatever number
        // the name writes or leaves out.
        let the_entry = single.is_some_and(|s| s.entry == Some(*file_idx));
        if single.is_some_and(|s| s.others.contains(file_idx)) {
            skipped.insert(*file_idx, SKIP_NOT_THE_SINGLE_ENTRY);
            continue;
        }
        let parsed = if the_entry {
            named_entries.insert(*file_idx);
            Some(media::EpisodeSpan::single(None, 1))
        } else {
            parsed
        };
        let Some(span) = parsed else {
            // A film packed with the season is no extra of it: left out as
            // one, its only copy would go with the finished download.
            if tv_series.contains(series_id)
                && single.is_none()
                && numbers_a_film(name, anchors.get(series_id).unwrap_or(&no_anchors))
            {
                skipped.insert(*file_idx, SKIP_FILM);
            }
            continue;
        };
        // The numbers in a pack's `SP/` count its shorts.
        if !the_entry && tv_series.contains(series_id) && media::path_names_side_specials(name) {
            skipped.insert(*file_idx, SKIP_SIDE_SPECIAL);
            continue;
        }
        let read: Numbering = (*numbering).into();
        let (numbering, route_offset) = match tags {
            SeasonTags::AsRead => (read, *route_offset),
            // The route's offset is of this reading too.
            SeasonTags::AsTheyStand if read != read.of_the_series() => (read.of_the_series(), None),
            SeasonTags::AsTheyStand => (read, *route_offset),
        };
        // First, as only a season of the series' own can be unread and put
        // the pack to the second reading.
        if !the_entry && cour_tags::is_another_seasons(&numbering, name, &span) {
            skipped.insert(*file_idx, SKIP_ANOTHER_ENTRYS_SEASON);
            continue;
        }
        if numbering.is_unread(&span) {
            skipped.insert(*file_idx, SKIP_UNREAD_TAG);
            continue;
        }
        if span.season.or(span.marked_season).is_some()
            && route_offset.is_none()
            && tags == SeasonTags::AsRead
            && facts.get(series_id).is_some_and(|f| f.unread_tags)
        {
            skipped.insert(*file_idx, SKIP_UNREAD_TAG);
            continue;
        }
        // A later season's tag for a series that can only be a first
        // season (`first_season_only`): another season's episode, not
        // this series' (`S02E01` is no episode 1 here), unless this
        // download's numbering says where it falls.
        if span
            .season
            .is_some_and(|season| season > 1 && !numbering.tag_counts_on(season))
            && facts.get(series_id).is_some_and(|f| f.first_season_only)
        {
            skipped.insert(*file_idx, SKIP_OTHER_SEASON);
            continue;
        }
        named.push(Named {
            file_idx: *file_idx,
            series_id: *series_id,
            route_offset: if the_entry { Some(0) } else { route_offset },
            numbering,
            span,
            path: name.as_str(),
            name: filename,
            folder: Path::new(name.as_str())
                .parent()
                .unwrap_or_else(|| Path::new("")),
            lower,
        });
    }

    // A series whose bare numbers read either way, and a pack that
    // settles it. File by file a number past the offset is absolute, so a
    // sequel longer than everything before it (Mob Psycho 100 II's `01` to
    // `13` after twelve) would put `13` at episode 1 beside `01`. A pack
    // holding a number at or below the offset, every number of which is an
    // episode the series has, uses the series' own numbers. Without the
    // count the per-file reading stands.

    let reads_either = |n: &Named<'_>| {
        n.route_offset.is_none()
            && n.numbering.season_of(&n.span).is_none()
            && n.numbering.reading == crate::services::numbering::Reading::Either
            && n.numbering.offset > 0
            && n.span.first > 0
    };
    let mut own_numbered: HashSet<i64> = HashSet::new();
    for n in named.iter().filter(|n| reads_either(n)) {
        let count = facts.get(&n.series_id).map_or(0, |f| f.episode_count);
        let of_series = || {
            named
                .iter()
                .filter(|m| m.series_id == n.series_id && reads_either(m))
        };
        if count > 0
            && of_series().any(|m| m.span.first <= m.numbering.offset)
            && of_series().all(|m| m.span.last <= count)
        {
            own_numbered.insert(n.series_id);
        }
    }

    let mut entries: Vec<Entry<'_>> = Vec::new();
    for n in &named {
        let route_offset = if own_numbered.contains(&n.series_id) && reads_either(n) {
            Some(0)
        } else {
            n.route_offset
        };
        let Ok(resolved) = resolve_episode(n.span, route_offset, n.numbering, &[], 0) else {
            continue;
        };
        // No version token reads as v1 so `E05` + `E05v2` compare 1 vs 2.
        let version = media::parse_release_version(&n.lower).unwrap_or(1);
        let labeled = crate::services::release_title::parse(&n.lower).label_follows_number();
        entries.push(Entry {
            file_idx: n.file_idx,
            series_id: n.series_id,
            version,
            single: !resolved.is_multi(),
            labeled,
            resolved,
            name: n.name,
            folder: n.folder,
        });
    }

    // A first season's pack can hold the seasons after it, each counted
    // from 1 (`Show S2 - 01`, `Show III - 01`), and another work in a folder
    // of its own (`Mob Psycho Mini - S01E01` beside `Mob Psycho 100 - 01`).
    // Only for a first season: a later one's longer name leaves the first's
    // files looking like its own. The other work is told by its name, and
    // only where two files would tie on one slot and fail the pack, since a
    // file can carry a name the series' titles don't list, and where the
    // series' own files are the more: under an unlisted name they would be
    // the ones left. Both are looked for in the whole pack before either is
    // taken out.
    let mut not_its_own: HashMap<usize, &'static str> = HashMap::new();
    for (series_id, _) in facts
        .iter()
        .filter(|(_, f)| f.first_season_only && f.single.is_none())
    {
        let files: Vec<other_files::NamedFile<'_>> = named
            .iter()
            .filter(|n| n.series_id == *series_id)
            .filter(|n| !n.span.season.is_some_and(|s| n.numbering.tag_counts_on(s)))
            .map(|n| other_files::NamedFile {
                idx: n.file_idx,
                path: n.path,
                span: n.span,
            })
            .collect();
        for idx in other_files::later_season_files(&files) {
            not_its_own.insert(idx, SKIP_OTHER_SEASON);
        }

        let Some(names) = anchors.get(series_id) else {
            continue;
        };
        let (its_own, others): (Vec<_>, Vec<_>) = entries
            .iter()
            .filter(|e| e.series_id == *series_id)
            .filter_map(|e| Some((e, other_files::is_named_as(e.name, names)?)))
            .partition(|(_, own)| *own);
        let ties = |e: &Entry<'_>| {
            its_own.iter().any(|(own, _)| {
                own.version == e.version
                    && own.single == e.single
                    && own
                        .resolved
                        .episodes()
                        .any(|n| e.resolved.episodes().contains(&n))
            })
        };
        let in_folder = |folder: &Path| {
            entries
                .iter()
                .filter(|e| e.series_id == *series_id && e.folder == folder)
                .map(|e| e.file_idx)
                .collect::<Vec<_>>()
        };
        let other_folders: HashSet<&Path> = others
            .iter()
            .filter(|(e, _)| ties(e) && !its_own.iter().any(|(own, _)| own.folder == e.folder))
            .map(|(e, _)| e.folder)
            .collect();
        for files in other_folders.into_iter().map(in_folder) {
            if files.len() < its_own.len() {
                for idx in files {
                    not_its_own.entry(idx).or_insert(SKIP_ANOTHER_WORK);
                }
            }
        }
    }
    entries.retain(|e| !not_its_own.contains_key(&e.file_idx));
    skipped.extend(not_its_own);

    // A volume pack can carry another work in a folder of its own (a
    // disc's mini-anime `[09]`, `[10]` beside episodes `21-24`). Its
    // numbers would land on earlier episodes of this series and replace
    // them, so a file numbered outside what the title names, in a folder
    // that holds none of the episodes it does name, is left where it is.
    let inside = |e: &Entry<'_>| {
        facts
            .get(&e.series_id)
            .and_then(|f| f.release_span)
            .is_none_or(|(lo, hi)| {
                let run = lo..=hi;
                e.resolved.episodes().any(|ep| run.contains(&ep))
                    || e.resolved.raw_episodes().any(|ep| run.contains(&ep))
            })
    };
    let release_folders: HashSet<(i64, &Path)> = entries
        .iter()
        .filter(|e| inside(e))
        .map(|e| (e.series_id, e.folder))
        .collect();
    entries.retain(|e| {
        let apart = !inside(e)
            && release_folders.iter().any(|(id, _)| *id == e.series_id)
            && !release_folders.contains(&(e.series_id, e.folder));
        if apart {
            skipped.insert(e.file_idx, SKIP_APART_FROM_RELEASE);
        }
        !apart
    });

    // More than a few files past the series' last episode are another
    // entry's run (the next season, numbered on), not this series'
    // episodes. They are left where they are.
    let past_the_end = |e: &Entry<'_>| {
        facts
            .get(&e.series_id)
            .is_some_and(|f| f.episode_count > 0 && e.resolved.episode > f.episode_count)
    };
    let mut overflow: HashMap<i64, usize> = HashMap::new();
    for e in entries.iter().filter(|e| past_the_end(e)) {
        *overflow.entry(e.series_id).or_default() += 1;
    }
    entries.retain(|e| {
        let another_entrys = past_the_end(e)
            && overflow
                .get(&e.series_id)
                .is_some_and(|n| *n > OVERFLOW_ALLOWANCE);
        if another_entrys {
            skipped.insert(e.file_idx, SKIP_PAST_THE_END);
        }
        !another_entrys
    });

    // Strongest claim first: a file with no extra's label, then the
    // highest version, then a single-episode file over a multi-episode one,
    // then file order so the error below names the same pair on every run.
    // Each file in turn takes every slot it covers, or is superseded by
    // whichever earlier file already holds one of them; a superseded file
    // holds nothing, so what it covered stays open for the files after it.
    entries.sort_by(|a, b| {
        a.labeled
            .cmp(&b.labeled)
            .then(b.version.cmp(&a.version))
            .then(b.single.cmp(&a.single))
            .then(a.file_idx.cmp(&b.file_idx))
    });
    let mut plan = BatchPlan {
        specials,
        skipped,
        named_entries,
        ..BatchPlan::default()
    };
    let mut taken: HashMap<(i64, i32), usize> = HashMap::new();
    for i in 0..entries.len() {
        let e = &entries[i];
        let clash = e
            .resolved
            .episodes()
            .find_map(|ep| taken.get(&(e.series_id, ep)).map(|holder| (ep, *holder)));
        match clash {
            None => {
                for ep in e.resolved.episodes() {
                    taken.insert((e.series_id, ep), i);
                }
                plan.slots.insert(e.file_idx, e.resolved);
            }
            Some((episode, holder)) => {
                let h = &entries[holder];
                if e.labeled && !h.labeled {
                    plan.skipped.insert(e.file_idx, SKIP_LABELED_AS_AN_EXTRA);
                    continue;
                }
                if h.version == e.version && h.single == e.single {
                    return Err(format!(
                        "batch preflight mapped both '{}' and '{}' to series {} episode {}; no files were changed",
                        h.name, e.name, e.series_id, episode
                    ));
                }
                plan.superseded.insert(e.file_idx, h.file_idx);
            }
        }
    }

    Ok(plan)
}

/// Whether a download's file is a sample: it sits in a `Sample` folder,
/// or its name says so the way the picker reads it (the word at either
/// end, or after the episode number: `handlers::grab::file_extra_tags`).
pub(crate) fn is_sample_file(path: &str) -> bool {
    let in_sample_folder = Path::new(path).parent().is_some_and(|parent| {
        parent.components().any(|part| {
            part.as_os_str().to_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("sample") || s.eq_ignore_ascii_case("samples")
            })
        })
    });
    in_sample_folder
        || crate::handlers::grab::file_extra_tags(
            path,
            &crate::services::release_title::SeriesAnchors::default(),
        )
        .contains(&"sample")
}

/// Whether a download's file is an extra by its own name: an opening
/// or ending, creditless or not, a preview, a trailer, a menu. The
/// picker's reading (`handlers::grab::file_extra_tags`), so a file it
/// leaves unticked as an extra is one the import does not file as a
/// special either.
pub(crate) fn name_is_an_extra(
    path: &str,
    anchors: &crate::services::release_title::SeriesAnchors,
) -> bool {
    crate::handlers::grab::file_extra_tags(path, anchors)
        .iter()
        .any(|tag| matches!(*tag, "credits" | "promo"))
}

/// Whether the number in a download's file name is that of a film of the TV
/// series `anchors` names (`- Movie 01 - Title`), and the file no extra of
/// the film (`- Movie 01 PV`).
fn numbers_a_film(path: &str, anchors: &crate::services::release_title::SeriesAnchors) -> bool {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    crate::services::release_title::parse(base).numbers_a_film_of(anchors)
        && !name_is_an_extra(path, anchors)
}

/// Whether the number in a download's file name counts something else than
/// the episodes of the TV series `anchors` names: a disc's extras (`-
/// Interview 4`), or the shorts in the pack's `SP/` folder.
fn numbers_an_extra(path: &str, anchors: &crate::services::release_title::SeriesAnchors) -> bool {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    crate::services::release_title::parse(base).numbers_an_extra_of(anchors)
        || (anchors.name_a_tv_series()
            && media::path_names_side_specials(path)
            && media::parse_file_path(path).is_some())
}

/// Whether a file of the series named `OVA 01` is its episode 1. An unknown
/// format is not taken for an OVA entry's by what replaces or deletes.
pub(crate) fn specials_are_episodes(row: &series::Series) -> bool {
    !row.format.trim().is_empty() && !media::is_tv_format(&row.format)
}

/// Whether the episode the scan read off a library file's name may not be
/// the one in the file: another number of the name can be it as well (`Show -
/// 23 The Origin of Blind Obedience - 2`), or the number is the show's own,
/// a special's or an extra's. `false` says nothing of the show in the name.
pub(crate) fn episode_is_in_doubt(
    rel_path: &str,
    anchors: &crate::services::release_title::SeriesAnchors,
    specials_are_episodes: bool,
) -> bool {
    use crate::services::release_title::{self, ClaimRule};
    let base = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let lower = base.to_lowercase();
    let Some(scanned) = media::library_span(&lower, anchors) else {
        return true;
    };
    if (scanned.special && !specials_are_episodes) || name_is_an_extra(rel_path, anchors) {
        return true;
    }
    // A number the series' name holds (`Kaiju No. 8 - Mission Recon`).
    if media::parse_episode_span_for(&lower, anchors)
        .is_none_or(|named| (named.first, named.last) != (scanned.first, scanned.last))
    {
        return true;
    }
    let parsed = release_title::parse(base);
    let tagged = parsed
        .episodes
        .as_ref()
        .is_some_and(|claim| claim.rule == ClaimRule::Tag);
    !tagged && parsed.may_be_another_episode(anchors)
}

/// What the name of a library file the scan put in an episode's slot says
/// about it, for the list an import retires. The scan reads a name with no
/// knowledge of the series and decides a special by place only, which the
/// have-sets need (not knowing must not download again) and this list must
/// not take: beside a flat batch's `- 01`, `OVA 01`, `SP1`, `Picture Drama
/// 01`, `Recap 01` and `Show S2 - 01` all read as episode 1, and all of it
/// is deleted. `None` when the name does not say it is the episode;
/// `Some(Some(season))` when it does under a season marker other than 1
/// outside a tag, for the caller to judge by the series' own season. The
/// number itself is not compared with the slot: `own_season` may have read
/// it as counted on from the earlier entries. `any_name` for a file known to
/// be the series' under whatever name it has.
fn library_name_reading(
    rel_path: &str,
    anchors: &crate::services::release_title::SeriesAnchors,
    specials_are_episodes: bool,
    any_name: bool,
) -> Option<Option<i32>> {
    use crate::services::release_title::{self, ClaimRule};
    if episode_is_in_doubt(rel_path, anchors, specials_are_episodes) {
        return None;
    }
    let base = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let scanned = media::library_span(&base.to_lowercase(), anchors)?;
    // The name as written: a Roman season marker is upper case.
    let parsed = release_title::parse(base);
    match &parsed.episodes {
        // A tag's season is `own_season`'s to judge.
        Some(claim) if claim.rule == ClaimRule::Tag => return Some(None),
        Some(_) => {}
        // An unmarked number counts only right after the series' name.
        None if parsed.name_reading(anchors, scanned.first) != Some(Some(scanned.first)) => {
            return None;
        }
        None => {}
    }
    // Another entry's name around the same number (`Code Geass R2 - 01`
    // in Code Geass's folder). `One Piece 151 - 100 Million Man!` stays
    // beside its upgrade for it: `Digimon Adventure 02 - 5 Title` is the
    // same shape, and there 02 is another show's name.
    if !any_name
        && parsed
            .series_title
            .as_deref()
            .is_some_and(|name| !anchors.knows_every_word_of(name))
    {
        return None;
    }
    match parsed.seasons.numbers.as_slice() {
        [] | [1] => Some(None),
        [season] => Some(Some(*season)),
        _ => None,
    }
}

static RE_FIRST_SEASON_TAG: LazyLock<regex_lite::Regex> = LazyLock::new(|| {
    regex_lite::Regex::new(r"(?i)\bS0?1[ ._-]?(E\d)").expect("RE_FIRST_SEASON_TAG compiles")
});

/// A library file's name with the brackets of the series' own title taken
/// out, for the readers that end a name at a bracket: `Fate_stay night
/// [Heaven's Feel] II. lost butterfly - S01E01` read as the 2006 series'.
/// `None` unless one of the series' `titles` has brackets and is, letter for
/// letter, everything before the `S01` tag. In any other name they may hold
/// a group or say which other entry it is.
fn without_the_titles_brackets(titles: &[&str], rel_path: &str) -> Option<String> {
    let is_bracket = |c: char| "()[]{}（）［］｛｝【】〔〕〖〗".contains(c);
    // A file name can't hold every mark a title has.
    let letters = |text: &str| -> String {
        crate::services::release_title::fold(text)
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect()
    };
    let base = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let (name, rest) = base.split_at(RE_FIRST_SEASON_TAG.find(base)?.start());
    let is_the_name = |title: &&str| title.contains(is_bracket) && letters(title) == letters(name);
    (name.contains(is_bracket) && titles.iter().any(is_the_name))
        .then(|| name.replace(is_bracket, " ") + rest)
}

/// Whether a library file whose name says no season, or only the `S01` of
/// a tag, is the series' and not another entry's of its franchise:
/// `Youjo Senki - 02` in Youjo Senki II's folder is the first season's.
/// [`library_name_reading`] asks whether the series knows every word of
/// the name, which it does of the name of the season before it.
///
/// The name is judged as a release title is, against the franchise as it is
/// cached: the file stays when another entry fits it better or as well, or
/// when a name says nothing in a later season's folder. A season before that
/// is not cached yet is [`leaves_the_season_out`]'s to notice. A tag's `S01`
/// is no part of the question, since Ryokan and many groups write it on
/// every season.
fn name_is_the_series(
    franchise: Option<&crate::services::identify::Franchise>,
    rel_path: &str,
    later_season: bool,
) -> bool {
    use crate::services::identify::{Verdict, identify};
    let base = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let name = RE_FIRST_SEASON_TAG.replace(base, "$1");
    match franchise.map(|franchise| identify(franchise, &name)) {
        Some(Verdict::Target | Verdict::Spans) => true,
        Some(Verdict::Rival(_) | Verdict::Ambiguous { .. }) => false,
        Some(Verdict::Neither) | None => !later_season,
    }
}

/// Whether every Latin title of the series states a later season and the
/// file's name states none. The franchise can't be asked alone: until the
/// season before is cached, its name has no rival there.
fn leaves_the_season_out(row: &series::Series, rel_path: &str) -> bool {
    use crate::services::release_title::{named_season, parse};
    let later = |season: Option<i32>| season.is_some_and(|s| s > 1);
    let mut titles = [&row.title_romaji, &row.title_english]
        .into_iter()
        .filter(|t| !t.trim().is_empty())
        .peekable();
    if titles.peek().is_none() || !titles.all(|t| later(named_season(t))) {
        return false;
    }
    let parsed = parse(rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path));
    !later(parsed.series_title.as_deref().and_then(named_season))
        && !parsed.seasons.numbers.iter().any(|s| *s > 1)
}

/// The franchise of a library series, from its cached metadata.
pub(crate) async fn franchise_of(
    db: &sqlx::SqlitePool,
    row: &series::Series,
) -> Option<std::sync::Arc<crate::services::identify::Franchise>> {
    let cached = metadata_cache::get_by_series_id(db, row.id).await.ok()??;
    Some(
        crate::services::identify::load_franchise(
            db,
            &cached.detail,
            row.cumulative_prior_episodes,
            &row.alternate_title_list(),
        )
        .await,
    )
}

/// A series' library files split by their own names: those that say they
/// are the episode the scan reads them as ([`library_name_reading`]), under
/// no other season's marker or name, and the rest. A file Ryokan imported
/// for the series, or a person matched to it, is the series' whatever its
/// name says. `files` carry the series' own numbers
/// (`own_season::read_files`).
pub(crate) async fn split_by_own_name(
    db: &sqlx::SqlitePool,
    row: &series::Series,
    files: Vec<media::EpisodeFile>,
) -> (Vec<media::EpisodeFile>, Vec<media::EpisodeFile>) {
    use crate::services::own_season::{OwnSeason, Owner};
    let base_of = |path: &str| path.rsplit(['/', '\\']).next().unwrap_or(path).to_string();
    let anchors = crate::services::grab_commit::series_anchors(row);
    let titles = [
        row.title.as_str(),
        &row.title_romaji,
        &row.title_english,
        &row.title_native,
    ];
    let specials_are_episodes = specials_are_episodes(row);
    let imports = ReleaseNames::load(db, row.id).await;
    let read: Vec<(media::EpisodeFile, Option<Option<i32>>)> = files
        .into_iter()
        .map(|f| {
            let any_name = imports.picked_by_hand(&f);
            let reading =
                library_name_reading(&f.filename, &anchors, specials_are_episodes, any_name);
            (f, reading)
        })
        .collect();
    if read.iter().all(|(_, reading)| reading.is_none()) {
        return (Vec::new(), read.into_iter().map(|(f, _)| f).collect());
    }
    let season = OwnSeason::load(db, row.id).await;
    let franchise = franchise_of(db, row).await;
    let (named, others): (Vec<_>, Vec<_>) = read.into_iter().partition(|(f, reading)| {
        let as_read = Owner::Series {
            first: f.episode_number,
            last: f.episode_last,
        };
        match reading {
            // Counted on from the earlier entries: `own_season` has judged
            // the name and its marker with the number.
            Some(_)
                if media::library_span(&base_of(&f.filename).to_lowercase(), &anchors)
                    .is_some_and(|name| name.first != f.episode_number) =>
            {
                true
            }
            // A later season's tag or folder was judged with the scan.
            Some(None) if f.season_number.is_some_and(|season| season > 1) => true,
            Some(None) => {
                let is_the_series = |name: &str| {
                    !leaves_the_season_out(row, name)
                        && name_is_the_series(franchise.as_deref(), name, season.is_later())
                };
                imports.is_the_import(&f.filename, f.episode_number)
                    || imports.picked_by_hand(f)
                    || is_the_series(&f.filename)
                    || without_the_titles_brackets(&titles, &f.filename)
                        .is_some_and(|name| is_the_series(&name))
            }
            Some(Some(marked)) => {
                season.owner(Some(*marked), f.episode_number, f.episode_last) == as_read
            }
            None => false,
        }
    });
    let files_of = |read: Vec<(media::EpisodeFile, _)>| read.into_iter().map(|(f, _)| f).collect();
    (files_of(named), files_of(others))
}

/// Of the library files the scan puts in an episode's slot, the ones an
/// import of that episode may retire ([`split_by_own_name`]). The rest stay
/// in the folder beside the new file, each with a log line.
pub(crate) async fn files_to_retire(
    db: &sqlx::SqlitePool,
    log: LogCategory,
    row: &series::Series,
    files: Vec<media::EpisodeFile>,
    slot: &str,
) -> Vec<media::EpisodeFile> {
    let (named, others) = split_by_own_name(db, row, files).await;
    for f in &others {
        log_left_in_folder(db, log, row, f, slot, false).await;
    }
    named
}

/// Say that an import of `slot` left `file` where it is: for its name, or
/// because it is `unsure` which episode it is (`own_season::TakenNames`).
pub(crate) async fn log_left_in_folder(
    db: &sqlx::SqlitePool,
    log: LogCategory,
    row: &series::Series,
    file: &media::EpisodeFile,
    slot: &str,
    unsure: bool,
) {
    let why = if unsure {
        "it may not be this series'"
    } else {
        "its name does not say it is this series'"
    };
    logger::info(
        db,
        log,
        &format!(
            "Left '{}' in the folder of '{}': {why} {slot}",
            file.filename, row.title
        ),
        "",
    )
    .await;
}

pub(crate) fn requires_episode_map_preflight(is_batch: bool, video_file_count: usize) -> bool {
    is_batch || video_file_count > 1
}

/// Return the wanted video indices only when every one is complete. Unwanted
/// files are never imported, and a partially complete wanted batch waits rather
/// than committing a partial library state.
pub(crate) fn ready_wanted_video_indices(
    files: &[crate::services::download_client::DownloadFile],
) -> Result<Vec<usize>, String> {
    let wanted: Vec<(usize, &crate::services::download_client::DownloadFile)> = files
        .iter()
        .enumerate()
        .filter(|(_, file)| file.wanted && is_video_file(&file.name))
        .collect();
    if wanted.is_empty() {
        return Err("no wanted video files are visible yet".to_string());
    }
    let incomplete = wanted
        .iter()
        .filter(|(_, file)| file.progress < 1.0)
        .count();
    if incomplete > 0 {
        return Err(format!(
            "{} of {} wanted video files are incomplete",
            incomplete,
            wanted.len()
        ));
    }
    Ok(wanted.into_iter().map(|(idx, _)| idx).collect())
}

/// Validate an untrusted file name from a download client's file list
/// before joining it onto a trusted base. A torrent can name its files
/// anything: `Path::join` with an absolute path replaces the base, and
/// `..` walks out of it. Backslashes are refused outright because on Unix
/// `C:\Windows\foo` parses as one `Normal` component.
pub(crate) fn validate_relative_path_fragment(name: &str) -> Result<(), &'static str> {
    if name.is_empty() {
        return Err("empty path fragment");
    }
    if name.contains('\\') {
        return Err("contains backslash (windows-style path separator)");
    }
    for component in Path::new(name).components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => return Err("contains parent-dir component"),
            Component::RootDir => return Err("absolute path (starts with root)"),
            Component::Prefix(_) => return Err("contains windows path prefix"),
        }
    }
    Ok(())
}

pub(crate) fn is_video_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(
        Path::new(&lower)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or(""),
        "mkv" | "mp4" | "avi" | "wmv" | "webm" | "m4v" | "ts"
    )
}

/// What a finished usenet job left ([`usenet_job_files`]).
enum UsenetJobFiles {
    /// The videos of the job's own folder.
    Folder(Vec<crate::services::download_client::DownloadFile>),
    /// The job is this one video, in a folder that is not its own.
    LoneFile {
        folder: String,
        file: crate::services::download_client::DownloadFile,
    },
}

/// The files of a usenet job saved at `saved_at`, or `None` when nothing
/// is there.
fn usenet_job_files(saved_at: &Path) -> Option<UsenetJobFiles> {
    let meta = std::fs::metadata(saved_at).ok()?;
    if meta.is_dir() {
        return Some(UsenetJobFiles::Folder(walk_video_files(saved_at)));
    }
    let name = saved_at.file_name()?.to_str()?;
    Some(UsenetJobFiles::LoneFile {
        folder: saved_at.parent()?.to_str()?.to_string(),
        file: crate::services::download_client::DownloadFile {
            name: name.to_string(),
            size: meta.len() as i64,
            progress: 1.0,
            wanted: true,
        },
    })
}

/// The video files under `root` as `DownloadFile`s, names relative to
/// `root` (complete and wanted), for a usenet job: SAB's `get_files` only
/// answers for queue items, never for history. The depth cap keeps a
/// symlink loop from hanging the import.
pub(crate) fn walk_video_files(root: &Path) -> Vec<crate::services::download_client::DownloadFile> {
    const MAX_WALK_DEPTH: u32 = 4;
    let mut out = Vec::new();
    fn recurse(
        root: &Path,
        cur: &Path,
        depth: u32,
        max_depth: u32,
        out: &mut Vec<crate::services::download_client::DownloadFile>,
    ) {
        if depth > max_depth {
            return;
        }
        let Ok(entries) = std::fs::read_dir(cur) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };
            if metadata.is_dir() {
                recurse(root, &path, depth + 1, max_depth, out);
                continue;
            }
            if !metadata.is_file() {
                continue;
            }
            let Some(name_str) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_video_file(name_str) {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .ok()
                .and_then(|p| p.to_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| name_str.to_string());
            out.push(crate::services::download_client::DownloadFile {
                name: rel,
                size: metadata.len() as i64,
                progress: 1.0,
                wanted: true,
            });
        }
    }
    recurse(root, root, 0, MAX_WALK_DEPTH, &mut out);
    out
}

/// True when `a` and `b` are the same inode (a re-import onto an earlier
/// hardlink, or both paths naming one file). `fs::copy` onto itself
/// truncates the shared inode to zero bytes, destroying both the library
/// file and the client's seeding copy. Non-Unix falls back to path
/// equality.
#[cfg(unix)]
pub(crate) fn files_share_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(am), Ok(bm)) => am.dev() == bm.dev() && am.ino() == bm.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
pub(crate) fn files_share_inode(a: &Path, b: &Path) -> bool {
    a == b
}

/// Whether something has the name `path`, a link whose target is not there
/// included: a library can hold links to a drive that is offline, and
/// [`do_file_op`] would put the new file in the link's place. `exists`
/// follows the link and calls such a name free. Only "not found" is free.
pub(crate) fn name_is_taken(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether `path` is a link whose file can't be read now.
fn is_dead_link(path: &Path) -> bool {
    path.is_symlink() && std::fs::metadata(path).is_err()
}

/// The mode an import actually used, for its log line, given the error
/// that made [`do_file_op_reporting`] copy instead of link. `EXDEV` is
/// named in words (two filesystems or two Docker mounts); anything else,
/// such as `EPERM` from `fs.protected_hardlinks`, is quoted as reported.
pub(crate) fn mode_used(mode: &str, link_error: Option<&std::io::Error>) -> String {
    match link_error {
        Some(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            "copy (a hardlink wasn't possible: the download and the library are on different filesystems or Docker mounts)".to_string()
        }
        Some(e) => format!("copy (a hardlink wasn't possible: {e})"),
        None => mode.to_string(),
    }
}

/// Place `src` at `dst` by `mode`: hardlink (copy on failure), `copy`, or
/// `move` (rename, else copy and delete). A copy, in any mode, is staged
/// beside the destination and renamed into place ([`copy_staged`]). Runs
/// under `spawn_blocking`: a Blu-ray episode is 1 to 4 GB.
pub(crate) async fn do_file_op(mode: &str, src: &Path, dst: &Path) -> std::io::Result<()> {
    do_file_op_reporting(mode, src, dst).await.map(|_| ())
}

/// [`do_file_op`], also returning the `hard_link` error when the file
/// was copied because the link failed (`None` when nothing fell back),
/// for [`mode_used`].
pub(crate) async fn do_file_op_reporting(
    mode: &str,
    src: &Path,
    dst: &Path,
) -> std::io::Result<Option<std::io::Error>> {
    place_file(mode, src, dst, None).await
}

/// [`do_file_op_reporting`] for a destination in the library: missing
/// folders are made only below `media_root` ([`create_dirs_below`]), so a
/// share that drops mid-import is never made again on the local disk.
pub(crate) async fn do_file_op_below(
    media_root: &Path,
    mode: &str,
    src: &Path,
    dst: &Path,
) -> std::io::Result<Option<std::io::Error>> {
    place_file(mode, src, dst, Some(media_root.to_path_buf())).await
}

/// `create_dir_all(dir)` that makes nothing at or above `root`: with the
/// root gone the first folder fails with ENOENT. A missing media root is
/// an unmounted share ([`media_root_is_there`]). A `dir` outside `root` is
/// refused.
pub(crate) fn create_dirs_below(root: &Path, dir: &Path) -> std::io::Result<()> {
    let below = dir.strip_prefix(root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not inside {}", dir.display(), root.display()),
        )
    })?;
    let mut at = root.to_path_buf();
    for part in below.components() {
        at.push(part);
        match std::fs::create_dir(&at) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && at.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Asked before making a folder the user may have put inside the media
/// root (the recycle bin, the backup folder): refused while neither it nor
/// the root is there. A missing root is an unmounted share
/// (`library_root::media_root_is_there`), and making the folder with its parents would
/// make the root again on the wrong disk, where downloads would then be
/// imported.
pub(crate) fn may_make_folder(dir: &Path, media_root: &str) -> Result<(), String> {
    let root = media_root.trim();
    if dir.is_dir() || root.is_empty() || Path::new(root).is_dir() {
        return Ok(());
    }
    Err(format!(
        "{} is not there, and neither is the media root {root}",
        dir.display()
    ))
}

async fn place_file(
    mode: &str,
    src: &Path,
    dst: &Path,
    below: Option<PathBuf>,
) -> std::io::Result<Option<std::io::Error>> {
    let mode = mode.to_string();
    let src = src.to_path_buf();
    let dst = dst.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<Option<std::io::Error>> {
        if let Some(p) = dst.parent() {
            match &below {
                Some(root) => create_dirs_below(root, p)?,
                None => std::fs::create_dir_all(p)?,
            }
        }
        // A symlinked source is imported as the file it names: `hard_link`
        // and `rename` act on the link itself, whose relative target breaks
        // in its new folder. The callers' containment checks canonicalize
        // the same way, so the file that lands is the one they verified. A
        // dangling link fails here.
        let (src, link) =
            if std::fs::symlink_metadata(&src).is_ok_and(|m| m.file_type().is_symlink()) {
                (std::fs::canonicalize(&src)?, Some(src))
            } else {
                (src, None)
            };
        // Same bytes already: every mode must stop here. A self-overlapping
        // `fs::copy` truncates the shared inode, and move mode's
        // `remove_file(src)` would delete the only copy.
        if files_share_inode(&src, &dst) {
            return Ok(None);
        }
        match mode.as_str() {
            "move" if link.is_some() => {
                // Moving a link's target could take it from under whatever
                // else uses it (a seeding download). Link or copy it and
                // consume only the link.
                let link_error = link_or_copy(&src, &dst)?;
                if let Some(link) = link
                    && let Err(e) = std::fs::remove_file(&link)
                {
                    tracing::warn!(
                        target: "ryokan::post_processing",
                        src = %link.display(),
                        error = %e,
                        "removing the imported symlink failed; it remains at the source",
                    );
                }
                Ok(link_error)
            }
            "move" => {
                if std::fs::rename(&src, &dst).is_ok() {
                    return Ok(None);
                }
                // Cross-filesystem: a staged copy, then the source goes. A
                // failed remove leaves the file in both places, so warn.
                copy_staged(&src, &dst)?;
                if let Err(e) = std::fs::remove_file(&src) {
                    tracing::warn!(
                        target: "ryokan::post_processing",
                        src = %src.display(),
                        error = %e,
                        "post-copy remove_file failed; file remains at source AND destination",
                    );
                }
                Ok(None)
            }
            "copy" => {
                copy_staged(&src, &dst)?;
                Ok(None)
            }
            // "hardlink" (default).
            _ => link_or_copy(&src, &dst),
        }
    })
    .await
    .map_err(|e| std::io::Error::other(format!("join error: {}", e)))?
}

/// Hardlink, else a staged copy; returns the link error when it copied.
/// `hard_link` refuses an existing dst, so one is removed, or a re-import
/// would silently become a copy. Never for a src that isn't there: dst can
/// then be the only copy of it. The caller has already ruled out dst being
/// src's own inode. Blocking.
fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<Option<std::io::Error>> {
    if dst.exists() && std::fs::metadata(src)?.is_file() {
        let _ = std::fs::remove_file(dst);
    }
    match std::fs::hard_link(src, dst) {
        Ok(()) => Ok(None),
        Err(link_error) => {
            copy_staged(src, dst)?;
            Ok(Some(link_error))
        }
    }
}

/// The name a copy is written under until it is whole: beside the
/// destination, so the rename onto it never crosses a filesystem.
fn temp_sibling(dst: &Path) -> PathBuf {
    let mut tmp = dst.as_os_str().to_os_string();
    tmp.push(".ryokan-tmp");
    PathBuf::from(tmp)
}

/// Copy `src` to `dst` so that `dst` only ever names a whole file: the
/// bytes go to `<dst>.ryokan-tmp` and are renamed into place.
///
/// Every copy an import makes goes through here. A copy killed midway and
/// written in place would leave a truncated file under the episode's final
/// name for the media server and the next scan. Killed here, it leaves a
/// `.ryokan-tmp` no scanner reads, which the retry overwrites and
/// `temp_sweep` removes.
///
/// The rename replaces the name, not the bytes, so another hard link to
/// an old file at `dst` keeps its content. A file that was not at `dst`
/// when the copy began is not replaced (`AlreadyExists`): a copy takes
/// minutes, and the caller weighed the library before it. Blocking.
fn copy_staged(src: &Path, dst: &Path) -> std::io::Result<()> {
    let taken = || std::fs::symlink_metadata(dst).is_ok();
    let was_taken = taken();
    let tmp = temp_sibling(dst);
    let placed = std::fs::copy(src, &tmp).and_then(|_| {
        if !was_taken && taken() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "another file took this name while the copy was made",
            ));
        }
        std::fs::rename(&tmp, dst)
    });
    if placed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    placed
}

/// Whether `path` resolves (symlinks followed) to a regular file inside
/// `base`. A torrent can carry a symlink, and a `.srt` linking to the
/// database or the key file would otherwise be copied into the library,
/// where the media server serves it. A file that can't be resolved fails.
fn resolves_to_file_inside(path: &Path, base: &Path) -> bool {
    match (path.canonicalize(), base.canonicalize()) {
        (Ok(real), Ok(real_base)) => real.starts_with(&real_base) && real.is_file(),
        _ => false,
    }
}

/// `videos` without the ones an earlier pass filed
/// (`grabbed_torrents::FiledInPart`).
fn still_to_land<'a>(
    videos: &[(usize, &'a crate::services::download_client::DownloadFile)],
    landed: &std::collections::BTreeMap<usize, grabbed_torrents::LandedFile>,
) -> Vec<(usize, &'a crate::services::download_client::DownloadFile)> {
    videos
        .iter()
        .filter(|(file_idx, _)| !landed.contains_key(file_idx))
        .copied()
        .collect()
}

/// The sources [`probe_sources`] probes before the loop places its first
/// file: files with a slot in the batch plan that the grab claims by
/// either numbering (never narrower than the loop's claim). Strangers,
/// specials, superseded versions and a lone file are left to the loop.
pub(crate) fn planned_sources(
    base: &Path,
    video_files: &[(usize, &crate::services::download_client::DownloadFile)],
    plan: &BatchPlan,
    grab: &grabbed_torrents::GrabbedTorrent,
    routes_by_file: &HashMap<usize, (i64, i32)>,
) -> Vec<(usize, PathBuf)> {
    let claimed = |idx: usize, slot: &ResolvedEpisode| {
        slot.raw_episodes().chain(slot.episodes()).any(|n| {
            grab_claims_episode(
                grab.is_batch,
                routes_by_file.contains_key(&idx),
                &grab.episode_numbers,
                n,
            )
        })
    };
    video_files
        .iter()
        .filter(|(idx, _)| plan.slots.get(idx).is_some_and(|slot| claimed(*idx, slot)))
        .map(|(idx, file)| (*idx, base.join(&file.name)))
        .collect()
}

/// Probe `candidates` ([`planned_sources`]) where they sit, up to
/// `source_ffprobe::parallelism()` at once, keyed by file index. Only
/// files inside `source_base` are probed. Nothing is cached here; the
/// loop caches each probe under the landed file's path.
pub(crate) async fn probe_sources(
    source_base: &str,
    candidates: Vec<(usize, PathBuf)>,
) -> HashMap<usize, crate::services::source_ffprobe::Probe> {
    use futures_util::{StreamExt, stream};

    let base = PathBuf::from(source_base);
    let candidates = tokio::task::spawn_blocking(move || {
        candidates
            .into_iter()
            .filter(|(_, path)| resolves_to_file_inside(path, &base))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    stream::iter(candidates)
        .map(|(idx, path)| async move {
            (
                idx,
                crate::services::source_ffprobe::probe_uncached(&path).await,
            )
        })
        .buffer_unordered(crate::services::source_ffprobe::parallelism())
        .collect()
        .await
}

/// Where an upgrade lands before the swap: `.<basename>.ryokan-new` beside
/// `dest`, so the swap is an atomic rename. The leading dot is load-bearing:
/// `recycle::recycle`'s companion sweep takes every `<stem>.`-prefixed
/// sibling, and `<dest>.ryokan-new` would be swept away with the file it
/// replaces. Not a video extension, so scans ignore a crash leftover.
pub(crate) fn staging_path(dest: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(dest.file_name().unwrap_or_default());
    name.push(".ryokan-new");
    dest.with_file_name(name)
}

/// Undo a staged placement after the old file could not be retired.
/// Hardlink and copy modes still have the source, so the staged file is
/// removed. Move mode has consumed the source, so the staged file is moved
/// back; if that fails the log names it for recovery by hand.
pub(crate) async fn unstage_upgrade(db: &sqlx::SqlitePool, mode: &str, landing: &Path, src: &Path) {
    let outcome = if mode == "move" {
        do_file_op("move", landing, src).await
    } else {
        tokio::fs::remove_file(landing).await
    };
    if let Err(e) = outcome {
        logger::error(
            db,
            LogCategory::PostProcess,
            &format!(
                "Could not undo the staged upgrade file {}",
                landing.display()
            ),
            &e.to_string(),
        )
        .await;
    }
}

/// Folder under the series folder that holds its specials, the
/// `Season 0` of Kodi / Jellyfin / Plex. Not a template: every
/// scanner recognizes this name.
pub const SPECIALS_FOLDER: &str = "Specials";

/// What [`import_special_file`] did.
enum SpecialOutcome {
    /// It landed here.
    Imported(PathBuf),
    /// The destination already holds this file (the same inode, or a
    /// byte-identical copy from an earlier pass). Counts as done for
    /// the grab.
    AlreadyThere,
    /// The destination, given here, holds a different file. A special is
    /// never replaced (no quality row to judge an upgrade by), and the
    /// grab is not done: counting it imported would let client cleanup
    /// delete a download that never landed.
    Occupied(PathBuf),
    /// The same for a link whose file can't be reached (an offline drive).
    /// Nobody can tell whether it holds this special, so that says nothing
    /// against the release.
    DeadLink(PathBuf),
}

/// Read size for [`files_same_content`].
const CONTENT_COMPARE_CHUNK: u64 = 1 << 20;

/// True when both paths exist and hold the same bytes: the copy-mode twin
/// of `files_share_inode` for "already placed". Length alone is not
/// enough (a v2 fixing a subtitle typo can have the same size).
///
/// Compares lengths, then chunks, stopping at the first difference.
/// Different releases nearly always differ in the first chunk (mkvmerge
/// writes a random segment UID), so only a real copy is read to the end.
/// Any read error counts as different, which leaves the download in the
/// client. Blocking.
fn files_same_content(a: &Path, b: &Path) -> bool {
    use std::io::Read;

    let (Ok(am), Ok(bm)) = (std::fs::metadata(a), std::fs::metadata(b)) else {
        return false;
    };
    if am.len() != bm.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let mut ba = Vec::with_capacity(CONTENT_COMPARE_CHUNK as usize);
    let mut bb = Vec::with_capacity(CONTENT_COMPARE_CHUNK as usize);
    loop {
        ba.clear();
        bb.clear();
        let read_a = fa.by_ref().take(CONTENT_COMPARE_CHUNK).read_to_end(&mut ba);
        let read_b = fb.by_ref().take(CONTENT_COMPARE_CHUNK).read_to_end(&mut bb);
        match (read_a, read_b) {
            (Ok(_), Ok(_)) if ba != bb => return false,
            (Ok(0), Ok(0)) => return true,
            (Ok(_), Ok(_)) => {}
            _ => return false,
        }
    }
}

/// Place a special of a TV series (`OVA 01`, `SP1`) in the Specials
/// folder as `S00Exx`. No tag row and no history row: the file is not an
/// episode of the series. Two specials of one pass that render the same
/// name (`OVA 01` and `SP 01`) get the second suffixed with its source
/// stem, tracked in `taken`. An error comes with where the file was to go.
async fn import_special_file(
    state: &AppState,
    cfg: &config::Config,
    ctx: &SeriesImportCtx,
    src: &Path,
    filename_only: &str,
    span: media::EpisodeSpan,
    taken: &mut HashSet<PathBuf>,
) -> Result<SpecialOutcome, (PathBuf, std::io::Error)> {
    let media_root = PathBuf::from(&cfg.media_root);
    let specials_dir = media_root.join(&ctx.folder_name).join(SPECIALS_FOLDER);
    {
        let dir = specials_dir.clone();
        let root = media_root.clone();
        tokio::task::spawn_blocking(move || create_dirs_below(&root, &dir))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)))
            .map_err(|e| {
                let said = format!("could not create {}: {e}", specials_dir.display());
                (
                    specials_dir.join(filename_only),
                    std::io::Error::new(e.kind(), said),
                )
            })?;
    }
    let ext = Path::new(filename_only)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mkv");
    let mut name_ctx =
        episode_name_context(ctx, None, span.first, span.last, "", filename_only, ext);
    name_ctx.season_number = 0;
    name_ctx.episode_absolute = None;
    let name = naming::episode_file(&cfg.episode_file_format, &name_ctx);
    let mut dest = specials_dir.join(&name.file_name);
    if taken.contains(&dest) {
        let source_stem = Path::new(filename_only)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("special");
        dest = specials_dir.join(format!(
            "{} - {}.{}",
            name.stem,
            crate::services::media::sanitize_folder_name(source_stem),
            ext
        ));
    }
    if name_is_taken(&dest) {
        if files_share_inode(src, &dest) {
            taken.insert(dest);
            return Ok(SpecialOutcome::AlreadyThere);
        }
        let same_content = {
            let (a, b) = (src.to_path_buf(), dest.clone());
            tokio::task::spawn_blocking(move || files_same_content(&a, &b))
                .await
                .unwrap_or(false)
        };
        if same_content {
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Special {} of '{}' is already in the Specials folder; leaving it",
                    name_ctx.slot_label(),
                    ctx.series.title
                ),
                &dest.display().to_string(),
            )
            .await;
            taken.insert(dest);
            return Ok(SpecialOutcome::AlreadyThere);
        }
        if is_dead_link(&dest) {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Special {} of '{}' is in the Specials folder as a link to a file that can't be reached. The link is kept and the download stays in the client",
                    name_ctx.slot_label(),
                    ctx.series.title
                ),
                &format!("existing={} incoming={}", dest.display(), src.display()),
            )
            .await;
            return Ok(SpecialOutcome::DeadLink(dest));
        }
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Special {} of '{}' is already in the Specials folder as a different file; leaving both, the download stays in the client",
                name_ctx.slot_label(),
                ctx.series.title
            ),
            &format!("existing={} incoming={}", dest.display(), src.display()),
        )
        .await;
        return Ok(SpecialOutcome::Occupied(dest));
    }
    do_file_op_below(&media_root, &cfg.post_processing_mode, src, &dest)
        .await
        .map_err(|e| (dest.clone(), e))?;
    taken.insert(dest.clone());
    logger::info(
        &state.db,
        LogCategory::PostProcess,
        &format!(
            "Imported special {} of '{}' into the Specials folder",
            name_ctx.slot_label(),
            ctx.series.title
        ),
        &dest.display().to_string(),
    )
    .await;
    Ok(SpecialOutcome::Imported(dest))
}

/// Undoes what a grab wrote for episodes whose file on disk it was refused
/// to replace: its history rows fail, and a tag row it took over describes
/// that file again. A `completed` row still does and a pinned one is the
/// user's; both stay.
async fn give_back_episodes(
    state: &AppState,
    ctx: &SeriesImportCtx,
    torrent_name: &str,
    refused: &[i32],
) {
    let series_id = ctx.series.id;
    let _ =
        episode_tags::mark_grab_failed_for_episodes(&state.db, series_id, torrent_name, refused)
            .await;
    for ep in refused {
        let taken_over = ctx.existing_tags.get(ep).is_some_and(|t| {
            !t.manual_override && t.state != "completed" && t.release_title == torrent_name
        });
        // Only a row with nothing given back is rebuilt.
        if taken_over && !episode_tags::is_completed(&state.db, series_id, *ep).await {
            let _ = episode_tags::clear_episode_tag(&state.db, series_id, *ep).await;
            let _ =
                crate::handlers::library::crud::reclassify_on_disk_episode(state, series_id, *ep)
                    .await;
        }
    }
}

/// The release the file on disk for an episode came from: the newest
/// `completed` grab-history row that is not `incoming`'s. The tag row was
/// taken over at grab time and describes the incoming release.
async fn release_title_on_disk(
    db: &sqlx::SqlitePool,
    series_id: i64,
    episode: i32,
    incoming: &str,
) -> Option<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT release_title FROM episode_grab_history \
         WHERE series_id = ? AND episode_number = ? AND state = 'completed' \
           AND release_title != '' AND release_title != ? \
         ORDER BY grabbed_at DESC, id DESC LIMIT 1",
    )
    .bind(series_id)
    .bind(episode)
    .bind(incoming)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()
}

/// Why a grab Ryokan chose itself (`grabbed_torrents::is_automatic`), or a
/// pack its batch search found (`is_found_by_batch_search`), may not
/// replace the files on disk for the slot `src` resolves to, or `None`
/// when it may. [`source::judge_upgrade`] is asked again here because the
/// disk can have changed since the grab (a better release landed first),
/// and a search for a missing episode judges nothing.
///
/// Refused outright: Upgrades off for the series, or a pinned episode.
/// Otherwise the incoming file's classification (probe included) is
/// judged against each file it would retire, described by its tag row
/// when that is `completed`. A row the incoming grab took over describes
/// the wrong release, so the file is classified afresh under the title
/// its grab history names.
///
/// With the reason comes the file's resolution, `Unknown` when it was refused
/// unread.
#[allow(clippy::too_many_arguments)]
async fn automatic_replacement_refusal(
    state: &AppState,
    cfg: &config::Config,
    ctx: &SeriesImportCtx,
    grab: &grabbed_torrents::GrabbedTorrent,
    resolved: &ResolvedEpisode,
    existing: &[(PathBuf, media::EpisodeSpan)],
    src: &Path,
    source_name: &str,
    source_size: i64,
    probe: Option<crate::services::source_ffprobe::ProbeJson>,
) -> Option<(source::UpgradeRejection, source::Resolution)> {
    use crate::services::custom_formats::total_cf_score_for_release;
    use crate::services::release_title::release_fields;

    let unread = source::Resolution::Unknown;
    if !ctx.series.allow_upgrades {
        return Some((source::UpgradeRejection::SeriesUpgradesOff, unread));
    }
    let pinned = |ep: i32| {
        ctx.existing_tags
            .get(&ep)
            .is_some_and(|t| t.manual_override)
    };
    if resolved.episodes().any(pinned)
        || existing.iter().any(|(_, span)| span.episodes().any(pinned))
    {
        return Some((source::UpgradeRejection::Pinned, unread));
    }

    let policy = source::UpgradePolicy::from_config(cfg);
    let cfs = state.custom_formats.read().await.clone();
    let no_seadex_hashes: HashSet<String> = HashSet::new();
    let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);
    let series_context = || SeriesContext {
        status: &ctx.series.status,
        season_year: ctx.series.season_year,
        end_year: ctx.series.end_year,
    };

    let incoming = source::classify_post_download_with_probe(
        &state.db,
        src,
        Some(&series_root),
        &grab.torrent_name,
        Some(series_context()),
        grab.is_batch,
        probe,
    )
    .await;
    let incoming = source::with_cached_page(&state.db, incoming, &grab.hash).await;
    let mut incoming_group = release_fields(&grab.torrent_name).group;
    if incoming_group.is_empty() {
        incoming_group = release_fields(source_name).group;
    }
    // A pack's title seldom carries the `v2` one of its files does.
    let title_revision = media::parse_release_revision(&grab.torrent_name);
    let file_revision = media::parse_release_revision(source_name);
    let candidate = source::UpgradeCandidate {
        classification: &incoming,
        title: &grab.torrent_name,
        revision: if file_revision.is_newer_than(title_revision) {
            file_revision
        } else {
            title_revision
        },
        release_group: &incoming_group,
        cf_score: total_cf_score_for_release(
            &cfs,
            &incoming,
            &grab.torrent_name,
            &incoming_group,
            source_size,
            &grab.hash,
            &no_seadex_hashes,
        ),
    };

    let picked = grabbed_torrents::titles_picked_by_ryokan(&state.db, Some(ctx.series.id))
        .await
        .unwrap_or_default();
    for (path, span) in existing {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let stored = ctx.existing_tags.get(&span.first).filter(|t| {
            t.state == "completed" && (!t.source.is_empty() || !t.resolution.is_empty())
        });
        // The release the file came from; empty for a file from outside
        // Ryokan.
        let title = match stored {
            Some(tag) if tag.release_title != grab.torrent_name => tag.release_title.clone(),
            _ => release_title_on_disk(&state.db, ctx.series.id, span.first, &grab.torrent_name)
                .await
                .unwrap_or_default(),
        };
        let classification = match stored {
            Some(tag) => source::classification_from_stored_full(
                &tag.source,
                &tag.resolution,
                tag.is_remux,
                tag.is_bdmv,
                source::WebKind::from_str(&tag.web_kind),
                tag.classification_confidence,
                tag.needs_review,
                &tag.classification_evidence,
            ),
            None => {
                let classify_title = if title.is_empty() {
                    file_name
                } else {
                    title.as_str()
                };
                let is_batch = grabbed_torrents::get_is_batch_by_name(
                    &state.db,
                    ctx.series.id,
                    classify_title,
                )
                .await
                .unwrap_or(false);
                source::classify_post_download(
                    &state.db,
                    path,
                    Some(&series_root),
                    classify_title,
                    Some(series_context()),
                    is_batch,
                )
                .await
            }
        };
        // No release record: no group (so no revision upgrade), as
        // `upgrade::judge_release_for_episode` reads a file with no tag
        // row. A score only for a release Ryokan grabbed.
        let group = if title.is_empty() {
            String::new()
        } else {
            release_fields(&title).group
        };
        let size = tokio::fs::metadata(path)
            .await
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        let on_disk = source::ExistingFile {
            classification: &classification,
            release_title: &title,
            revision: media::parse_release_revision(if title.is_empty() {
                file_name
            } else {
                title.as_str()
            }),
            release_group: &group,
            cf_score: episode_tags::is_grabbed_release(&state.db, ctx.series.id, &title)
                .await
                .then(|| {
                    total_cf_score_for_release(
                        &cfs,
                        &classification,
                        &title,
                        &group,
                        size,
                        "",
                        &no_seadex_hashes,
                    )
                }),
            age_days: None,
            picked_by_ryokan: picked.contains(&(ctx.series.id, title.clone())),
            // The candidate is read from the file itself, not its title.
            fell_short: &[],
        };
        if let Err(rejection) = source::judge_upgrade(&policy, &on_disk, &candidate, false) {
            return Some((rejection, incoming.resolution));
        }
    }
    None
}

/// Whether an import that landed `landed` (series id, episode) replaced
/// all of `old`, so its torrent can leave the client. Every episode `old`
/// claims, on its own row and its routes, must be among the landed ones,
/// so a list claiming more than the torrent holds only ever keeps it. A
/// partial import is never replaced whole: its failed file exists only in
/// the download folder. Unreadable routes answer no.
async fn replaced_whole(
    db: &sqlx::SqlitePool,
    old: &grabbed_torrents::GrabbedTorrent,
    landed: &HashSet<(i64, i32)>,
) -> bool {
    if grabbed_torrents::import_mode(db, old.id).await.as_deref() == Some("partial") {
        return false;
    }
    let Ok(routes) = grabbed_torrents::get_series_routes(db, old.id).await else {
        return false;
    };
    let mut claimed: Vec<(i64, i32)> = old
        .episode_numbers
        .iter()
        .map(|n| (old.series_id, *n))
        .collect();
    for route in &routes {
        claimed.extend(route.episode_numbers.iter().map(|n| (route.series_id, *n)));
    }
    !claimed.is_empty() && claimed.iter().all(|slot| landed.contains(slot))
}

/// The naming template's values for a file. `tag` is the tag row that
/// describes it, when there is one: a special has no row of its own and
/// must not read the main run's.
fn episode_name_context(
    ctx: &SeriesImportCtx,
    tag: Option<&episode_tags::EpisodeQualityTag>,
    ep_num: i32,
    ep_last: i32,
    ep_title: &str,
    source_name: &str,
    ext: &str,
) -> naming::NameContext {
    let (resolution, source_label, group) = match tag {
        Some(t) if !t.source.is_empty() || !t.resolution.is_empty() => (
            if t.resolution.eq_ignore_ascii_case("unknown") {
                String::new()
            } else {
                t.resolution.clone()
            },
            naming::quality_source_label(&t.source, t.is_remux, &t.web_kind),
            t.release_group.clone(),
        ),
        _ => {
            let (resolution, source_label, name_group) = quality_from_name(source_name);
            let group = tag
                .map(|t| t.release_group.clone())
                .filter(|g| !g.is_empty())
                .unwrap_or(name_group);
            (resolution, source_label, group)
        }
    };
    let group = if group.is_empty() {
        crate::services::source_filename::classify_filename(source_name)
            .release_group
            .unwrap_or_default()
    } else {
        group
    };
    naming::NameContext {
        series_title: ctx.series_title.clone(),
        series_year: ctx.series.season_year,
        season_number: 1,
        episode_number: ep_num,
        episode_last: ep_last,
        episode_absolute: ctx.absolute_offset.map(|offset| offset + ep_num),
        episode_title: ep_title.to_string(),
        quality_resolution: resolution,
        quality_source: source_label,
        release_group: group,
        ext: ext.to_string(),
    }
}

/// Whether the episode template gives the library file `f` the very path it
/// has. That says which episode it is where the name alone reads as nothing
/// (`01 [1080p BluRay].mkv`). The quality can be any the template writes:
/// the file's tag may have changed since. The group could be any word, so it
/// has to be the one on record for the file: a `01 [Commentary].mkv`
/// somebody added is not the episode.
fn named_by_the_template(
    cfg: &config::Config,
    ctx: &SeriesImportCtx,
    names: &ReleaseNames,
    f: &media::EpisodeFile,
    title: &str,
) -> bool {
    let path = Path::new(&cfg.media_root)
        .join(&ctx.folder_name)
        .join(&f.filename);
    let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let (first, last) = (f.episode_number, f.episode_last);
    let mut name = episode_name_context(ctx, None, first, last, title, base, ext);
    name.release_group = names.group_of(f);
    naming::QUALITY_SOURCES.into_iter().any(|source| {
        name.quality_source = source.to_string();
        // The episode's title is often known only after the file landed.
        [title, ""].into_iter().any(|title| {
            name.episode_title = title.to_string();
            let given = naming::episode_file(&cfg.episode_file_format, &name).file_name;
            ctx.season_dir.join(given) == path
        })
    })
}

/// The naming tokens a file name alone gives (resolution, source label,
/// release group), each empty when the name doesn't say.
pub(crate) fn quality_from_name(source_name: &str) -> (String, String, String) {
    let c = source::classify_release_sync(source_name, None);
    let resolution = match c.resolution {
        crate::services::source::Resolution::Unknown => String::new(),
        r => r.as_str().to_string(),
    };
    let group = crate::services::source_filename::classify_filename(source_name)
        .release_group
        .unwrap_or_default();
    (
        resolution,
        naming::quality_source_label(c.source.as_str(), c.is_remux, c.web_kind.as_str()),
        group,
    )
}

struct SeriesImportCtx {
    series: series::Series,
    folder_name: String,
    series_title: String,
    season_dir: PathBuf,
    /// The offset once known (`series::absolute_offset_if_known`), for the
    /// `{episode.absolute}` naming token. `None` renders no absolute number.
    absolute_offset: Option<i32>,
    ep_meta: HashMap<i32, local_metadata::CachedEpisodeMetadata>,
    /// Cached detail for the NFOs (plot, genres, runtime). `None` writes
    /// the minimal series-row-only shape.
    cached_detail: Option<crate::services::anilist::AnimeDetail>,
    runtime_minutes: Option<i32>,
    /// `episode_quality_tags` for the series at import start. Read once:
    /// a pass writes each episode at most once, so no file depends on an
    /// earlier file's write.
    existing_tags: HashMap<i32, episode_tags::EpisodeQualityTag>,
    /// [`first_season_only`]: a file tagged for a later season is not
    /// this series' episode.
    first_season_only: bool,
}

impl SeriesImportCtx {
    /// The series' episode count in the order `monitoring::known_episodes`
    /// reads it (row, cached detail with its aired bound, episode map), so
    /// the import and the search agree. 0 when none knows.
    fn known_episode_count(&self) -> i32 {
        let plausible = |n: i32| crate::services::anilist::plausible_episode_count(n.into());
        self.series
            .episodes
            .and_then(plausible)
            .or_else(|| {
                self.cached_detail
                    .as_ref()
                    .and_then(|d| plausible(d.effective_episode_count()))
            })
            .or_else(|| self.ep_meta.keys().copied().filter_map(plausible).max())
            .unwrap_or(0)
    }
}

/// Why [`load_series_import_ctx`] has no context.
#[derive(Debug)]
enum CtxError {
    /// The season folder could not be made in the library.
    Library(library_refuses::Refusal),
    Other(String),
}

impl From<String> for CtxError {
    fn from(e: String) -> Self {
        Self::Other(e)
    }
}

impl std::fmt::Display for CtxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Library(refusal) => write!(f, "create season dir: {}", refusal.reason),
            Self::Other(e) => f.write_str(e),
        }
    }
}

/// Load the [`SeriesImportCtx`] for `series_id`: the row, its folder name
/// and season folder (created), and the cached metadata. Built once per
/// series of a routed batch.
async fn load_series_import_ctx(
    state: &AppState,
    cfg: &config::Config,
    series_id: i64,
) -> Result<SeriesImportCtx, CtxError> {
    let series = series::get_by_id(&state.db, series_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("series {} not found", series_id))?;

    // Empty or unusable (`.`, `..` from an old sanitizer): generate it
    // from the template, which can produce neither.
    let folder_name = if !media::usable_folder_name(&series.folder_name) {
        if nfo::best_title(&series).trim().is_empty() {
            return Err(CtxError::Other(format!(
                "series '{}' has no usable title for folder name",
                series.title
            )));
        }
        let generated = naming::series_folder(
            &cfg.series_folder_format,
            &cfg.title_language,
            &naming::SeriesNames::from_series(&series),
        );
        // The uniqueness rule a new row gets (`series::upsert`): a remake
        // shares its original's title, so the plain name can be another
        // series' folder.
        let generated =
            series::unique_series_folder(&state.db, generated, series.season_year, Some(series.id))
                .await
                .map_err(|e| e.to_string())?;
        let _ = series::update_folder(&state.db, series.id, &generated).await;
        generated
    } else {
        series.folder_name.clone()
    };

    // Follows `title_language` (NFO `<showtitle>`, file names). The folder
    // name is persisted once, so a later preference change renames nothing.
    let series_title = nfo::title_for_preference(&series, &cfg.title_language);
    let season_dir = Path::new(&cfg.media_root)
        .join(&folder_name)
        .join(naming::season_folder(
            &cfg.season_folder_format,
            &cfg.title_language,
            &naming::SeriesNames::from_series(&series),
            1,
        ));

    {
        let folder = season_dir.clone();
        let media_root = PathBuf::from(&cfg.media_root);
        tokio::task::spawn_blocking(move || {
            // Only folders below the media root are this import's to make.
            if !media_root.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("the media root {} is not there", media_root.display()),
                ));
            }
            create_dirs_below(&media_root, &folder)
        })
        .await
        .map_err(|e| format!("create season dir join: {}", e))?
        .map_err(|e| CtxError::Library(library_refuses::Refusal::of_folder(&season_dir, &e)))?;
    }

    let ep_meta = local_metadata::get_episode_map_for_series(&state.db, series.id)
        .await
        .unwrap_or_default();

    let cached_detail = metadata_cache::get_by_series_id(&state.db, series.id)
        .await
        .ok()
        .flatten()
        .map(|c| c.detail);
    let runtime_minutes = cached_detail.as_ref().and_then(|d| d.duration);

    let existing_tags = episode_tags::get_for_series(&state.db, series.id)
        .await
        .unwrap_or_default();
    let absolute_offset = series::absolute_offset_if_known(&state.db, series.id)
        .await
        .unwrap_or(None);
    let first_season_only = first_season_only(&state.db, &series).await;

    Ok(SeriesImportCtx {
        series,
        folder_name,
        series_title,
        season_dir,
        absolute_offset,
        ep_meta,
        cached_detail,
        runtime_minutes,
        existing_tags,
        first_season_only,
    })
}

/// Series-level sidecars for one series, as an import writes them:
/// artwork from the cache, then `tvshow.nfo` and `season.nfo` (or Plex's
/// `.plexmatch`, or neither, by `MetadataFiles`). Best effort: a missing
/// cached detail still writes the minimal NFO.
pub async fn write_series_sidecars(state: &AppState, series_id: i64) -> Result<(), String> {
    write_sidecars(state, series_id, false).await
}

/// The same files for a series that is already in the library, written
/// again after its metadata was refreshed (Refresh and scan, the
/// library's Refresh selected), so a show does not keep what an older
/// version wrote until its next import. Unlike an import's files:
///
/// - Nothing is created but the files themselves. A series with no
///   folder is left without one, and a library kept without season
///   folders gets no `season.nfo`.
/// - A file is written only when what it would say has changed, so a
///   refresh of a whole library does not make the media server read
///   every show again.
/// - Only over a file Ryokan wrote ([`nfo::is_ryokans`],
///   `plexmatch`'s marker): somebody's own `tvshow.nfo` stays.
/// - No artwork is copied. The NFO names the pictures that are in
///   the folder, as the import's does.
///
/// Not waited on by an import or a deletion of the same folder: `Ok` and
/// nothing written while the series' files are being deleted.
pub async fn refresh_series_sidecars(state: &AppState, series_id: i64) -> Result<(), String> {
    let Some(_folder) = files_into(&state.db, series_id) else {
        return Ok(());
    };
    write_sidecars(state, series_id, true).await
}

async fn write_sidecars(state: &AppState, series_id: i64, refresh: bool) -> Result<(), String> {
    let cfg = config::get_config(&state.db)
        .await
        .map_err(|e| format!("config read failed: {e}"))?
        .ok_or_else(|| "config row missing".to_string())?;
    // A refresh of a series with nowhere to write is no failure.
    if refresh
        && (cfg.media_root.trim().is_empty() || MetadataFiles::of(&cfg) == MetadataFiles::Off)
    {
        return Ok(());
    }
    if cfg.media_root.trim().is_empty() {
        return Err("media root is not set".to_string());
    }
    let series_row = series::get_by_id(&state.db, series_id)
        .await
        .map_err(|e| format!("series lookup failed: {e}"))?
        .ok_or_else(|| format!("series {series_id} not found"))?;
    // `.` / `..` would put the sidecars in the media root or above it.
    if !media::usable_folder_name(&series_row.folder_name) {
        if refresh {
            return Ok(());
        }
        return Err(format!("series {series_id} has no usable folder name"));
    }
    let cached_detail = metadata_cache::get_by_series_id(&state.db, series_id)
        .await
        .ok()
        .flatten()
        .map(|c| c.detail);

    let series_root = Path::new(cfg.media_root.trim()).join(&series_row.folder_name);
    // The folder the files went into (`load_series_import_ctx`, Library
    // Import's placement), not a fixed `Season 01` beside it.
    let season_dir = series_root.join(naming::season_folder(
        &cfg.season_folder_format,
        &cfg.title_language,
        &naming::SeriesNames::from_series(&series_row),
        1,
    ));
    if refresh {
        if !is_dir(&series_root).await {
            return Ok(());
        }
    } else {
        // Below the media root only: the sidecars of a series whose
        // library went away are not written onto the local disk.
        let season_dir = season_dir.clone();
        let media_root = PathBuf::from(cfg.media_root.trim());
        tokio::task::spawn_blocking(move || create_dirs_below(&media_root, &season_dir))
            .await
            .map_err(|e| format!("create season dir join: {e}"))?
            .map_err(|e| format!("create season dir: {e}"))?;
    }

    let poster_dest = series_root.join("poster.jpg");
    let season_poster_dest = season_dir.join("folder.jpg");
    let banner_dest = series_root.join("banner.jpg");
    let backdrop_dest = series_root.join("backdrop.jpg");
    let cover_source = cached_detail.as_ref().map(|d| d.cover_url.as_str());
    let banner_source = cached_detail.as_ref().map(|d| d.banner_url.as_str());

    let (poster_outcome, banner_outcome) = if refresh {
        (
            artwork_copy::PosterOutcome {
                series_root: is_file(&poster_dest).await,
                season_folder: is_file(&season_poster_dest).await,
            },
            artwork_copy::BannerOutcome {
                series_banner: is_file(&banner_dest).await,
                series_backdrop: is_file(&backdrop_dest).await,
            },
        )
    } else {
        (
            copy_series_and_season_poster(
                &state.db,
                series_id,
                cover_source,
                &poster_dest,
                &season_poster_dest,
            )
            .await,
            copy_series_banner_and_backdrop(
                &state.db,
                series_id,
                banner_source,
                &banner_dest,
                &backdrop_dest,
            )
            .await,
        )
    };

    if MetadataFiles::of(&cfg) != MetadataFiles::Nfo {
        plexmatch::sync(&state.db, &cfg, &series_row).await;
        return Ok(());
    }

    // A refresh stages `season.nfo` outside the library. The writer of
    // `tvshow.nfo` looks at the file that is there itself.
    let staging = if refresh {
        Some(Staging::new().map_err(|e| format!("staging folder: {e}"))?)
    } else {
        None
    };
    let lookup = nfo::series_lookup(
        &state.db,
        &series_row,
        cached_detail.as_ref(),
        cfg.media_root.trim(),
        &series_row.folder_name,
    )
    .await;
    nfo::write_series_nfo(
        &series_root.join("tvshow.nfo"),
        &series_row,
        cached_detail.as_ref(),
        &cfg.title_language,
        lookup,
        nfo::SeriesArt {
            poster: poster_outcome.series_root,
            banner: banner_outcome.series_banner,
            backdrop: banner_outcome.series_backdrop,
        },
    )
    .await
    .map_err(|e| format!("tvshow.nfo: {e}"))?;
    if refresh && !is_dir(&season_dir).await {
        return Ok(());
    }
    let season_nfo = season_dir.join("season.nfo");
    if !nfo::is_free_or_ryokans(&season_nfo, "season", &series_row).await {
        return Ok(());
    }
    let season_nfo = Sidecar::at(season_nfo, staging.as_ref());
    nfo::write_season_nfo(
        season_nfo.written_at(),
        1,
        &series_row,
        cached_detail.as_ref(),
        &cfg.title_language,
        poster_outcome.season_folder,
    )
    .await
    .map_err(|e| format!("season.nfo: {e}"))?;
    season_nfo
        .settle(|there| nfo::is_ryokans(there, "season", &series_row))
        .await
        .map_err(|e| format!("season.nfo: {e}"))?;
    Ok(())
}

async fn is_dir(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|m| m.is_dir())
}

async fn is_file(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok_and(|m| m.is_file())
}

/// A private folder outside the library (system temp, random name, mode
/// 0700, removed on drop) where a refresh stages files before it knows
/// whether they say anything new, so a refresh that changes nothing
/// touches no folder a media server watches.
struct Staging(PathBuf);

impl Staging {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "ryokan-sidecars-{}",
            hex::encode(rand::random::<[u8; 8]>())
        ));
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A file [`write_sidecars`] writes: straight to its place after an
/// import, or into [`Staging`] on a refresh, where [`Sidecar::settle`]
/// decides whether it takes the place.
struct Sidecar {
    dest: PathBuf,
    staged: Option<PathBuf>,
}

impl Sidecar {
    fn at(dest: PathBuf, staging: Option<&Staging>) -> Self {
        let staged = staging.map(|staging| staging.0.join(dest.file_name().unwrap_or_default()));
        Self { dest, staged }
    }

    fn written_at(&self) -> &Path {
        self.staged.as_deref().unwrap_or(&self.dest)
    }

    /// Put what was staged in place when it says something new and the
    /// file there is missing or Ryokan's (`ryokans`, asked of its bytes).
    /// Written as `<name>.ryokan-tmp` and renamed, so the media server
    /// never reads half an NFO.
    async fn settle(self, ryokans: impl FnOnce(&[u8]) -> bool) -> std::io::Result<()> {
        let Some(staged) = self.staged else {
            return Ok(());
        };
        let new = tokio::fs::read(&staged).await?;
        let write = match tokio::fs::read(&self.dest).await {
            Ok(there) => new != there && ryokans(&there),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
        if !write {
            return Ok(());
        }
        let mut name = self.dest.file_name().unwrap_or_default().to_os_string();
        name.push(".ryokan-tmp");
        let beside = self.dest.with_file_name(name);
        tokio::fs::write(&beside, &new).await?;
        let moved = tokio::fs::rename(&beside, &self.dest).await;
        if moved.is_err() {
            let _ = tokio::fs::remove_file(&beside).await;
        }
        moved
    }
}

/// Run one post-processing cycle. Called by the background task every minute.
pub async fn run_once(state: &AppState) {
    run_once_until(state, crate::services::shutdown::global()).await
}

/// [`run_once`] against a given stop state, so a test can ask for a
/// stop without stopping every other test in its process.
pub(crate) async fn run_once_until(state: &AppState, stop: &crate::services::shutdown::Shutdown) {
    let _guard = match POST_PROC_LOCK.try_lock() {
        Ok(g) => g,
        Err(_) => return, // already running
    };

    let cfg = match config::get_config(&state.db).await {
        Ok(Some(c)) => c,
        _ => return,
    };

    // Before the clients are listed: a pack narrowed here downloads and
    // imports only the series' files.
    grab_narrowing::settle_owed(state).await;

    // Post-processing off (or no media root): still mark finished
    // downloads complete, moving no files.
    if !cfg.post_processing_enabled || cfg.media_root.is_empty() {
        let _ = advance_state_without_import(state, &cfg, stop).await;
    } else {
        import_pending(state, cfg, stop).await;
    }
    // Last, so a grab whose download was just found gets its rules, and
    // before the finished-seed sweep that follows this pass.
    seed_rules::deliver_owed(state).await;
}

/// Import every pending grab its client has finished.
async fn import_pending(
    state: &AppState,
    cfg: config::Config,
    stop: &crate::services::shutdown::Shutdown,
) {
    let pending = match grabbed_torrents::get_all_pending(&state.db).await {
        Ok(p) => p,
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::PostProcess,
                "Failed to query pending grabs",
                &e.to_string(),
            )
            .await;
            return;
        }
    };

    if pending.is_empty() {
        return;
    }

    // Each grab is matched against the list of its own client
    // (`download_client_id`), each client listed once. A client that
    // fails to list leaves only its own grabs pending.
    use std::collections::HashSet;

    // Clear the client stamp of a pending grab whose client row is gone,
    // so it is looked for in the others. Before the fan-out, so it runs
    // even when every grab names a gone client. A disabled client keeps its
    // grabs' stamps: the download is still in it, and another client would
    // say "not here" and mark the grab removed. Such a grab waits until
    // its client is back in the pool.
    for grab in &pending {
        if let Some(id) = grab.download_client_id
            && state.client_by_id(id).await.is_none()
            && matches!(
                crate::models::download_clients::get_by_id(&state.db, id).await,
                Ok(None)
            )
        {
            let _ = grabbed_torrents::set_download_client(&state.db, grab.id, None).await;
        }
    }

    let mut needed_ids: HashSet<i64> = HashSet::new();
    // Re-read for the cleared stamps.
    let pending = match grabbed_torrents::get_all_pending(&state.db).await {
        Ok(p) => p,
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::PostProcess,
                "Failed to re-query pending grabs after orphan cleanup",
                &e.to_string(),
            )
            .await;
            return;
        }
    };
    // An unstamped grab is looked for in every client that could hold it
    // (`DownloadClientPool::could_hold`), not only the default: a client
    // that was deleted and added again still has its downloads.
    let pool = state.download_clients.read().await.clone();
    let candidates_of = |grab: &grabbed_torrents::GrabbedTorrent| match grab.download_client_id {
        Some(id) => vec![id],
        None => pool.could_hold(&grab.hash),
    };
    for grab in &pending {
        needed_ids.extend(candidates_of(grab));
    }
    if needed_ids.is_empty() {
        // No client in the pool for any grab.
        return;
    }

    // Per-client lists by hash. A client gone from the pool drops out and
    // its grabs wait for the next pass.
    let mut clients: HashMap<i64, std::sync::Arc<dyn DownloadClient>> = HashMap::new();
    let mut by_hash_per_client: HashMap<
        i64,
        HashMap<String, crate::services::download_client::DownloadItem>,
    > = HashMap::new();
    // Each client row's Download path; empty means no mapping.
    let mut download_path_per_client: HashMap<i64, String> = HashMap::new();
    // When each client's list was taken. The pass can run for minutes
    // after it (a pack copied across filesystems, ffprobe timeouts),
    // and "not in the list" is only as true as the list is recent.
    let mut listed_at: HashMap<i64, std::time::Instant> = HashMap::new();
    for id in needed_ids {
        let Some(client) = state.client_by_id(id).await else {
            tracing::debug!("post_processing: skipping client id {id} — no longer in pool");
            continue;
        };
        let path = crate::models::download_clients::get_by_id(&state.db, id)
            .await
            .ok()
            .flatten()
            .map(|r| r.download_path)
            .unwrap_or_default();
        download_path_per_client.insert(id, path);
        match client.list_scoped().await {
            Ok(torrents) => {
                let by_hash: HashMap<String, _> = torrents
                    .iter()
                    .map(|t| (t.hash.to_lowercase(), t.clone()))
                    .collect();
                by_hash_per_client.insert(id, by_hash);
                clients.insert(id, client);
                listed_at.insert(id, std::time::Instant::now());
            }
            Err(e) if crate::services::download_client::still_starting(&e) => {
                logger::info(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Waiting for download client id={id} to finish starting"),
                    &e,
                )
                .await;
            }
            Err(e) => {
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Failed to query download client id={id}"),
                    &e.to_string(),
                )
                .await;
                // Report a client that stopped answering (rate limited in
                // the emitter), or it goes unnoticed with nobody on the
                // Settings page.
                if let Ok(Some(row)) =
                    crate::models::download_clients::get_by_id(&state.db, id).await
                {
                    crate::services::notifications::emit_download_client_unreachable(
                        state,
                        id,
                        &row.kind,
                        &e.to_string(),
                    )
                    .await;
                }
            }
        }
    }

    if clients.is_empty() {
        return;
    }

    let mut any_imported = false;

    // Failed downloads to find another release for, by series: grabs that
    // fail in the same pass share one search, after the pass has seen
    // them all.
    let mut to_replace: std::collections::BTreeMap<i64, Vec<grabbed_torrents::GrabbedTorrent>> =
        std::collections::BTreeMap::new();
    let pass = crate::services::datetime::rfc3339(crate::services::datetime::now());
    for grab in &pending {
        // A stop waits for the download being imported and starts no
        // other. The unit is the download, not the file: a pack cut
        // between files has none of its bookkeeping done, and in move
        // mode the files that landed have lost their sources, so the
        // retry no longer finds them.
        let Some(_importing) = stop.begin(format!("importing {}", grab.torrent_name)) else {
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                "Import pass stopped",
                "Ryokan is shutting down; downloads not yet imported are picked up on the next start",
            )
            .await;
            break;
        };
        // Asked before the row is read, which has its episodes once this is
        // over.
        let awaits_metadata =
            crate::services::library_add::awaits_metadata(&state.db, grab.series_id);
        // Read the row again: since the pass began it may have been
        // cancelled, judged a misgrab, or had its episode list written
        // (`AheadGrab::sent`). Only a still-pending non-misgrab goes on.
        let mut grab = match grabbed_torrents::get_by_id(&state.db, grab.id).await {
            Ok(Some(row))
                if row.state == "pending" && row.verification.as_deref() != Some("misgrab") =>
            {
                row
            }
            _ => continue,
        };
        // An unstamped grab takes the first client that has its hash;
        // Ryokan never adds one download to two clients.
        let candidate_ids = candidates_of(&grab);
        // "Not there" is only known once every client it could be in has
        // answered. One that is down, or not set up again yet, may hold it.
        let all_listed =
            !candidate_ids.is_empty() && candidate_ids.iter().all(|cid| clients.contains_key(cid));
        // A grab recorded with no hash is found first (`hashless`); one
        // that cannot be told apart from the listed downloads waits.
        if grab.hash.is_empty() {
            if !all_listed {
                continue;
            }
            let listed: Vec<&crate::services::download_client::DownloadItem> = candidate_ids
                .iter()
                .filter_map(|cid| by_hash_per_client.get(cid))
                .flat_map(|items| items.values())
                .collect();
            let from_torrent_client = candidate_ids
                .iter()
                .filter_map(|cid| clients.get(cid))
                .all(|client| client.protocol() == "torrent");
            match hashless::look_for(state, &grab, &listed, from_torrent_client).await {
                hashless::Hashless::Is(hash) => grab.hash = hash,
                hashless::Hashless::MayBeThere => {
                    give_up_if_never_told_apart(state, &cfg, &grab).await;
                    continue;
                }
                hashless::Hashless::NotThere => {}
            }
        }
        let mut hit: Option<(
            i64,
            std::sync::Arc<dyn DownloadClient>,
            crate::services::download_client::DownloadItem,
        )> = None;
        for cid in &candidate_ids {
            let Some(client) = clients.get(cid).cloned() else {
                continue;
            };
            let Some(by_hash) = by_hash_per_client.get(cid) else {
                continue;
            };
            if !grab.hash.is_empty()
                && let Some(t) = by_hash.get(&grab.hash.to_lowercase())
            {
                hit = Some((*cid, client, t.clone()));
                break;
            }
        }
        // Found, so the row can name its client again: from here on only
        // that one's list and its Settings count for the grab.
        if let Some((id, _, _)) = &hit
            && grab.download_client_id.is_none()
        {
            let _ = grabbed_torrents::set_download_client(&state.db, grab.id, Some(*id)).await;
            grab.download_client_id = Some(*id);
        }
        // In the client but not among Ryokan's (`unlabeled`): imported, and
        // left alone otherwise.
        let elsewhere = hit.is_none();
        if elsewhere {
            if !all_listed {
                continue;
            }
            // Under a new id, the next pass finds it by that.
            let listed = candidate_ids
                .iter()
                .filter_map(|cid| by_hash_per_client.get(cid))
                .flat_map(|items| items.values());
            if retried::follow(&state.db, &grab, listed).await {
                continue;
            }
            let listed_at = candidate_ids
                .iter()
                .filter_map(|cid| listed_at.get(cid))
                .min()
                .copied();
            let could_have_it = candidate_ids
                .iter()
                .filter_map(|cid| Some((*cid, clients.get(cid)?.clone())))
                .collect::<Vec<_>>();
            let Some((id, item)) =
                find_or_end_missing(state, &grab, &could_have_it, listed_at).await
            else {
                continue;
            };
            // In this copy only. The row is not stamped for a client that
            // has the download as somebody else's.
            grab.download_client_id = Some(id);
            hit = clients.get(&id).map(|client| (id, client.clone(), item));
        } else if let Some((id, _, _)) = &hit
            && let Some(taken_at) = listed_at.get(id)
        {
            unlabeled::listed(&state.db, &grab, *taken_at).await;
        }
        let grab = &grab;
        let Some((grab_client_id, client, torrent)) = hit else {
            continue;
        };

        let torrent = &torrent;

        retried::remember(&state.db, grab, torrent).await;
        let _ = grabbed_torrents::set_whole_by(&state.db, grab.id, torrent.secs_left()).await;

        // It was whole when the library took a part of it. A move took those
        // files out from under its client, which can call it damaged since.
        let was_whole = if reports_failure(torrent) || !torrent.state_kind.is_complete() {
            match grabbed_torrents::filed_in_part(&state.db, grab.id).await {
                Ok(part) => part.is_some(),
                Err(_) => continue,
            }
        } else {
            false
        };

        if reports_failure(torrent) && !was_whole {
            if end_failed_download(state, grab, torrent, &pass).await {
                to_replace
                    .entry(grab.series_id)
                    .or_default()
                    .push(grab.clone());
            }
            continue;
        }

        if !elsewhere && lost_pick::send_again(&state.db, &*client, grab, torrent).await {
            continue;
        }

        if !torrent.state_kind.is_complete() && !was_whole {
            continue;
        }

        // The first tick that sees the grab complete starts the stall
        // clock (first writer wins).
        let _ = grabbed_torrents::stamp_completed_seen(&state.db, grab.id).await;

        // Stamp where the client left the download, before the import, so
        // it is recorded even if the import fails. Paths go through this
        // grab's own client row's Download path (`client_paths`).
        let path_map = client_paths::resolve(
            &torrent.save_path,
            &torrent.content_path,
            download_path_per_client
                .get(&grab_client_id)
                .map(|s| s.as_str())
                .unwrap_or(""),
            client.protocol() == "usenet",
        )
        .await;
        let client_path = path_map.apply(if !torrent.content_path.is_empty() {
            &torrent.content_path
        } else {
            &torrent.save_path
        });
        let local_save_path = path_map.apply(&torrent.save_path);
        let _ = grabbed_torrents::stamp_client_content_path(&state.db, grab.id, &client_path).await;

        // The series is being removed with its files, and the row goes with
        // it, or Library Import is placing files there: next pass.
        let Some(_filing) = files_into(&state.db, grab.series_id) else {
            continue;
        };
        // A move would take the files out from under a torrent that is not
        // Ryokan's to stop.
        let not_moved;
        let import_cfg = if elsewhere && cfg.post_processing_mode == "move" {
            not_moved = config::Config {
                post_processing_mode: "hardlink".to_string(),
                ..cfg.clone()
            };
            &not_moved
        } else {
            &cfg
        };
        // Held from when the import begins placing files until the outcome
        // is on the row, so a cancel cannot fall between
        // (`grabbed_torrents::begin_filing`).
        let mut filing = None;
        let outcome = if awaits_metadata {
            // Which episodes the files are is not known yet. That is no fault
            // of the release, so no stall.
            let _ = grabbed_torrents::restart_stall_clock(&state.db, grab.id).await;
            Ok(ImportOutcome::NotReady)
        } else if grabbed_torrents::is_narrowing_owed(&state.db, grab.id).await {
            // Which of the pack's files are the series' is not settled.
            Ok(ImportOutcome::NotReady)
        } else if let Some(refusal) = library_refuses::still_refuses(&state.db, &cfg, grab.id).await
        {
            Ok(ImportOutcome::LibraryRefuses {
                refusal,
                landed: false,
            })
        } else {
            let outcome = import_torrent(
                state,
                import_cfg,
                grab,
                &torrent.hash,
                &local_save_path,
                &client,
                &mut filing,
            )
            .await;
            if let Ok(ImportOutcome::LibraryRefuses { refusal, .. }) = &outcome {
                library_refuses::remember(grab.id, refusal, &cfg.media_root).await;
            }
            outcome
        };
        // The library going away before anything landed is a wait too.
        let outcome = match outcome {
            Ok(ImportOutcome::AllFailed { .. } | ImportOutcome::LibraryRefuses { .. }) | Err(_)
                if !media_root_is_there(&state.db, &cfg).await =>
            {
                Ok(ImportOutcome::NotReady)
            }
            outcome => outcome,
        };
        match outcome {
            Ok(ImportOutcome::Imported) => {
                any_imported = true;
                // State and mode in one write; nothing follows unless it
                // landed.
                if !record_import(state, grab, &import_cfg.post_processing_mode).await {
                    continue;
                }
                // The outcome is on the row; what follows asks the
                // client, and is not done under the grab's gate.
                drop(filing.take());
                // The list is what the grab claimed; the per-file lines
                // name what landed.
                logger::info(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Imported '{}'", grab.torrent_name),
                    &format!(
                        "series_id={} grab_episodes={:?}",
                        grab.series_id, grab.episode_numbers
                    ),
                )
                .await;
                if !elsewhere {
                    client_cleanup::remove_after_import(state, &cfg, grab, grab_client_id, &client)
                        .await;
                }
                // Tags completed in `import_torrent`, per routed series;
                // what the grab claimed and no file holds fails here.
                fail_grab_tags_not_on_disk(state, &cfg, grab).await;
            }
            Ok(ImportOutcome::PartiallyImported {
                failed_episodes,
                failed_specials,
                left,
            }) => {
                // Imported, with one summary log for what failed.
                any_imported = true;
                // "partial" keeps the row out of the finished-seed sweep
                // for good (the failed files exist only in the download).
                // Written with the state: as two writes, a stop between
                // them would leave a whole-looking import.
                if !record_import(state, grab, "partial").await {
                    continue;
                }
                drop(filing.take());
                if failed_episodes.is_empty() && failed_specials.is_empty() {
                    // Nothing failed; each file left was named above.
                    logger::info(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Imported '{}' without {} of its files. The download stays in the client.",
                            grab.torrent_name,
                            left.len()
                        ),
                        &format!("series_id={} left={:?}", grab.series_id, left),
                    )
                    .await;
                } else {
                    logger::error(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Partial import for '{}': {} failed",
                            grab.torrent_name,
                            what_failed(&failed_episodes, &failed_specials)
                        ),
                        &format!(
                            "series_id={} failed_episodes={:?} failed_specials={:?} left={:?}",
                            grab.series_id, failed_episodes, failed_specials, left
                        ),
                    )
                    .await;
                }
                // The failed episodes' `grabbed` rows fail; landed ones are
                // `completed` already.
                fail_grab_tags(state, grab).await;
            }
            Ok(ImportOutcome::AllFailed {
                failed_episodes,
                failed_specials,
                behind_dead_links,
            }) => {
                let blocklist = if behind_dead_links {
                    ". The library's links at their names lead nowhere, so the release is not on the blocklist"
                } else {
                    ""
                };
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import failed for '{}': every file errored",
                        grab.torrent_name
                    ),
                    &format!(
                        "series_id={} failed_episodes={:?} failed_specials={:?}{blocklist}",
                        grab.series_id, failed_episodes, failed_specials
                    ),
                )
                .await;
                let ended = if behind_dead_links {
                    grabbed_torrents::give_up_if_pending(&state.db, grab.id).await
                } else {
                    grabbed_torrents::mark_failed_if_pending(&state.db, grab.id, "").await
                };
                if ended.unwrap_or(false) {
                    fail_grab_tags(state, grab).await;
                }
            }
            Ok(ImportOutcome::NotAnUpgrade {
                refused_episodes,
                settings_changed,
                measured,
            }) => {
                // Failed with its own reason: the row is the blocklist
                // entry that keeps the automatic paths off the release.
                // Not after a change of settings: the entry would outlast
                // the user changing them back. A release taken again and
                // refused under the same settings does get one, so this
                // can't go round. The download stays in the client.
                let blocklist = if settings_changed {
                    "the upgrade settings changed after it was grabbed, so the release is not on the blocklist"
                } else {
                    "the release is on the blocklist"
                };
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import refused for '{}': not an upgrade over what is on disk",
                        grab.torrent_name
                    ),
                    &format!(
                        "series_id={} episodes={:?}; the files on disk were kept, the download stays in the client, and {blocklist}",
                        grab.series_id, refused_episodes
                    ),
                )
                .await;
                let ended = if settings_changed {
                    grabbed_torrents::give_up_if_pending(&state.db, grab.id).await
                } else {
                    grabbed_torrents::mark_failed_if_pending(
                        &state.db,
                        grab.id,
                        NOT_AN_UPGRADE_REASON,
                    )
                    .await
                };
                if ended.unwrap_or(false) {
                    if measured != source::Resolution::Unknown {
                        let _ =
                            grabbed_torrents::set_measured_resolution(&state.db, grab.id, measured)
                                .await;
                    }
                    fail_grab_tags(state, grab).await;
                }
            }
            Ok(ImportOutcome::Unusable { refused_episodes }) => {
                // Ends like the refusal above: on the blocklist, with the
                // download kept for a look at it.
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import refused for '{}': its files are not the episodes",
                        grab.torrent_name
                    ),
                    &format!(
                        "series_id={} episodes={:?}; the download stays in the client, and the release is on the blocklist",
                        grab.series_id, refused_episodes
                    ),
                )
                .await;
                if grabbed_torrents::mark_failed_if_pending(
                    &state.db,
                    grab.id,
                    UNUSABLE_FILE_REASON,
                )
                .await
                .unwrap_or(false)
                {
                    fail_grab_tags(state, grab).await;
                }
            }
            Ok(ImportOutcome::Ended) => {}
            Ok(ImportOutcome::ScriptAtWork { file }) => {
                // Not a stall: the release did nothing wrong, and a queue
                // of encodes can outlast the stall timer. The script's own
                // time limit ends the wait.
                let _ = grabbed_torrents::restart_stall_clock(&state.db, grab.id).await;
                if logger::first_in_window(
                    &format!("import-script-at-work:{}:{}", grab.id, grab.hash),
                    std::time::Duration::from_secs(6 * 3600),
                ) {
                    logger::info(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Import waiting for '{}': a custom script has not finished with the episode's current file",
                            grab.torrent_name
                        ),
                        &format!(
                            "file={}; it is imported once the script has ended. hash={}",
                            file.display(),
                            grab.hash
                        ),
                    )
                    .await;
                }
            }
            Ok(ImportOutcome::LibraryRefuses { refusal, landed }) => {
                any_imported |= landed;
                // The library's side, so no stall. A person has to see to
                // it, so it is told, once a day.
                let _ = grabbed_torrents::restart_stall_clock(&state.db, grab.id).await;
                if logger::first_in_window(
                    &format!(
                        "import-library-refuses:{}:{}:{}",
                        grab.id, grab.hash, grab.grabbed_at
                    ),
                    std::time::Duration::from_secs(24 * 3600),
                ) {
                    let why = refusal.why();
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("Import waiting for '{}': {why}", grab.torrent_name),
                        &format!(
                            "{}: {}; it is imported once that works. hash={}",
                            refusal.folder.display(),
                            refusal.reason,
                            grab.hash
                        ),
                    )
                    .await;
                    crate::services::notifications::emit_import_failed(
                        state,
                        grab.series_id,
                        grab.episode_numbers.first().copied(),
                        &grab.torrent_name,
                        &format!("{why}. The import waits and goes on once that is fixed"),
                    )
                    .await;
                }
            }
            Ok(ImportOutcome::CannotRetire { reason }) => {
                // The library's side again, so no stall: the wait ends when
                // the old file can go. A person has to see to that, so it is
                // told, once a day.
                let _ = grabbed_torrents::restart_stall_clock(&state.db, grab.id).await;
                if logger::first_in_window(
                    &format!("{}:told", retire::key(grab)),
                    std::time::Duration::from_secs(24 * 3600),
                ) {
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Import waiting for '{}': the file it replaces can't be moved out of the library",
                            grab.torrent_name
                        ),
                        &format!(
                            "{reason}; it is imported once that works. hash={}",
                            grab.hash
                        ),
                    )
                    .await;
                    crate::services::notifications::emit_import_failed(
                        state,
                        grab.series_id,
                        grab.episode_numbers.first().copied(),
                        &grab.torrent_name,
                        &format!(
                            "the file it replaces can't be moved out of the library ({reason}). The import waits and is tried again until it can"
                        ),
                    )
                    .await;
                }
            }
            Ok(ImportOutcome::NameTaken { file }) => {
                // The library's side too: only a person can say what that
                // file is.
                let _ = grabbed_torrents::restart_stall_clock(&state.db, grab.id).await;
                if logger::first_in_window(
                    &format!(
                        "import-name-taken:{}:{}:{}",
                        grab.id, grab.hash, grab.grabbed_at
                    ),
                    std::time::Duration::from_secs(24 * 3600),
                ) {
                    let file = file.display();
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Import waiting for '{}': another video has the name its file would get",
                            grab.torrent_name
                        ),
                        &format!(
                            "{file} is not known to be the same episode. It is imported once that file is renamed or deleted, or the episode file template changes. hash={}",
                            grab.hash
                        ),
                    )
                    .await;
                    crate::services::notifications::emit_import_failed(
                        state,
                        grab.series_id,
                        grab.episode_numbers.first().copied(),
                        &grab.torrent_name,
                        &format!(
                            "{file} in the library has the name its file would get, and is not known to be the same episode. The import waits until you rename or delete that file, or change the episode file template"
                        ),
                    )
                    .await;
                }
            }
            Ok(ImportOutcome::NotReady) => {
                // Stays pending; only the stall timer ends the wait.
                escalate_if_stalled(state, &cfg, grab).await;
            }
            Err(ImportError::Release(e)) => {
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Import failed for '{}'", grab.torrent_name),
                    &e,
                )
                .await;
                if grabbed_torrents::mark_failed_if_pending(&state.db, grab.id, "")
                    .await
                    .unwrap_or(false)
                {
                    fail_grab_tags(state, grab).await;
                    // The whole download, so no file of it was named yet.
                    crate::services::notifications::emit_import_failed(
                        state,
                        grab.series_id,
                        grab.episode_numbers.first().copied(),
                        &grab.torrent_name,
                        &e,
                    )
                    .await;
                }
            }
            Err(ImportError::NoAnswer(e)) => {
                // One lost answer (a client restarting, a timeout) must
                // not put a good release on the blocklist. The next pass
                // asks again, and the stall timer ends a wait for an
                // answer that never comes.
                if logger::first_in_window(
                    &format!("import-no-answer:{}:{}", grab.id, grab.hash),
                    std::time::Duration::from_secs(6 * 3600),
                ) {
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Import waiting for '{}': its files could not be read",
                            grab.torrent_name
                        ),
                        &format!("{e}; the next pass asks again. hash={}", grab.hash),
                    )
                    .await;
                }
                escalate_if_stalled(state, &cfg, grab).await;
            }
        }
    }

    if !stop.requested() {
        for grabs in to_replace.values() {
            crate::services::redownload::search_replacements(state, grabs, FAILED_DOWNLOAD).await;
        }
    }

    if any_imported && let Some(jellyfin) = state.jellyfin.read().await.as_ref() {
        if let Err(e) = jellyfin.refresh_library().await {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!("{} refresh failed after import", jellyfin.label()),
                &e,
            )
            .await;
        } else {
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!("Triggered {} library refresh", jellyfin.label()),
                "",
            )
            .await;
        }
    }
}

/// Write `imported` and the import's `mode` (the file mode, or `partial`)
/// in one statement (`grabbed_torrents::mark_imported_as`). False when the
/// row did not take it (logged); then nothing that follows an import is
/// done, least of all removal from the client.
async fn record_import(
    state: &AppState,
    grab: &grabbed_torrents::GrabbedTorrent,
    mode: &str,
) -> bool {
    match grabbed_torrents::mark_imported_as(&state.db, grab.id, mode).await {
        Ok(true) => true,
        Ok(false) => {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "'{}' was imported, but its grab is no longer waiting for one",
                    grab.torrent_name
                ),
                &format!(
                    "grab_id={}; the row was ended while its files were placed and is left as it is, and the download is left in the client",
                    grab.id
                ),
            )
            .await;
            false
        }
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Could not record the import of '{}'",
                    grab.torrent_name
                ),
                &format!(
                    "grab_id={}; {e}. The grab stays pending and the download stays in the client; the next pass tries again.",
                    grab.id
                ),
            )
            .await;
            false
        }
    }
}

/// `2 episode(s)`, `1 special(s)`, or both, for a partial import's log
/// line.
fn what_failed(episodes: &[i32], specials: &[String]) -> String {
    let counted = |n: usize, what: &str| format!("{n} {what}(s)");
    match (episodes.len(), specials.len()) {
        (e, 0) => counted(e, "episode"),
        (0, s) => counted(s, "special"),
        (e, s) => format!("{} and {}", counted(e, "episode"), counted(s, "special")),
    }
}

/// Fail the `grabbed` rows a failed grab wrote, for every series it fed
/// (`episode_tags::end_rows_of_grab`), or the episodes read as downloading
/// and no search takes them. Only rows still `grabbed` under this
/// release's title change.
async fn fail_grab_tags(state: &AppState, grab: &grabbed_torrents::GrabbedTorrent) {
    let _ = episode_tags::end_rows_of_grab(
        &state.db,
        grab.id,
        grab.series_id,
        &grab.torrent_name,
        episode_tags::GrabEnd::Failed,
    )
    .await;
}

/// A full import can still leave episodes its grab named but its download
/// did not hold (a short pack, a stranger skipped). End this release's
/// `grabbed` rows for them, for the grab's series and each routed sibling,
/// or they read as downloading for good. An episode no file in the series
/// folder holds fails. One with a file kept that file, which its row
/// describes again.
async fn fail_grab_tags_not_on_disk(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
) {
    let mut fed: Vec<i64> = grabbed_torrents::get_series_routes(&state.db, grab.id)
        .await
        .unwrap_or_default()
        .iter()
        .map(|route| route.series_id)
        .collect();
    fed.push(grab.series_id);
    fed.sort_unstable();
    fed.dedup();
    for series_id in fed {
        let Ok(claimed) =
            episode_tags::grabbed_episodes_for_release(&state.db, series_id, &grab.torrent_name)
                .await
        else {
            continue;
        };
        if claimed.is_empty() {
            continue;
        }
        let Ok(Some(series_row)) = series::get_by_id(&state.db, series_id).await else {
            continue;
        };
        let mut files = media::scan_series_folder(&cfg.media_root, &series_row.folder_name).await;
        media::read_by_names(
            &mut files,
            &crate::services::grab_commit::series_anchors(&series_row),
        );
        // An empty scan proves nothing: the read may have failed. The
        // library scan, which checks the folder was read whole, settles it.
        if files.is_empty() {
            continue;
        }
        let total = i64::from(series_row.episodes.unwrap_or(0));
        let files =
            crate::services::own_season::read_files(&state.db, series_id, total, files).await;
        // A film is one episode. The pack's other numbers (`Films 1-3`) are
        // the films beside it, and none of them is missing here.
        let (not_missing, missing): (Vec<i32>, Vec<i32>) = claimed.into_iter().partition(|ep| {
            files.held().any(|f| f.holds(*ep)) || *ep > 1 && single_entry::has_one_slot(&series_row)
        });
        if !not_missing.is_empty() {
            let _ = episode_tags::clear_grab_rows_for_removal(
                &state.db,
                series_id,
                &grab.torrent_name,
                Some(&not_missing),
            )
            .await;
        }
        if missing.is_empty() {
            continue;
        }
        let _ = episode_tags::mark_grab_failed_for_episodes(
            &state.db,
            series_id,
            &grab.torrent_name,
            &missing,
        )
        .await;
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Imported '{}' without {} episode(s) the grab named",
                grab.torrent_name,
                missing.len()
            ),
            &format!(
                "series_id={} missing_episodes={:?}; the download did not hold them",
                series_id, missing
            ),
        )
        .await;
    }
}

/// The stall timer: fail a grab the client has reported complete for
/// longer than `cfg.import_stall_hours` while every tick came back
/// `NotReady` (a download folder Ryokan cannot see, a release of extras).
/// Failed with [`IMPORT_STALLED_REASON`], it is the blocklist entry, and
/// its tags fail so the series page stops showing "Importing".
///
/// Measured from `completed_seen_at`, never `grabbed_at`: a slow download
/// is not a stall. `0` hours retries forever. Quiet for
/// [`IMPORT_STALL_BOOT_GRACE_SECS`] after boot, and time with the media
/// root missing does not count.
async fn escalate_if_stalled(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
) {
    if cfg.import_stall_hours <= 0 {
        return;
    }
    // An unmounted library says nothing about the release. The clock
    // starts over once the folder is back.
    if !media_root_is_there(&state.db, cfg).await {
        let _ = grabbed_torrents::restart_stall_clock(&state.db, grab.id).await;
        return;
    }
    let uptime_secs = (crate::services::datetime::now() - state.start_time).whole_seconds();
    if uptime_secs < IMPORT_STALL_BOOT_GRACE_SECS {
        return;
    }
    let Some(seen) = grabbed_torrents::completed_seen_at(&state.db, grab.id).await else {
        return;
    };
    let Some(age_secs) = state::sqlite_age_secs(&seen) else {
        return;
    };
    if age_secs <= cfg.import_stall_hours.saturating_mul(3600) {
        return;
    }
    // A grab this very tick judged a misgrab also comes back NotReady;
    // the misgrab sweep removes and blocklists it with its own reason.
    if grabbed_torrents::get_verification(&state.db, grab.id)
        .await
        .as_deref()
        == Some("misgrab")
    {
        return;
    }
    let stuck_hours = age_secs / 3600;
    match grabbed_torrents::mark_failed_if_pending(&state.db, grab.id, IMPORT_STALLED_REASON).await
    {
        Ok(true) => {}
        // No longer pending: not this function's to fail.
        Ok(false) => return,
        Err(e) => {
            logger::error(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Failed to mark stalled import '{}' failed",
                    grab.torrent_name
                ),
                &e.to_string(),
            )
            .await;
            return;
        }
    }
    // After the write, so the line is true and fires once.
    logger::warn(
        &state.db,
        LogCategory::PostProcess,
        &format!(
            "Import gave up on '{}': complete for {}h with no importable video files",
            grab.torrent_name, stuck_hours
        ),
        &format!(
            "series_id={} hash={} completed_seen_at={} limit_hours={}; marked failed and blocklisted, remove it from Downloads > Blocklist to allow it again",
            grab.series_id, grab.hash, seen, cfg.import_stall_hours
        ),
    )
    .await;
    fail_grab_tags(state, grab).await;
    crate::services::notifications::emit_import_failed(
        state,
        grab.series_id,
        grab.episode_numbers.first().copied(),
        &grab.torrent_name,
        &format!(
            "complete in the download client for {stuck_hours}h with no importable video files"
        ),
    )
    .await;
}

/// End the wait for a grab with no hash that cannot be told apart from
/// the listed downloads (`Hashless::MayBeThere`). Nothing else ends it:
/// it never reaches the stall clock.
///
/// Once older than `cfg.import_stall_hours` (`0` keeps waiting; the boot
/// grace applies), it ends like a download that is gone: `removed`, its
/// rows cleared, so the episode is searched again. Nothing is deleted in
/// the client (which download is unknown) and nothing is blocklisted.
async fn give_up_if_never_told_apart(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
) {
    if cfg.import_stall_hours <= 0 {
        return;
    }
    let uptime_secs = (crate::services::datetime::now() - state.start_time).whole_seconds();
    if uptime_secs < IMPORT_STALL_BOOT_GRACE_SECS {
        return;
    }
    let Some(age_secs) = state::sqlite_age_secs(&grab.grabbed_at) else {
        return;
    };
    if age_secs <= cfg.import_stall_hours.saturating_mul(3600) {
        return;
    }
    if !grabbed_torrents::mark_removed_if_pending(&state.db, grab.id)
        .await
        .unwrap_or(false)
    {
        return;
    }
    logger::warn(
        &state.db,
        LogCategory::PostProcess,
        &format!(
            "Gave up on '{}': after {}h Ryokan still cannot tell which download it is",
            grab.torrent_name,
            age_secs / 3600
        ),
        &format!(
            "The indexer gave no info-hash and no download in the client could be matched to the grab. Nothing was removed from the download client and the release is not blocklisted; the episode can be searched again. series_id={} grab_id={} limit_hours={}",
            grab.series_id, grab.id, cfg.import_stall_hours
        ),
    )
    .await;
    let _ = episode_tags::end_rows_of_grab(
        &state.db,
        grab.id,
        grab.series_id,
        &grab.torrent_name,
        episode_tags::GrabEnd::Removed,
    )
    .await;
}

/// The client's own setting that may have taken a grab's download, gone
/// from the list the client gave at `listed_at` (unix seconds). A seeding
/// limit takes only a finished torrent, so it is not named for one last
/// seen with nothing coming in, or with too much left to be done by then.
/// SABnzbd gives no size for a queued job to tell that by, so its setting
/// always is.
pub(crate) async fn why_gone(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    grab_id: i64,
    listed_at: i64,
) -> Option<String> {
    if client.protocol() != "usenet"
        && !grabbed_torrents::may_have_been_whole(db, grab_id, listed_at).await
    {
        return None;
    }
    client.settings_warning().await
}

/// A grab that no list has: found under another category or label in one
/// of `clients`, all it could be in, which is the answer with that client's
/// id, or ended. One over a minute old that they say they don't have was
/// removed there, or never arrived. Not one whose client's entry was just
/// deleted (`may_get_its_client_back`).
///
/// The minute counts up to `listed_at`, when the list was taken, not to
/// now: a slow pass would otherwise mark a fresh grab removed while it
/// downloaded (its row is written before the client is asked). A grab whose
/// client has yet to answer is left alone (`grabbed_torrents::end_if_gone`).
/// Tags are cleared only when the write landed.
async fn find_or_end_missing(
    state: &AppState,
    grab: &grabbed_torrents::GrabbedTorrent,
    clients: &[(i64, std::sync::Arc<dyn DownloadClient>)],
    listed_at: Option<std::time::Instant>,
) -> Option<(i64, crate::services::download_client::DownloadItem)> {
    let listing_age_secs = listed_at.map_or(0, |taken| taken.elapsed().as_secs() as i64);
    let listed_at_unix = crate::services::datetime::now_unix() - listing_age_secs;
    let stale_when_listed =
        state::sqlite_age_secs(&grab.grabbed_at).is_some_and(|age| age - listing_age_secs > 60);
    if !stale_when_listed {
        return None;
    }
    match unlabeled::ask(&state.db, clients, grab).await {
        unlabeled::Missing::Elsewhere(id, item) => return Some((id, *item)),
        unlabeled::Missing::Wait => return None,
        unlabeled::Missing::Gone => {}
    }
    if grabbed_torrents::may_get_its_client_back(&state.db, grab.id).await
        || !grabbed_torrents::end_if_gone(&state.db, grab)
            .await
            .unwrap_or(false)
    {
        return None;
    }
    // Only this grab's rows, never by episode number.
    let _ = episode_tags::end_rows_of_grab(
        &state.db,
        grab.id,
        grab.series_id,
        &grab.torrent_name,
        episode_tags::GrabEnd::Removed,
    )
    .await;
    // Last: the client may be slow to answer.
    let mut detail = "Marking as removed (not found in client)".to_string();
    if let Some(id) = grab.download_client_id
        && let Some(client) = state.client_by_id(id).await
        && let Some(warning) = why_gone(&state.db, &*client, grab.id, listed_at_unix).await
    {
        detail = format!("{detail}. {warning}");
    }
    logger::warn(
        &state.db,
        LogCategory::PostProcess,
        &format!("Item removed from download client: '{}'", grab.torrent_name),
        &detail,
    )
    .await;
    None
}

/// Whether the client reports the download as failed, or as never got from
/// the indexer.
fn reports_failure(torrent: &crate::services::download_client::DownloadItem) -> bool {
    torrent.state_kind.is_errored()
        || torrent.state_kind == crate::services::download_client::DownloadItemState::NotFetched
}

/// End a grab whose download [`reports_failure`]: the grab fails with a
/// reason, its episodes no longer read as downloading, and the item leaves
/// the client. Unlike an import failure, a replacement is searched for:
/// true when one may be, by the caller at the end of its pass, so that a
/// series' failed grabs go in one search. `pass` is when that pass began.
async fn end_failed_download(
    state: &AppState,
    grab: &grabbed_torrents::GrabbedTorrent,
    torrent: &crate::services::download_client::DownloadItem,
    pass: &str,
) -> bool {
    // The item is removed with its data, so the stall timer's boot grace
    // applies (a download disk mounting after the client).
    let uptime_secs = (crate::services::datetime::now() - state.start_time).whole_seconds();
    if uptime_secs < IMPORT_STALL_BOOT_GRACE_SECS {
        logger::debug(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Item in error state, waiting out the boot grace: '{}'",
                grab.torrent_name
            ),
            &format!(
                "state={} kind={:?} uptime_secs={}",
                torrent.state, torrent.state_kind, uptime_secs
            ),
        )
        .await;
        return false;
    }
    // Ended the same way as a failed download, but off the blocklist.
    let not_fetched =
        torrent.state_kind == crate::services::download_client::DownloadItemState::NotFetched;
    let ended = if not_fetched {
        grabbed_torrents::mark_not_fetched_if_pending(&state.db, grab.id).await
    } else {
        grabbed_torrents::mark_failed_if_pending(
            &state.db,
            grab.id,
            crate::services::redownload::CLIENT_ERROR_REASON,
        )
        .await
    };
    // What follows happens only when this write landed.
    if !ended.unwrap_or(false) {
        return false;
    }
    let _ = grabbed_torrents::stamp_failed_in(&state.db, grab.id, pass).await;
    let (message, reason) = if not_fetched {
        (
            format!(
                "The download client could not get '{}' from the indexer",
                grab.torrent_name
            ),
            "the download client could not get it from the indexer".to_string(),
        )
    } else {
        (
            format!("Item in error state: '{}'", grab.torrent_name),
            format!("the download client reported an error ({})", torrent.state),
        )
    };
    logger::warn(
        &state.db,
        LogCategory::PostProcess,
        &message,
        &format!("state={} kind={:?}", torrent.state, torrent.state_kind),
    )
    .await;
    fail_grab_tags(state, grab).await;
    crate::services::notifications::emit_import_failed(
        state,
        grab.series_id,
        grab.episode_numbers.first().copied(),
        &grab.torrent_name,
        &reason,
    )
    .await;
    crate::services::redownload::remove_failed_from_client(state, grab).await;
    crate::services::redownload::may_search_again(state, grab, FAILED_DOWNLOAD).await
}

/// `run_once` with post-processing off (or no media root): mark a pending
/// grab its client reports complete as completed, moving no files, so the
/// series page does not show "Importing" forever. One whose download
/// failed or is not there ends as in the import pass, or its episode reads
/// as downloading for good and nothing searches for it.
async fn advance_state_without_import(
    state: &AppState,
    cfg: &config::Config,
    stop: &crate::services::shutdown::Shutdown,
) -> Result<(), ()> {
    let pending = grabbed_torrents::get_all_pending(&state.db)
        .await
        .map_err(|_| ())?;
    if pending.is_empty() {
        return Ok(());
    }

    let pool = state.download_clients.read().await.clone();
    if pool.clients.is_empty() {
        return Ok(());
    }
    // Each item with its client: usenet or not (only a usenet job's
    // folder is walked below), and its Download path.
    struct Listed {
        client_id: i64,
        item: crate::services::download_client::DownloadItem,
        from_usenet: bool,
        download_path: String,
    }
    let mut all_torrents: Vec<Listed> = Vec::new();
    // When each client's list was taken, `None` for one that gave none.
    let mut listed_at: HashMap<i64, Option<std::time::Instant>> = HashMap::new();
    for (id, c) in &pool.clients {
        let items = c.list_scoped().await;
        listed_at.insert(*id, items.is_ok().then(std::time::Instant::now));
        if let Ok(items) = items {
            let from_usenet = c.protocol() == "usenet";
            let download_path = crate::models::download_clients::get_by_id(&state.db, *id)
                .await
                .ok()
                .flatten()
                .map(|row| row.download_path)
                .unwrap_or_default();
            all_torrents.extend(items.into_iter().map(|item| Listed {
                client_id: *id,
                item,
                from_usenet,
                download_path: download_path.clone(),
            }));
        }
    }
    let by_hash: HashMap<String, &Listed> = all_torrents
        .iter()
        .map(|t| (t.item.hash.to_lowercase(), t))
        .collect();
    let mut to_replace: std::collections::BTreeMap<i64, Vec<grabbed_torrents::GrabbedTorrent>> =
        std::collections::BTreeMap::new();
    let pass = crate::services::datetime::rfc3339(crate::services::datetime::now());

    for grab in &pending {
        let mut grab = grab.clone();
        // A grab whose client's row is gone can be in any client of its
        // kind, as one that never had a client can (`could_hold`). A client
        // that is only switched off keeps its grabs.
        let its_client = match grab.download_client_id {
            Some(id)
                if !listed_at.contains_key(&id)
                    && matches!(
                        crate::models::download_clients::get_by_id(&state.db, id).await,
                        Ok(None)
                    ) =>
            {
                None
            }
            id => id,
        };
        // When the lists it should be in were taken (the oldest). `None`
        // when one of them did not come, which sorts first, or no client
        // could hold it: then a download that is not listed may still be
        // there.
        let could_have_it: Vec<(i64, std::sync::Arc<dyn DownloadClient>)> = match its_client {
            Some(id) => vec![id],
            None => pool.could_hold(&grab.hash),
        }
        .into_iter()
        .filter_map(|id| Some((id, pool.clients.get(&id)?.clone())))
        .collect();
        let its_lists = could_have_it
            .iter()
            .map(|(id, _)| listed_at.get(id).copied().flatten())
            .min()
            .flatten();
        if grab.hash.is_empty() {
            // As in the import pass (`hashless`).
            let in_its_client =
                |listed: &&Listed| its_client.is_none_or(|id| id == listed.client_id);
            let listed: Vec<&crate::services::download_client::DownloadItem> = all_torrents
                .iter()
                .filter(in_its_client)
                .map(|listed| &listed.item)
                .collect();
            let from_torrent_client = all_torrents
                .iter()
                .filter(in_its_client)
                .all(|listed| !listed.from_usenet);
            match hashless::look_for(state, &grab, &listed, from_torrent_client).await {
                hashless::Hashless::Is(hash) => grab.hash = hash,
                hashless::Hashless::NotThere => {
                    if its_lists.is_some() {
                        find_or_end_missing(state, &grab, &could_have_it, its_lists).await;
                    }
                    continue;
                }
                hashless::Hashless::MayBeThere => {
                    if its_lists.is_some() {
                        give_up_if_never_told_apart(state, cfg, &grab).await;
                    }
                    continue;
                }
            }
        }
        let filed_elsewhere;
        let listed_as_ours = by_hash.get(&grab.hash.to_lowercase()).copied();
        let elsewhere = listed_as_ours.is_none();
        let listed = match listed_as_ours {
            Some(listed) => {
                if let Some(taken_at) = listed_at.get(&listed.client_id).copied().flatten() {
                    unlabeled::listed(&state.db, &grab, taken_at).await;
                }
                listed
            }
            None => {
                if its_lists.is_none()
                    || retried::follow(&state.db, &grab, all_torrents.iter().map(|l| &l.item)).await
                {
                    continue;
                }
                let Some((client_id, item)) =
                    find_or_end_missing(state, &grab, &could_have_it, its_lists).await
                else {
                    continue;
                };
                let row = crate::models::download_clients::get_by_id(&state.db, client_id).await;
                filed_elsewhere = Listed {
                    client_id,
                    item,
                    from_usenet: pool
                        .clients
                        .get(&client_id)
                        .is_some_and(|client| client.protocol() == "usenet"),
                    download_path: row
                        .ok()
                        .flatten()
                        .map(|r| r.download_path)
                        .unwrap_or_default(),
                };
                &filed_elsewhere
            }
        };
        let torrent = &listed.item;
        retried::remember(&state.db, &grab, torrent).await;
        let _ = grabbed_torrents::set_whole_by(&state.db, grab.id, torrent.secs_left()).await;

        if reports_failure(torrent) && its_client.is_none_or(|id| id == listed.client_id) {
            // The client's own spelling, not the row's: SABnzbd takes
            // an id only as it wrote it, and says yes to one it doesn't know.
            grab.hash = torrent.hash.clone();
            grab.download_client_id = Some(listed.client_id);
            if end_failed_download(state, &grab, torrent, &pass).await {
                to_replace.entry(grab.series_id).or_default().push(grab);
            }
            continue;
        }

        if !elsewhere
            && its_client.is_none_or(|id| id == listed.client_id)
            && let Some(client) = pool.clients.get(&listed.client_id)
            && lost_pick::send_again(&state.db, &**client, &grab, torrent).await
        {
            continue;
        }

        if !torrent.state_kind.is_complete() {
            continue;
        }

        // Stamp where the client left the download; content path when
        // the client reports one, else the save path.
        let path_map = client_paths::resolve(
            &torrent.save_path,
            &torrent.content_path,
            &listed.download_path,
            listed.from_usenet,
        )
        .await;
        let client_path = path_map.apply(if !torrent.content_path.is_empty() {
            &torrent.content_path
        } else {
            &torrent.save_path
        });
        let _ = grabbed_torrents::stamp_client_content_path(&state.db, grab.id, &client_path).await;

        // Stamp a usenet job's videos as source paths, so a later delete
        // can clean SAB's complete folder. Never a torrent's: its client
        // removes its own files, and its save path can be the folder
        // every download shares.
        let walk_root = std::path::Path::new(&client_path).to_path_buf();
        if listed.from_usenet && walk_root.is_dir() {
            let walk_root_for_blocking = walk_root.clone();
            let videos =
                tokio::task::spawn_blocking(move || walk_video_files(&walk_root_for_blocking))
                    .await
                    .unwrap_or_default();
            let source_paths: Vec<String> = videos
                .into_iter()
                .map(|f| walk_root.join(&f.name).display().to_string())
                .collect();
            if !source_paths.is_empty() {
                let _ = grabbed_torrents::stamp_imported_source_paths(
                    &state.db,
                    grab.id,
                    &source_paths,
                )
                .await;
            }
        }

        // `mark_completed_no_import` leaves `imported_at` NULL: no file
        // moved, and the finished-seed sweep must never take this
        // download. Only for a grab still pending.
        if !grabbed_torrents::mark_completed_no_import(&state.db, grab.id)
            .await
            .unwrap_or(false)
        {
            continue;
        }

        let routes = grabbed_torrents::get_series_routes(&state.db, grab.id)
            .await
            .unwrap_or_default();
        if routes.is_empty() {
            let _ = episode_tags::mark_completed(&state.db, grab.series_id, &grab.episode_numbers)
                .await;
        } else {
            for route in &routes {
                let _ = episode_tags::mark_completed(
                    &state.db,
                    route.series_id,
                    &route.episode_numbers,
                )
                .await;
            }
        }
    }

    if !stop.requested() {
        for grabs in to_replace.values() {
            crate::services::redownload::search_replacements(state, grabs, FAILED_DOWNLOAD).await;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests;
