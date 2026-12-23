use std::collections::{HashMap, HashSet, VecDeque};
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
use crate::services::health::outcomes::{Unseen, download_unseen};
use crate::services::jellyfin::MetadataFiles;
use crate::services::library_root::media_root_is_there;
use crate::services::notifications::script;
use crate::services::numbering::Numbering;
use crate::services::recycle;
use crate::services::source::{self, SeriesContext};
use crate::services::{cour_tags, grab_narrowing, logger, media, naming, nfo, plexmatch};

mod artwork_copy;
pub mod client_cleanup;
pub(crate) mod client_paths;
mod cut_short;
pub mod extras;
mod film;
mod hashless;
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

/// Outcome of an [`import_torrent`] call.
///
/// - `NotReady`: complete in the client but no video visible yet (still
///   finalizing, all extras, or an unmounted or unmapped download path).
///   The grab stays pending until the stall timer (`escalate_if_stalled`)
///   gives up.
/// - `Imported`: every video landed.
/// - `PartiallyImported`: some files landed, some failed or were left. The
///   row is `partial`, so the download stays, with one summary error log
///   naming the missing episodes.
/// - `AllFailed`: every file op failed. The grab ends instead of being
///   retried (and logged) every tick: failed, which blocklists the release,
///   unless all that kept its files out was a dead link in the library
///   (`behind_dead_links`).
pub(crate) enum ImportOutcome {
    NotReady,
    Imported,
    /// `failed_specials`: file names of specials that could not be filed.
    /// `left`: videos the pass put nowhere and did not count as failed,
    /// whose only copy is in the download folder.
    PartiallyImported {
        failed_episodes: Vec<i32>,
        failed_specials: Vec<String>,
        left: Vec<String>,
    },
    AllFailed {
        failed_episodes: Vec<i32>,
        failed_specials: Vec<String>,
        behind_dead_links: bool,
    },
    /// Nothing landed: every file was an automatic grab's, or a batch
    /// search's, and no upgrade over the one on disk. `settings_changed`: a
    /// refusal rests on settings the user changed after the release was
    /// chosen, so it says nothing against the release. `measured`: the best
    /// resolution among its files, `Unknown` with none read.
    NotAnUpgrade {
        refused_episodes: Vec<i32>,
        settings_changed: bool,
        measured: source::Resolution,
    },
    /// Nothing landed, and a file was refused for what is in it
    /// (`playable`).
    Unusable {
        refused_episodes: Vec<i32>,
    },
    /// The grab was ended (Cancel download, Mark failed) before filing
    /// began. Nothing was placed and the row is left as it is.
    Ended,
    /// A custom script is queued or running for `file`, which holds an
    /// episode of this download. Nothing was placed; the grab waits.
    ScriptAtWork {
        file: PathBuf,
    },
    /// The library can't take a file now (a full disk, a folder Ryokan may
    /// not write to). The grab waits, and what landed before is kept on its
    /// row (`grabbed_torrents::FiledInPart`). `landed`: some of it this pass.
    LibraryRefuses {
        refusal: library_refuses::Refusal,
        landed: bool,
    },
    /// A file this download replaces can't leave the library now (a
    /// recycle bin that is down or full). Nothing was placed; the grab
    /// waits.
    CannotRetire {
        reason: String,
    },
    /// The library file at the name the new one gets is not known to be the
    /// same episode, so it is neither replaced nor overwritten. Nothing was
    /// placed; the grab waits for the name.
    NameTaken {
        file: PathBuf,
    },
}

/// Why [`import_torrent`] has no outcome.
enum ImportError {
    /// The client or the database gave no answer. That says nothing about
    /// the release: the grab waits and is asked about again.
    NoAnswer(String),
    /// The download can't be imported as it is.
    Release(String),
}

impl From<sqlx::Error> for ImportError {
    fn from(e: sqlx::Error) -> Self {
        Self::NoAnswer(e.to_string())
    }
}

impl From<String> for ImportError {
    fn from(e: String) -> Self {
        Self::Release(e)
    }
}

/// Import one completed download. Files with a route in
/// `grabbed_torrent_series` (auto-expand) go to the sibling series'
/// folder; every other file targets `grab.series_id`.
async fn import_torrent(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
    torrent_hash: &str,
    torrent_save_path: &str,
    // The client this grab is on (`run_once` resolved it), never the
    // default.
    client: &std::sync::Arc<dyn DownloadClient>,
    // The hold on the grab while its files are placed
    // (`grabbed_torrents::begin_filing`), taken here once every client
    // and provider question is answered, and kept by the caller until
    // the outcome is on the row.
    filing: &mut Option<grabbed_torrents::Filing>,
) -> Result<ImportOutcome, ImportError> {
    // SAB lists a job's files only while it is queued, and names what was
    // posted, not what it unpacked, so a finished usenet job's folder is
    // walked instead. Never for a torrent client: an empty list means not
    // ready or gone (qBittorrent's 404 reads as no files), and a
    // single-file torrent's save path is the folder every download shares.
    //
    // The subtitle import needs to know whether the list is the client's
    // (every file) or the walk's (videos only).
    let files_from_walk = client.protocol() == "usenet";
    // The rest of a download the library took a part of.
    let in_part = grabbed_torrents::filed_in_part(&state.db, grab.id).await?;
    let is_the_rest = in_part.is_some();
    let (listed_then, landed_before) =
        in_part.map_or_else(Default::default, |part| (part.files, part.landed));
    let mut files = if is_the_rest {
        listed_then
    } else if files_from_walk {
        Vec::new()
    } else {
        client
            .get_files(torrent_hash)
            .await
            .map_err(|e| ImportError::NoAnswer(format!("get torrent files: {}", e)))?
    };
    // Another film of the trilogy, wanted in the client by the grab before
    // this one, is not this series'.
    if let Some(own) = grabbed_torrents::own_files(&state.db, grab.id).await {
        for (file_idx, file) in files.iter_mut().enumerate() {
            file.wanted &= own.contains(&file_idx);
        }
    }
    // Wanted videos this pass settled: landed, failed, or not the
    // import's to file (a sample, a superseded version, an extra, a
    // stranger). After the loop, every other wanted video is left behind,
    // whatever kept it out, and the download is not imported whole. A new
    // `continue` in the loop therefore keeps the download unless it adds
    // the file here.
    let mut settled: HashSet<usize> = HashSet::new();

    // The source base is the item's own save path as Ryokan sees it
    // (`run_once` maps it through `client_paths`): SAB's per-job folder,
    // or a torrent's own save path, which its file names are relative to.
    // No save path (a torrent still fetching metadata) is not ready.
    let mut source_base = torrent_save_path.to_string();
    if source_base.is_empty() {
        tracing::debug!(
            grab_id = grab.id,
            hash = %grab.hash,
            "import_torrent: the client reports no save path for this item yet"
        );
        return Ok(ImportOutcome::NotReady);
    }

    // The usenet job is one file in a folder other downloads share
    // (`sabnzbd::canonical_job_path`): nothing else there is its own.
    let mut lone_file = false;
    if files_from_walk && !is_the_rest {
        let saved_at = PathBuf::from(&source_base);
        match tokio::task::spawn_blocking(move || usenet_job_files(&saved_at))
            .await
            .unwrap_or_default()
        {
            Some(UsenetJobFiles::Folder(found)) => files = found,
            Some(UsenetJobFiles::LoneFile { folder, file }) => {
                source_base = folder;
                files = vec![file];
                lone_file = true;
            }
            // Not on Ryokan's side, or a path SAB gave no folder for.
            None => {
                if logger::first_in_window(
                    &format!("import-source-missing:{}:{}", grab.id, grab.hash),
                    std::time::Duration::from_secs(6 * 3600),
                ) {
                    let why = tokio::time::timeout(
                        std::time::Duration::from_secs(15),
                        client.settings_warning(),
                    )
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| {
                        "check that the download folder is mounted and that the client's download path is set to where Ryokan sees it".to_string()
                    });
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Import waiting for '{}': the download client reports it complete, but Ryokan cannot find its folder",
                            grab.torrent_name
                        ),
                        &format!(
                            "expected {source_base}; {why}. Retrying every tick. hash={}",
                            grab.hash
                        ),
                    )
                    .await;
                }
            }
        }
    }

    // Drop unsafe file names before readiness and batch planning, so one
    // neither blocks a sibling nor makes a single video look like a batch.
    // `files` itself stays untouched: route indices are the client's.
    let mut files_for_readiness = files.clone();
    let mut unsafe_video_indices = HashSet::new();
    for (file_idx, file) in files.iter().enumerate() {
        if !file.wanted || !is_video_file(&file.name) {
            continue;
        }
        if let Err(reason) = validate_relative_path_fragment(&file.name) {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Rejected suspicious file-list entry '{}' from grab #{}: {}",
                    file.name, grab.id, reason
                ),
                &format!("hash={}", grab.hash),
            )
            .await;
            files_for_readiness[file_idx].wanted = false;
            unsafe_video_indices.insert(file_idx);
        }
    }

    // A sample beside the episode (`Sample/<name>.sample.mkv`) is left
    // out: it would make a one-episode grab a pack of two on one slot,
    // and the tie fails the grab. A download that is only a sample is
    // imported.
    let is_wanted_video = |file: &crate::services::download_client::DownloadFile| {
        file.wanted && is_video_file(&file.name)
    };
    let samples: Vec<usize> = files_for_readiness
        .iter()
        .enumerate()
        .filter(|(_, file)| is_wanted_video(file) && is_sample_file(&file.name))
        .map(|(file_idx, _)| file_idx)
        .collect();
    let wanted_videos = files_for_readiness
        .iter()
        .filter(|file| is_wanted_video(file))
        .count();
    if !samples.is_empty() && samples.len() < wanted_videos {
        for file_idx in samples {
            tracing::debug!(
                grab_id = grab.id,
                file = %files[file_idx].name,
                "import_torrent: leaving a sample out of the import"
            );
            files_for_readiness[file_idx].wanted = false;
            settled.insert(file_idx);
        }
    }

    let wanted_video_indices = match ready_wanted_video_indices(&files_for_readiness) {
        Ok(indices) => indices,
        Err(reason) => {
            // Wait for the whole wanted set, so a batch is never marked
            // imported after only a subset landed.
            logger::debug(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Wanted video files are not ready for '{}' — retrying next tick",
                    grab.torrent_name
                ),
                &reason,
            )
            .await;
            return Ok(ImportOutcome::NotReady);
        }
    };
    let mut video_files: Vec<(usize, &crate::services::download_client::DownloadFile)> =
        wanted_video_indices
            .iter()
            .map(|file_idx| (*file_idx, &files[*file_idx]))
            .collect();

    // A fast download can finish before the misgrab sweep's first look:
    // judge the file list now if nobody has. A misgrab is never imported.
    //
    // The verdict is read back after judging, since the sweep may have
    // stamped first, and a stored `misgrab` stops the import whoever wrote
    // it. A stored verdict never becomes `misgrab` later
    // (`stamp_verification` writes a NULL only), so one read is enough.
    //
    // A verdict the sweep gave without a file list is reopened here, now
    // that the files can be read.
    crate::services::misgrab::reopen_verdict_given_without_files(&state.db, grab.id).await;
    if grabbed_torrents::get_verification(&state.db, grab.id)
        .await
        .is_none()
    {
        let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
        crate::services::misgrab::assess_grab(&state.db, grab, &names).await;
    }
    if grabbed_torrents::get_verification(&state.db, grab.id)
        .await
        .as_deref()
        == Some("misgrab")
    {
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Import skipped for '{}': its files name a different series",
                grab.torrent_name
            ),
            "detected as a misgrab; the misgrab sweep removes and blocklists it",
        )
        .await;
        return Ok(ImportOutcome::NotReady);
    }

    // What a killed pass had moved out of the download and not yet put in
    // place counts as there again.
    if !files_from_walk {
        let to_land = still_to_land(&video_files, &landed_before);
        cut_short::put_back(&state.db, cfg, grab, &source_base, &to_land).await;
    }

    // A client file list is not proof the files are there. With none of
    // the wanted videos visible (download folder unmounted or unmapped),
    // every file op would fail and the release be blocklisted for a setup
    // problem: wait, and let the stall timer give up. With some visible,
    // the missing ones fail as usual.
    if !files_from_walk || is_the_rest {
        let sources: Vec<PathBuf> = still_to_land(&video_files, &landed_before)
            .iter()
            .map(|(_, file)| Path::new(&source_base).join(&file.name))
            .collect();
        let expected = sources.first().cloned();
        let any_visible = tokio::task::spawn_blocking(move || sources.iter().any(|p| p.exists()))
            .await
            .unwrap_or(true);
        if !any_visible {
            let looked_for = expected.as_deref().unwrap_or(Path::new(&source_base));
            download_unseen(
                grab.id,
                Unseen {
                    client: grab.download_client_id,
                    path: looked_for.display().to_string(),
                },
            );
            if logger::first_in_window(
                &format!("import-source-missing:{}:{}", grab.id, grab.hash),
                std::time::Duration::from_secs(6 * 3600),
            ) {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import waiting for '{}': the download client reports it complete, but Ryokan cannot see its files",
                        grab.torrent_name
                    ),
                    &format!(
                        "expected {}; check that the download folder is mounted and that the client's download path is set to where Ryokan sees it. Retrying every tick. hash={}",
                        looked_for.display(),
                        grab.hash
                    ),
                )
                .await;
            }
            return Ok(ImportOutcome::NotReady);
        }
    }

    // The library's side: a media root that is not there is an unmounted
    // share, and nothing under it is ever created. Wait for as long as it takes
    // (`escalate_if_stalled` does not count it): the release did nothing
    // wrong.
    if !media_root_is_there(&state.db, cfg).await {
        if logger::first_in_window(
            &format!("import-media-root-missing:{}:{}", grab.id, grab.hash),
            std::time::Duration::from_secs(6 * 3600),
        ) {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Import waiting for '{}': the media root is not there",
                    grab.torrent_name
                ),
                &format!(
                    "{} Retrying every tick. hash={}",
                    crate::services::library_root::describe_not_there(cfg),
                    grab.hash
                ),
            )
            .await;
        }
        return Ok(ImportOutcome::NotReady);
    }

    // How the grab's series reads this download, judged by the client's
    // whole list: a file left out of the download still shows which
    // numbering the pack uses.
    let mut pack_numbering =
        crate::services::grab_commit::GrabSeries::load(&state.db, grab.series_id)
            .await
            .numbering_of(&grab.torrent_name, files.iter().map(|f| f.name.as_str()));
    let whole_list: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
    // A walk can be of the folder every usenet job shares, whose other
    // files say nothing of a single episode's grab.
    let listed: &[String] = if files_from_walk && !grab.is_batch {
        &[]
    } else {
        &whole_list
    };
    // Nor are they a pack that its title was given to.
    let pack_title = if files_from_walk && !grab.is_batch {
        ""
    } else {
        &grab.torrent_name
    };
    if let Ok(Some(row)) = series::get_by_id(&state.db, grab.series_id).await {
        let anchors = crate::services::grab_commit::series_anchors(&row);
        pack_numbering.other_seasons =
            cour_tags::other_seasons(&state.db, &row, listed, &anchors).await;
    }

    // Auto-expand's per-file routes; empty means every file targets
    // `grab.series_id`.
    let mut routes = grabbed_torrents::get_series_routes(&state.db, grab.id)
        .await
        .unwrap_or_default();

    let grab_detail = metadata_cache::get_by_series_id(&state.db, grab.series_id).await;
    // The files whose names give them to another entry of the franchise.
    let named_elsewhere = match &grab_detail {
        Ok(Some(cached)) => {
            let row = series::get_by_id(&state.db, grab.series_id)
                .await
                .ok()
                .flatten();
            crate::services::auto_expand::files_of_other_entries(
                &state.db,
                row.as_ref(),
                &cached.detail,
                &whole_list,
                pack_title,
            )
            .await
        }
        _ => vec![None; files.len()],
    };

    // Grab-time auto-expand gives up when the client's metadata wait
    // times out; a batch with no routes retries sibling detection here.
    // After the readiness, misgrab and visibility checks, so a pack that
    // waits does not run it every tick, and at most once an hour, since a
    // pack whose files are all left behind comes back every tick past
    // this point and a retry that finds no sibling writes nothing.
    //
    // Never for a pack that imports only what its routes name: the series
    // whose route is missing left the library, and this would add it back.
    // Nor for the rest of a pack, whose other files went by the old answer.
    //
    // With routes, a video none of them takes can be one that only its number
    // gives to a sequel, which waits for this.
    let mut routed_only = grabbed_torrents::imports_routed_files_only(&state.db, grab.id).await;
    let routed: HashSet<usize> = routes
        .iter()
        .flat_map(|route| route.file_indices.iter().copied())
        .collect();
    let all_decided = !routes.is_empty()
        && video_files
            .iter()
            .all(|(file_idx, _)| routed.contains(file_idx) || named_elsewhere[*file_idx].is_some());
    if !all_decided
        && !is_the_rest
        && (grab.is_batch
            || video_files
                .iter()
                .any(|(file_idx, _)| named_elsewhere[*file_idx].is_some()))
        && grab.series_id > 0
        && !routed_only
        && logger::first_in_window(
            &format!(
                "import-expand:{}:{}:{}",
                grab.id, grab.hash, grab.grabbed_at
            ),
            std::time::Duration::from_secs(3600),
        )
    {
        match &grab_detail {
            Ok(Some(cached)) => {
                // A file the client skips never lands, so it must not
                // widen coverage or add a sibling. An empty name keeps
                // the indices aligned with the client's list.
                let filenames: Vec<String> = files
                    .iter()
                    .map(|f| {
                        if f.wanted {
                            f.name.clone()
                        } else {
                            String::new()
                        }
                    })
                    .collect();
                // The tag rows this writes are reclassified after the
                // download lands, so an unknown classification is fine.
                let ctx = crate::services::auto_expand::AutoExpandGrabContext {
                    classification: crate::services::source::ClassificationResult::unknown(),
                    release_group: String::new(),
                    size_bytes: 0,
                };
                // The grab's own list, never the series' whole range:
                // this is written back as what the grab covers.
                let _ = crate::services::auto_expand::expand_from_files_at_import(
                    &state.db,
                    &filenames,
                    &whole_list,
                    &cached.detail,
                    grab.series_id,
                    &grab.episode_numbers,
                    grab.id,
                    &grab.torrent_name,
                    pack_title,
                    &ctx,
                    pack_numbering,
                    &source_base,
                    &routed,
                )
                .await;
                // Reload whatever it returned: routes are written even
                // when no sibling was newly added.
                routes = grabbed_torrents::get_series_routes(&state.db, grab.id)
                    .await
                    .unwrap_or_default();
                routed_only = grabbed_torrents::imports_routed_files_only(&state.db, grab.id).await;
            }
            Ok(None) => {
                // The metadata sync has not cached this series yet.
                logger::debug(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Auto-expand retry skipped for '{}' — no cached AniList detail for parent series_id={}",
                        grab.torrent_name, grab.series_id,
                    ),
                    "",
                )
                .await;
            }
            Err(e) => {
                logger::debug(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Auto-expand retry skipped for '{}' — metadata_cache lookup failed for parent series_id={}",
                        grab.torrent_name, grab.series_id,
                    ),
                    &e.to_string(),
                )
                .await;
            }
        }
    }

    // file_idx → (target series_id, episode_offset). The offset comes off
    // the parsed number, so an absolute-numbered pack lands on each
    // sibling's own episodes; 0 for sibling-relative numbering.
    let routes_by_file: HashMap<usize, (i64, i32)> = routes
        .iter()
        .flat_map(|r| {
            let series_id = r.series_id;
            let offset = r.episode_offset;
            r.file_indices
                .iter()
                .map(move |i| (*i, (series_id, offset)))
        })
        .collect();

    // The grab's own series is claimed by the pass (`files_into`); the
    // siblings a pack is filed under are claimed here.
    let mut _filing_siblings = Vec::new();
    for route in routes.iter().filter(|r| r.series_id != grab.series_id) {
        match files_into(&state.db, route.series_id) {
            Some(claim) => _filing_siblings.push(claim),
            None => return Ok(ImportOutcome::NotReady),
        }
    }

    // A pack one of whose series left the library
    // (`hand_shared_grabs_to_siblings`, `route_only_packs_feeding`), whose
    // files no route names were the departed series', or one with a show's
    // specials beside an OVA's or film's files (auto-expand). Falling back
    // to the grab's series would file them over its episodes, so they are
    // left behind, which keeps the download in the client.
    if routed_only {
        video_files.retain(|(file_idx, _)| routes_by_file.contains_key(file_idx));
        if video_files.is_empty() {
            return Ok(ImportOutcome::NotReady);
        }
    }

    // A file of another entry that no route takes there is no episode of the
    // grab's series, whatever its number: filed here it would replace one. It
    // is left behind.
    let mut left_elsewhere: Vec<&str> = Vec::new();
    video_files.retain(|(file_idx, file)| {
        let routed_away = routes_by_file
            .get(file_idx)
            .is_some_and(|(series_id, _)| *series_id != grab.series_id);
        if routed_away || named_elsewhere[*file_idx].is_none() {
            return true;
        }
        left_elsewhere.push(&file.name);
        false
    });
    if !left_elsewhere.is_empty()
        && logger::first_in_window(
            &format!(
                "import-elsewhere:{}:{}:{}",
                grab.id, grab.hash, grab.grabbed_at
            ),
            std::time::Duration::from_secs(6 * 3600),
        )
    {
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Left {} file(s) of '{}' in the download: their names give another entry than the series it was grabbed for",
                left_elsewhere.len(),
                grab.torrent_name
            ),
            &format!("series_id={} left={:?}", grab.series_id, left_elsewhere),
        )
        .await;
    }
    if video_files.is_empty() {
        return Ok(ImportOutcome::NotReady);
    }

    // How this download's files are numbered for the grab's own series: as
    // the series is, unless the release numbers a later cour's season its
    // own way. `None` when its tags can't be read for it. A pack's files left
    // out of the download show that too, and another entry's never do.
    let own_numbering = match series::get_by_id(&state.db, grab.series_id).await {
        Ok(Some(row)) => {
            let names: Vec<String> = video_files
                .iter()
                .filter(|(file_idx, _)| named_elsewhere[*file_idx].is_none())
                .map(|(_, f)| f.name.clone())
                .collect();
            let own_list: Vec<String> = whole_list
                .iter()
                .zip(&named_elsewhere)
                .filter(|(_, elsewhere)| elsewhere.is_none())
                .map(|(name, _)| name.clone())
                .collect();
            let release = cour_tags::Release {
                title: &grab.torrent_name,
                files: &names,
                whole_list: &own_list,
                listed,
                claimed: &grab.episode_numbers,
                posted: grabbed_torrents::posted(&state.db, grab.id).await,
                is_batch: grab.is_batch,
                left_over: names.len() < video_files.len(),
            };
            cour_tags::numbering_for(&state.db, &row, None, &release).await
        }
        // The series gone or unreadable: said where the row is needed.
        _ => Some(Numbering::relative()),
    };
    // One file kept of a pack that counts on past the series' end counts on
    // too, whatever its own number could be read as.
    let own_numbering = own_numbering.map(|tags| match pack_numbering.reading {
        crate::services::numbering::Reading::Absolute => Numbering {
            reading: pack_numbering.reading,
            ..tags
        },
        _ => tags,
    });
    let numbering_of = |series: &series::Series| match own_numbering {
        Some(numbering) if series.id == grab.series_id => numbering,
        _ => series.numbering(),
    };

    // Resolve the whole batch before anything is changed
    // (`validate_batch_episode_map`). Decided by the files received, not
    // the stored batch flag: a multi-video download through the
    // single-file path could put two files on one slot.
    //
    // So is the one file ticked of a pack, for a film or one-episode
    // entry: the files beside it say whether it is that.
    let ticked_of_a_pack = video_files.len() == 1
        && files.iter().enumerate().any(|(idx, file)| {
            idx != video_files[0].0 && is_video_file(&file.name) && !is_sample_file(&file.name)
        });
    let preflight_ran = requires_episode_map_preflight(grab.is_batch, video_files.len())
        || ticked_of_a_pack
            && series::get_by_id(&state.db, grab.series_id)
                .await?
                .is_some_and(|row| single_entry::has_one_slot(&row));
    let mut series_folders: HashMap<i64, PathBuf> = HashMap::new();
    let batch_episode_plan = if preflight_ran {
        let mut numbering_by_series = HashMap::new();
        let mut anchors_by_series = HashMap::new();
        let mut facts_by_series: HashMap<i64, PackSeries> = HashMap::new();
        let mut tv_series: HashSet<i64> = HashSet::new();
        let videos: Vec<usize> = video_files.iter().map(|(idx, _)| *idx).collect();
        let mut film_unclear = false;
        let mut batch_files = Vec::with_capacity(video_files.len());
        let wanted_now: HashSet<usize> = video_files.iter().map(|(idx, _)| *idx).collect();
        for (file_idx, file) in &video_files {
            let route = routes_by_file.get(file_idx).copied();
            let target_series_id = route
                .map(|(series_id, _)| series_id)
                .unwrap_or(grab.series_id);
            let numbering: Numbering =
                if let Some(value) = numbering_by_series.get(&target_series_id) {
                    *value
                } else {
                    let row = series::get_by_id(&state.db, target_series_id)
                        .await?
                        .ok_or_else(|| format!("series {} not found", target_series_id))?;
                    if media::is_tv_format(&row.format) {
                        tv_series.insert(target_series_id);
                    }
                    if media::usable_folder_name(&row.folder_name) {
                        series_folders.insert(
                            target_series_id,
                            Path::new(&cfg.media_root).join(&row.folder_name),
                        );
                    }
                    anchors_by_series.insert(
                        target_series_id,
                        crate::services::grab_commit::series_anchors(&row),
                    );
                    // A film's own file is told by what lies beside it, so
                    // files routed to a series are read with the film's.
                    let mut read_together = HashSet::from([target_series_id]);
                    if target_series_id == grab.series_id && single_entry::has_one_slot(&row) {
                        for sibling in routes.iter().map(|r| r.series_id) {
                            if series::get_by_id(&state.db, sibling)
                                .await?
                                .is_some_and(|row| !single_entry::has_one_slot(&row))
                            {
                                read_together.insert(sibling);
                            }
                        }
                    }
                    // The download's whole list, not only what may land.
                    let own_files: Vec<single_entry::PackFile> = files
                        .iter()
                        .enumerate()
                        .filter(|(idx, file)| {
                            is_video_file(&file.name)
                                && !unsafe_video_indices.contains(idx)
                                && read_together.contains(
                                    &routes_by_file
                                        .get(idx)
                                        .map_or(grab.series_id, |(series_id, _)| *series_id),
                                )
                        })
                        .map(|(idx, file)| single_entry::PackFile {
                            idx,
                            name: file.name.clone(),
                            wanted: wanted_now.contains(&idx),
                        })
                        .collect();
                    let read = single_entry::read_for_series(&state.db, &row, own_files).await;
                    // Only for the entry the grab was made for, and never
                    // beside files auto-expand gave to another series.
                    let single = match read {
                        Some(read)
                            if target_series_id == grab.series_id && routes_by_file.is_empty() =>
                        {
                            let anchors = &anchors_by_series[&row.id];
                            let read = film::complete(read, &files, &videos, &row, anchors);
                            film_unclear = !read.decided();
                            Some(read)
                        }
                        read => read,
                    };
                    facts_by_series.insert(
                        target_series_id,
                        PackSeries {
                            episode_count: row
                                .episodes
                                .and_then(|n| {
                                    crate::services::anilist::plausible_episode_count(n.into())
                                })
                                .unwrap_or(0),
                            first_season_only: first_season_only(&state.db, &row).await,
                            release_span: (grab.is_batch && target_series_id == grab.series_id)
                                .then(|| release_title_span(&grab.torrent_name, &row))
                                .flatten(),
                            single,
                            unread_tags: row.id == grab.series_id && own_numbering.is_none(),
                        },
                    );
                    let value = if target_series_id == grab.series_id {
                        // The tags as this download reads them, the bare
                        // numbers as the whole pack does.
                        own_numbering.map_or(pack_numbering, |tags| Numbering {
                            reading: pack_numbering.reading,
                            ..tags
                        })
                    } else {
                        row.numbering()
                    };
                    numbering_by_series.insert(target_series_id, value);
                    value
                };
            batch_files.push((
                *file_idx,
                target_series_id,
                route_offset_for(route, grab.series_id, numbering),
                numbering,
                file.name.clone(),
            ));
        }
        let plan = validate_batch_episode_map_with_anchors(
            &batch_files,
            &tv_series,
            &anchors_by_series,
            &facts_by_series,
        )?;
        // Filed as the film, an extra replaces the one on disk and, in move
        // mode, takes the download with the film in it out of the client.
        if film_unclear
            && let Some(first) = plan
                .slots
                .iter()
                .find(|(_, slot)| slot.episodes().contains(&1))
                .map(|(idx, _)| *idx)
        {
            let unplaced: Vec<usize> = videos
                .iter()
                .copied()
                .filter(|idx| !plan.specials.contains(idx))
                .collect();
            if let Some(bigger) = film::bigger_than_the_first(
                &files,
                &unplaced,
                first,
                &anchors_by_series[&grab.series_id],
            ) {
                if logger::first_in_window(
                    &format!("import-film-unclear:{}:{}", grab.id, grab.hash),
                    std::time::Duration::from_secs(6 * 3600),
                ) {
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Import waiting for '{}': more than one video could be its episode",
                            grab.torrent_name
                        ),
                        &format!(
                            "'{}' reads as episode 1, but '{}' is bigger. hash={}",
                            files[first].name, files[bigger].name, grab.hash
                        ),
                    )
                    .await;
                }
                return Ok(ImportOutcome::NotReady);
            }
        }
        plan
    } else {
        BatchPlan::default()
    };
    // A script still at work on one of the pack's episodes holds the whole
    // pack: a file left out of an import is never come back for.
    let claimed_slots: Vec<retire::Claimed> = batch_episode_plan
        .slots
        .iter()
        .filter(|(file_idx, _)| !landed_before.contains_key(file_idx))
        .filter_map(|(file_idx, slot)| {
            let route = routes_by_file.get(file_idx);
            let series_id = route.map_or(grab.series_id, |(id, _)| *id);
            slot.raw_episodes()
                .chain(slot.episodes())
                .any(|n| {
                    grab_claims_episode(grab.is_batch, route.is_some(), &grab.episode_numbers, n)
                })
                .then(|| retire::Claimed {
                    series_id,
                    slot,
                    source: Path::new(&source_base).join(&files[*file_idx].name),
                    came_along: series_id != grab.series_id,
                })
        })
        .collect();
    for claimed in &claimed_slots {
        let folder = series_folders.get(&claimed.series_id);
        if let Some(file) = folder.and_then(|dir| script::at_work_on(dir, claimed.slot.episodes()))
        {
            return Ok(ImportOutcome::ScriptAtWork { file });
        }
    }
    // So does a file it replaces that can't go now.
    if let Some(reason) = retire::pack_refusal(&state.db, cfg, grab, &claimed_slots).await {
        return Ok(ImportOutcome::CannotRetire { reason });
    }
    let to_land = still_to_land(&video_files, &landed_before);
    // The ffprobe of every video this pass may land, run in parallel once,
    // just before the first file is placed, so a grab that waits or is
    // refused probes nothing.
    let mut unprobed_sources = Some(planned_sources(
        Path::new(&source_base),
        &to_land,
        &batch_episode_plan,
        grab,
        &routes_by_file,
    ));
    let mut source_probes = HashMap::new();
    // Specials imported into (or already in) the Specials folder; they
    // have no episode rows, so they count apart from `imported_count`.
    // `specials_written` dedupes S00 names within the pass;
    // `special_claims` holds the episodes each special's grab claims, so
    // the grab-time rows it never fills are cleared below.
    let mut specials_imported = 0_usize;
    // Specials refused (`SpecialOutcome::Occupied`) or errored: their only
    // copy is in the download, so the grab is not imported whole.
    let mut specials_refused: Vec<String> = Vec::new();
    // How many of them a dead link in the library kept out.
    let mut dead_links = 0;
    let mut specials_written: HashSet<PathBuf> = HashSet::new();
    let mut special_claims: Vec<Vec<i32>> = Vec::new();

    let mut series_ctx_cache: HashMap<i64, SeriesImportCtx> = HashMap::new();
    // Series with at least one landed file, for the sidecar writes after
    // the loop. Ordered so the logs come out in a stable order.
    let mut touched_series: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    // The episodes every landed file holds, by target series.
    let mut imported_eps_by_series: std::collections::BTreeMap<i64, Vec<i32>> =
        std::collections::BTreeMap::new();
    let mut imported_count = 0_usize;
    // Source paths imported from (Ryokan's view), stamped on the row so
    // client cleanup and the delete paths can remove SAB's leftovers
    // whatever the import mode.
    let mut imported_source_paths: Vec<String> = Vec::new();
    // Episodes (post-offset) whose file failed or was refused. Drives the
    // PartiallyImported / AllFailed outcomes and their one summary log.
    // Files that never reached the file op log their own warning and are
    // not counted here.
    let mut failed_episodes: Vec<i32> = Vec::new();
    // Rate limit for per-file lines: a download that waits comes back
    // every tick.
    let first_said = |file_idx: usize| {
        logger::first_in_window(
            &format!(
                "import-left:{}:{}:{}:{}",
                grab.id, grab.hash, grab.grabbed_at, file_idx
            ),
            std::time::Duration::from_secs(6 * 3600),
        )
    };
    // Whether a file the pass cannot place is the grab's by its name's
    // numbers (`grab_claims_episode`). One that is not is a stranger
    // (another job's file in a shared usenet folder), not a file left
    // behind.
    let claims_by_name = |file_idx: usize, span: Option<media::EpisodeSpan>| {
        let routed = routes_by_file.contains_key(&file_idx);
        match span {
            Some(span) => span
                .episodes()
                .any(|n| grab_claims_episode(grab.is_batch, routed, &grab.episode_numbers, n)),
            None => grab.is_batch || routed || grab.episode_numbers.is_empty(),
        }
    };
    // An automatic grab replaces a file on disk only as an upgrade. The
    // episodes it is refused are in `failed_episodes` too.
    let automatic = grabbed_torrents::is_automatic(&state.db, grab.id).await;
    // So does a pack the batch search found for the missing episodes. The
    // other episodes' files are kept (`kept`), and none of that is a failure.
    let batch_search = grabbed_torrents::is_found_by_batch_search(&state.db, grab.id).await;
    let picked_by_person = grabbed_torrents::is_picked_by_person(&state.db, grab.id).await;
    let for_one_entry = series::get_by_id(&state.db, grab.series_id)
        .await
        .ok()
        .flatten()
        .is_some_and(|row| single_entry::has_one_slot(&row));
    // Picked for a film or special, a pack was not picked for the series it
    // brings along.
    let picked_for_one_entry = for_one_entry && !routes_by_file.is_empty();
    let mut not_upgrades: Vec<i32> = Vec::new();
    let mut kept: Vec<i32> = Vec::new();
    let mut refused_by_settings = false;
    let mut best_refused = source::Resolution::Unknown;
    // The ones whose file `playable` refused, in `failed_episodes` too.
    let mut unusable: Vec<i32> = Vec::new();
    // The grab's own series' videos with no episode in their name, and
    // whether a special of it landed (its episodes are in
    // `imported_eps_by_series`).
    let mut own_unread: Vec<usize> = Vec::new();
    let mut own_special_landed = false;

    // Imported grabs a file of this pass replaced an episode of, by id.
    // Whether each leaves the client is decided once after the loop
    // (`replaced_whole`), when everything this pass landed is known.
    let mut old_grabs_touched: HashMap<i64, grabbed_torrents::GrabbedTorrent> = HashMap::new();
    // The ones a linked library file was replaced for: the link can name
    // the old download's own file, so that download is not deleted.
    let mut old_grabs_linked: HashSet<i64> = HashSet::new();

    // What an earlier pass filed counts as if this one had.
    for (file_idx, landed) in &landed_before {
        settled.insert(*file_idx);
        if landed.episodes.is_empty() {
            specials_imported += 1;
            own_special_landed |= landed.series_id == grab.series_id;
            special_claims.push(grab.episode_numbers.clone());
            specials_written.insert(PathBuf::from(&landed.path));
            continue;
        }
        imported_count += 1;
        if !grab.is_batch
            && !routes_by_file.contains_key(file_idx)
            && landed
                .episodes
                .iter()
                .any(|n| !grab.episode_numbers.contains(n))
        {
            special_claims.push(grab.episode_numbers.clone());
        }
        imported_eps_by_series
            .entry(landed.series_id)
            .or_default()
            .extend(&landed.episodes);
    }
    if is_the_rest {
        imported_source_paths =
            grabbed_torrents::get_imported_source_paths(&state.db, grab.id).await;
    }
    let mut landed_now: std::collections::BTreeMap<usize, grabbed_torrents::LandedFile> =
        std::collections::BTreeMap::new();
    // What the library would not take, and the series it was for.
    let mut refused_by_library: Vec<(library_refuses::Refusal, i64)> = Vec::new();

    // Which numbering the grab's own list is in under the absolute
    // reading (`grab_commit::grab_list_numbering`). Only for the grab's
    // own series: a routed sibling never takes the list.
    let own_list_numbering = std::sync::OnceLock::new();
    let grab_list_numbering = |series: &series::Series| {
        use crate::services::grab_commit::{GrabSeries, ListNumbering, grab_list_numbering};
        if series.id != grab.series_id {
            return ListNumbering::Series;
        }
        *own_list_numbering.get_or_init(|| {
            grab_list_numbering(
                &grab.torrent_name,
                &grab.episode_numbers,
                &GrabSeries::from_row(series).with_numbering(numbering_of(series)),
                grab.is_batch,
            )
        })
    };

    // Every client and provider question is answered; from here the pass
    // changes the library. Claim the grab: a person can no longer end it
    // (`grabbed_torrents::end_unless_filing`), and one ended while the
    // file list was being read is not filed.
    match grabbed_torrents::begin_filing(&state.db, grab.id).await {
        Some(claim) => *filing = Some(claim),
        None => return Ok(ImportOutcome::Ended),
    }

    // Set when the media root went away while the pass was filing.
    let mut library_gone = false;
    // By episode, whatever order the download lists them in: an old file
    // that can be episode 13 or a second part's first goes with the new 13
    // once the new first one is there (`own_season::TakenNames`). A special
    // goes last.
    let mut to_file: VecDeque<_> = to_land.iter().collect();
    to_file.make_contiguous().sort_by_key(|(file_idx, _)| {
        let slot = batch_episode_plan.slots.get(file_idx);
        slot.map_or(i32::MAX, |slot| slot.episode)
    });
    // The files put off for a held name, and how many had landed by then.
    let mut put_off: HashMap<usize, usize> = HashMap::new();
    // Each series' folder as it was before the pass changed it.
    let mut folders_before: HashMap<i64, crate::services::own_season::TakenNames> = HashMap::new();
    while let Some(next) = to_file.pop_front() {
        let (file_idx, file) = next;
        debug_assert!(!unsafe_video_indices.contains(file_idx));
        // A file no route covers goes to the grab's series.
        let target_series_id = routes_by_file
            .get(file_idx)
            .map(|(sid, _)| *sid)
            .unwrap_or(grab.series_id);
        // The rest waits with the file the library refused. Another series'
        // folder can still take files, unless the disk is full.
        if refused_by_library
            .iter()
            .any(|(refusal, series_id)| refusal.no_room() || *series_id == target_series_id)
        {
            continue;
        }
        // A share that drops mid-pack ends the pass: what landed stays,
        // the rest stays in the download.
        if !media_root_is_there(&state.db, cfg).await {
            library_gone = true;
            break;
        }
        let ctx = match series_ctx_cache.entry(target_series_id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                match load_series_import_ctx(state, cfg, target_series_id).await {
                    Ok(ctx) => entry.insert(ctx),
                    Err(CtxError::Library(refusal)) => {
                        refused_by_library.push((refusal, target_series_id));
                        continue;
                    }
                    Err(e) => {
                        // Not settled: the file counts as left behind.
                        if first_said(*file_idx) {
                            logger::error(
                                &state.db,
                                LogCategory::PostProcess,
                                &format!(
                                    "Failed to load series context for id={}",
                                    target_series_id
                                ),
                                &e.to_string(),
                            )
                            .await;
                        }
                        continue;
                    }
                }
            }
        };

        // `file.name` is the torrent's to choose: never let it join
        // outside `source_base`.
        if let Err(reason) = validate_relative_path_fragment(&file.name) {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Rejected suspicious file-list entry '{}' from grab #{}: {}",
                    file.name, grab.id, reason
                ),
                &format!("hash={}", grab.hash),
            )
            .await;
            continue;
        }

        let src: PathBuf = Path::new(&source_base).join(&file.name);

        // Defense in depth: the canonical source must stay under the
        // canonical base (a `legit.mkv` that is a symlink to
        // `/etc/passwd`). A symlink that passes is imported as the file it
        // resolves to (`do_file_op` canonicalizes the same way).
        // Permissive on canonicalize errors: a missing file fails in the
        // file op, with nothing to dereference.
        //
        // A race remains between this check and the file op. Closing it
        // would need `O_NOFOLLOW` discipline, and an attacker who can
        // write the source folder already owns more than this.
        if let (Ok(canon_src), Ok(canon_base)) =
            (src.canonicalize(), Path::new(&source_base).canonicalize())
            && !canon_src.starts_with(&canon_base)
        {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Rejected file '{}' from grab #{}: resolves outside source base \
                     ({} -> {})",
                    file.name,
                    grab.id,
                    canon_base.display(),
                    canon_src.display()
                ),
                &format!("hash={}", grab.hash),
            )
            .await;
            continue;
        }

        let filename_only = Path::new(&file.name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&file.name);

        // A lower version of a file that won the same slot in the
        // preflight. The higher version lands instead.
        if let Some(winner) = batch_episode_plan.superseded.get(file_idx) {
            let winner_name = video_files
                .iter()
                .find(|(idx, _)| idx == winner)
                .and_then(|(_, f)| Path::new(&f.name).file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("a higher version");
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Skipping '{}': superseded by '{}' in the same batch",
                    filename_only, winner_name
                ),
                &format!("series={}", ctx.series.title),
            )
            .await;
            settled.insert(*file_idx);
            continue;
        }

        let lower_name = filename_only.to_lowercase();
        let series_anchors = crate::services::grab_commit::series_anchors(&ctx.series);
        let name_span = media::parse_file_path_for(&file.name, &series_anchors);

        // A file the preflight found to be no episode of this series. It
        // is left behind (keeping the download) unless it is a stranger.
        if let Some(reason) = batch_episode_plan.skipped.get(file_idx) {
            // A film's grab claims no number of the season packed with it,
            // nor an episode's grab the film. Each is the download's all
            // the same where the client lists what it holds.
            let the_downloads_own =
                matches!(*reason, SKIP_NOT_THE_SINGLE_ENTRY | SKIP_FILM) && !files_from_walk;
            if !the_downloads_own && !claims_by_name(*file_idx, name_span) {
                settled.insert(*file_idx);
                continue;
            }
            if first_said(*file_idx) {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Skipping '{}': {}", filename_only, reason),
                    &format!("series={}", ctx.series.title),
                )
                .await;
            }
            continue;
        }

        // A special of a TV series: the preflight set it aside for a
        // batch; the single-file path reads the name here. It goes to the
        // Specials folder as `S00Exx`, with no tag or history row.
        let is_special = batch_episode_plan.specials.contains(file_idx)
            || (!preflight_ran
                && media::is_tv_format(&ctx.series.format)
                && (name_span.is_some_and(|s| s.special)
                    || (name_span.is_none() && media::has_special_marker(&lower_name))
                    || (media::path_names_specials(Path::new(&file.name))
                        && !name_is_an_extra(&file.name, &series_anchors))));
        if is_special {
            // Filed, a stranger, or one of `specials_refused`.
            settled.insert(*file_idx);
            // `grab_claims_episode`'s rule, with a single-episode grab
            // claiming a special only when its release is one: a `- 05`
            // grab's folder-mate OVAs are strangers.
            let claimed = grab.is_batch
                || routes_by_file.contains_key(file_idx)
                || grab.episode_numbers.is_empty()
                || media::is_special_release_for(&grab.torrent_name, &series_anchors);
            if !claimed {
                logger::debug(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Skipping stranger special '{}': grab #{} is for {:?}, not a special",
                        filename_only, grab.id, grab.episode_numbers
                    ),
                    "",
                )
                .await;
                continue;
            }
            // A bare `- OVA` with no number is the show's one special.
            let span = name_span
                .or_else(|| media::parse_special_span_for(&lower_name, &series_anchors))
                .unwrap_or(media::EpisodeSpan {
                    season: None,
                    first: 1,
                    last: 1,
                    special: true,
                    marked_season: None,
                });
            let refused = match import_special_file(
                state,
                cfg,
                ctx,
                &src,
                filename_only,
                span,
                &mut specials_written,
            )
            .await
            {
                Ok(SpecialOutcome::Imported(dest)) => {
                    specials_imported += 1;
                    own_special_landed |= target_series_id == grab.series_id;
                    special_claims.push(grab.episode_numbers.clone());
                    imported_source_paths.push(src.display().to_string());
                    landed_now.insert(
                        *file_idx,
                        grabbed_torrents::LandedFile {
                            series_id: target_series_id,
                            episodes: Vec::new(),
                            path: dest.display().to_string(),
                        },
                    );
                    crate::services::notifications::emit_imported(
                        state,
                        ctx.series.id,
                        span.first,
                        true,
                        false,
                        &src.display().to_string(),
                        &dest.display().to_string(),
                    )
                    .await;
                    continue;
                }
                Ok(SpecialOutcome::AlreadyThere) => {
                    specials_imported += 1;
                    own_special_landed |= target_series_id == grab.series_id;
                    special_claims.push(grab.episode_numbers.clone());
                    continue;
                }
                Ok(SpecialOutcome::Occupied(existing)) => format!(
                    "this special is already in the library as a different file, {}. Not replacing it",
                    existing.display()
                ),
                Ok(SpecialOutcome::DeadLink(existing)) => {
                    dead_links += 1;
                    format!(
                        "this special is in the library as a link to a file that can't be reached, {}. Not replacing it",
                        existing.display()
                    )
                }
                Err((dest, e)) => {
                    if let Some(refusal) =
                        library_refuses::Refusal::of_file(&src, &dest, &e, &cfg.media_root).await
                    {
                        refused_by_library.push((refusal, target_series_id));
                        continue;
                    }
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("Could not import special '{}': {}", filename_only, e),
                        &format!("series={}", ctx.series.title),
                    )
                    .await;
                    e.to_string()
                }
            };
            specials_refused.push(filename_only.to_string());
            // A later file can make the download wait for the library, and
            // this one is then met again.
            if first_said(*file_idx) {
                crate::services::notifications::emit_import_failed(
                    state,
                    ctx.series.id,
                    None,
                    &src.display().to_string(),
                    &refused,
                )
                .await;
            }
            continue;
        }
        let resolved = if let Some(resolved) = batch_episode_plan.slots.get(file_idx) {
            *resolved
        } else {
            // A one-episode entry's one video is its film when its number
            // is a film's: `Made in Abyss Movie 3 - Dawn of the Deep Soul`
            // is the franchise's third film, not an episode 3 the grab
            // never claimed. It takes the slot as it stands. Any other
            // number stays a stranger: a TV single of the same name must
            // not replace the entry's file.
            let the_film = video_files.len() == 1
                && routes_by_file.is_empty()
                && !grab.is_batch
                && ctx.series.id == grab.series_id
                && grab.episode_numbers == [1]
                && ctx.known_episode_count() == 1
                && name_span.is_some_and(|span| {
                    span.first == span.last
                        && span.first != 1
                        && film_number_explained(&ctx.series, filename_only, span.first)
                });
            let parsed = if the_film {
                Some(media::EpisodeSpan::single(None, 1))
            } else {
                name_span
            };
            // An extra the client kept alone (the episode unticked) is
            // still no episode, whatever its label. Nor is a half episode
            // (`S01E13.5`), except for a one-episode entry: its own file can
            // be numbered by its place in the parent series (`- 14.5 -
            // Special`).
            let fallback = if video_files.len() == 1
                && routes_by_file.is_empty()
                && !name_is_an_extra(&file.name, &series_anchors)
                && !media::path_names_extras(&file.name)
                && !numbers_an_extra(&file.name, &series_anchors)
                && (ctx.series.episodes == Some(1)
                    || !crate::services::release_title::parse(filename_only).half_episode)
            {
                span_from_grab_episodes(&grab.episode_numbers)
            } else {
                None
            };
            // Under the absolute reading a span from the grab's list is
            // series-relative already, so no offset comes off it again,
            // unless the list predates the split and holds the title's own
            // numbers. Under the either reading the claim rule settles it.
            let from_grab_list = the_film
                || parsed.is_none()
                    && fallback.is_some()
                    && numbering_of(&ctx.series).reading
                        == crate::services::numbering::Reading::Absolute
                    && grab_list_numbering(&ctx.series)
                        != crate::services::grab_commit::ListNumbering::TitlesOwn;
            let Some(span) = parsed.or(fallback) else {
                // An extra: not the import's to place, so not left behind
                // (but see `own_unread` after the loop). Two kinds of file
                // are one only when a folder or label says so. Beside a
                // film or special the next film's has no number either, and
                // a half episode (`S02E08.5`) is often a special.
                let maybe_wanted = for_one_entry
                    || crate::services::release_title::parse(filename_only).half_episode;
                let a_stranger = files_from_walk && !claims_by_name(*file_idx, None);
                if !maybe_wanted || a_stranger || film::is_an_extra(file, &series_anchors) {
                    settled.insert(*file_idx);
                    if target_series_id == grab.series_id {
                        own_unread.push(*file_idx);
                    }
                }
                if first_said(*file_idx) {
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("Could not parse episode number from '{}'", filename_only),
                        &format!("series={}", ctx.series.title),
                    )
                    .await;
                }
                continue;
            };
            // The preflight's season rules for a lone file: a tag nobody can
            // read, a later season's tag for a first season, and one file
            // ticked of several seasons is of the season it names.
            let numbering = numbering_of(&ctx.series);
            let is_unread = own_numbering.is_none()
                && ctx.series.id == grab.series_id
                && !routes_by_file.contains_key(file_idx)
                && span.season.or(span.marked_season).is_some();
            let is_of_a_later_season = span
                .season
                .is_some_and(|season| season > 1 && !numbering.tag_counts_on(season));
            let other_season = if is_unread {
                Some(SKIP_UNREAD_TAG)
            } else if ctx.first_season_only && is_of_a_later_season {
                Some(SKIP_OTHER_SEASON)
            } else {
                name_span
                    .filter(|named| cour_tags::is_another_seasons(&numbering, &file.name, named))
                    .map(|_| SKIP_ANOTHER_ENTRYS_SEASON)
            };
            if let Some(reason) = other_season {
                if !claims_by_name(*file_idx, Some(span)) {
                    settled.insert(*file_idx);
                    continue;
                }
                if first_said(*file_idx) {
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("Skipping '{}': {}", filename_only, reason),
                        &format!("series={}", ctx.series.title),
                    )
                    .await;
                }
                continue;
            }
            // The grab's list is in this series' numbering only when the
            // file belongs to the grab's own series.
            let claimed: &[i32] = if ctx.series.id == grab.series_id {
                &grab.episode_numbers
            } else {
                &[]
            };
            let route_offset = if from_grab_list {
                Some(0)
            } else {
                route_offset_for(
                    routes_by_file.get(file_idx).copied(),
                    grab.series_id,
                    numbering_of(&ctx.series),
                )
            };
            match resolve_episode(
                span,
                route_offset,
                numbering_of(&ctx.series),
                claimed,
                ctx.known_episode_count(),
            ) {
                Ok(resolved) => resolved,
                // An earlier part's number, or an episode 0.
                Err(reason) => {
                    if !claims_by_name(*file_idx, Some(span)) {
                        settled.insert(*file_idx);
                        continue;
                    }
                    if first_said(*file_idx) {
                        logger::warn(
                            &state.db,
                            LogCategory::PostProcess,
                            &format!("Skipping '{}' — {}", filename_only, reason),
                            &format!("series={}", ctx.series.title),
                        )
                        .await;
                    }
                    continue;
                }
            }
        };
        let raw_ep_num = resolved.raw_episode;
        let ep_num = resolved.episode;
        let ep_last = resolved.episode_last;
        let season = 1_i32;
        let slot = resolved.slot_label(season);

        // Skip stranger files (`grab_claims_episode`). A multi-episode file
        // is claimed when any episode it holds is. A grab list can be
        // series-relative or in the title's own numbering, so by default
        // both the raw and the resolved numbers count. Under the absolute
        // reading only the numbering the title shows counts: with both, a
        // grab for `[6]` (`- 07`) would claim a stray `- 06` and replace
        // E05. A title naming no episode counts both while the download
        // holds one video, and only the series' reading once it holds more.
        let (raw_counts, resolved_counts) = {
            use crate::services::grab_commit::ListNumbering;
            let absolute_only =
                numbering_of(&ctx.series).reading == crate::services::numbering::Reading::Absolute;
            match grab_list_numbering(&ctx.series) {
                ListNumbering::TitlesOwn => (true, false),
                ListNumbering::Undecided if video_files.len() == 1 => (true, true),
                ListNumbering::Series | ListNumbering::Undecided if absolute_only => (false, true),
                ListNumbering::Series | ListNumbering::Undecided => (true, true),
            }
        };
        let mut claim_numbers = resolved
            .raw_episodes()
            .filter(|_| raw_counts)
            .chain(resolved.episodes().filter(|_| resolved_counts));
        let claims_this_episode = claim_numbers.any(|n| {
            grab_claims_episode(
                grab.is_batch,
                routes_by_file.contains_key(file_idx),
                &grab.episode_numbers,
                n,
            )
        });
        if !claims_this_episode {
            logger::debug(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Skipping stranger file '{}' (parsed ep {}) — grab #{} only claims {:?}",
                    filename_only, raw_ep_num, grab.id, grab.episode_numbers
                ),
                "",
            )
            .await;
            settled.insert(*file_idx);
            continue;
        }
        // The same for a file the preflight gave no slot: a lone video, by
        // its name or by the grab's list.
        if !batch_episode_plan.slots.contains_key(file_idx)
            && let Some(file) = script::at_work_on(
                &Path::new(&cfg.media_root).join(&ctx.folder_name),
                resolved.episodes(),
            )
        {
            if imported_count + specials_imported == 0 {
                return Ok(ImportOutcome::ScriptAtWork { file });
            }
            // Others of the download landed already: left behind.
            continue;
        }
        // From here it lands, or it is one of `failed_episodes`.
        settled.insert(*file_idx);
        // A list recorded before the split was stored names the title's
        // own number (`- 07` as `[7]`), as does its `grabbed` tag row, and
        // the file lands lower (E06). The cleanup after the loop clears
        // the rows this pass did not fill.
        if !grab.is_batch
            && !routes_by_file.contains_key(file_idx)
            && resolved
                .episodes()
                .any(|n| !grab.episode_numbers.contains(&n))
        {
            special_claims.push(grab.episode_numbers.clone());
        }

        let title_for = |ep: i32| -> String {
            ctx.ep_meta
                .get(&ep)
                .map(|m| {
                    if !m.title_english.is_empty() {
                        m.title_english.clone()
                    } else if !m.title.is_empty() {
                        m.title.clone()
                    } else {
                        m.title_romaji.clone()
                    }
                })
                .unwrap_or_default()
        };
        let aired_for = |ep: i32| -> String {
            ctx.ep_meta
                .get(&ep)
                .map(|m| m.aired.clone())
                .unwrap_or_default()
        };
        // The file name's `{episode.title}` joins every held episode's
        // title with ` + ` (Sonarr's multi-episode shape); the NFO gets
        // one block per episode below.
        let joined_titles = |episodes: std::ops::RangeInclusive<i32>| -> String {
            episodes
                .map(title_for)
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(" + ")
        };
        let ep_title = joined_titles(resolved.episodes());
        let nfo_entries: Vec<nfo::EpisodeNfoEntry> = resolved
            .episodes()
            .map(|ep| nfo::EpisodeNfoEntry {
                episode: ep,
                title: title_for(ep),
                aired: aired_for(ep),
            })
            .collect();

        let ext = Path::new(filename_only)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");

        // The quality and group tokens read the tag row (else the source
        // name). The post-download reclassify below does not rename.
        // Only this release's row, or the quality of a pinned one: the
        // group in that is another release's.
        let tag = match ctx.existing_tags.get(&ep_num) {
            Some(t) if t.release_title == grab.torrent_name => Some(t.clone()),
            Some(t) if t.manual_override => Some(episode_tags::EpisodeQualityTag {
                release_group: String::new(),
                ..t.clone()
            }),
            _ => None,
        };
        let mut name_ctx = episode_name_context(
            ctx,
            tag.as_ref(),
            ep_num,
            ep_last,
            &ep_title,
            filename_only,
            ext,
        );
        // Often only the torrent's title names the group.
        if name_ctx.release_group.is_empty() {
            name_ctx.release_group =
                crate::services::release_title::release_fields(&grab.torrent_name).group;
        }
        let episode_name = naming::episode_file(&cfg.episode_file_format, &name_ctx);
        if episode_name.truncated {
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Shortened the file name for {} of '{}' to fit the filesystem limit",
                    slot, ctx.series.title
                ),
                &episode_name.file_name,
            )
            .await;
        }
        let dest_video = ctx.season_dir.join(&episode_name.file_name);
        let dest_nfo = ctx.season_dir.join(format!("{}.nfo", episode_name.stem));

        // Existing files for this slot, found by the library scan over the
        // whole series folder, never only the folder the season template
        // names now (a flat library, `Season 1`, an edited template). Any
        // overlapping span counts: `S01E05-E06` and a lone `S01E06` retire
        // each other. Specials, extras and other seasons' files are not
        // this episode's (the scan and `own_season`, then each name read
        // again with the series' names, `files_to_retire`); a file whose
        // season is unclear is not replaced, and neither is one whose name
        // does not say it is the episode: it stays beside the new one.
        // A name the template gives says it, to no other episode: the new
        // file's, whatever the extension, or the one it has for the old
        // file's quality and group (`named_by_the_template`). Without the
        // series' name (`{episode.number:00}{ext}`) it reads as nothing
        // alone, and that is enough unless the file is known to be something
        // else (`TakenNames`) or another one says by its own name that it is
        // the episode. A file at exactly the new one's name is then not
        // replaced, and nothing can be placed over it (`name_held`). Else it
        // is among them even when the scan reads nothing off it: unlisted it
        // would be overwritten, unjudged and past the recycle bin.
        // A commentary kept beside the episode stays
        // (`SeriesFiles::is_commentary_beside`), and so beside a file under
        // that name.
        // NFOs and subtitles go with their file through the recycle bin's
        // companion sweep. A `.strm` stub counts as the episode's file.
        let mut name_held = false;
        // The files read as the episode that may be another one.
        let mut left_unsure: Vec<PathBuf> = Vec::new();
        // The commentaries kept beside it.
        let mut commentaries: Vec<PathBuf> = Vec::new();
        let existing_for_ep: Vec<(PathBuf, media::EpisodeSpan)> = {
            let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);
            // With sizes, which `ReleaseNames::picked_by_hand` tells two files
            // of one name apart by.
            let files = media::scan_series_folder(&cfg.media_root, &ctx.folder_name).await;
            let names = ReleaseNames::load(&state.db, ctx.series.id).await;
            let known = match folders_before.entry(ctx.series.id) {
                std::collections::hash_map::Entry::Occupied(read) => read.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                    crate::services::own_season::TakenNames::load(
                        &state.db,
                        &ctx.series,
                        &files,
                        &names,
                    )
                    .await,
                ),
            };
            let is_else =
                |path: &str| known.is_something_else(path, ep_num..=ep_last, &files, &names);
            // Links are not followed, and only "not found" means the name is
            // free: a link whose drive is offline is still the episode's
            // file, and placing the new one would replace the link.
            let taken = match tokio::fs::symlink_metadata(&dest_video).await {
                Ok(meta) => !meta.is_dir(),
                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
            };
            // Before the rest are told apart: a commentary's name says it is
            // the episode, and nothing of the `02.mkv` beside it.
            let (beside, holding): (Vec<_>, Vec<_>) = known
                .own(&files, &names)
                .into_iter()
                .filter(|f| f.episode_number <= ep_last && f.episode_last >= ep_num)
                .partition(|f| {
                    series_root.join(&f.filename) != dest_video
                        && (known.is_commentary_beside(f, &files, &names)
                            || taken && f.is_commentary())
                });
            commentaries.extend(beside.iter().map(|f| series_root.join(&f.filename)));
            let (unsure, holding): (Vec<_>, Vec<_>) =
                holding.into_iter().partition(|f| is_else(&f.filename));
            let new_name = dest_video.with_extension("");
            let (by_template, mut others): (Vec<_>, Vec<_>) = holding.into_iter().partition(|f| {
                series_root.join(&f.filename).with_extension("") == new_name
                    || named_by_the_template(cfg, ctx, &names, f, &joined_titles(f.episodes()))
            });
            let mut existing: Vec<media::EpisodeFile> = Vec::new();
            if taken || !by_template.is_empty() {
                let own_name = dest_video
                    .strip_prefix(&series_root)
                    .unwrap_or(&dest_video)
                    .to_string_lossy();
                let (named, unread) = split_by_own_name(&state.db, &ctx.series, by_template).await;
                let (others_named, _) =
                    split_by_own_name(&state.db, &ctx.series, others.clone()).await;
                let one_says_it = !named.is_empty() || !others_named.is_empty();
                let is_ours = |path: &str| {
                    !one_says_it || known.is_the_import(path, ep_num..=ep_last, &names)
                };
                let (ours, not_ours): (Vec<_>, Vec<_>) =
                    unread.into_iter().partition(|f| is_ours(&f.filename));
                existing.extend(named);
                existing.extend(ours);
                name_held = taken
                    && !existing.iter().any(|f| f.filename == own_name)
                    && (is_else(&own_name) || !is_ours(&own_name));
                if name_held {
                    // A wait comes back every tick, so no line for each file
                    // that stays.
                    existing.extend(others_named);
                    others.clear();
                } else {
                    others.extend(not_ours);
                }
            }
            for f in unsure.iter().filter(|_| !name_held) {
                log_left_in_folder(
                    &state.db,
                    LogCategory::PostProcess,
                    &ctx.series,
                    f,
                    &slot,
                    true,
                )
                .await;
            }
            left_unsure.extend(unsure.iter().map(|f| series_root.join(&f.filename)));
            existing.extend(
                files_to_retire(
                    &state.db,
                    LogCategory::PostProcess,
                    &ctx.series,
                    others,
                    &slot,
                )
                .await,
            );
            let mut existing: Vec<(PathBuf, media::EpisodeSpan)> = existing
                .into_iter()
                .map(|f| (series_root.join(&f.filename), f.span()))
                .filter(|(path, _)| *path != dest_video)
                .collect();
            if taken && !name_held {
                let span = media::EpisodeSpan {
                    season: Some(season),
                    first: ep_num,
                    last: ep_last,
                    special: false,
                    marked_season: None,
                };
                existing.push((dest_video.clone(), span));
            }
            existing
        };
        // The file at the name can be the one another file of the pack
        // replaces, so the rest go first, and again as long as some of them
        // land: the one it waits for may itself wait for a name. Not settled
        // until it is its turn again: the pass can stop before.
        if name_held
            && !to_file.is_empty()
            && put_off.insert(*file_idx, imported_count) != Some(imported_count)
        {
            settled.remove(file_idx);
            to_file.push_back(next);
            continue;
        }

        // The file is in the library already (same inode or same bytes: a
        // release grabbed again). It is no upgrade of itself: it stays
        // under the name it has, and the bookkeeping runs as for a file
        // that landed. A commentary beside the episode is asked too:
        // grabbed again, it would replace the episode.
        let already_there: Option<PathBuf> = {
            let src = src.clone();
            let candidates: Vec<PathBuf> = existing_for_ep
                .iter()
                .map(|(path, _)| path.clone())
                .chain(left_unsure)
                .chain(name_held.then(|| dest_video.clone()))
                .chain(commentaries)
                .collect();
            tokio::task::spawn_blocking(move || {
                candidates
                    .into_iter()
                    .find(|path| files_share_inode(&src, path) || files_same_content(&src, path))
            })
            .await
            .unwrap_or(None)
        };
        let (dest_video, dest_nfo) = match &already_there {
            Some(held) => (held.clone(), held.with_extension("nfo")),
            None => (dest_video, dest_nfo),
        };
        let existing_for_ep = if already_there.is_some() {
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "{} of '{}' is in the library already. Nothing was replaced.",
                    slot, ctx.series.title
                ),
                &format!("file={} grab_id={}", dest_video.display(), grab.id),
            )
            .await;
            Vec::new()
        } else {
            existing_for_ep
        };

        // The other direction of the overlap rule: a release covering
        // fewer episodes than a file it would retire is refused, as in
        // Sonarr. The grab ends failed, which blocklists it.
        if let Some((wider, wider_span)) = existing_for_ep
            .iter()
            .find(|(_, s)| s.first < ep_num || s.last > ep_last)
        {
            let reason = format!(
                "the file on disk holds {} and this release only covers {}; not replacing it",
                wider_span.label(),
                slot
            );
            if first_said(*file_idx) {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import of '{}' for '{}' skipped: {}",
                        filename_only, ctx.series.title, reason
                    ),
                    &format!("existing={}", wider.display()),
                )
                .await;
                crate::services::notifications::emit_import_failed(
                    state,
                    target_series_id,
                    Some(ep_num),
                    &src.display().to_string(),
                    &reason,
                )
                .await;
            }
            // Fail only the refused episodes' grab-time rows (a batch's
            // other files land in this pass, and `mark_completed` promotes
            // `grabbed` rows only), then rebuild their tags from the file
            // on disk. A pinned row is the user's and stays.
            let refused: Vec<i32> = resolved.episodes().collect();
            let _ = episode_tags::mark_grab_failed_for_episodes(
                &state.db,
                target_series_id,
                &grab.torrent_name,
                &refused,
            )
            .await;
            // A row the failure gave back (`completed`) is the file's own
            // and stays.
            let mut rebuild = false;
            for ep in &refused {
                let pinned = ctx.existing_tags.get(ep).is_some_and(|t| t.manual_override);
                if !pinned && !episode_tags::is_completed(&state.db, target_series_id, *ep).await {
                    let _ = episode_tags::clear_episode_tag(&state.db, target_series_id, *ep).await;
                    rebuild = true;
                }
            }
            if rebuild {
                let _ = crate::handlers::library::crud::reclassify_on_disk_episode(
                    state,
                    target_series_id,
                    ep_num,
                )
                .await;
            }
            failed_episodes.extend(resolved.episodes());
            continue;
        }

        // Place-then-swap: an upgrade lands at `staging_path` first and
        // only then retires the old file, so a failed placement (disk
        // full, interrupted copy) changes nothing. The swap is a
        // same-directory rename, and the old torrent leaves the client
        // only after it.
        let is_upgrade = !existing_for_ep.is_empty();
        if let Some(candidates) = unprobed_sources.take() {
            source_probes = probe_sources(&source_base, candidates).await;
        }
        if already_there.is_none() && !source_probes.contains_key(file_idx) {
            let this_one = vec![(*file_idx, src.clone())];
            source_probes.extend(probe_sources(&source_base, this_one).await);
        }
        // A sibling's file came along with a pack picked for this series, and
        // so did a series packed with a film, or the film.
        let came_along = target_series_id != grab.series_id;
        let nobody_picked = came_along
            && (!automatic
                || picked_for_one_entry
                || batch_episode_plan.named_entries.contains(file_idx));
        // What is in the file, before what its release is worth.
        if already_there.is_none()
            && let Some(probe) = source_probes.get(file_idx)
            && let Some(why) = playable::refusal(
                probe,
                file.size,
                ctx.runtime_minutes,
                picked_by_person && !nobody_picked,
            )
        {
            let refused: Vec<i32> = resolved.episodes().collect();
            // A later file can make the download wait for the library, and
            // this one is then met again.
            if first_said(*file_idx) {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import of '{}' for '{}' skipped: it is not {}. {}",
                        filename_only, ctx.series.title, slot, why
                    ),
                    &format!("file={} grab_id={}", src.display(), grab.id),
                )
                .await;
                crate::services::notifications::emit_import_failed(
                    state,
                    target_series_id,
                    Some(ep_num),
                    &src.display().to_string(),
                    &why,
                )
                .await;
            }
            if is_upgrade {
                give_back_episodes(state, ctx, &grab.torrent_name, &refused).await;
            }
            unusable.extend(refused.iter().copied());
            failed_episodes.extend(refused);
            continue;
        }
        // An automatic grab replaces a file only as an upgrade (never a
        // pinned one). A person's pick lands whatever it is, in the series
        // they picked it for: a sibling's files came along with the pack.
        // Those of episodes that were not missing came along with a batch
        // search's. Judged before anything is placed.
        if (automatic || batch_search || came_along)
            && is_upgrade
            && let Some((rejection, measured)) = automatic_replacement_refusal(
                state,
                cfg,
                ctx,
                grab,
                &resolved,
                &existing_for_ep,
                &src,
                filename_only,
                file.size,
                source_probes.get(file_idx).cloned().and_then(|p| p.json()),
            )
            .await
        {
            let refused: Vec<i32> = resolved.episodes().collect();
            if measured.rank() > best_refused.rank() {
                best_refused = measured;
            }
            // The import is whole without the file, whose episode the
            // library has: no failure, and what the grab wrote for that
            // episode is undone.
            if nobody_picked || batch_search {
                if batch_search {
                    refused_by_settings |= rejection.rests_on_settings();
                    kept.extend(refused.iter().copied());
                }
                if first_said(*file_idx) {
                    logger::info(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Keeping the file of '{}': '{}' came with '{}' and does not replace it. {}",
                            ctx.series.title,
                            filename_only,
                            grab.torrent_name,
                            rejection.message()
                        ),
                        &format!(
                            "existing={} grab_id={}",
                            existing_for_ep[0].0.display(),
                            grab.id
                        ),
                    )
                    .await;
                }
                let _ = episode_tags::clear_grab_rows_for_removal(
                    &state.db,
                    target_series_id,
                    &grab.torrent_name,
                    Some(&refused),
                )
                .await;
                // Where a whole import deletes the download at once
                // (`client_cleanup::remove_after_import`), the file would
                // go with it. Left behind, it stays.
                if cfg.post_processing_mode == "move" || client.protocol() == "usenet" {
                    settled.remove(file_idx);
                }
                continue;
            }
            let reason = format!("{} is not replaced. {}", slot, rejection.message());
            if first_said(*file_idx) {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import of '{}' for '{}' skipped: {}",
                        filename_only, ctx.series.title, reason
                    ),
                    &format!(
                        "existing={} grab_id={}",
                        existing_for_ep[0].0.display(),
                        grab.id
                    ),
                )
                .await;
                crate::services::notifications::emit_import_failed(
                    state,
                    target_series_id,
                    Some(ep_num),
                    &src.display().to_string(),
                    &reason,
                )
                .await;
            }
            give_back_episodes(state, ctx, &grab.torrent_name, &refused).await;
            refused_by_settings |= rejection.rests_on_settings();
            not_upgrades.extend(refused.iter().copied());
            failed_episodes.extend(refused);
            continue;
        }
        if name_held && already_there.is_none() {
            // Once some of a pack is dealt with, the pass is never repeated for
            // the rest.
            if imported_count + specials_imported == 0
                && failed_episodes.is_empty()
                && specials_refused.is_empty()
            {
                return Ok(ImportOutcome::NameTaken { file: dest_video });
            }
            if first_said(*file_idx) {
                let reason = format!(
                    "{} in the library has the name it would get, and is not known to be {}",
                    dest_video.display(),
                    slot
                );
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import of '{}' for '{}' skipped: another video has the name it would get",
                        filename_only, ctx.series.title
                    ),
                    &format!("existing={} grab_id={}", dest_video.display(), grab.id),
                )
                .await;
                crate::services::notifications::emit_import_failed(
                    state,
                    target_series_id,
                    Some(ep_num),
                    &src.display().to_string(),
                    &reason,
                )
                .await;
            }
            failed_episodes.extend(resolved.episodes());
            continue;
        }
        // The preflight asked this for a whole pack. Once a file of the
        // download has landed, the rest can't wait any more.
        if imported_count + specials_imported == 0 {
            let old_files: Vec<PathBuf> = existing_for_ep.iter().map(|(p, _)| p.clone()).collect();
            if let Some(reason) = retire::refusal(cfg, grab, &old_files).await {
                return Ok(ImportOutcome::CannotRetire { reason });
            }
        }
        let landing = if is_upgrade {
            staging_path(&dest_video)
        } else {
            dest_video.clone()
        };
        let placed = match &already_there {
            Some(_) => Ok(None),
            None => {
                do_file_op_below(
                    Path::new(&cfg.media_root),
                    &cfg.post_processing_mode,
                    &src,
                    &landing,
                )
                .await
            }
        };

        if placed.is_ok() && is_upgrade {
            // The imported grabs being replaced, by the routed series
            // (`find_imported_for_episode` reads routes too).
            let mut old_grabs: Vec<grabbed_torrents::GrabbedTorrent> = Vec::new();
            for ep in resolved.episodes() {
                for old in
                    grabbed_torrents::find_imported_for_episode(&state.db, target_series_id, ep)
                        .await
                        .unwrap_or_default()
                {
                    if !old_grabs.iter().any(|g| g.id == old.id) {
                        old_grabs.push(old);
                    }
                }
            }

            // No prior grab row for a file on disk (placed by hand, an
            // older mis-recorded list, a grab never imported): an orphan
            // upgrade. The disk wins; nothing gets `mark_replaced`.
            if old_grabs.is_empty() {
                logger::info(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Orphan upgrade: '{}' replacing {} file on disk (no prior imported grab)",
                        filename_only, slot
                    ),
                    &format!(
                        "series_id={}, existing_files={}, grab_id={}",
                        target_series_id,
                        existing_for_ep.len(),
                        grab.id
                    ),
                )
                .await;
            }

            // Retire the old files through the recycle bin, each with its
            // companions by its own stem (an old NFO's stem may differ
            // from the new one): all of them, or none.
            let old_files: Vec<PathBuf> = existing_for_ep
                .iter()
                .map(|(path, _)| path.clone())
                .collect();
            let mut replaces_a_link = false;
            for old_file in &old_files {
                replaces_a_link |= tokio::fs::symlink_metadata(old_file)
                    .await
                    .is_ok_and(|m| m.is_symlink());
            }
            // A refused recycle (bin not writable) must not become an
            // overwrite: undo the staging and skip this episode.
            if let Err(e) = recycle::recycle_episode_files(
                &state.db,
                &cfg.recycle_bin_path,
                Some(target_series_id),
                &ctx.series.title,
                &old_files,
            )
            .await
            {
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Upgrade for {} of '{}' skipped: the old file could not be recycled",
                        slot, ctx.series.title
                    ),
                    &format!("{e} release={}", grab.torrent_name),
                )
                .await;
                unstage_upgrade(&state.db, &cfg.post_processing_mode, &landing, &src).await;
                // With nothing landed the grab waits for it, like for a bin
                // that is down, and a try costs this one file.
                if imported_count + specials_imported == 0 {
                    retire::refused(grab, &e);
                    return Ok(ImportOutcome::CannotRetire { reason: e });
                }
                crate::services::notifications::emit_import_failed(
                    state,
                    target_series_id,
                    Some(ep_num),
                    &src.display().to_string(),
                    "the old file could not be recycled, so the upgrade was skipped",
                )
                .await;
                failed_episodes.extend(resolved.episodes());
                continue;
            }

            // The swap. A failure leaves the new file at the staged path,
            // named in the log.
            if let Err(e) = tokio::fs::rename(&landing, &dest_video).await {
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Upgrade for {} of '{}' stalled: the new file is staged at {} but could not be renamed into place",
                        slot,
                        ctx.series.title,
                        landing.display()
                    ),
                    &e.to_string(),
                )
                .await;
                crate::services::notifications::emit_import_failed(
                    state,
                    target_series_id,
                    Some(ep_num),
                    &src.display().to_string(),
                    &format!(
                        "the new file is staged at {} but could not be renamed into place: {e}",
                        landing.display()
                    ),
                )
                .await;
                failed_episodes.extend(resolved.episodes());
                continue;
            }

            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Replacing {} of '{}' with upgraded release",
                    slot, ctx.series.title
                ),
                &format!("old_grabs={}", old_grabs.len()),
            )
            .await;

            // Only noted here: after the loop, the ones this pass replaced
            // whole leave the client.
            for old_grab in old_grabs {
                if replaces_a_link {
                    old_grabs_linked.insert(old_grab.id);
                }
                old_grabs_touched.entry(old_grab.id).or_insert(old_grab);
            }

            // The old file's history rows become `replaced`, so the
            // episode's history shows the upgrade chain.
            for ep in resolved.episodes() {
                let _ =
                    episode_tags::mark_grab_history_replaced(&state.db, target_series_id, ep).await;
            }
        }

        match placed {
            Ok(link_error) => {
                // The NFO beside a file that was there before can be
                // somebody's own. An upgrade's old one went with its file.
                let kept_nfo = already_there.is_some() && is_file(&dest_nfo).await;
                if MetadataFiles::of(cfg) == MetadataFiles::Nfo && !kept_nfo {
                    let _ = nfo::write_multi_episode_nfo(
                        &dest_nfo,
                        &ctx.series_title,
                        season,
                        &nfo_entries,
                        ctx.runtime_minutes,
                    )
                    .await;
                }
                imported_count += 1;
                if cfg.import_extra_files {
                    let extensions = extras::parse_extensions(&cfg.extra_file_extensions);
                    // From the client's list, or a walk of the video's
                    // folder when Ryokan listed the videos itself.
                    let candidates: Vec<PathBuf> = if lone_file {
                        Vec::new()
                    } else if files_from_walk {
                        match src.parent() {
                            Some(dir) => {
                                let dir = dir.to_path_buf();
                                let exts = extensions.clone();
                                tokio::task::spawn_blocking(move || {
                                    extras::walk_extras(&dir, &exts)
                                })
                                .await
                                .unwrap_or_default()
                            }
                            None => Vec::new(),
                        }
                    } else {
                        // Only files the client downloaded (`wanted`),
                        // with the video loop's path checks: the name is
                        // the client's.
                        files
                            .iter()
                            .filter(|f| f.wanted)
                            .filter(|f| {
                                Path::new(&f.name)
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .map(|e| e.to_ascii_lowercase())
                                    .is_some_and(|e| extensions.contains(&e))
                            })
                            .filter(|f| match validate_relative_path_fragment(&f.name) {
                                Ok(()) => true,
                                Err(reason) => {
                                    tracing::warn!(
                                        file = %f.name,
                                        grab_id = grab.id,
                                        reason,
                                        "rejected suspicious subtitle entry in the client's file list"
                                    );
                                    false
                                }
                            })
                            .map(|f| Path::new(&source_base).join(&f.name))
                            .filter(|p| resolves_to_file_inside(p, Path::new(&source_base)))
                            .collect()
                    };
                    // Every video, wanted or not: a subtitle named after
                    // one left unticked is still that one's, and the lone
                    // video rule must not fire for a pack narrowed to one.
                    let videos: Vec<&Path> = files
                        .iter()
                        .filter(|f| is_video_file(&f.name))
                        .map(|f| Path::new(&f.name))
                        .collect();
                    let report = extras::import_subtitles(
                        &cfg.post_processing_mode,
                        &src,
                        &dest_video,
                        name_span,
                        &series_anchors,
                        &candidates,
                        &videos,
                    )
                    .await;
                    if report.skipped > 0 {
                        tracing::debug!(
                            skipped = report.skipped,
                            "subtitle import: destinations already present"
                        );
                    }
                    if !report.imported.is_empty() {
                        logger::info(
                            &state.db,
                            LogCategory::PostProcess,
                            &format!(
                                "Imported {} subtitle file(s) for {} of '{}'",
                                report.imported.len(),
                                slot,
                                ctx.series.title
                            ),
                            &report
                                .imported
                                .iter()
                                .map(|p| p.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", "),
                        )
                        .await;
                    }
                    for error in &report.errors {
                        logger::warn(
                            &state.db,
                            LogCategory::PostProcess,
                            &format!(
                                "Could not import a subtitle for {} of '{}'",
                                slot, ctx.series.title
                            ),
                            error,
                        )
                        .await;
                    }
                }
                imported_source_paths.push(src.display().to_string());
                touched_series.insert(target_series_id);
                landed_now.insert(
                    *file_idx,
                    grabbed_torrents::LandedFile {
                        series_id: target_series_id,
                        episodes: resolved.episodes().collect(),
                        path: dest_video.display().to_string(),
                    },
                );
                logger::info(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Imported {} of '{}'", slot, ctx.series.title),
                    &format!(
                        "mode={} dest={}",
                        mode_used(&cfg.post_processing_mode, link_error.as_ref()),
                        dest_video.display()
                    ),
                )
                .await;
                // Post-download classification of the landed file. Pinned
                // rows are left alone by the tag helpers. The source's
                // probe stands for the landed file (same inode or same
                // bytes); a file with none is probed here.
                let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);
                let post = source::classify_post_download_with_probe(
                    &state.db,
                    &dest_video,
                    Some(&series_root),
                    &grab.torrent_name,
                    Some(SeriesContext {
                        status: &ctx.series.status,
                        season_year: ctx.series.season_year,
                        end_year: ctx.series.end_year,
                    }),
                    grab.is_batch,
                    source_probes.remove(file_idx).and_then(|p| p.json()),
                )
                .await;
                let post = source::with_cached_page(&state.db, post, &grab.hash).await;
                // One tag row and one history row per episode the file
                // holds, all with the file's one verdict.
                let dest_basename = dest_video
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(filename_only)
                    .to_string();
                for ep in resolved.episodes() {
                    let pre_source = ctx
                        .existing_tags
                        .get(&ep)
                        .map(|t| t.source.clone())
                        .unwrap_or_default();
                    if post.needs_review {
                        let verdict = post.label();
                        crate::services::notifications::emit_classifier_needs_review(
                            state,
                            target_series_id,
                            ep,
                            post.confidence,
                            &verdict,
                        )
                        .await;
                    }

                    let persist_result = episode_tags::record_landed(
                        &state.db,
                        target_series_id,
                        ep,
                        &post,
                        &grab.torrent_name,
                        &name_ctx.release_group,
                    )
                    .await;
                    let _ = episode_tags::complete_grab_history(
                        &state.db,
                        target_series_id,
                        ep,
                        &episode_tags::LandedFile {
                            release_title: &grab.torrent_name,
                            release_group: &name_ctx.release_group,
                            quality_tag: &post.label(),
                            file_name: &dest_basename,
                            size_bytes: file.size,
                            is_batch: grab.is_batch,
                        },
                    )
                    .await;
                    if let Err(e) = persist_result {
                        logger::warn(
                            &state.db,
                            LogCategory::PostProcess,
                            &format!(
                                "Post-download tag persist failed for S{:02}E{:02}",
                                season, ep
                            ),
                            &e.to_string(),
                        )
                        .await;
                    } else {
                        logger::debug(
                            &state.db,
                            LogCategory::PostProcess,
                            &format!(
                                "Post-download classify S{:02}E{:02}: {} (conf={:.2})",
                                season,
                                ep,
                                post.label(),
                                post.confidence
                            ),
                            &format!("pre={}, post={}", pre_source, post.source.as_str()),
                        )
                        .await;
                        if post.needs_review {
                            logger::info(
                                &state.db,
                                LogCategory::PostProcess,
                                &format!(
                                    "Needs review: {} S{:02}E{:02}",
                                    ctx.series.title, season, ep
                                ),
                                &format!(
                                    "post-download classification {} flagged for review",
                                    post.label()
                                ),
                            )
                            .await;
                        }
                    }

                    imported_eps_by_series
                        .entry(target_series_id)
                        .or_default()
                        .push(ep);
                }

                // `Imported` once per file (as Sonarr), keyed on the first
                // episode. After the tag writes, which it reads.
                crate::services::notifications::emit_imported(
                    state,
                    target_series_id,
                    ep_num,
                    false,
                    is_upgrade,
                    &src.display().to_string(),
                    &dest_video.display().to_string(),
                )
                .await;
            }
            // The episode had no file when this one was weighed and has one
            // now. The next pass weighs it again, as an upgrade.
            Err(e)
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    && !is_upgrade
                    && dest_video.exists() =>
            {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Not importing '{}' over a file that turned up in the library meanwhile",
                        filename_only
                    ),
                    &format!("existing={} grab_id={}", dest_video.display(), grab.id),
                )
                .await;
                if imported_count + specials_imported == 0 {
                    return Ok(ImportOutcome::NotReady);
                }
                settled.remove(file_idx);
            }
            Err(e) => {
                if let Some(refusal) =
                    library_refuses::Refusal::of_file(&src, &landing, &e, &cfg.media_root).await
                {
                    refused_by_library.push((refusal, target_series_id));
                    continue;
                }
                // Met again when the rest of the download waits for the
                // library.
                if first_said(*file_idx) {
                    logger::error(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("File op failed for '{}'", filename_only),
                        &e.to_string(),
                    )
                    .await;
                    crate::services::notifications::emit_import_failed(
                        state,
                        target_series_id,
                        Some(ep_num),
                        &src.display().to_string(),
                        &e.to_string(),
                    )
                    .await;
                }
                // Whatever is at the landing path was there before: a file
                // op that fails leaves nothing under that name. A
                // `.ryokan-new` can be the only copy of a file a killed
                // pass had moved out of its download (`cut_short`).
                failed_episodes.extend(resolved.episodes());
            }
        }
    }

    let refused_by_library = refused_by_library
        .into_iter()
        .next()
        .map(|(first, _)| first);
    if landed_now.is_empty()
        && let Some(refusal) = refused_by_library
    {
        return Ok(ImportOutcome::LibraryRefuses {
            refusal,
            landed: false,
        });
    }

    // A pack that filled only the series it brought along: what could not
    // be read may be the very file it was picked for (a special numbered
    // `S02E08.5`), so it is no extra.
    if !own_special_landed && !imported_eps_by_series.contains_key(&grab.series_id) {
        for file_idx in &own_unread {
            settled.remove(file_idx);
        }
    }

    // One rule for every video that ended up nowhere: a wanted video the
    // pass did not settle is left behind, and the download is not
    // imported whole (`PartiallyImported.left`), so it stays in the
    // client. Counted whole, it would be deleted with the file's only
    // copy in it.
    let left: Vec<String> = files
        .iter()
        .enumerate()
        .filter(|(file_idx, file)| {
            file.wanted && is_video_file(&file.name) && !settled.contains(file_idx)
        })
        .map(|(_, file)| {
            Path::new(&file.name)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&file.name)
                .to_string()
        })
        .collect();
    if library_gone && imported_count + specials_imported > 0 {
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Import of '{}' stopped: the media root is not there anymore",
                grab.torrent_name
            ),
            &format!(
                "{} is not a folder Ryokan can see; {} file(s) were not placed and stay in the download. hash={}",
                cfg.media_root,
                left.len(),
                grab.hash
            ),
        )
        .await;
    }

    // The `grabbed` tag rows written for the claimed episodes: a file that
    // landed as a special, or in another slot than the list named, never
    // fills them, and nothing else would clear them. The rest of a download
    // still goes by what the grab claims.
    if !special_claims.is_empty() && refused_by_library.is_none() {
        let imported: HashSet<i32> = imported_eps_by_series
            .get(&grab.series_id)
            .map(|eps| eps.iter().copied().collect())
            .unwrap_or_default();
        let mut claimed: Vec<i32> = special_claims.into_iter().flatten().collect();
        claimed.sort_unstable();
        claimed.dedup();
        claimed.retain(|ep| !imported.contains(ep));
        // The grab's own rows, by release title, never by episode number:
        // a special picked from an episode's list took that episode's row
        // over, and the episode's file is on disk.
        if !claimed.is_empty() {
            let _ = episode_tags::clear_grab_rows_for_removal(
                &state.db,
                grab.series_id,
                &grab.torrent_name,
                Some(&claimed),
            )
            .await;
            // The row stops naming those episodes, or an upgrade or delete
            // of one would find this grab and remove the special's
            // torrent. A pack keeps its list, which only ever keeps a
            // download (`replaced_whole`).
            if !grab.is_batch {
                let mut landed: Vec<i32> = imported.into_iter().collect();
                landed.sort_unstable();
                let _ =
                    grabbed_torrents::update_episode_coverage(&state.db, grab.id, &landed, false)
                        .await;
            }
        }
    }
    if imported_count == 0 && refused_by_library.is_none() {
        if !failed_episodes.is_empty() {
            if specials_imported == 0 && specials_refused.is_empty() {
                if failed_episodes.len() == not_upgrades.len() {
                    return Ok(ImportOutcome::NotAnUpgrade {
                        refused_episodes: not_upgrades,
                        measured: best_refused,
                        settings_changed: refused_by_settings
                            && grabbed_torrents::upgrade_settings_changed(&state.db, grab.id).await,
                    });
                }
                if failed_episodes.len() == not_upgrades.len() + unusable.len() {
                    return Ok(ImportOutcome::Unusable {
                        refused_episodes: failed_episodes,
                    });
                }
            }
            return Ok(ImportOutcome::AllFailed {
                failed_episodes,
                failed_specials: specials_refused,
                behind_dead_links: false,
            });
        }
        if specials_imported > 0 {
            // A release of specials only. Stamp its sources for client
            // cleanup. A refused special keeps the grab partial.
            let _ = grabbed_torrents::stamp_imported_source_paths(
                &state.db,
                grab.id,
                &imported_source_paths,
            )
            .await;
            if !specials_refused.is_empty() || !left.is_empty() {
                return Ok(ImportOutcome::PartiallyImported {
                    failed_episodes: Vec::new(),
                    failed_specials: specials_refused,
                    left,
                });
            }
            return Ok(ImportOutcome::Imported);
        }
        if !specials_refused.is_empty() {
            // Nothing landed: every special's name holds a different
            // file. Failed keeps the download in the client.
            return Ok(ImportOutcome::AllFailed {
                failed_episodes: Vec::new(),
                behind_dead_links: dead_links == specials_refused.len(),
                failed_specials: specials_refused,
            });
        }
        // Every file of the batch search's pack was kept out, and no later
        // pass would take one.
        if !kept.is_empty() && !library_gone {
            crate::services::notifications::emit_import_failed(
                state,
                grab.series_id,
                None,
                &source_base,
                "Nothing in this batch is an upgrade over the files in the library.",
            )
            .await;
            return Ok(ImportOutcome::NotAnUpgrade {
                refused_episodes: kept,
                measured: best_refused,
                settings_changed: refused_by_settings
                    && grabbed_torrents::upgrade_settings_changed(&state.db, grab.id).await,
            });
        }
        return Ok(ImportOutcome::NotReady);
    }

    if refused_by_library.is_none() {
        let ticked: HashSet<(i64, i32)> = batch_episode_plan
            .slots
            .iter()
            .flat_map(|(file_idx, slot)| {
                let route = routes_by_file.get(file_idx);
                let series_id = route.map_or(grab.series_id, |(id, _)| *id);
                slot.episodes().map(move |episode| (series_id, episode))
            })
            .collect();
        unticked::undo_rows(
            &state.db,
            grab,
            &files,
            &routes_by_file,
            |file_idx| !routed_only && named_elsewhere[file_idx].is_none(),
            // As the preflight reads the pack's own files.
            own_numbering.map_or(pack_numbering, |tags| Numbering {
                reading: pack_numbering.reading,
                ..tags
            }),
            &ticked,
        )
        .await;
    }

    let _ =
        grabbed_torrents::stamp_imported_source_paths(&state.db, grab.id, &imported_source_paths)
            .await;
    // What this pass landed, by series and episode.
    let landed: HashSet<(i64, i32)> = landed_now
        .values()
        .flat_map(|file| file.episodes.iter().map(|n| (file.series_id, *n)))
        .collect();
    if refused_by_library.is_some() {
        let mut in_library = landed_before;
        in_library.extend(landed_now);
        let part = grabbed_torrents::FiledInPart {
            files: files.clone(),
            landed: in_library,
        };
        if let Err(e) = grabbed_torrents::set_filed_in_part(&state.db, grab.id, &part).await {
            logger::error(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Could not record which files of '{}' are in the library already",
                    grab.torrent_name
                ),
                &e,
            )
            .await;
        }
    }

    // Retire the old grabs this pass replaced whole (`replaced_whole`):
    // out of the client, and `replaced` with a pointer to this grab (not
    // `removed`, which is a cancel). A grab only partly replaced stays
    // `imported`, so the finished-seed sweep still removes it once its
    // seeding rules are met; `replaced` would leave it in the client for
    // good. After the `imported_count == 0` return, so a pass that landed
    // nothing touches no old grab. Nor does what an earlier pass landed count:
    // whether that replaced a link (`old_grabs_linked`) is not known any more.
    let mut deleter = client_cleanup::DownloadDeleter::default();
    for old_grab in old_grabs_touched.values() {
        if !replaced_whole(&state.db, old_grab, &landed).await {
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Keeping '{}' in the download client: this import did not replace all of it",
                    old_grab.torrent_name
                ),
                &format!(
                    "grab_id={} episodes={:?} replaced_by={}",
                    old_grab.id, old_grab.episode_numbers, grab.torrent_name
                ),
            )
            .await;
            continue;
        }
        if !old_grab.hash.is_empty() {
            // A download Ryokan saw leave its client (`client_removed_at`)
            // is never asked for again: what sits under that hash now is
            // someone else's, and a delete by hash takes it whatever its
            // category.
            if grabbed_torrents::client_removed_at(&state.db, old_grab.id)
                .await
                .is_some()
            {
                logger::debug(
                    &state.db,
                    LogCategory::DownloadClient,
                    &format!(
                        "Not asking the client to delete upgraded torrent {}: it had left the client already",
                        old_grab.torrent_name
                    ),
                    &old_grab.hash,
                )
                .await;
            } else if old_grabs_linked.contains(&old_grab.id) {
                logger::info(
                    &state.db,
                    LogCategory::DownloadClient,
                    &format!(
                        "Leaving upgraded torrent {} in the download client: the replaced library file was a symlink, which can name the torrent's own file",
                        old_grab.torrent_name
                    ),
                    &old_grab.hash,
                )
                .await;
            } else if grabbed_torrents::respects_seed_rules(&state.db, &old_grab.hash).await {
                // Keep a private tracker's seed rules: the old torrent
                // seeds on. It is still `mark_replaced` below.
                logger::info(
                    &state.db,
                    LogCategory::DownloadClient,
                    &format!(
                        "Skipping client delete for upgraded torrent {} (respect_seed_rules)",
                        old_grab.torrent_name
                    ),
                    &old_grab.hash,
                )
                .await;
            } else {
                // The old grab's own client, not this grab's: an upgrade
                // can cross protocols.
                let target = state
                    .resolve_grab_client_with_id(old_grab.download_client_id, &old_grab.hash)
                    .await;
                if let Some((client_id, client)) = target {
                    let deleted = deleter
                        .delete(&state.db, old_grab.id, &old_grab.hash, (client_id, &client))
                        .await;
                    match deleted {
                        Ok(true) => {}
                        Ok(false) => {
                            logger::info(
                                &state.db,
                                LogCategory::DownloadClient,
                                &format!(
                                    "Leaving upgraded torrent {} alone: the client does not list it under Ryokan's category",
                                    old_grab.torrent_name
                                ),
                                &old_grab.hash,
                            )
                            .await;
                        }
                        Err(e) => {
                            logger::warn(
                                &state.db,
                                LogCategory::DownloadClient,
                                &format!(
                                    "Could not remove upgraded torrent {} from the download client",
                                    old_grab.torrent_name
                                ),
                                &e,
                            )
                            .await;
                        }
                    }
                } else {
                    logger::warn(
                        &state.db,
                        LogCategory::DownloadClient,
                        &format!(
                            "Leaving upgraded torrent {} where it is: {}",
                            old_grab.torrent_name,
                            state.why_no_grab_client(old_grab.download_client_id).await
                        ),
                        &old_grab.hash,
                    )
                    .await;
                }
            }
        }
        let _ = grabbed_torrents::mark_replaced(&state.db, old_grab.id, grab.id).await;
    }

    // Series-level files once for each series a file landed in. Not into
    // a library that went away during the pass: the artwork copy makes
    // its destination's folders, the media root included.
    let library_there = !library_gone && media_root_is_there(&state.db, cfg).await;
    for series_id in &touched_series {
        if !library_there {
            break;
        }
        let Some(ctx) = series_ctx_cache.get(series_id) else {
            continue;
        };
        let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);

        // Artwork before the NFOs, whose `<art>` blocks name only the
        // files that are there: a missing one makes Jellyfin log an error
        // every scan.
        let poster_dest = series_root.join("poster.jpg");
        let season_poster_dest = ctx.season_dir.join("folder.jpg");
        let banner_dest = series_root.join("banner.jpg");
        let backdrop_dest = series_root.join("backdrop.jpg");

        let cover_source = ctx.cached_detail.as_ref().map(|d| d.cover_url.as_str());
        let banner_source = ctx.cached_detail.as_ref().map(|d| d.banner_url.as_str());

        let poster_outcome = copy_series_and_season_poster(
            &state.db,
            ctx.series.id,
            cover_source,
            &poster_dest,
            &season_poster_dest,
        )
        .await;
        let has_folder_poster = poster_outcome.season_folder;

        let banner_outcome = copy_series_banner_and_backdrop(
            &state.db,
            ctx.series.id,
            banner_source,
            &banner_dest,
            &backdrop_dest,
        )
        .await;

        // Plex's file, or nothing (`MetadataFiles`).
        if MetadataFiles::of(cfg) != MetadataFiles::Nfo {
            plexmatch::sync(&state.db, cfg, &ctx.series).await;
            continue;
        }

        // Written every import, so refreshed metadata reaches the media
        // server.
        let series_nfo = series_root.join("tvshow.nfo");
        let lookup = nfo::series_lookup(
            &state.db,
            &ctx.series,
            ctx.cached_detail.as_ref(),
            &cfg.media_root,
            &ctx.folder_name,
        )
        .await;
        let _ = nfo::write_series_nfo(
            &series_nfo,
            &ctx.series,
            ctx.cached_detail.as_ref(),
            &cfg.title_language,
            lookup,
            nfo::SeriesArt {
                poster: poster_outcome.series_root,
                banner: banner_outcome.series_banner,
                backdrop: banner_outcome.series_backdrop,
            },
        )
        .await;

        let season_nfo = ctx.season_dir.join("season.nfo");
        if nfo::is_free_or_ryokans(&season_nfo, "season", &ctx.series).await {
            let _ = nfo::write_season_nfo(
                &season_nfo,
                1,
                &ctx.series,
                ctx.cached_detail.as_ref(),
                &cfg.title_language,
                has_folder_poster,
            )
            .await;
        }
    }

    if let Some(refusal) = refused_by_library {
        return Ok(ImportOutcome::LibraryRefuses {
            refusal,
            landed: true,
        });
    }

    // A row written ahead of a send its process did not survive
    // (`AheadGrab`) has no episode list. The import above went by the
    // files' own names; what landed for the grab's own series goes onto
    // the row, so the lookups that find a grab by its episodes (an
    // upgrade's old torrent, an episode delete) find this one too.
    if grab.episode_numbers.is_empty()
        && let Some(episodes) = imported_eps_by_series.get(&grab.series_id)
    {
        let _ = grabbed_torrents::fill_episode_numbers(&state.db, grab.id, episodes).await;
    }

    if failed_episodes.is_empty() && specials_refused.is_empty() && left.is_empty() {
        Ok(ImportOutcome::Imported)
    } else {
        Ok(ImportOutcome::PartiallyImported {
            failed_episodes,
            failed_specials: specials_refused,
            left,
        })
    }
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
