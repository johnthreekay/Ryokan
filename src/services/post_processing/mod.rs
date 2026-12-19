use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{
    config, episode_tags, grabbed_torrents, local_metadata, metadata_cache, series,
};
use crate::services::download_client::DownloadClient;
use crate::services::jellyfin::MetadataFiles;
use crate::services::numbering::Numbering;
use crate::services::recycle::{self, RecycleKind};
use crate::services::source::{self, SeriesContext};
use crate::services::{logger, media, naming, nfo, plexmatch};

mod artwork_copy;
pub mod client_cleanup;
mod client_paths;
pub mod extras;
mod hashless;
mod state;
pub mod temp_sweep;

use artwork_copy::{copy_series_and_season_poster, copy_series_banner_and_backdrop};
pub use client_cleanup::{
    remove_stamped_source_paths, sweep_finished_seeds, sweep_finished_seeds_now,
};
pub(crate) use hashless::download_of as hashless_download;
pub(crate) use state::{ReleaseNames, claimed_ep_offset, fallback_ep_offset, folder_read_whole};
pub use state::{grab_is_stale, scan_library_for_unclassified, scan_series_for_unclassified};

/// `grabbed_torrents.failure_reason` written by the #205 stall timer, so
/// the blocklist row reads as "never became importable" rather than a
/// client error or a misgrab.
pub const IMPORT_STALLED_REASON: &str = "import_stalled";

/// `grabbed_torrents.failure_reason` for a grab Ryokan chose itself
/// whose files were all refused at import because none was an upgrade
/// over the file already on disk (see `automatic_replacement_refusal`).
pub const NOT_AN_UPGRADE_REASON: &str = "not_an_upgrade";

/// How long after boot the #205 stall timer stays quiet, in seconds.
/// `completed_seen_at` is wall-clock, so a grab stamped before a long
/// shutdown reads as stalled on the very first tick after boot, before
/// this process has retried it even once; a download mount that comes up
/// after Ryokan in boot order is the usual shape. Measured against
/// `AppState.start_time`.
pub const IMPORT_STALL_BOOT_GRACE_SECS: i64 = 15 * 60;

pub(crate) static POST_PROC_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// One gate per series, by library id: held open by each import that
/// files into the series' folder, and shut by a deletion of that folder.
/// Neither waits for the other ([`files_into`], [`deletes_files_of`]):
/// an import works from the folder it found when it began, so one whose
/// series was removed under it made the folder again for its sidecars,
/// and left an empty show in the media root.
static SERIES_FOLDER_GATES: LazyLock<
    std::sync::Mutex<HashMap<i64, std::sync::Arc<tokio::sync::RwLock<()>>>>,
> = LazyLock::new(Default::default);

fn series_folder_gate(series_id: i64) -> std::sync::Arc<tokio::sync::RwLock<()>> {
    SERIES_FOLDER_GATES
        .lock()
        .unwrap()
        .entry(series_id)
        .or_default()
        .clone()
}

/// Claim the series' folder for an import, until the guard drops.
/// `None` while its files are being deleted: the import does not begin.
fn files_into(series_id: i64) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
    series_folder_gate(series_id).try_read_owned().ok()
}

/// Claim the series' folder for deleting it, until the guard drops.
/// `None` while a download is being imported into it.
pub(crate) fn deletes_files_of(series_id: i64) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
    series_folder_gate(series_id).try_write_owned().ok()
}

/// Process-wide lock for `scan_library_for_unclassified`. Mirrors the
/// `RSS_SYNC_LOCK` / `EXTERNAL_SYNC_LOCK` shape — the supervised 6h
/// sweep awaits it, and the manual Run-now click `try_lock`s and
/// surfaces a friendly busy message instead of interleaving with the
/// supervised tick. Without this, a Run-now click during the
/// supervised cadence flipped the row's `last_started_at` /
/// `last_status` between the two runs' writes (cosmetic flicker on
/// Scheduled Tasks; not data-corrupting since the scan is read-mostly
/// but visible to the user).
pub static LIBRARY_CLASSIFY_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

// Completion and error detection goes through the trait's normalized
// `DownloadItemState` enum (`torrent.state_kind.is_complete()` etc.)
// rather than matching on the raw `state` string — the string is the
// client-native label (qBit: `"stalledUP"`; Deluge: `"Seeding"`), and
// the Phase 1 enum normalizes those into one representation for
// client-agnostic checks. Pre-refactor this function only knew qBit's
// string set, which silently skipped Deluge's completed torrents
// forever (#63 regression).

/// Decide whether a walked file's parsed episode number is one this
/// grab's import should claim.
///
/// SAB's `storage` field can be the parent complete dir (not the
/// per-job folder), so `walk_video_files` may sweep in stranger
/// episodes from sibling jobs. Without a guard, those strangers get
/// hardlinked AND trigger upgrade-replace on existing grabs for those
/// episodes — which incorrectly flips unrelated grabs to `replaced`.
///
/// Permissive cases (return `true`):
///   - `is_batch = 1` — batches legitimately span many episodes.
///   - File is covered by a route row — Phase-2 sibling-routed
///     imports are allowed to import any episode the route claims.
///   - `episode_numbers` is empty — legacy grabs from before the
///     column was reliably populated. Permissive-on-empty preserves
///     backward compatibility for those rows; tightening to
///     "everything must claim explicitly" would silently break
///     imports for any grab whose episode list never got stamped.
///
/// Strict case: parsed `raw_ep_num` must appear in
/// `grab.episode_numbers`.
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

/// The library slot(s) one file lands in: the first episode as parsed
/// from the name, the same after the route / cumulative offset, and the
/// last episode after the offset. A multi-episode file (issue #246,
/// `S01E05-E06`) spans `episode..=episode_last`; the ordinary file has
/// the two equal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedEpisode {
    raw_episode: i32,
    episode: i32,
    episode_last: i32,
}

impl ResolvedEpisode {
    /// Every library episode the file holds, first to last.
    fn episodes(&self) -> std::ops::RangeInclusive<i32> {
        self.episode..=self.episode_last
    }

    /// The same span in the file name's own numbering.
    fn raw_episodes(&self) -> std::ops::RangeInclusive<i32> {
        self.raw_episode..=self.raw_episode + (self.episode_last - self.episode)
    }

    /// True for a multi-episode file.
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
/// [`claimed_ep_offset`]. `numbering` is the target series' (#303): a
/// split part's bare `- 01` resolves to episode 0, an error, so the
/// file is skipped as an earlier entry's.
fn resolve_episode(
    span: media::EpisodeSpan,
    route_offset: Option<i32>,
    numbering: Numbering,
    claimed: &[i32],
    episode_count: i32,
) -> Result<ResolvedEpisode, String> {
    let episode_offset = route_offset.unwrap_or_else(|| match span.season {
        // A tag counts within its season, unless it names the TVDB season
        // a split part counts in (#303: `S06E07` is its episode 6).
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

/// The offset a routed file is read with (`resolve_episode`'s
/// `route_offset`). A route to the grab's own series under the single
/// absolute reading (#303, the parent route auto-expand writes for a
/// split part) is read with the series' numbering rather than the
/// route's fixed offset, so a tag counts the way auto-expand's coverage
/// rows read it: `S01E06` within season 1, `S06E07` on from 1st STAGE.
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

/// The slot a lone video with an unparseable name takes from the grab
/// row's own episode list (issue #246): a contiguous list of at most
/// `MAX_FILE_SPAN` episodes is the file's span, anything else narrows
/// to the first episode the way it did before spans existed. Only the
/// non-batch single-video path reaches this (the preflight owns every
/// batch), so the list is a release title's `05-06`, never a pack's.
pub(crate) fn span_from_grab_episodes(episode_numbers: &[i32]) -> Option<media::EpisodeSpan> {
    let first = *episode_numbers.first()?;
    let mut sorted: Vec<i32> = episode_numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let contiguous = sorted.windows(2).all(|w| w[1] == w[0] + 1);
    let last = *sorted.last()?;
    if contiguous && sorted.len() > 1 && last - sorted[0] < media::MAX_FILE_SPAN {
        return Some(media::EpisodeSpan {
            season: None,
            first: sorted[0],
            last,
            special: false,
        });
    }
    Some(media::EpisodeSpan::single(None, first))
}

/// Resolved batch plan from [`validate_batch_episode_map`].
#[derive(Debug, Default)]
pub(crate) struct BatchPlan {
    /// File index → destination slot for every file the loop imports.
    pub(crate) slots: HashMap<usize, ResolvedEpisode>,
    /// File index → index of the higher-version sibling that won the
    /// same slot (issue #204). The loop skips these with an info log.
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
}

/// What the preflight knows about a target series besides its
/// numbering and its names.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PackSeries {
    /// The series' final episode count (`series.episodes`), 0 when the
    /// provider gives none. Not the aired bound: a count that can be
    /// behind is no ceiling.
    pub(crate) episode_count: i32,
    /// [`first_season_only`].
    pub(crate) first_season_only: bool,
}

/// How many files past a series' last episode a pack may hold before
/// they read as another entry's run. A disc release splits an episode
/// in two, or numbers a bundled OVA on (`13` after twelve); a
/// following season is a dozen.
const OVERFLOW_ALLOWANCE: usize = 3;

const SKIP_OTHER_SEASON: &str = "its name gives a later season, and this series is a first season";
const SKIP_PAST_THE_END: &str =
    "it is one of a run numbered past the series' last episode, another entry's";

/// Whether the series can only be a first season: nothing comes before
/// it (an offset that was worked out and is 0), none of its names
/// carries a season, no later TVDB season is on record for it, and the
/// mappings have it as TVDB's first season. Where they do not place it,
/// it must have no prequel of any kind. A file tagged
/// for a later season (`S02E01`) is then another season's, not this
/// series' episode 1: a season 2 pack grabbed for the first season used
/// to be filed over the first season's episodes. Anything less sure is
/// not "first season only", and its tags count within their season as
/// they always did (a row not refreshed yet).
///
/// The offset alone is not enough: it counts the TV seasons before an
/// entry, and a season can follow a film. Made in Abyss: Retsujitsu no
/// Ougonkyou is TVDB's season 2, with a film for its one prequel and no
/// season in its names, and every `S02Exx` of it was refused.
async fn first_season_only(db: &sqlx::SqlitePool, row: &series::Series) -> bool {
    if row.cumulative_prior_episodes > 0 || row.cumulative_offset_season.is_some() {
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

/// Validate every wanted video in a batch before the import loop performs
/// upgrades or file operations. Inputs carry the exact route and series
/// cumulative offset used by execution, and the resolved plan returned here is
/// consumed by the loop. Validation and execution therefore cannot drift onto
/// different destination slots.
///
/// Unparseable and non-positive files are excluded from the plan rather than
/// failing it: batches routinely ship NCOP/NCED/PV/CM/menu extras that parse
/// to `None` by design, and an excluded file moves nothing, so skipping is
/// non-destructive. (The import loop re-derives the same verdict for files
/// absent from the plan and logs a per-file warning with series context.)
///
/// Two files resolving to the same destination slot are compared by release
/// version (issue #204): `E05` + `E05v2` keeps the v2 and lists the v1 under
/// `superseded`, since a group re-releasing one episode inside its own pack
/// is routine. Candidates that tie on version (true duplicates, or a
/// mis-parse) still fail the whole batch before any mutation — that
/// ambiguity has no safe per-file answer, and importing either file could
/// destroy the other.
///
/// A multi-episode file (issue #246) occupies every slot in its span and
/// is superseded as a whole when it loses any one of them; the slots it
/// held are then free for the files ranked below it, so `05-06v2` beside
/// `05` and `06v3` still imports episode 5 from `05`. At equal version a
/// single-episode file beats a multi-episode one: `OVA 01-02` beside `01`
/// and `02` imports the singles and skips the range file, which is what
/// happened before ranges parsed at all, instead of failing the pack.
/// Only two files of the same version and the same shape on one slot
/// fail closed.
/// `tv_series` holds the ids of target series whose AniList format is
/// TV (`media::is_tv_format`): only for those does a special marker in
/// a file name mean "special" rather than the series' own numbering.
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
pub(crate) fn validate_batch_episode_map_with_anchors<N: Into<Numbering> + Copy>(
    files: &[(usize, i64, Option<i32>, N, String)],
    tv_series: &HashSet<i64>,
    anchors: &HashMap<i64, crate::services::release_title::SeriesAnchors>,
    facts: &HashMap<i64, PackSeries>,
) -> Result<BatchPlan, String> {
    struct Entry<'a> {
        file_idx: usize,
        series_id: i64,
        version: u32,
        single: bool,
        resolved: ResolvedEpisode,
        name: &'a str,
    }
    /// A file whose name reads as an episode, before its number is
    /// resolved: the pack is read as a whole first.
    struct Named<'a> {
        file_idx: usize,
        series_id: i64,
        route_offset: Option<i32>,
        numbering: Numbering,
        span: media::EpisodeSpan,
        name: &'a str,
        lower: String,
    }
    let mut named: Vec<Named<'_>> = Vec::new();
    let mut specials: HashSet<usize> = HashSet::new();
    let mut skipped: HashMap<usize, &'static str> = HashMap::new();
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
        // A special of a TV series takes no slot: the name says so
        // (`OVA 01`, a bare `- OVA` with no number at all), or the
        // pack keeps it in a `Specials/` subfolder whatever it is
        // called there, unless the name says it is an extra. Discs keep
        // creditless openings and endings in `Specials/` too, and each
        // was filed as a special: `NCOP`, `NCED` and the real `OVA`
        // all came out `S00E01`, and the OVA found its slot taken.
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
        let Some(span) = parsed else {
            continue;
        };
        // A later season's tag for a series that can only be a first
        // season ([`first_season_only`]): another season's episode, not
        // this series' (`S02E01` is no episode 1 here).
        if span.season.is_some_and(|season| season > 1)
            && facts.get(series_id).is_some_and(|f| f.first_season_only)
        {
            skipped.insert(*file_idx, SKIP_OTHER_SEASON);
            continue;
        }
        named.push(Named {
            file_idx: *file_idx,
            series_id: *series_id,
            route_offset: *route_offset,
            numbering: (*numbering).into(),
            span,
            name: filename,
            lower,
        });
    }

    // A series whose bare numbers read either way (#30), and a pack
    // that settles it. Read one file at a time, a number past the
    // offset is absolute, so a sequel longer than everything before it
    // lost its own pack: Mob Psycho 100 II's `01` to `13` after a
    // twelve-episode first season had `13` at episode 1 beside `01`,
    // and the whole pack failed. A pack holding a number at or below
    // the offset is not numbered on from the earlier entries, and when
    // every number in it is an episode the series has, the numbers are
    // the series' own. Without the count nothing says so (both seasons
    // numbered through look the same from below), and the per-file
    // reading stands.
    let reads_either = |n: &Named<'_>| {
        n.route_offset.is_none()
            && n.span.season.is_none()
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
        entries.push(Entry {
            file_idx: n.file_idx,
            series_id: n.series_id,
            version,
            single: !resolved.is_multi(),
            resolved,
            name: n.name,
        });
    }

    // More than a few files past the series' last episode are another
    // entry's run (the season after it, numbered on), not this series'
    // episodes: a II + III pack filed all of III under II as episodes
    // 14 to 25. They are left where they are.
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

    // Strongest claim first: highest version, then a single-episode file
    // over a multi-episode one, then file order so the error below names
    // the same pair on every run. Each file in turn takes every slot it
    // covers, or is superseded by whichever earlier file already holds
    // one of them; a superseded file holds nothing, so what it covered
    // stays open for the files after it.
    entries.sort_by(|a, b| {
        b.version
            .cmp(&a.version)
            .then(b.single.cmp(&a.single))
            .then(a.file_idx.cmp(&b.file_idx))
    });
    let mut plan = BatchPlan {
        specials,
        skipped,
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
fn is_sample_file(path: &str) -> bool {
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
fn name_is_an_extra(path: &str, anchors: &crate::services::release_title::SeriesAnchors) -> bool {
    crate::handlers::grab::file_extra_tags(path, anchors)
        .iter()
        .any(|tag| matches!(*tag, "credits" | "promo"))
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

/// Validate an untrusted relative path fragment from a download client's
/// file-list API (`DownloadClient::get_files`) before joining it onto a
/// trusted base path.
///
/// `Path::join` with an absolute path **replaces** the base entirely
/// rather than appending — `Path::new("/data").join("/etc/passwd")`
/// resolves to `/etc/passwd`, not `/data/etc/passwd`. Likewise, parent-dir
/// components walk up out of the base. A torrent's file metadata can put
/// arbitrary strings in its file-list entries, so the post-processing
/// import loop must reject any name that would escape the source base
/// before composing the source path.
///
/// Cross-platform note: `Path::components` parses path syntax for the
/// current target. On Unix, `C:\Windows\foo` is a single `Normal`
/// component because `\` is not a separator — the raw-byte `\` check
/// catches Windows-style paths even on a Unix build, so the validator
/// behaves the same regardless of build target.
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

/// Walk `root` recursively and synthesize `DownloadFile` entries for
/// every video file found. Returns the names RELATIVE to `root` so
/// the caller can compose `root + name` to get an absolute path
/// matching the BT-shape `save_path + file.name` convention the
/// import loop already uses. Used as a fallback when a download
/// client's `get_files` returns empty for a completed torrent —
/// notably SAB, whose `mode=get_files` API only works for queue
/// items and returns nothing once a job moves to history.
///
/// All synthesized entries set `progress: 1.0` (anything visible
/// on disk has finished downloading by definition) and `wanted:
/// true`. Sizes come from `metadata.len()`, matching what
/// `is_video_file`'s caller does post-import.
///
/// Recursion guard: hard-stops at `MAX_WALK_DEPTH = 4` so a
/// pathological symlink loop or a deeply-nested archive can't hang
/// the import path. Real-world SAB extractions are 1 directory
/// deep (`<storage>/<filename.mkv>`); BT clients with multi-file
/// torrents go 2-3 deep at most.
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
            // Build the path relative to `root` so the caller's
            // `Path::new(&source_base).join(&file.name)` resolves
            // back to the absolute path. `strip_prefix` always
            // succeeds here because `path` is descended from `root`.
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

/// True when `a` and `b` resolve to the same inode (same device + same
/// inode number). Used by [`do_file_op`] to detect "src and dst already
/// point at the same bytes" cases — a re-import on top of a previously
/// hardlinked dst, or a misconfiguration that resolves both paths to
/// the same file. Without an early-out, the hardlink mode falls through
/// to `fs::copy` on `EEXIST`, and `fs::copy` on a self-overlapping path
/// truncates the shared inode to zero bytes (the read fd reads from the
/// inode the write fd just truncated). That corrupts both the user's
/// media file *and* the seeding source the torrent client still
/// references.
///
/// On non-Unix targets we fall back to plain path equality, which still
/// catches the misconfiguration case (caller passed identical paths)
/// but misses the "hardlinked elsewhere" case. Windows hardlinks are
/// rarer in this codebase's deployment shape (Docker / Linux is the
/// primary target) and the path-identity check is sufficient for the
/// catastrophic-data-loss scenario.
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

/// The mode an import actually used, for its log line, given the error
/// that made [`do_file_op_reporting`] copy instead of link. Hardlink
/// mode copies when the link fails, and the log used to say "hardlink"
/// either way, so a user whose every import was a full copy had no way
/// to tell. The cause is named only when the error says it: `EXDEV` is
/// the download and the library on two filesystems (or two Docker
/// mounts of one disk); anything else, such as `EPERM` from
/// `fs.protected_hardlinks` when Ryokan's user doesn't own the
/// download, is quoted as the system reported it.
pub(crate) fn mode_used(mode: &str, link_error: Option<&std::io::Error>) -> String {
    match link_error {
        Some(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            "copy (a hardlink wasn't possible: the download and the library are on different filesystems or Docker mounts)".to_string()
        }
        Some(e) => format!("copy (a hardlink wasn't possible: {e})"),
        None => mode.to_string(),
    }
}

/// Hardlink → copy fallback. For "move" mode: rename → copy+delete fallback.
/// A copy, in any mode, is staged beside the destination and renamed
/// into place ([`copy_staged`]).
///
/// Runs the whole operation under `spawn_blocking` because a Blu-ray
/// episode cross-device copy can easily be 1–4 GB and blocks for
/// multiple seconds; doing that on a tokio worker starves the RSS sync,
/// HTTP handlers, and other background tasks sharing the same runtime.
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

/// [`do_file_op_reporting`] for a destination in the library: the
/// folders `dst` is missing are made only below `media_root`
/// ([`create_dirs_below`]), never the root itself. An import files one
/// download for minutes, and a share that dropped in the middle was
/// made again on the local disk by the next file's own `create_dir_all`,
/// with the rest of the pack landing in it.
pub(crate) async fn do_file_op_below(
    media_root: &Path,
    mode: &str,
    src: &Path,
    dst: &Path,
) -> std::io::Result<Option<std::io::Error>> {
    place_file(mode, src, dst, Some(media_root.to_path_buf())).await
}

/// `create_dir_all(dir)` for a folder inside `root` that makes nothing
/// at or above `root`: each missing folder below it is made on its own,
/// so with the root gone the first one fails ("No such file or
/// directory") where `create_dir_all` would have made the root too. A
/// media root that is not there is a share that is not mounted
/// ([`media_root_is_there`]), and what is made in its place is on the
/// wrong disk. A `dir` that is not inside `root` is refused.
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
        // A symlinked source is imported as the file it names, never as
        // the link itself: `hard_link` links the symlink's own inode and
        // `rename` moves the link, so the library got a symlink whose
        // relative target resolves somewhere else from its new folder
        // (`fs::copy` always followed it). The callers' containment
        // checks canonicalize the same way, so the file that lands is
        // the one they verified. A link that resolves to nothing fails
        // here rather than landing dangling.
        let (src, link) =
            if std::fs::symlink_metadata(&src).is_ok_and(|m| m.file_type().is_symlink()) {
                (std::fs::canonicalize(&src)?, Some(src))
            } else {
                (src, None)
            };
        // No-op when src and dst already point at the same bytes — by
        // a prior hardlink import landing the same file twice, or by a
        // misconfiguration that resolves both to the same path. All
        // three modes need this guard: a self-overlapping `fs::copy`
        // truncates the shared inode (corrupting hardlink + copy modes)
        // and the move-mode cross-fs fallback's `remove_file(src)`
        // after the rename would delete the only surviving copy.
        if files_share_inode(&src, &dst) {
            return Ok(None);
        }
        match mode.as_str() {
            "move" if link.is_some() => {
                // Moving a link's target could take it from under
                // whatever else uses it: it can sit outside what was
                // handed over (a manual import with symlinks followed
                // pointing at a seeding download). Place it the way
                // hardlink mode does and consume only the link.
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
                // Same-fs rename is atomic and instant — the happy path.
                if std::fs::rename(&src, &dst).is_ok() {
                    return Ok(None);
                }
                // Cross-fs fallback: a staged copy, then the source goes.
                copy_staged(&src, &dst)?;
                // Source-remove failure is rare (qBit still holds the
                // file open, source dir is read-only, etc.) and the
                // file is safely at dst either way — but surface a warn
                // so the operator can spot duplicate state in qBit's
                // downloads directory.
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

/// Hardlink preferred, copy on failure (cross-fs). `std::fs::hard_link`
/// does NOT overwrite — it returns `EEXIST` if dst already exists.
/// Clean any pre-existing dst first so a re-import doesn't fall through
/// to the `fs::copy` fallback (which would silently degrade to a real
/// copy, breaking the seed-safe-via-shared-inode property the user
/// picked hardlink mode for). `do_file_op`'s same-inode short-circuit
/// already handled the "dst is the same file as src via prior hardlink"
/// case; reaching here means dst is a different file we're free to
/// replace. Returns the link error when it copied. Blocking;
/// `do_file_op` runs it under `spawn_blocking`.
fn link_or_copy(src: &Path, dst: &Path) -> std::io::Result<Option<std::io::Error>> {
    if dst.exists() {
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
/// bytes are written to `<dst>.ryokan-tmp` and renamed into place.
///
/// Every copy an import makes goes through here (copy mode, hardlink
/// mode falling back across filesystems, a cross-filesystem move). A
/// copy of a Blu-ray episode takes seconds to minutes, and a process
/// killed in the middle of one written in place left a truncated file
/// under the episode's final name, which a media server indexes and
/// the next scan counts as the episode. Killed here, what is left is a
/// `.ryokan-tmp` no scanner reads; the retry writes over it, and
/// `temp_sweep` removes one nobody came back for.
///
/// The rename replaces the destination's name rather than its bytes, so
/// another hard link to an old file at `dst` keeps its content.
/// Blocking; `do_file_op` runs it under `spawn_blocking`.
fn copy_staged(src: &Path, dst: &Path) -> std::io::Result<()> {
    let tmp = temp_sibling(dst);
    let placed = std::fs::copy(src, &tmp).and_then(|_| std::fs::rename(&tmp, dst));
    if placed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    placed
}

/// Whether `path` resolves (symlinks followed) to a regular file inside
/// `base`. Subtitles from the client's file list go through this: a
/// torrent can carry a symlink, and a `.srt` linking to the database
/// or the key file would otherwise be copied into the library, where
/// Jellyfin serves it. Strict, unlike the video loop's check: a file
/// that can't be resolved is skipped. A link that passes is imported as
/// the file it resolves to (`do_file_op`).
fn resolves_to_file_inside(path: &Path, base: &Path) -> bool {
    match (path.canonicalize(), base.canonicalize()) {
        (Ok(real), Ok(real_base)) => real.starts_with(&real_base) && real.is_file(),
        _ => false,
    }
}

/// The sources [`probe_sources`] probes just before the import loop
/// places its first file: files with a slot in the batch plan that the
/// grab claims by either numbering (`grab_claims_episode` on the raw
/// and the resolved span, so never narrower than the loop's claim).
/// A stranger from SAB's
/// shared complete folder, a special, a superseded version and a lone
/// file (no plan) are left to the loop.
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
/// `source_ffprobe::parallelism()` at once, keyed by file index; only a
/// source that is a file inside `source_base` (the loop refuses any
/// other before touching it). Nothing is cached under the source path
/// here; the loop caches the probe under the landed file's (and, for a
/// file `automatic_replacement_refusal` judges before it lands, under
/// the source's as well).
async fn probe_sources(
    source_base: &str,
    candidates: Vec<(usize, PathBuf)>,
) -> HashMap<usize, crate::services::source_ffprobe::ProbeJson> {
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
        .filter_map(|(idx, probe)| async move { probe.map(|p| (idx, p)) })
        .collect()
        .await
}

/// Sibling temp name an upgrade lands at before the swap (issue #202):
/// `.<basename>.ryokan-new` in the same directory as `dest`, so the
/// final step is an atomic rename. The leading dot matters: retiring
/// the old file goes through `recycle::recycle`, whose companion sweep
/// takes everything prefixed `<stem>.`, and a `<dest>.ryokan-new` name
/// would be swept away with the file it is about to replace. Not a
/// video extension, so library scans ignore a leftover from a crash
/// mid-swap; the next upgrade of the same slot lists it with the old
/// files and retires it.
pub(crate) fn staging_path(dest: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(dest.file_name().unwrap_or_default());
    name.push(".ryokan-new");
    dest.with_file_name(name)
}

/// Undo a staged placement after the old file could not be retired
/// (issue #202). Hardlink / copy modes still have the source, so the
/// staged file is simply removed. Move mode has already consumed the
/// source; the staged file is moved back so a retry sees the original
/// layout, and if even that fails the staged path is named in the log
/// so the file is recoverable by hand.
async fn unstage_upgrade(db: &sqlx::SqlitePool, mode: &str, landing: &Path, src: &Path) {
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

/// Build the naming context for one episode (#124). Quality and group
/// come from the grab-time `episode_quality_tags` row when present
/// (manual overrides included), otherwise from a filename-only pass
/// over the source name; both are the same pre-download signals the
/// grab itself was scored on.
/// Folder under the series folder that holds its specials, the
/// `Season 0` of Kodi / Jellyfin / Plex. Not a template: every
/// scanner recognizes this name.
pub const SPECIALS_FOLDER: &str = "Specials";

/// What [`import_special_file`] did.
enum SpecialOutcome {
    Imported,
    /// The destination already holds this file (the same inode, or a
    /// byte-identical copy from an earlier pass). Counts as done for
    /// the grab.
    AlreadyThere,
    /// The destination holds a different file. A special is never
    /// replaced, since no quality row exists to judge an upgrade by,
    /// and the grab is not done either: counting this as imported let
    /// client cleanup delete a download that never landed.
    Occupied,
}

/// Read size for [`files_same_content`].
const CONTENT_COMPARE_CHUNK: u64 = 1 << 20;

/// True when both paths exist and hold the same bytes; the copy-mode
/// twin of `files_share_inode` for "already placed". Length alone was
/// not enough: another release of the same special at the same size
/// (a v2 that only fixes a subtitle typo) read as placed, the grab
/// counted as imported, and client cleanup could delete a download
/// that never landed.
///
/// Compares lengths first, then the contents a chunk at a time,
/// stopping at the first difference. Two different releases nearly
/// always differ in the first chunk (mkvmerge writes a random segment
/// UID on every mux), so only a real earlier copy is read to the end.
/// A direct compare beats hashing here: both files are local, a hash
/// would read both in full every time, and nothing stores a hash of
/// the placed file to reuse. Any read error counts as different, which
/// leaves the download in the client. Blocking: call it from
/// `spawn_blocking`.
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
/// folder as `S00Exx`. No tag row, no history row, no notification:
/// the file is not an episode of the series. Two specials of one pass
/// that render the same name (`OVA 01` and `SP 01`) get the second
/// suffixed with its source stem, tracked in `taken`.
async fn import_special_file(
    state: &AppState,
    cfg: &config::Config,
    ctx: &SeriesImportCtx,
    src: &Path,
    filename_only: &str,
    span: media::EpisodeSpan,
    taken: &mut HashSet<PathBuf>,
) -> Result<SpecialOutcome, String> {
    let media_root = PathBuf::from(&cfg.media_root);
    let specials_dir = media_root.join(&ctx.folder_name).join(SPECIALS_FOLDER);
    {
        let dir = specials_dir.clone();
        let root = media_root.clone();
        tokio::task::spawn_blocking(move || create_dirs_below(&root, &dir))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("could not create {}: {e}", specials_dir.display()))?;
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
    if dest.exists() {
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
        return Ok(SpecialOutcome::Occupied);
    }
    do_file_op_below(&media_root, &cfg.post_processing_mode, src, &dest)
        .await
        .map_err(|e| e.to_string())?;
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
    Ok(SpecialOutcome::Imported)
}

/// The release the file on disk for an episode came from: the title on
/// the newest `completed` grab-history row that is not `incoming`'s.
/// Every grab path takes the episode's tag row over when it grabs, so
/// by import time that row describes the incoming release, and the
/// history is where the earlier one is still written down.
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

/// Why a grab Ryokan chose itself (`grabbed_torrents::is_automatic`)
/// may not replace the files on disk for the slot `src` resolves to,
/// or `None` when it may. The decision is [`source::judge_upgrade`],
/// the one RSS and the upgrade search make before they grab, made
/// again here because what is on disk can have changed since: a better
/// release grabbed later can land first, and autobrr and a search for
/// a missing episode judge nothing. Until this check, whichever
/// download finished last took the episode.
///
/// Refused outright: a series with its Upgrades switch off, and a
/// pinned episode. Otherwise the incoming file's classification (the
/// one the import would store for it, its ffprobe included) is judged
/// against each file it would retire. That file is described by its
/// tag row when the row is `completed`; a row the incoming grab took
/// over at grab time describes the wrong release, so the file is then
/// classified afresh under the release title its grab history names
/// (its probe is cached from its own import).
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
) -> Option<source::UpgradeRejection> {
    use crate::services::custom_formats::total_cf_score_for_release;
    use crate::services::release_title::release_fields;

    if !ctx.series.allow_upgrades {
        return Some(source::UpgradeRejection::SeriesUpgradesOff);
    }
    let pinned = |ep: i32| {
        ctx.existing_tags
            .get(&ep)
            .is_some_and(|t| t.manual_override)
    };
    if resolved.episodes().any(pinned)
        || existing.iter().any(|(_, span)| span.episodes().any(pinned))
    {
        return Some(source::UpgradeRejection::Pinned);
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
    let mut incoming_group = release_fields(&grab.torrent_name).group;
    if incoming_group.is_empty() {
        incoming_group = release_fields(source_name).group;
    }
    // A pack's title seldom carries the `v2` one of its files does.
    let title_revision = media::parse_release_revision(&grab.torrent_name);
    let file_revision = media::parse_release_revision(source_name);
    let candidate = source::UpgradeCandidate {
        classification: &incoming,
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

    for (path, span) in existing {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let stored = ctx.existing_tags.get(&span.first).filter(|t| {
            t.state == "completed" && (!t.source.is_empty() || !t.resolution.is_empty())
        });
        // The title of the release the file came from; empty when
        // nothing records one (a file from outside Ryokan).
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
        // No release record: no group (so no revision upgrade) and no
        // score, as `upgrade::judge_release_for_episode` reads a file
        // with no tag row. The renamed library file is not a release
        // title.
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
            revision: media::parse_release_revision(if title.is_empty() {
                file_name
            } else {
                title.as_str()
            }),
            release_group: &group,
            cf_score: (!title.is_empty()).then(|| {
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
        };
        if let Err(rejection) = source::judge_upgrade(&policy, &on_disk, &candidate, false) {
            return Some(rejection);
        }
    }
    None
}

/// Whether an import that landed `landed` (series id and episode, for
/// every file it placed) replaced the whole of what `old` holds, so
/// that `old`'s torrent has nothing left to seed or to import and can
/// leave the download client.
///
/// Every episode `old` claims, on its own row and on its routes to
/// sibling series, has to be among the landed ones. A list that claims
/// more than the torrent holds therefore only ever keeps it. A grab
/// whose own import was partial is never replaced whole: a file of it
/// failed to import and exists nowhere but in the download folder.
/// When the routes cannot be read the answer is no.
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

/// The naming tokens a file name alone gives: resolution, source label
/// and release group, each empty when the name doesn't say. What an
/// import names a file by when no tag row knows better.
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
    /// `series.cumulative_prior_episodes` once a refresh or first grab
    /// has written it (`series::absolute_offset_if_known`): the input
    /// of the `{episode.absolute}` naming token. `None` renders no
    /// absolute number.
    absolute_offset: Option<i32>,
    ep_meta: HashMap<i32, local_metadata::CachedEpisodeMetadata>,
    /// Cached AniList detail used to enrich episode + series NFOs with
    /// plot, genres, runtime, etc. `None` when the per-series metadata
    /// cache is empty — the NFO writers fall back to the minimal
    /// series-row-only shape.
    cached_detail: Option<crate::services::anilist::AnimeDetail>,
    runtime_minutes: Option<i32>,
    /// Snapshot of `episode_quality_tags` for this series at import
    /// start. Used by the per-file post-download reclassify path to
    /// decide whether to UPDATE in place vs INSERT a new row, and to
    /// log the prior source for diagnostics. Refreshed once per
    /// series-ctx build — safe because within a single import pass
    /// each episode is written at most once, so later files can't
    /// depend on earlier files' writes landing in this map.
    existing_tags: HashMap<i32, episode_tags::EpisodeQualityTag>,
    /// [`first_season_only`]: a file tagged for a later season is not
    /// this series' episode.
    first_season_only: bool,
}

impl SeriesImportCtx {
    /// The series' episode count from what the context already holds,
    /// in the order `monitoring::known_episodes` reads it (the
    /// row, the cached detail with its aired bound, the episode map),
    /// so the import and the search agree on which episodes exist.
    /// 0 when none of them knows.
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

/// Whether the configured media root is a folder Ryokan can see right
/// now. An import creates a series' folders below it and never the
/// root itself: a root that is missing is a share that is not mounted,
/// and one made in its place is on the wrong disk.
async fn media_root_is_there(media_root: &str) -> bool {
    let root = PathBuf::from(media_root);
    tokio::task::spawn_blocking(move || root.is_dir())
        .await
        .unwrap_or(false)
}

/// Resolve the [`SeriesImportCtx`] for `series_id`: loads the series
/// row, materializes its folder name + season directory, and warms up
/// the episode metadata and AniList detail caches. Split out of
/// [`import_torrent`] so a multi-series routed batch can reuse the same
/// context across files without re-running the expensive preamble.
async fn load_series_import_ctx(
    state: &AppState,
    cfg: &config::Config,
    series_id: i64,
) -> Result<SeriesImportCtx, String> {
    let series = series::get_by_id(&state.db, series_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("series {} not found", series_id))?;

    // Auto-generate folder_name from the series-folder template (#124)
    // if it was never set.
    // Empty (never set) or unusable (`.`, `..`, from a title written
    // before `sanitize_folder_name` handled dots and spaces together):
    // regenerate it from the template, which can't produce either.
    let folder_name = if !media::usable_folder_name(&series.folder_name) {
        if nfo::best_title(&series).trim().is_empty() {
            return Err(format!(
                "series '{}' has no usable title for folder name",
                series.title
            ));
        }
        let generated = naming::series_folder(
            &cfg.series_folder_format,
            &cfg.title_language,
            &naming::SeriesNames::from_series(&series),
        );
        // The uniqueness rule a new row gets (`series::upsert`): two
        // dots-only titles both render `Unknown Series`, and a remake
        // shares its original's title, so the plain name can be another
        // series' folder.
        let generated =
            series::unique_series_folder(&state.db, generated, series.season_year, Some(series.id))
                .await
                .map_err(|e| e.to_string())?;
        // Persist it so future imports skip this path.
        let _ = series::update_folder(&state.db, series.id, &generated).await;
        generated
    } else {
        series.folder_name.clone()
    };

    // `series_title` flows into `<showtitle>` in every episode NFO and
    // into the renamed filename stem, so it respects the user's
    // `title_language` preference. `folder_name` above stays on
    // `best_title` because it's a one-time persisted default — later
    // preference changes should not rename folders.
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
        let season_dir = season_dir.clone();
        let media_root = PathBuf::from(&cfg.media_root);
        tokio::task::spawn_blocking(move || {
            // Only the folders below the media root are this import's
            // to create (`media_root_is_there`).
            if !media_root.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("the media root {} is not there", media_root.display()),
                ));
            }
            create_dirs_below(&media_root, &season_dir)
        })
        .await
        .map_err(|e| format!("create season dir join: {}", e))?
        .map_err(|e| format!("create season dir: {}", e))?;
    }

    let ep_meta = local_metadata::get_episode_map_for_series(&state.db, series.id)
        .await
        .unwrap_or_default();

    // Cached AniList detail. Used to enrich both series and episode NFOs
    // (plot, year, rating, runtime, real genres) so Jellyfin doesn't have
    // to scrape its own metadata. Optional — falls back to the minimal
    // series-row-only NFO when the cache is empty.
    let cached_detail = metadata_cache::get_by_series_id(&state.db, series.id)
        .await
        .ok()
        .flatten()
        .map(|c| c.detail);
    let runtime_minutes = cached_detail.as_ref().and_then(|d| d.duration);

    // Load the full `episode_quality_tags` snapshot once here instead
    // of inside the per-file import loop. Previously this ran N times
    // per batch (one fetch per file) even though each file only writes
    // its own episode row and no inter-file read dependency exists.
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

/// Process a single completed torrent. Returns `true` if at least one file was
/// imported, `false` if there was nothing to do yet.
///
/// Outcome of an [`import_torrent`] call. Replaces the older
/// `Result<bool, String>` shape so the caller can distinguish four
/// states the prior bool flattened together:
///
/// - `NotReady` — torrent complete but no video files visible yet
///   (qBit still finalizing, the pack is all samples/.nfo, or the
///   client lists files Ryokan cannot find on disk: an unmounted or
///   unmapped download path). Leave the grab pending so the next tick
///   retries, until the #205 stall timer (`escalate_if_stalled`) gives
///   up on it.
/// - `Imported` — every video file landed.
/// - `PartiallyImported { failed_episodes }` — some files imported,
///   some failed (typically transient: disk full mid-copy, source
///   vanished, permission flake on one file). Mark the grab imported
///   so the user sees the partial success in the Downloads page, but
///   surface a single SUMMARY error log naming the missing episodes
///   so the failure is greppable in System → Logs rather than buried
///   among per-file errors.
/// - `AllFailed { failed_episodes }` — files were attempted but every
///   `do_file_op` failed. Mark the grab failed rather than leaving it
///   pending forever — the previous Ok(false) collapse meant a disk-
///   full pack would re-attempt every tick, generating duplicate
///   error logs without ever escalating to a user-visible failure.
pub(crate) enum ImportOutcome {
    NotReady,
    Imported,
    /// `failed_specials` are the file names of the specials that could
    /// not be filed; they have no episode number to go by. `left` are
    /// the names of the videos the pass put nowhere and did not count
    /// as failed (another season's in the pack, a series whose folder
    /// could not be made, a departed series' share): the download
    /// folder has their only copy.
    PartiallyImported {
        failed_episodes: Vec<i32>,
        failed_specials: Vec<String>,
        left: Vec<String>,
    },
    AllFailed {
        failed_episodes: Vec<i32>,
        failed_specials: Vec<String>,
    },
    /// Nothing landed, and every file that would have was refused for
    /// the same reason: the grab is one Ryokan chose itself, and the
    /// file is no upgrade over the one on disk. Nothing was changed.
    NotAnUpgrade {
        refused_episodes: Vec<i32>,
    },
    /// The grab was ended (Cancel download, Mark failed) while the
    /// import was still reading up on it. Nothing was placed, and the
    /// row stays as the person who ended it left it.
    Ended,
}

/// Phase 2: if the grab has routing rows in `grabbed_torrent_series`
/// (written by the auto-expand path when a megapack contained sibling
/// entries), each file is routed to the sibling's own library folder
/// instead of the parent's. Grabs without routes fall through to the
/// legacy single-series behavior where every file targets
/// `grab.series_id`.
async fn import_torrent(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
    torrent_hash: &str,
    torrent_save_path: &str,
    // Multi-client routing — the client this grab landed on, threaded
    // through from `run_once`'s per-grab resolution. Pre-PR-F this was
    // re-fetched here as `default_download_client()`, which silently
    // routed `get_files` to the wrong client for any pinned grab.
    client: &std::sync::Arc<dyn DownloadClient>,
    // The hold on the grab while its files are put in place
    // (`grabbed_torrents::begin_filing`), taken here once everything
    // the client and the providers are asked is answered, and kept by
    // the caller until the outcome is on the row.
    filing: &mut Option<grabbed_torrents::Filing>,
) -> Result<ImportOutcome, String> {
    let mut files = client
        .get_files(torrent_hash)
        .await
        .map_err(|e| format!("get torrent files: {}", e))?;
    // The wanted videos whose fate this pass has decided as anything
    // but "left where it is": landed, counted as failed, or not this
    // import's to file at all (a sample, a lower version of a file that
    // lands, an extra with no episode in its name, a stranger the grab
    // does not claim). Every other wanted video of the download is a
    // file left behind, by one rule after the loop, whatever kept it
    // from being filed.
    let mut settled: HashSet<usize> = HashSet::new();

    // The source base is the item's own save path as Ryokan sees it
    // (`run_once` maps it through the client row's Download path,
    // `client_paths`), not the client's download folder:
    //   1. SAB's `save_path` is the per-job extracted directory
    //      (e.g. `/downloads/complete/[Erai-raws].One.Piece-1158]/`).
    //      Using that as source_base + filename lands at the actual
    //      .mkv.
    //   2. For BT clients with per-category save paths (Deluge
    //      "Move completed on label", qBit per-category save paths)
    //      each torrent reports its own `save_path` below a common
    //      base, and the file names are relative to it.
    // A client that reports no save path (it can for a torrent still
    // fetching its metadata, never for a finished one) gives nothing
    // to import from yet. The fallback there used to be a path setting
    // from before clients had rows of their own, which named the whole
    // download folder.
    let source_base = torrent_save_path.to_string();
    if source_base.is_empty() {
        tracing::debug!(
            grab_id = grab.id,
            hash = %grab.hash,
            "import_torrent: the client reports no save path for this item yet"
        );
        return Ok(ImportOutcome::NotReady);
    }

    // Some clients (notably SAB) don't expose a per-file API for
    // completed jobs — `mode=get_files&value=<nzo_id>` only works
    // while the slot is in the queue, returning an empty list once
    // the job moves to history. Without a fallback, completed SAB
    // imports got stuck in NotReady forever. When `get_files` came
    // back empty AND the source directory exists locally, walk it
    // for video files. Synthesizes `DownloadFile` entries with
    // `progress: 1.0` (everything we see on disk has finished
    // downloading by definition) so the rest of the import loop
    // works unchanged.
    //
    // Only for a usenet client. A torrent client lists its files once
    // it has the metadata, so an empty list from one means the torrent
    // is not ready or no longer there (qBittorrent answers 404 for a
    // hash it does not hold, which its client reads as no files). A
    // single-file torrent's save path is the download folder every
    // other download shares, and walking it filed other downloads'
    // videos under this grab's series. With no files the import waits
    // below, and the next pass's listing says whether the torrent is
    // gone.
    //
    // Whether the file list below came from the client (every file,
    // subtitles included) or from Ryokan's own walk of the folder
    // (videos only); the subtitle import needs to know which.
    let files_from_walk = files.is_empty() && client.protocol() == "usenet";
    if files_from_walk {
        let walk_root = Path::new(&source_base).to_path_buf();
        if walk_root.is_dir() {
            // Recursive sync read_dir; cross the >5ms threshold easily on
            // a SAB BD-pack with hundreds of files. Hop to the blocking
            // pool so the supervised post-processing tick doesn't stall
            // the runtime while filesystem I/O waits.
            let walk_root_for_blocking = walk_root.clone();
            files = tokio::task::spawn_blocking(move || walk_video_files(&walk_root_for_blocking))
                .await
                .unwrap_or_default();
        } else {
            // SAB's `canonical_job_path` case-3 candidate (constructed
            // as `<storage>/<title>/` when SAB reports the parent
            // complete dir as `storage`) doesn't always resolve on
            // Ryokan's host view. Surface the miss here so a user
            // reporting "SAB job completed but never imported" has a
            // log line to grep for; without it the grab silently
            // stays pending and `client.get_files()` empty leaves no
            // breadcrumb for what went wrong.
            tracing::debug!(
                source_base = %source_base,
                grab_id = grab.id,
                hash = %grab.hash,
                "import_torrent: source_base is not a directory on Ryokan's view — \
                 SAB-canonical path may not resolve through download_path translation"
            );
        }
    }

    // Reject attacker-controlled path fragments before readiness and batch
    // planning. Unsafe entries are not part of the importable video set: they
    // must neither block a legitimate sibling nor make an otherwise single
    // video look like a batch. Keep the original vector untouched so route
    // indices still match the download client's canonical file indices.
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

    // A sample shipped beside the episode (`Sample/<name>.sample.mkv`,
    // `<name>-sample.mkv`; usual in usenet posts and some disc
    // releases) is no file to import. It made a one-episode grab a pack
    // of two, both names read as the same episode, and the tie failed
    // the grab and blocklisted the release. Left out only while the
    // download holds another video: a download that is one file called
    // a sample is imported as it always was.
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
            // #27 — log this at debug rather than silently looping. qBit
            // reported the torrent complete but its wanted file list may
            // still be finalizing. Waiting for the whole wanted video set is
            // what prevents a batch from being marked imported after only a
            // completed subset landed.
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

    // Misgrab guardrails: a fast download can finish before the sweep's
    // first look. Judge the file list now if nobody has; a misgrab is
    // never imported, and the sweep removes and blocklists it.
    //
    // The verdict is read back after judging, and a stored `misgrab`
    // stops the import whoever stamped it and whenever: the sweep ticks
    // at the same moment as this pass and stamps a grab the pass has
    // already read as pending, and the first writer's verdict is the
    // one that counts. Asking only "has nobody judged it?" let every
    // such grab through. Once a verdict is stored it never becomes
    // `misgrab` later (`stamp_verification` writes a NULL only), so
    // nothing has to be read again further down.
    //
    // "Nobody has judged it" includes a grab the sweep gave up on with
    // no file list to read (slow metadata, a client that was down):
    // that give-up is taken back here, now that the files can be read.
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

    // The client reports the download complete; its files also have to
    // be where Ryokan can read them. When none of the wanted videos is
    // at the path the client names (the download folder is not mounted
    // yet, or the client's path is not mapped onto Ryokan's view of
    // it), every file op below fails with "No such file", and the grab
    // was failed on its first tick and the release blocklisted for
    // good. That is a setup problem, not a bad release: wait as the
    // empty-list walk above does (#205), and let the stall timer give
    // up on it. A download with some of its files visible still goes
    // through, and the missing ones fail as before.
    if !files_from_walk {
        let sources: Vec<PathBuf> = video_files
            .iter()
            .map(|(_, file)| Path::new(&source_base).join(&file.name))
            .collect();
        let expected = sources.first().cloned();
        let any_visible = tokio::task::spawn_blocking(move || sources.iter().any(|p| p.exists()))
            .await
            .unwrap_or(true);
        if !any_visible {
            // Every tick lands here until the path resolves; one line
            // per grab every few hours is enough to act on.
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
                        expected
                            .as_deref()
                            .unwrap_or(Path::new(&source_base))
                            .display(),
                        grab.hash
                    ),
                )
                .await;
            }
            return Ok(ImportOutcome::NotReady);
        }
    }

    // The library's side of the same question. A media root that is
    // not there is a share that is not mounted: `create_dir_all` below
    // made the whole path on the local disk and the import landed in
    // it (a full copy, the link crossing filesystems), in a folder the
    // share hides as soon as it is back, with the download removed
    // from the client in move mode. Nothing under a missing root is
    // ever created. The import waits for as long as that takes
    // (`escalate_if_stalled`): the release did nothing wrong.
    if !media_root_is_there(&cfg.media_root).await {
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
                    "{} is not a folder Ryokan can see; check that the library is mounted. Retrying every tick. hash={}",
                    cfg.media_root, grab.hash
                ),
            )
            .await;
        }
        return Ok(ImportOutcome::NotReady);
    }

    // Phase 2: look up per-file routing rows written by the auto-expand
    // path. A non-empty result means this grab was an auto-expanded
    // batch and each file is tagged with the sibling series_id it
    // belongs to; an empty result is the legacy path where every file
    // routes to `grab.series_id` (pre-Phase-2 grabs, or Phase-2 grabs
    // where sibling detection returned nothing).
    let mut routes = grabbed_torrents::get_series_routes(&state.db, grab.id)
        .await
        .unwrap_or_default();

    // Grab-time auto-expand can fail when qBit's metadata wait times
    // out on a slow tracker (see the 180s wait in
    // `handlers::library::search::auto_expand_library_from_pack`). By
    // import time the file list is always available — if the grab was
    // a batch and no routes were written, retry sibling detection now
    // so siblings still land in their own folders instead of every
    // file falling back to the parent. Motivating case (#45): the
    // HorribleSubs JoJo P3 48-ep pack, where the grab-time wait timed
    // out and Egypt-hen never got auto-added.
    //
    // Down here, after the readiness, misgrab and visibility checks,
    // so a pack that waits does not run it on every tick (a provider
    // request, tag writes and two log rows each time), and so the
    // import's own verdict, which knows the series' alternate titles,
    // is the one stamped.
    //
    // At most once an hour for a grab, for the same reason: a pack
    // whose every file is left where it is (another season's tags)
    // comes back to wait from the end of the import, past this point,
    // and a retry that found no sibling writes no route to say it ran.
    //
    // Never for a pack that imports only what its routes name: its
    // siblings were found once, and the series whose route is missing
    // left the library. Looking again would add it back.
    let routed_only = grabbed_torrents::imports_routed_files_only(&state.db, grab.id).await;
    if routes.is_empty()
        && grab.is_batch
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
        match metadata_cache::get_by_series_id(&state.db, grab.series_id).await {
            Ok(Some(cached)) => {
                // A file the client was told to skip (a partial pick
                // from the file picker) never lands on disk, so it
                // must not widen the grab's episode coverage, backfill
                // a "downloading" tag, or add a sibling series. An
                // empty name keeps the index aligned with the client's
                // list; every parse-based pass ignores it.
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
                // Synthetic grab context. The per-episode tag rows
                // `expand_from_files` writes for new siblings get
                // their classifications overwritten by
                // `classify_post_download` further down, so
                // `ClassificationResult::unknown()` is fine here.
                // Release group and size are recoverable via post-
                // download paths too.
                let ctx = crate::services::auto_expand::AutoExpandGrabContext {
                    classification: crate::services::source::ClassificationResult::unknown(),
                    release_group: String::new(),
                    size_bytes: 0,
                };
                // The grab's own list, as at grab time, and never the
                // series' whole range: what is passed here is written
                // back to the row as what the grab covers.
                let _ = crate::services::auto_expand::expand_from_files_at_import(
                    &state.db,
                    &filenames,
                    &cached.detail,
                    grab.series_id,
                    &grab.episode_numbers,
                    grab.id,
                    &grab.torrent_name,
                    &ctx,
                )
                .await;
                // Reload regardless of return value: `expand_from_files`
                // writes routes when it detects siblings even if those
                // siblings were already tracked (added=0 but routes
                // written).
                routes = grabbed_torrents::get_series_routes(&state.db, grab.id)
                    .await
                    .unwrap_or_default();
            }
            Ok(None) => {
                // Rare but possible: a grab landed before the metadata
                // sync populated the cache for this series. Log so
                // operators can trace "batch imported but siblings
                // never added" without reading the code.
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

    // file_idx → (target series_id, episode_offset), flattened from
    // the routes table. `episode_offset` is subtracted from each
    // file's parsed episode number before the file is renamed /
    // tagged so absolute-numbered batches (e.g. smol Monogatari
    // S07E14 → Owari S2 E01 with offset 13) land under the correct
    // arc-local episode number. Offset is 0 for siblings with arc-
    // local numbering and for all legacy routes (via COALESCE in the
    // model read).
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
        match files_into(route.series_id) {
            Some(claim) => _filing_siblings.push(claim),
            None => return Ok(ImportOutcome::NotReady),
        }
    }

    // A pack one of whose series left the library: handed to a sibling
    // when the series it was grabbed for went
    // (`hand_shared_grabs_to_siblings`), or kept by its own series when
    // a sibling it also fed went (`route_only_packs_feeding`). The files
    // no route names were the departed series'. They used to fall back
    // to "the grab's series" below and landed in its folder as its own
    // episodes, over the ones it had, or failed the preflight for the
    // whole pack. They are nobody's, and are left where they are, which
    // keeps the download in the client like any other file left behind.
    if routed_only {
        video_files.retain(|(file_idx, _)| routes_by_file.contains_key(file_idx));
        if video_files.is_empty() {
            return Ok(ImportOutcome::NotReady);
        }
    }

    // Preserve the canonical qBit file index alongside each entry so
    // completed files can be correlated back to their route row. qBit
    // returns files in a deterministic order keyed by file index, so
    // `enumerate()` applied to the untouched `files` vec yields the
    // same indices that `detect_sibling_entries_in_pack` recorded at
    // grab time.
    // Resolve and validate the complete batch mapping before loading series
    // context, deleting an upgrade target, or moving/copying any source.
    // Duplicate destination slots fail the whole import without mutation;
    // unparseable extras (NCOP/PV/CM/menu files) are merely absent from the
    // plan and get skipped with a per-file warning in the loop below.
    // Trust the files we actually received over the stored classifier. Older
    // grabs can predate (or have missed) batch classification; allowing a
    // multi-video import through the single-file path would reintroduce the
    // duplicate-destination overwrite that this preflight prevents.
    let batch_episode_plan = if requires_episode_map_preflight(grab.is_batch, video_files.len()) {
        let mut numbering_by_series = HashMap::new();
        let mut anchors_by_series = HashMap::new();
        let mut facts_by_series: HashMap<i64, PackSeries> = HashMap::new();
        let mut tv_series: HashSet<i64> = HashSet::new();
        let mut batch_files = Vec::with_capacity(video_files.len());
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
                        .await
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("series {} not found", target_series_id))?;
                    if media::is_tv_format(&row.format) {
                        tv_series.insert(target_series_id);
                    }
                    anchors_by_series.insert(
                        target_series_id,
                        crate::services::grab_commit::series_anchors(&row),
                    );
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
                        },
                    );
                    let value = row.numbering();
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
        validate_batch_episode_map_with_anchors(
            &batch_files,
            &tv_series,
            &anchors_by_series,
            &facts_by_series,
        )?
    } else {
        BatchPlan::default()
    };
    let preflight_ran = requires_episode_map_preflight(grab.is_batch, video_files.len());
    // Layer 5's ffprobe for every video this pass may land, up to
    // `source_ffprobe::parallelism()` at once, instead of one by one
    // after each landing (a 12-file pack spent most of its import in 12
    // probes in a row). Run once, just before the pass places its first
    // file, so a grab that waits, is refused, or lands nothing probes
    // nothing: one whose series context cannot load (an unwritable
    // media root) comes back NotReady every tick, and probed its whole
    // pack each time.
    let mut unprobed_sources = Some(planned_sources(
        Path::new(&source_base),
        &video_files,
        &batch_episode_plan,
        grab,
        &routes_by_file,
    ));
    let mut source_probes = HashMap::new();
    // Specials of a TV series imported into (or already in) the
    // Specials folder; they carry no episode rows, so they count apart
    // from `imported_count`. `specials_written` dedupes the S00 names
    // within this pass (`OVA 01` and `SP 01` both render S00E01);
    // `special_claims` holds the grab's episode list per special so
    // the grab-time rows a special never fills are cleared below.
    let mut specials_imported = 0_usize;
    // Specials the folder already holds under a different file (see
    // `SpecialOutcome::Occupied`), and specials whose import errored.
    // The grab is not done while one of these is pending: its only
    // copy is in the download folder, and a grab counted as imported
    // whole is removed from the client with its files in move mode.
    let mut specials_refused: Vec<String> = Vec::new();
    let mut specials_written: HashSet<PathBuf> = HashSet::new();
    let mut special_claims: Vec<Vec<i32>> = Vec::new();

    // Lazily-loaded per-series context cache. The single-series case
    // fills exactly one entry; a multi-series routed batch fills one
    // entry per sibling touched.
    let mut series_ctx_cache: HashMap<i64, SeriesImportCtx> = HashMap::new();
    // Unique series_ids that had at least one file successfully
    // imported — drives the per-series NFO/poster write after the loop.
    let mut touched_series: std::collections::BTreeSet<i64> = std::collections::BTreeSet::new();
    // The episodes every file we landed holds, by target series. BTreeMap
    // for deterministic iteration order downstream, matching
    // `touched_series`'s BTreeSet so log interleaving is stable and
    // greppable.
    let mut imported_eps_by_series: std::collections::BTreeMap<i64, Vec<i32>> =
        std::collections::BTreeMap::new();
    let mut imported_count = 0_usize;
    // Source-side paths we successfully imported FROM. Persisted on
    // the grab row at the end of this function so the delete and
    // series-remove handlers can clean up SAB's complete dir
    // regardless of whether the inode-based fallback applies (only
    // hardlink mode shares inodes; copy mode has separate inodes,
    // move mode has no surviving source). Captured in
    // local-translated form (Ryokan's view of the path).
    let mut imported_source_paths: Vec<String> = Vec::new();
    // Episode numbers (post-offset, the same value the rest of the
    // codebase uses) that reached `do_file_op` but failed. Drives the
    // PartiallyImported / AllFailed branches below so partial failures
    // surface as a single summary log rather than scattered per-file
    // errors. Files that never reached the file op (couldn't parse an
    // episode number, offset produced a non-positive result, series
    // context failed to load) skip via `continue` and aren't counted —
    // those paths already log their own warning and aren't retryable
    // by re-running the file op.
    let mut failed_episodes: Vec<i32> = Vec::new();
    // Said once in a while for a file of a download that waits: one
    // holding nothing but another season's, or nothing but extras, or
    // whose series folder cannot be made, comes back every tick.
    let first_said = |file_idx: usize| {
        logger::first_in_window(
            &format!(
                "import-left:{}:{}:{}:{}",
                grab.id, grab.hash, grab.grabbed_at, file_idx
            ),
            std::time::Duration::from_secs(6 * 3600),
        )
    };
    // Whether a file the pass cannot place is the grab's own by the
    // numbers its name gives (`grab_claims_episode`, the rule the
    // episode path applies to a file it can place). One that is not is
    // a stranger: another job's file in a usenet folder every job
    // shares, which this grab did not leave behind.
    let claims_by_name = |file_idx: usize, span: Option<media::EpisodeSpan>| {
        let routed = routes_by_file.contains_key(&file_idx);
        match span {
            Some(span) => span
                .episodes()
                .any(|n| grab_claims_episode(grab.is_batch, routed, &grab.episode_numbers, n)),
            None => grab.is_batch || routed || grab.episode_numbers.is_empty(),
        }
    };
    // Whether Ryokan chose this release itself; such a grab replaces a
    // file on disk only as an upgrade over it. The episodes refused
    // for that reason are counted in `failed_episodes` too.
    let automatic = grabbed_torrents::is_automatic(&state.db, grab.id).await;
    let mut not_upgrades: Vec<i32> = Vec::new();

    // The imported grabs a file of this pass replaced an episode of,
    // by id. What becomes of each (out of the client and `replaced`,
    // or left as it is) is decided once after the file loop, when the
    // whole of what this pass landed is known: see `replaced_whole`.
    let mut old_grabs_touched: HashMap<i64, grabbed_torrents::GrabbedTorrent> = HashMap::new();

    // #303: which numbering the grab's own list is in under its series'
    // absolute reading (`grab_commit::grab_list_numbering`). Read once,
    // for the grab's own series only: a routed sibling never takes the
    // list.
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
                &GrabSeries::from_row(series),
                grab.is_batch,
            )
        })
    };

    // Everything the client and the providers are asked for this grab
    // has been answered. From here on the pass changes the library, so
    // the grab is claimed for it: a person can no longer end it
    // (`grabbed_torrents::end_unless_filing`), and one that was ended
    // while the file list was being read is not filed. It used to be:
    // a cancel pressed in that moment marked the row removed, and the
    // release still replaced the file on disk.
    match grabbed_torrents::begin_filing(&state.db, grab.id).await {
        Some(claim) => *filing = Some(claim),
        None => return Ok(ImportOutcome::Ended),
    }

    // Set when the media root went away while the pass was filing.
    let mut library_gone = false;
    for (file_idx, file) in &video_files {
        debug_assert!(!unsafe_video_indices.contains(file_idx));
        // The library is looked for again before each file. A share
        // that drops in the middle of a pack ends the pass here: what
        // has landed stays landed, and the rest stays in the download.
        if !media_root_is_there(&cfg.media_root).await {
            library_gone = true;
            break;
        }
        // Route this file: prefer the routes table (Phase 2 batch
        // auto-expansion), fall back to `grab.series_id` for legacy
        // grabs and for any completed video file whose index wasn't
        // covered by a route (e.g. extension mismatch between
        // `auto_search::is_media_filename` and [`is_video_file`]).
        //
        // `ep_offset` is computed below, once `ctx` is loaded and the
        // filename is parsed — the legacy fallback needs
        // `series.cumulative_prior_episodes` (#30) to pick the right
        // offset for absolute-numbered releases like
        // `[SubsPlease] Jujutsu Kaisen - 56` (which must land as S3 E9,
        // not S3 E56).
        let target_series_id = routes_by_file
            .get(file_idx)
            .map(|(sid, _)| *sid)
            .unwrap_or(grab.series_id);

        // Can't use the clean `Entry::or_insert_with_async` pattern
        // because the loader is async and `entry()` borrows the map
        // across the await. Branching on the Entry variant keeps the
        // hot path (cache hit) to a single lookup and only calls the
        // loader on a cold miss.
        let ctx = match series_ctx_cache.entry(target_series_id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                match load_series_import_ctx(state, cfg, target_series_id).await {
                    Ok(ctx) => entry.insert(ctx),
                    Err(e) => {
                        // Not settled, so the file counts as left
                        // behind: a pack whose other series lands is
                        // not imported whole while this one's folder
                        // cannot be made. It used to count as nothing,
                        // and the download was deleted with the file.
                        if first_said(*file_idx) {
                            logger::error(
                                &state.db,
                                LogCategory::PostProcess,
                                &format!(
                                    "Failed to load series context for id={}",
                                    target_series_id
                                ),
                                &e,
                            )
                            .await;
                        }
                        continue;
                    }
                }
            }
        };

        // Reject malicious file-list entries from the download client
        // before composing the source path. `file.name` originates in
        // torrent metadata and is fully attacker-controlled — without
        // this guard, an entry like `/etc/passwd` (or `../../escape`)
        // would let `Path::join` resolve outside `source_base` and the
        // hardlink/copy/move op would touch a host file the user never
        // intended to import. See issue #117.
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

        // Defense-in-depth: after the join, canonicalize both sides and
        // confirm the resolved source still lives under the resolved
        // base. Catches symlink games (a `legit.mkv` entry that resolves
        // to a symlink pointing at `/etc/passwd`) and any string-level
        // oversight the validator above might miss. A symlink that
        // passes is imported as the file it resolves to (`do_file_op`
        // canonicalizes it the same way), never as the link. Permissive on
        // canonicalize errors — the file may not yet exist on this
        // node's view, in which case `do_file_op` surfaces the real I/O
        // error downstream and there's nothing for an attacker to
        // dereference anyway.
        //
        // **TOCTOU residual**: there's still a race window between this
        // canonicalize check and the eventual `fs::rename` /
        // `fs::hard_link` inside `do_file_op`. A co-resident attacker
        // with write access to the source-base directory tree could
        // swap a legitimate `release.mkv` for a symlink to `/etc/passwd`
        // after this check passes but before the file op runs. The
        // string-level `validate_relative_path_fragment` (the loop's
        // first defense) is what handles the attacker-controlled-
        // metadata case from issue #117 fully — that's the primary
        // defense and runs before any FS access. Closing the residual
        // would require `O_NOFOLLOW`-style FD discipline through the
        // file ops, which is out of scope for the path-traversal fix
        // and doesn't apply to Ryokan's threat model anyway (the
        // process user already owns the source path; co-resident
        // attacker with write access there is a deeper compromise).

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

        // Batch imports consume the exact plan validated before this loop;
        // a batch file absent from the plan was preflight-skipped
        // (unparseable or non-positive) and re-derives the same verdict
        // here, landing in the warn-and-continue arms below. Singles use
        // the same resolver, retaining the legacy first-episode fallback
        // only when exactly one video exists.
        // Issue #204: a lower-version sibling of the file that won the
        // same slot in the batch preflight. Nothing to import; the
        // higher version lands instead.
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

        // A file the preflight read as an episode and found to be no
        // episode of this series (another season's tag, a run past the
        // series' end). Said here once, and not read again below. It is
        // left where it is, which keeps the download in the client,
        // unless it is a stranger to the grab.
        if let Some(reason) = batch_episode_plan.skipped.get(file_idx) {
            if !claims_by_name(*file_idx, name_span) {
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

        // A special of a TV series (Sonarr's Season 0): the preflight
        // set it aside for a batch; the single-file path reads the
        // name here. It goes to the Specials folder as `S00Exx`, with
        // no tag or history row, and never fails the grab.
        let is_special = batch_episode_plan.specials.contains(file_idx)
            || (!preflight_ran
                && media::is_tv_format(&ctx.series.format)
                && (name_span.is_some_and(|s| s.special)
                    || (name_span.is_none() && media::has_special_marker(&lower_name))
                    || (media::path_names_specials(Path::new(&file.name))
                        && !name_is_an_extra(&file.name, &series_anchors))));
        if is_special {
            // Whatever becomes of it below, it is not left unaccounted:
            // filed, a stranger, or one of `specials_refused`.
            settled.insert(*file_idx);
            // The ownership rule the episode path applies below
            // (`grab_claims_episode`): a batch, a routed file, or a
            // legacy grab with no episode list claims every file; a
            // single-episode grab claims a special only when the
            // release it grabbed is that special (`Show - OVA 01` from
            // the interactive list). A `- 05` grab whose folder holds a
            // pack's OVAs (SAB's parent complete dir, a torrent that is
            // really the whole BD) is a stranger to them; before
            // specials existed `OVA 01` parsed to episode 1 and the
            // rule below rejected it.
            let claimed = grab.is_batch
                || routes_by_file.contains_key(file_idx)
                || grab.episode_numbers.is_empty()
                || media::is_special_release(&grab.torrent_name);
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
            let span = name_span.unwrap_or(media::EpisodeSpan {
                season: None,
                first: 1,
                last: 1,
                special: true,
            });
            match import_special_file(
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
                Ok(SpecialOutcome::Imported) => {
                    specials_imported += 1;
                    special_claims.push(grab.episode_numbers.clone());
                    imported_source_paths.push(src.display().to_string());
                }
                Ok(SpecialOutcome::AlreadyThere) => {
                    specials_imported += 1;
                    special_claims.push(grab.episode_numbers.clone());
                }
                Ok(SpecialOutcome::Occupied) => {
                    specials_refused.push(filename_only.to_string());
                }
                Err(e) => {
                    specials_refused.push(filename_only.to_string());
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("Could not import special '{}': {}", filename_only, e),
                        &format!("series={}", ctx.series.title),
                    )
                    .await;
                }
            }
            continue;
        }
        let resolved = if let Some(resolved) = batch_episode_plan.slots.get(file_idx) {
            *resolved
        } else {
            let parsed = name_span;
            let fallback = if video_files.len() == 1 && routes_by_file.is_empty() {
                span_from_grab_episodes(&grab.episode_numbers)
            } else {
                None
            };
            // A span taken from the grab's own list is series-relative
            // already under the single absolute reading (#303: every
            // writer records the resolved episode for it), so no offset
            // comes off it a second time, unless the list predates the
            // reading and holds the title's own numbers. Under the
            // either-reading a list can still hold a title's own absolute
            // number, which the claim rule below settles as it always has.
            let from_grab_list = parsed.is_none()
                && fallback.is_some()
                && ctx.series.numbering().reading == crate::services::numbering::Reading::Absolute
                && grab_list_numbering(&ctx.series)
                    != crate::services::grab_commit::ListNumbering::TitlesOwn;
            let Some(span) = parsed.or(fallback) else {
                // An extra: no file an import places, so none it left
                // behind either.
                settled.insert(*file_idx);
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
            // The preflight's season rule for a lone file: a later
            // season's tag is no episode of a first season.
            if ctx.first_season_only && span.season.is_some_and(|season| season > 1) {
                if !claims_by_name(*file_idx, Some(span)) {
                    settled.insert(*file_idx);
                    continue;
                }
                if first_said(*file_idx) {
                    logger::warn(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("Skipping '{}': {}", filename_only, SKIP_OTHER_SEASON),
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
                    ctx.series.numbering(),
                )
            };
            match resolve_episode(
                span,
                route_offset,
                ctx.series.numbering(),
                claimed,
                ctx.known_episode_count(),
            ) {
                Ok(resolved) => resolved,
                // An earlier part's number (#303), or an episode 0.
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
        // `S01E05` / `S01E05-E06` for every log line about this file.
        let slot = resolved.slot_label(season);

        // Skip stranger files. See `grab_claims_episode` doc for the
        // full rationale and matrix of cases. A multi-episode file is
        // claimed when any episode it holds is (issue #246): a grab
        // recorded from a `- 05` title still owns the `05-06` file.
        // The grab row's list is series-relative when it came from an
        // episode endpoint, the Wanted page, or the picker (which
        // applies the cumulative offset at commit) and in the file's
        // own numbering when it was read off a title, so an
        // absolute-numbered file (`- 56` for episode 9 after 47 prior
        // episodes) matches by either.
        // The file's own number counts too, for grab rows that recorded a
        // title's number as it was: a Search-page grab that auto-added the
        // series before its offset was stored. Under the single absolute
        // reading (#303) the title says which numbering the list is in,
        // and only that one counts: with both, a grab for `[6]` (`- 07`)
        // also claimed a stray `- 06` beside it (episode 5) and replaced
        // the library's E05 with it. A title naming no episode cannot
        // say: both count while the download holds this one video (a
        // click on episode 7 before the split was stored, `[7]`, still
        // owns its `- 07`), and only the series' reading once it holds
        // more, where a raw number could claim a neighbor.
        let (raw_counts, resolved_counts) = {
            use crate::services::grab_commit::ListNumbering;
            let absolute_only =
                ctx.series.numbering().reading == crate::services::numbering::Reading::Absolute;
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
        // The grab's own episode: from here it lands, or it is one of
        // `failed_episodes`.
        settled.insert(*file_idx);
        // #303 — A list recorded before the split was stored names the
        // title's own number (`- 07` as `[7]`), and so does the `grabbed`
        // tag row the grab wrote. The file lands one slot lower (E06), so
        // nothing would ever fill or clear the row for 7: the Wanted page
        // dropped the episode as downloading for good. The cleanup after
        // the loop clears what this pass did not import.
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
        let ep_title = resolved
            .episodes()
            .map(title_for)
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" + ");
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

        // Destination name from the episode-file template (#124). The
        // quality and group tokens read the grab-time tag row when there
        // is one (it may carry a manual override), else a filename-only
        // classification of the source; the post-download reclassify
        // below still runs on the landed file, it just doesn't rename.
        let name_ctx = episode_name_context(
            ctx,
            // The row this release wrote, or one a person pinned. Another
            // release's (the file it replaces, a second download of the
            // episode) says nothing of this one.
            ctx.existing_tags
                .get(&ep_num)
                .filter(|t| t.manual_override || t.release_title == grab.torrent_name),
            ep_num,
            ep_last,
            &ep_title,
            filename_only,
            ext,
        );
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

        // Existing files for this episode slot. Read by the scan the
        // rest of the app counts the series' files with
        // (`media::scan_series_folder`: each name parsed back through
        // `parse_episode_span`, so it works for every template the
        // validator accepts and for files named under an earlier one or
        // by another tool), over the whole series folder. It used to be
        // the one folder the season template names now, so the old file
        // of a library kept flat, or under `Season 1`, or imported
        // before the template was edited, was not seen: the new file
        // landed beside it, nothing was retired, and the page went on
        // showing the old one. A file whose span overlaps the incoming
        // one counts (issue #246): `S01E05-E06` retires a lone `S01E06`,
        // and a lone `S01E06` retires `S01E05-E06`, since either would
        // leave two files claiming the same episode. Specials, extras
        // and another season's files are not this episode's (the scan
        // drops the first two, `own_season` the third, with a file whose
        // season is unclear: only what is known to be the series' is
        // replaced); the `.nfo`
        // and subtitles named after a file go with it through the
        // recycle bin's companion sweep, never as entries of their own;
        // a `.strm` stub (issue #287) is the episode's file to the
        // scanner, so the upgrade retires it too.
        let existing_for_ep: Vec<(PathBuf, media::EpisodeSpan)> = {
            let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);
            let files = media::scan_series_folders_batch(
                &cfg.media_root,
                vec![(ctx.series.id, ctx.folder_name.clone())],
            )
            .await
            .remove(&ctx.series.id)
            .unwrap_or_default();
            let total = i64::from(ctx.series.episodes.unwrap_or(0));
            crate::services::own_season::read_files(&state.db, ctx.series.id, total, files)
                .await
                .own
                .into_iter()
                .filter(|f| f.episode_number <= ep_last && f.episode_last >= ep_num)
                .map(|f| (series_root.join(&f.filename), f.span()))
                .collect()
        };

        // The file is in the library already: the same inode (a hard
        // link of this download), or a byte-identical copy. A release
        // grabbed again while its file was still there was taken for an
        // upgrade of itself: the library's file went to the recycle bin
        // as a deleted episode and was linked in again. It stays where
        // it is, under the name it has, and the grab's bookkeeping runs
        // for it as for a file that landed.
        let already_there: Option<PathBuf> = {
            let src = src.clone();
            let candidates: Vec<PathBuf> = existing_for_ep
                .iter()
                .map(|(path, _)| path.clone())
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

        // The other direction of the overlap rule (issue #246): a
        // release that covers fewer episodes than a file it would retire
        // is not imported, since the import would take the other
        // episode with it and the library would then hunt for it
        // again. Sonarr rejects the same import ("existing file contains
        // more episodes than this release"). The grab ends up failed,
        // which also blocklists the release for this series.
        if let Some((wider, wider_span)) = existing_for_ep
            .iter()
            .find(|(_, s)| s.first < ep_num || s.last > ep_last)
        {
            let reason = format!(
                "the file on disk holds {} and this release only covers {}; not replacing it",
                wider_span.label(),
                slot
            );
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
            // The grab-time rows this release wrote for these episodes
            // describe a file that never lands: fail them the way the
            // stall and misgrab paths do, but only for the refused
            // episodes, since a batch's other files land in this same
            // pass and `mark_completed` below promotes `grabbed` rows
            // only. Then rebuild the refused episodes' rows from the file
            // that is on disk (the reclassify core finds it by any held
            // episode), so the series page and the upgrade checks see the
            // real file's quality again instead of the refused release's.
            // A pinned row was never touched by the grab-time upsert and
            // stays as it is (`clear_episode_tag` would blank its state).
            // Cost: one ffprobe per refused file, under the import lock;
            // a pack with several singles refused against one range file
            // probes that file once per single.
            let refused: Vec<i32> = resolved.episodes().collect();
            let _ = episode_tags::mark_grab_failed_for_episodes(
                &state.db,
                target_series_id,
                &grab.torrent_name,
                &refused,
            )
            .await;
            // A row the failure above gave back (`completed`, with the
            // release the file came from) is the file's own and stays:
            // a rebuild can only guess at it.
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

        // Issue #202: on an upgrade, land the new file beside the
        // destination FIRST and only then retire the old one. The
        // previous order (recycle old, delete old torrent, then place)
        // left the user with no old file and no old torrent data when
        // the placement failed (cross-fs copy interrupted, disk full,
        // permissions), and with no recycle bin configured that loss
        // was permanent. Staging at `.<basename>.ryokan-new` makes the
        // failure mode "nothing changed": hardlink mode pays nothing
        // extra, copy / move pay the same cost they always did, just
        // before the old file is touched. The swap itself is a
        // same-directory rename, and the old torrent leaves the client
        // only after the swap.
        let is_upgrade = !existing_for_ep.is_empty();
        if let Some(candidates) = unprobed_sources.take() {
            source_probes = probe_sources(&source_base, candidates).await;
        }
        // A release Ryokan chose itself replaces a file only as an
        // upgrade over it (and never a pinned one); a release a person
        // picked lands whatever it is. Judged before anything is
        // placed, so a refusal changes nothing on disk.
        if automatic
            && is_upgrade
            && let Some(rejection) = automatic_replacement_refusal(
                state,
                cfg,
                ctx,
                grab,
                &resolved,
                &existing_for_ep,
                &src,
                filename_only,
                file.size,
                source_probes.get(file_idx).cloned(),
            )
            .await
        {
            let reason = format!("{} is not replaced. {}", slot, rejection.message());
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
            // As in the same-episodes refusal above: the rows this
            // release wrote for the refused episodes fail, and a tag
            // row it took over at grab time is rebuilt from the file
            // on disk. A row that is `completed` still describes that
            // file, and a pinned one was never touched; both stay.
            let refused: Vec<i32> = resolved.episodes().collect();
            let _ = episode_tags::mark_grab_failed_for_episodes(
                &state.db,
                target_series_id,
                &grab.torrent_name,
                &refused,
            )
            .await;
            for ep in &refused {
                let taken_over = ctx.existing_tags.get(ep).is_some_and(|t| {
                    !t.manual_override
                        && t.state != "completed"
                        && t.release_title == grab.torrent_name
                });
                // Given back by the failure above, the row is the file's
                // own again; only one with nothing to give back is rebuilt.
                if taken_over && !episode_tags::is_completed(&state.db, target_series_id, *ep).await
                {
                    let _ = episode_tags::clear_episode_tag(&state.db, target_series_id, *ep).await;
                    let _ = crate::handlers::library::crud::reclassify_on_disk_episode(
                        state,
                        target_series_id,
                        *ep,
                    )
                    .await;
                }
            }
            not_upgrades.extend(refused.iter().copied());
            failed_episodes.extend(refused);
            continue;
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
            // Check if this is an upgrade replacing a previously imported file.
            // If an older imported grab exists for this episode, this is an
            // upgrade — remove the old file and old torrent, then import the new one.
            //
            // Using `target_series_id` (the routed sibling) rather than
            // `grab.series_id` (the parent) is what makes per-sibling
            // upgrade detection work: `find_imported_for_episode`
            // unions across the legacy grabbed_torrents column and the
            // routes table, so a prior sibling-routed import still
            // surfaces here.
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

            // No matching prior grab row but disk has a file for this
            // SxxExx slot — treat it as an **orphan upgrade**. The disk
            // state is ground truth: a file exists, the user is grabbing
            // something new, they expect the new file to replace what's
            // there. Covers three historical shapes where the DB row
            // doesn't line up:
            //   1. Legacy batch grabs whose `episode_numbers` was
            //      mis-parsed from the release title before the current
            //      batch_episode_numbers logic existed (e.g. Kaizoku
            //      Season 3 packs stored as [3] instead of [1..12] —
            //      `find_imported_for_episode(series, 1)` misses them).
            //   2. Files manually dropped into the library from outside
            //      Ryokan (pre-existing rips, migration from another
            //      PVR) — no grab row ever existed.
            //   3. The original grab's row is in state='pending'
            //      (torrent stuck, crash mid-import) — not 'imported',
            //      so find_imported skips it.
            // The `mark_replaced` step is skipped when old_grabs is
            // empty — the new row simply replaces on disk without a
            // chain pointer. The replacing grab still shows up as
            // 'imported' in history; there's just no "replaced by"
            // backlink because nothing in the DB was the predecessor.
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

            // Retire the old file(s) to make way for the upgrade. Recycle
            // bin (#123): each old video moves into the bin with its
            // companions (the old NFO's stem may differ from the new
            // dest_stem when the episode title changed between grabs, so
            // the companion sweep keyed on the old stem is what catches
            // it); with no bin configured this is the permanent unlink
            // the upgrade path always did.
            let mut retire_failed = false;
            for (old_file, _) in &existing_for_ep {
                if let Err(e) = recycle::recycle(
                    &state.db,
                    &cfg.recycle_bin_path,
                    RecycleKind::Episode,
                    Some(target_series_id),
                    &ctx.series.title,
                    old_file,
                )
                .await
                {
                    retire_failed = true;
                    logger::error(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!(
                            "Failed to remove old file for upgrade: {}",
                            old_file.display()
                        ),
                        &e,
                    )
                    .await;
                }
            }
            // A refused recycle (bin configured but not writable) must not
            // turn into an overwrite: the swap below would replace the
            // file the bin was supposed to keep. Undo the staging, skip
            // this episode; the grab stays partially imported and the log
            // names the reason.
            if retire_failed {
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Upgrade for {} of '{}' skipped: the old file could not be recycled",
                        slot, ctx.series.title
                    ),
                    &grab.torrent_name,
                )
                .await;
                unstage_upgrade(&state.db, &cfg.post_processing_mode, &landing, &src).await;
                // Issue #118: a stalled upgrade is an import failure the
                // user wants to hear about, same as a failed placement.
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

            // Swap the staged file into place. Same directory, so this
            // is a rename; the old files are retired, so the
            // destination is free. A failure here is exotic (the
            // directory changed under us) and leaves the new file at
            // the staged path, named in the log.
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

            // The old grabs are only noted here. Their torrents leave
            // the client after the loop, and only the ones this pass
            // replaced whole.
            for old_grab in old_grabs {
                old_grabs_touched.entry(old_grab.id).or_insert(old_grab);
            }

            // Per-episode history counterpart: flip the old grab's
            // episode_grab_history row for this specific ep from
            // 'completed' to 'replaced' so the episode detail modal
            // mirrors what the Downloads tab shows. Without this the
            // old Kaizoku row and the new SubsPlease row both read
            // 'completed' in grab history, hiding the upgrade chain.
            // Stays inside the loop since episode_grab_history is
            // keyed on (series_id, episode_number) — one UPDATE per
            // episode is correct, not redundant.
            for ep in resolved.episodes() {
                let _ =
                    episode_tags::mark_grab_history_replaced(&state.db, target_series_id, ep).await;
            }
        }

        match placed {
            Ok(link_error) => {
                if MetadataFiles::of(cfg) == MetadataFiles::Nfo {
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
                // Subtitles that travel with the video (Sonarr's "Import
                // Extra Files"): named after the episode file so the
                // recycle bin retires them with it.
                if cfg.import_extra_files {
                    let extensions = extras::parse_extensions(&cfg.extra_file_extensions);
                    // The download's own files with a wanted extension:
                    // from the client's list, or a walk of the video's
                    // folder when Ryokan listed the videos itself.
                    let candidates: Vec<PathBuf> = if files_from_walk {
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
                        // Only files the client downloaded (`wanted`;
                        // a narrowed batch leaves the rest at priority
                        // 0, so they are not on disk), with the same
                        // path-fragment check the video loop applies:
                        // the name comes from the client, and a `../`
                        // or absolute entry would otherwise be joined
                        // onto the source base and land in the library
                        // as a subtitle.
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
                    // Every video the download holds, wanted or not:
                    // the "one video, so every subtitle is its" rule in
                    // `find_subtitles` must not fire for a pack the
                    // user narrowed to one episode.
                    let videos_in_download =
                        files.iter().filter(|f| is_video_file(&f.name)).count();
                    let report = extras::import_subtitles(
                        &cfg.post_processing_mode,
                        &src,
                        &dest_video,
                        name_span,
                        &candidates,
                        videos_in_download,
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
                // The early `claims_this_episode` guard above already
                // filtered out stranger files for this grab — so any
                // file reaching this point is a legitimate import,
                // and its source path is safe to stamp.
                imported_source_paths.push(src.display().to_string());
                touched_series.insert(target_series_id);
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
                // Post-download re-classification (Layers 5 + 6). Runs ffprobe
                // on the landed file and walks the series directory for BD
                // artifacts, then upserts episode_quality_tags.
                // Rows with manual_override = 1 are left alone by the DB
                // helpers so user tags stick.
                // The source's probe stands for the landed file: the same
                // inode when linked or moved on one filesystem, the same
                // bytes when copied. A file with none is probed here.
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
                    source_probes.remove(file_idx),
                )
                .await;
                // One tag row, one history row, and one set of events
                // per episode the file holds (issue #246): the file is
                // classified once and every episode in its span gets
                // the same verdict, so `S01E05-E06` reads as present
                // for both episodes everywhere the tag table is read.
                let dest_basename = dest_video
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(filename_only)
                    .to_string();
                for ep in resolved.episodes() {
                    // Snapshot loaded once per series in
                    // `load_series_import_ctx`; see
                    // `SeriesImportCtx::existing_tags` for why
                    // refreshing per-file is unnecessary.
                    let pre_source = ctx
                        .existing_tags
                        .get(&ep)
                        .map(|t| t.source.clone())
                        .unwrap_or_default();
                    // Issue #118 — fire `ClassifierNeedsReview` when the
                    // post-download classifier flips this row into
                    // needs-review. Default-off in the per-event matrix
                    // because a reclassify sweep can produce hundreds of
                    // rows in a short window; users who want it opt in.
                    // The emit is keyed on `post.needs_review` (the
                    // in-memory ClassificationResult), not the DB row,
                    // since the helper below would have to re-read.
                    if post.needs_review {
                        let verdict = post.label();
                        // The event field is i32 representing the
                        // percent (0..=100). `post.confidence` is f32 in
                        // [0.0, 1.0], so cast directly truncates 0.50
                        // to 0 — Discord then renders "0%" for any
                        // sub-1.0 verdict, which is every needs-review
                        // case. Multiply by 100 first so the value sent
                        // matches the percent the user expects.
                        let confidence_pct = (post.confidence * 100.0).round() as i32;
                        crate::services::notifications::emit_classifier_needs_review(
                            state,
                            target_series_id,
                            ep,
                            confidence_pct,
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
                        // If the post-download classifier flipped into
                        // needs_review, surface at INFO so the user can
                        // find it in the review list.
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

                // Issue #118 — fire `Imported` once per file, like Sonarr,
                // keyed on the first episode; a two-episode file is one
                // import, not two. Sequenced AFTER the tag writes above so
                // the DB lookup inside `emit_imported` reads the
                // post-download `quality_tag`. Quality tag is best-effort:
                // if the persist errored, the helper falls back to an
                // empty tag rather than skipping the dispatch, since the
                // file did land.
                crate::services::notifications::emit_imported(
                    state,
                    target_series_id,
                    ep_num,
                    &src.display().to_string(),
                    &dest_video.display().to_string(),
                )
                .await;
            }
            Err(e) => {
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("File op failed for '{}'", filename_only),
                    &e.to_string(),
                )
                .await;
                // Issue #118 — fire `ImportFailed` per-file. Captures
                // the file-op error string (cross-fs copy failure,
                // permission denied, disk full, ENOSPC). Episode
                // number is known here because the `claims_this_episode`
                // guard above resolved it.
                crate::services::notifications::emit_import_failed(
                    state,
                    target_series_id,
                    Some(ep_num),
                    &src.display().to_string(),
                    &e.to_string(),
                )
                .await;
                // A copy that died part-way (disk full, the hardlink
                // fallback's `fs::copy`) leaves a partial file at the
                // landing path: the hidden `.ryokan-new` on an upgrade,
                // the destination itself on a first import. Neither is
                // a finished file; drop it so the slot reads as empty on
                // the next pass. Best effort: the same-inode guard means
                // a landing that is the source's own link never gets
                // here with `Err`.
                if landing.is_file() && !files_share_inode(&src, &landing) {
                    let _ = tokio::fs::remove_file(&landing).await;
                }
                failed_episodes.extend(resolved.episodes());
            }
        }
    }

    // One rule for every way a video of the download ends up nowhere:
    // a wanted video this pass did not settle is left where it is, and
    // a download that holds one is not imported whole
    // (`ImportOutcome::PartiallyImported.left`), so it stays in its
    // client. Counted as whole, it was deleted with the file in it (in
    // move mode and for a usenet job at once, otherwise once it had
    // seeded), and that was the file's only copy. What gets a file here:
    // another entry's episodes in the pack (the preflight's skips, the
    // lone file's season rule, an earlier part's number), a series whose
    // folder could not be made, a pack's files for a series that left
    // the library, a name refused as unsafe, and whatever the pass did
    // not reach because the library went away under it. A new way out
    // of the loop above lands here too unless it says otherwise.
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

    // The picker (and auto-expand's backfill) wrote `grabbed` tag rows
    // for the episodes the grab claimed; a file that landed as a
    // special, or in another slot than the list named (#303, a list
    // recorded before a split offset was stored), never fills them, and
    // nothing else would clear them.
    if !special_claims.is_empty() {
        let imported: HashSet<i32> = imported_eps_by_series
            .get(&grab.series_id)
            .map(|eps| eps.iter().copied().collect())
            .unwrap_or_default();
        let mut claimed: Vec<i32> = special_claims.into_iter().flatten().collect();
        claimed.sort_unstable();
        claimed.dedup();
        claimed.retain(|ep| !imported.contains(ep));
        // The grab's own rows for those episodes, by its release title:
        // a `grabbed` row goes back to the file it displaced, or is
        // deleted when there was none, and the grab's history row
        // becomes `removed`. Clearing by episode number deleted the row
        // of an episode whose file is on disk (a special picked from
        // that episode's list took the row over at grab time) and
        // marked that file's history removed.
        if !claimed.is_empty() {
            let _ = episode_tags::clear_grab_rows_for_removal(
                &state.db,
                grab.series_id,
                &grab.torrent_name,
                Some(&claimed),
            )
            .await;
            // The grab is not those episodes' download, so its row stops
            // naming them: an upgrade of one, or its deletion, found this
            // grab by its list and took the special's torrent out of the
            // client. A pack keeps its list, which only ever keeps a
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
    if imported_count == 0 {
        // Distinguish "no video files visible yet" (handled earlier as
        // NotReady) from "video files were attempted but every one
        // failed." The latter shouldn't sit pending forever.
        if !failed_episodes.is_empty() {
            if specials_imported == 0
                && specials_refused.is_empty()
                && failed_episodes.len() == not_upgrades.len()
            {
                return Ok(ImportOutcome::NotAnUpgrade {
                    refused_episodes: not_upgrades,
                });
            }
            return Ok(ImportOutcome::AllFailed {
                failed_episodes,
                failed_specials: specials_refused,
            });
        }
        if specials_imported > 0 {
            // A release that was all specials (an OVA grabbed from the
            // picker for a TV series) landed in full, or was already
            // there; nothing to mark per episode, but the grab is done.
            // Stamp what it took from the download folder first, so the
            // client cleanup still sees it. One the folder refused
            // keeps the grab partial, which keeps the download in the
            // client.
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
            // Nothing landed: the folder already holds a different
            // file under every special's name. A failed grab keeps the
            // download in the client, where an imported one would have
            // it deleted with its data.
            return Ok(ImportOutcome::AllFailed {
                failed_episodes: Vec::new(),
                failed_specials: specials_refused,
            });
        }
        return Ok(ImportOutcome::NotReady);
    }

    // Persist the source-side paths so the delete + series-remove
    // handlers can clean up SAB's complete dir for copy/move modes
    // (no shared inode) or for hardlink mode when SAB's
    // `del_files=1` doesn't reach the file (the user's reported
    // bug — SAB's history `storage` field can be the parent
    // complete dir while the actual extracted .mkv lives in a
    // subfolder created by the rar archive contents).
    let _ =
        grabbed_torrents::stamp_imported_source_paths(&state.db, grab.id, &imported_source_paths)
            .await;

    // Retire the old grabs this pass replaced: out of the download
    // client, and `replaced` with a pointer to this grab so the
    // Downloads history keeps the upgrade chain (not `removed`, which
    // is a user's cancel).
    //
    // Only a grab this pass replaced whole (`replaced_whole`). An old
    // grab used to be removed from the client, with its data, as soon
    // as one episode on its list was replaced: a pack lost every other
    // episode's seed for one upgraded episode, a pack whose import had
    // been partial lost the files that were nowhere else, and a row
    // whose list claimed more than the pack held (every batch imported
    // up to 2.5.1 claims its series' whole range) took its pack with
    // it for an episode the pack never had. A grab that is kept stays
    // `imported`, so the finished-seed sweep still removes it once the
    // client's own seeding rules are met; marked `replaced` it would
    // sit in the client for good.
    //
    // Deliberately placed AFTER the `imported_count == 0` early return
    // above: if zero files actually landed (cross-fs copy failure, disk
    // full, permission denied across the whole set), no old grab is
    // touched and the upgrade chain isn't misrepresented.
    let landed: HashSet<(i64, i32)> = imported_eps_by_series
        .iter()
        .flat_map(|(series_id, episodes)| episodes.iter().map(move |n| (*series_id, *n)))
        .collect();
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
            // A download Ryokan already saw leave its client
            // (`client_removed_at`: removed after its import, or found
            // gone) is not asked for again. What sits in the client
            // under that hash by now was added there by someone else,
            // under a category of their own, and a delete by hash takes
            // it with its data whatever category it is in.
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
            } else if grabbed_torrents::respects_seed_rules(&state.db, &old_grab.hash).await {
                // Issue #28 — preserve PT seed rules across
                // upgrade-replace. The old torrent has imported and is
                // seeding to its per-tracker ratio; deleting it mid-seed
                // could ding the user's tracker ratio. The grab row still
                // gets `mark_replaced` below so the upgrade sweep doesn't
                // re-grab.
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
                // Route the OLD grab's delete to the OLD grab's client
                // — not the NEW grab's client bound above. A
                // cross-protocol upgrade (SAB→qBit or qBit→SAB) would
                // otherwise hit a client that doesn't know the old hash
                // and silently leave the old job behind.
                // `resolve_grab_client` also rescues legacy
                // NULL-stamped SAB grabs via the nzo_id-shape heuristic.
                let target = state
                    .resolve_grab_client(old_grab.download_client_id, &old_grab.hash)
                    .await;
                if let Some(target) = target {
                    let _ = target.delete(&old_grab.hash, true).await;
                }
            }
        }
        let _ = grabbed_torrents::mark_replaced(&state.db, old_grab.id, grab.id).await;
    }

    // Series-level artifacts (tvshow.nfo + poster) run once per unique
    // series actually touched, not once total. A multi-series routed
    // batch now maintains the correct per-sibling artifacts instead of
    // dumping everything into the parent's folder.
    //
    // Always (re)write tvshow.nfo so Jellyfin picks up refreshed
    // metadata (status flips from RELEASING to FINISHED, plot updates,
    // newly indexed genres). The previous "write once if missing"
    // behavior meant any NFO written before metadata enrichment shipped
    // never got upgraded. The file is small and the write is local;
    // rewriting on every import run is cheap.
    //
    // Not into a library that went away during the pass: the artwork
    // copy makes its destination's folders, and would make the media
    // root with them.
    let library_there = !library_gone && media_root_is_there(&cfg.media_root).await;
    for series_id in &touched_series {
        if !library_there {
            break;
        }
        let Some(ctx) = series_ctx_cache.get(series_id) else {
            continue;
        };
        let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);

        // Artwork copies run before NFO writes so the NFO's `<art>`
        // block can reference only the files that actually landed on
        // disk. A hard-coded `<banner>banner.jpg</banner>` tag in
        // tvshow.nfo is worse than useless when banner.jpg doesn't
        // exist — Jellyfin logs a missing-file error per scan and the
        // external-scrape fallback still fires for the empty slot.
        //
        // Series-level cover also feeds the season-level folder.jpg
        // slot, so we dispatch both dests in one `copy_poster` call;
        // the blob is read into memory once and fanned out to both
        // paths under a single `spawn_blocking` (see `copy_artwork`).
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
        let has_poster = poster_outcome.series_root;
        let has_folder_poster = poster_outcome.season_folder;

        let banner_outcome = copy_series_banner_and_backdrop(
            &state.db,
            ctx.series.id,
            banner_source,
            &banner_dest,
            &backdrop_dest,
        )
        .await;
        let has_banner = banner_outcome.series_banner;
        let has_backdrop = banner_outcome.series_backdrop;

        // Which files the media server reads is the Media Server
        // card's choice: Plex's file, written whole from the folder as
        // it is now, or nothing at all.
        if MetadataFiles::of(cfg) != MetadataFiles::Nfo {
            plexmatch::sync(&state.db, cfg, &ctx.series).await;
            continue;
        }

        // Always (re)write tvshow.nfo + season.nfo so refreshed
        // AniList metadata (status flips, plot updates, new genres)
        // propagates. The `<art>` blocks are gated on what landed
        // above so a missing banner doesn't leave a dangling
        // reference in the NFO.
        let series_nfo = series_root.join("tvshow.nfo");
        let _ = nfo::write_series_nfo(
            &series_nfo,
            &ctx.series,
            ctx.cached_detail.as_ref(),
            &cfg.title_language,
            has_poster,
            has_banner,
            has_backdrop,
        )
        .await;

        let season_nfo = ctx.season_dir.join("season.nfo");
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

/// Series-level sidecars for one series: poster / banner / backdrop
/// copies from the artwork cache, then `tvshow.nfo` and `season.nfo`
/// with `<art>` blocks gated on what actually landed. This is the tail
/// of the per-series import loop above, exposed on its own so the
/// manual-import job (#122) can finish a series it just filled the
/// same way a post-processed grab would. Best-effort throughout: a
/// missing cached detail still writes the minimal series-row NFO.
///
/// Which files the media server reads is the Media Server card's choice
/// (`MetadataFiles`): the two NFOs, Plex's `.plexmatch`, or neither. The
/// artwork is copied either way.
pub async fn write_series_sidecars(state: &AppState, series_id: i64) -> Result<(), String> {
    write_sidecars(state, series_id, false).await
}

/// The same files for a series that is already in the library, written
/// again after its metadata was refreshed (Refresh and scan, the
/// library's Refresh selected), so a show does not keep what an older
/// version wrote until its next import. Unlike an import's files:
///
/// - **Nothing is created but the files themselves.** A series with no
///   folder is left without one, and a library kept without season
///   folders gets no `season.nfo`.
/// - **A file is written only when what it would say has changed**, so a
///   refresh of a whole library does not make the media server read
///   every show again.
/// - **Only over a file Ryokan wrote** ([`nfo_is_ryokans`],
///   `plexmatch`'s marker): somebody's own `tvshow.nfo` stays.
/// - **No artwork is copied.** The NFO names the pictures that are in
///   the folder, as the import's does.
///
/// Not waited on by an import or a deletion of the same folder: `Ok` and
/// nothing written while the series' files are being deleted.
pub async fn refresh_series_sidecars(state: &AppState, series_id: i64) -> Result<(), String> {
    let Some(_folder) = files_into(series_id) else {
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

    // A refresh stages what it would write outside the library.
    let staging = if refresh {
        Some(Staging::new().map_err(|e| format!("staging folder: {e}"))?)
    } else {
        None
    };
    let series_nfo = Sidecar::at(series_root.join("tvshow.nfo"), staging.as_ref());
    nfo::write_series_nfo(
        series_nfo.written_at(),
        &series_row,
        cached_detail.as_ref(),
        &cfg.title_language,
        poster_outcome.series_root,
        banner_outcome.series_banner,
        banner_outcome.series_backdrop,
    )
    .await
    .map_err(|e| format!("tvshow.nfo: {e}"))?;
    series_nfo
        .settle(|there| nfo_is_ryokans(there, "tvshow", &series_row))
        .await
        .map_err(|e| format!("tvshow.nfo: {e}"))?;
    if refresh && !is_dir(&season_dir).await {
        return Ok(());
    }
    let season_nfo = Sidecar::at(season_dir.join("season.nfo"), staging.as_ref());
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
        .settle(|there| nfo_is_ryokans(there, "season", &series_row))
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

/// A folder of Ryokan's own, outside the library, for the files a
/// refresh stages before it knows whether they say anything new. A
/// refresh that changes nothing then touches no folder a media server
/// watches. Made new for each refresh under the system's temporary
/// folder, with a name nobody can guess and for Ryokan's user alone,
/// and removed when dropped.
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

/// A file [`write_sidecars`] writes, and where its writer is pointed.
/// After an import that is the file's own place. On a refresh it is a
/// name in the [`Staging`] folder, and [`Sidecar::settle`] then decides
/// whether what was staged takes the place.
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

    /// Put what was staged in the file's place when it says something
    /// new and the file there is none or one of Ryokan's (`ryokans`,
    /// asked of that file's bytes). Nothing to do for a file written
    /// straight to its place.
    ///
    /// The new file is written beside its place as `<name>.ryokan-tmp`
    /// (which the hourly temp sweep clears if a crash leaves one) and
    /// renamed onto it, so the media server never reads half an NFO.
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

/// Whether a `tvshow.nfo` or `season.nfo` (`root`: `tvshow`, `season`)
/// is one Ryokan wrote for this series. Every version of the writer
/// began the file the same way, down to the spacing, and named the
/// series' AniList or MAL id as a `<uniqueid>`; an NFO another tool
/// saved (Jellyfin's own NFO saver, Kodi, tinyMediaManager, Sonarr)
/// begins differently or names other ids.
fn nfo_is_ryokans(text: &[u8], root: &str, series: &series::Series) -> bool {
    let Ok(text) = std::str::from_utf8(text) else {
        return false;
    };
    let opening = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<{root}>\n  <title>"
    );
    if !text.starts_with(&opening) {
        return false;
    }
    // A MAL-sourced series' older files name its sentinel
    // (`-mal_id`) as the AniList id.
    let ids = [
        ("anilist", Some(series.anilist_id)),
        ("myanimelist", series.mal_id),
        (
            "myanimelist",
            (series.anilist_id < 0).then_some(-series.anilist_id),
        ),
    ];
    text.lines().any(|line| {
        let line = line.trim();
        ids.iter().any(|(kind, id)| {
            id.is_some_and(|id| {
                line.starts_with(&format!("<uniqueid type=\"{kind}\""))
                    && line.ends_with(&format!(">{id}</uniqueid>"))
            })
        })
    })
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

    // When post-processing is disabled, we still want the UI checkmark to
    // flip as soon as qBit reports the torrent complete — otherwise the
    // row is stuck showing a progress bar forever even though the download
    // finished. Run a lightweight sweep that advances state on
    // episode_quality_tags and grabbed_torrents without moving any files.
    //
    // media_root being empty implies post-processing is unusable even if
    // the toggle is on, so treat it the same as the disabled case.
    if !cfg.post_processing_enabled || cfg.media_root.is_empty() {
        let _ = advance_state_without_import(state).await;
        return;
    }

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

    // Multi-client fan-out: pending grabs may have landed on
    // different clients (autobrr → seedbox Deluge, RSS → Nyaa-pinned,
    // manual → default). Each grab carries its `download_client_id`
    // (NULL for legacy / unstamped rows → fall back to default).
    // Pre-#PR-F we called `list_scoped()` on the default only, which
    // missed every pinned grab and marked them stale after 60s.
    //
    // Strategy: collect the distinct client ids referenced, fan out
    // `list_scoped()` once per unique client, and build a per-client
    // (hash → torrent) lookup. Each grab is then matched against the
    // map for *its* client. A failed `list_scoped` against one client
    // doesn't poison the others — its grabs just stay pending until
    // the next pass.
    use std::collections::HashSet;
    // Capture both per-protocol defaults — an un-stamped pending grab
    // could come from either side, and post-processing doesn't know
    // the original indexer's protocol from the grab row alone, so it
    // checks both. The grab will only match against `list_scoped()`
    // on the client that actually has it, so naming both as candidates
    // is harmless when only one applies.
    let default_ids: Vec<i64> = {
        let pool = state.download_clients.read().await.clone();
        let mut v = Vec::new();
        if let Some(id) = pool.default_torrent_id {
            v.push(id);
        }
        if let Some(id) = pool.default_usenet_id
            && !v.contains(&id)
        {
            v.push(id);
        }
        v
    };

    // Pre-pass: NULL the `download_client_id` stamp on any pending
    // grab whose stamped client no longer exists (deleted by the
    // user, or referenced via a never-existed id due to an earlier
    // crash mid-write). A client that is only disabled keeps its
    // grabs' stamps: its row is still there, the download is still
    // in it, and the stamp is the one thing that says which client
    // to ask once it is enabled again. Cleared, the grab was looked
    // for in the default client, not found, and marked removed while
    // it went on downloading. Such a grab is skipped below until its
    // client is back in the pool. Runs unconditionally
    // before fan-out so the cleanup fires even in the corner case
    // where every pending grab points at a gone client and the
    // fan-out itself would early-return at `clients.is_empty()`.
    //
    // PR 110's in-loop cleanup also handled this but only when at
    // least one valid client made it into the per-pass `clients`
    // map — the all-orphans case fell through the `is_empty()`
    // guard. The pre-pass is sufficient because the pool can't
    // change mid-run; checking once up front catches every orphan
    // and lets the loop body stay focused on matching.
    //
    // The next post-processing tick re-loads `pending` and finds
    // the now-NULLed grab, falls through to default, and either
    // matches against the default's `list_scoped` or hits the 60s
    // stale-mark grace window.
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
    // Re-read pending after the cleanup so post-cleanup NULL stamps
    // contribute to needed_ids via the `or(default_id_opt)` branch.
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
    for grab in &pending {
        if let Some(id) = grab.download_client_id {
            needed_ids.insert(id);
        } else {
            for id in &default_ids {
                needed_ids.insert(*id);
            }
        }
    }
    if needed_ids.is_empty() {
        // No clients in pool at all — neither default nor any
        // pinned grab has somewhere to go. Same posture as the
        // pre-PR-F early return when default_download_client
        // returned None.
        return;
    }

    // Build per-client lookup maps. Resolves each id back to its
    // `Arc<dyn DownloadClient>`. A client deleted between the grab
    // and now (rare race) drops out — affected grabs see no match
    // and re-poll on the next pass. The structure carries the
    // resolved Arc so each grab's per-torrent calls (`get_files`,
    // etc.) reach the right client.
    let mut clients: HashMap<i64, std::sync::Arc<dyn DownloadClient>> = HashMap::new();
    let mut by_hash_per_client: HashMap<
        i64,
        HashMap<String, crate::services::download_client::DownloadItem>,
    > = HashMap::new();
    // Per-pass cache of `download_clients.download_path` keyed by
    // client id. Hoisted out of the per-grab loop so a pass with N
    // pending grabs sharing M clients does M queries instead of N.
    // Empty string means "row missing or path not configured": the
    // client's paths are used as they are.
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
        // Fetch the row's download_path once. Resolves to "" when the
        // row vanished between needed_ids collection and now (rare
        // race).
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
            Err(e) => {
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Failed to query download client id={id}"),
                    &e.to_string(),
                )
                .await;
                // A client holding downloads that stopped answering is
                // reported from here (at most once an hour for each
                // client): the Settings pill's probe was the only
                // sender, so a client that died with nobody on that
                // page was never reported.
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
                // Fall through — this client's grabs stay pending; the
                // others still get processed.
            }
        }
    }

    if clients.is_empty() {
        return;
    }

    let mut any_imported = false;

    // Series already sent to the re-search in this sweep: several
    // grabs of one series failing in the same tick (a dropped mount)
    // get one search, not one per grab.
    let mut researched: HashSet<i64> = HashSet::new();
    for grab in &pending {
        // One download is the unit a stop of Ryokan waits for, and
        // after a stop no further one begins. Not one file: a pack cut
        // between files has had none of its bookkeeping done (history,
        // sidecars, the grabs it replaced), and in move mode the files
        // that did land have lost their sources, so the retry on the
        // next start no longer finds them.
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
        // `pending` was read when the pass began. By the time a grab's
        // turn comes its row can say something else: the user cancelled
        // it, the misgrab sweep condemned it, its episode list was
        // written (`AheadGrab::sent`). Everything below is decided from
        // the row as it is now, and a grab that is no longer pending,
        // or is a misgrab, is none of this pass's business. A row that
        // cannot be read waits for the next pass.
        let mut grab = match grabbed_torrents::get_by_id(&state.db, grab.id).await {
            Ok(Some(row))
                if row.state == "pending" && row.verification.as_deref() != Some("misgrab") =>
            {
                row
            }
            _ => continue,
        };
        // Resolve which client this grab landed on. Stamped grabs
        // land on exactly one id; un-stamped grabs (older history,
        // orphan-cleanup just NULLed it) check each per-protocol
        // default in turn and take the first that has the torrent.
        // First-match-wins is safe because Ryokan never adds the
        // same torrent to two clients — the duplicate-add detection
        // in each impl rejects the second.
        let candidate_ids: Vec<i64> = match grab.download_client_id {
            Some(id) => vec![id],
            None => default_ids.clone(),
        };
        // A grab recorded with no hash is found first (`hashless`), and
        // everything below goes by the hash of its download. One that
        // cannot be told from the downloads listed waits: it used to be
        // marked removed while it downloaded.
        if grab.hash.is_empty() {
            if !candidate_ids.iter().all(|cid| clients.contains_key(cid)) {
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
        let grab = &grab;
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
        // Pick the first reachable candidate's id even on miss so the
        // `unmatched-grab` branch below can speak about *some* client
        // when emitting the "torrent not found" log line. Falls
        // through to `continue` if nothing was reachable at all.
        let Some(grab_client_id) = hit.as_ref().map(|(id, _, _)| *id).or_else(|| {
            candidate_ids
                .iter()
                .find(|cid| clients.contains_key(cid))
                .copied()
        }) else {
            continue;
        };
        let Some(client) = clients.get(&grab_client_id).cloned() else {
            // Pool changed mid-loop (shouldn't happen — pool is read
            // once at the top of `run_once`), skip defensively.
            continue;
        };
        let matched: Option<&crate::services::download_client::DownloadItem> =
            hit.as_ref().map(|(_, _, t)| t);

        let Some(torrent) = matched else {
            // Item not found in any configured download client. If the
            // grab is old enough (> 60 seconds), the user likely
            // deleted it from the client — mark as removed. The grace
            // window used to be 5 minutes to cover qBit restarts, but
            // in practice the `list_scoped` call would fail outright
            // during a restart (we'd not even reach this branch with
            // a valid item list), so the long grace window just
            // delayed reconciliation of manual deletes for no safety
            // gain. A minute is enough slack for a slow first-poll
            // after an add-torrent / addurl RPC, short enough that
            // "deleted ep 9 in the client and it still shows pending"
            // becomes "shows cancelled within a minute."
            //
            // The minute is counted up to when the list was taken, not
            // up to now. The list is as old as every import this pass
            // has run since, and a grab made a moment before the pass
            // (its row is written before the client is asked, and the
            // client takes seconds to show a `.torrent` link it has to
            // fetch) was "not in the list" and, minutes later, "older
            // than a minute": marked removed while it downloaded, and
            // never imported. The next pass, with its own list, judges
            // it. The write itself only lands on a grab that is still
            // pending, and the tags are only cleared when it did.
            let listing_age_secs = candidate_ids
                .iter()
                .filter_map(|cid| listed_at.get(cid))
                .map(|taken| taken.elapsed().as_secs() as i64)
                .max()
                .unwrap_or(0);
            let stale_when_listed = state::sqlite_age_secs(&grab.grabbed_at)
                .is_some_and(|age| age - listing_age_secs > 60);
            if stale_when_listed
                && grabbed_torrents::mark_removed_if_pending(&state.db, grab.id)
                    .await
                    .unwrap_or(false)
            {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Item removed from download client: '{}'", grab.torrent_name),
                    "Marking as removed (not found in client)",
                )
                .await;
                // Only the rows this grab wrote: by episode number alone
                // this also cleared the tag and history of an earlier
                // import of the episode and of another download of it
                // still under way.
                let _ = episode_tags::end_rows_of_grab(
                    &state.db,
                    grab.id,
                    grab.series_id,
                    &grab.torrent_name,
                    episode_tags::GrabEnd::Removed,
                )
                .await;
            }
            continue;
        };

        // Detect failed/error items and mark them. The detail line
        // surfaces both the client's native state string (`Failed`
        // for SAB) and Ryokan's normalized
        // `state_kind` slug so a System → Logs reader can diagnose
        // without having to remember which client uses which
        // vocabulary. Pre-multi-client this read `qbit_state=`,
        // which mis-labelled SAB/Deluge/Transmission/rtorrent
        // failures with a qBit prefix.
        if torrent.state_kind.is_errored() {
            // The client's own failure report (Sonarr's `DownloadItemStatus.
            // Failed`): the grab fails with a reason, its history rows
            // fail, and, unlike an import failure, a replacement is
            // searched for. What follows removes the item with its
            // data, so the same boot grace as the stall timer applies:
            // a client that came up alongside Ryokan with a stale error
            // (a download disk mounting after the client) gets
            // `IMPORT_STALL_BOOT_GRACE_SECS` to sort itself out before
            // the first tick acts on what it reports.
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
                continue;
            }
            // Only a grab that is still pending fails, and what follows
            // (its tags, the removal from the client with its data, the
            // re-search) only happens when this write landed.
            if !grabbed_torrents::mark_failed_if_pending(
                &state.db,
                grab.id,
                crate::services::redownload::CLIENT_ERROR_REASON,
            )
            .await
            .unwrap_or(false)
            {
                continue;
            }
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!("Item in error state: '{}'", grab.torrent_name),
                &format!("state={} kind={:?}", torrent.state, torrent.state_kind),
            )
            .await;
            fail_grab_tags(state, grab).await;
            crate::services::notifications::emit_import_failed(
                state,
                grab.series_id,
                grab.episode_numbers.first().copied(),
                &grab.torrent_name,
                &format!("the download client reported an error ({})", torrent.state),
            )
            .await;
            crate::services::redownload::remove_failed_from_client(state, grab).await;
            if researched.insert(grab.series_id) {
                crate::services::redownload::after_failed_download(
                    state,
                    grab,
                    "a failed download",
                )
                .await;
            }
            continue;
        }

        if !torrent.state_kind.is_complete() {
            continue;
        }

        // Import robustness (#205): the first tick that sees the client
        // report the grab complete starts the stall clock. Idempotent,
        // so later ticks keep the original stamp and the timer measures
        // the whole "complete but not imported" window.
        let _ = grabbed_torrents::stamp_completed_seen(&state.db, grab.id).await;

        // Stamp qBit's output path on the grab row before we move/
        // hardlink the file into the library. Done BEFORE import so
        // that even if import errors out mid-way, the UI still has a
        // record of where the client left the file. The client's paths
        // are mapped through the Download path of the *actual*
        // `download_clients` row this grab landed on (#PR-F
        // multi-client), so a seedbox-reported `/downloads/…` path
        // becomes Ryokan's local mount (e.g. `/mnt/seedbox/downloads/…`)
        // with the item's own subfolder kept (`client_paths`). A blank
        // Download path is a same-host client: nothing is rewritten.
        // It used to fall back to `cfg.<active_client>_download_path`,
        // a field Settings no longer shows, so a row could not be given
        // "no mapping" and a second client took the first one's
        // (`migrations` moved that value onto the rows it applied to).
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

        // The series is being removed with its files at this moment: the
        // grab's row goes with it.
        let Some(_filing) = files_into(grab.series_id) else {
            continue;
        };
        // Held from the moment the import begins placing files until
        // the outcome below is on the row, so a cancel cannot fall
        // between the two (`grabbed_torrents::begin_filing`).
        let mut filing = None;
        let outcome = import_torrent(
            state,
            &cfg,
            grab,
            &torrent.hash,
            &local_save_path,
            &client,
            &mut filing,
        )
        .await;
        // The library going away under an import that had landed nothing
        // yet is the same wait as finding it gone before the import.
        let outcome = match outcome {
            Ok(ImportOutcome::AllFailed { .. }) | Err(_)
                if !media_root_is_there(&cfg.media_root).await =>
            {
                Ok(ImportOutcome::NotReady)
            }
            outcome => outcome,
        };
        match outcome {
            Ok(ImportOutcome::Imported) => {
                any_imported = true;
                // The state and the mode in one write, and nothing that
                // follows it (the removal from the client) unless it
                // landed.
                if !record_import(state, grab, &cfg.post_processing_mode).await {
                    continue;
                }
                // The outcome is on the row; what follows asks the
                // client, and is not done under the grab's gate.
                drop(filing.take());
                // #27 — log every successful import so there's a trail
                // from grab → complete in System → Logs. Before this,
                // the only log a successful grab produced was the grab
                // itself and maybe the Jellyfin refresh at the end.
                // Operators who went looking for "did this episode
                // land?" had to check the library row or disk.
                // The list is what the grab row claimed at grab time; the
                // per-file "Imported S01E05-E06" lines above name what
                // actually landed (a multi-episode file covers more than
                // a single-episode grab row lists, issue #246).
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
                // Issue #228: a usenet job, or a torrent imported in
                // move mode, has nothing left to seed and leaves the
                // client now. Hardlink and copy mode torrents keep
                // seeding until the finished-seed sweep sees the
                // client's own rules met.
                client_cleanup::remove_after_import(state, &cfg, grab, grab_client_id, &client)
                    .await;
                // Episode tag "grabbed → completed" flips happen inside
                // `import_torrent` itself so a Phase 2 routed batch can
                // mark each sibling's tags under the sibling's own
                // series_id + per-route episode numbers. Legacy grabs
                // still get the same flip as before via the
                // `routes.is_empty()` fallback there.
                fail_grab_tags_not_on_disk(state, &cfg, grab).await;
            }
            Ok(ImportOutcome::PartiallyImported {
                failed_episodes,
                failed_specials,
                left,
            }) => {
                // Some files imported, some failed. Mark the grab
                // imported because the user does have partial data on
                // disk and the Downloads page should reflect that — but
                // also emit a single SUMMARY error log so the failure
                // is greppable in System → Logs rather than scattered
                // across N per-file errors. Without this, a 24-episode
                // pack that lost one file to a transient disk-full
                // would silently report as fully imported and the user
                // would only notice in Jellyfin.
                any_imported = true;
                // Issue #228: a partial import must never be swept out
                // of the client; the episodes that failed are still only
                // in the download folder. "partial" keeps the row out of
                // `list_imported_in_client` for good, and is written
                // with the state: as a second write, a stop between the
                // two left the row reading as a whole import.
                if !record_import(state, grab, "partial").await {
                    continue;
                }
                drop(filing.take());
                if failed_episodes.is_empty() && failed_specials.is_empty() {
                    // Nothing failed; each file left was named above
                    // where the pass had a reason of its own for it.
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
                // The episodes that failed never land from this grab
                // (it is no longer pending), so their `grabbed` rows go
                // the way `AllFailed`'s do; the ones that landed are
                // `completed` already.
                fail_grab_tags(state, grab).await;
            }
            Ok(ImportOutcome::AllFailed {
                failed_episodes,
                failed_specials,
            }) => {
                // Every video file we attempted failed. Mark the grab
                // failed so the user can see and act — leaving it
                // pending would re-run the same broken import every
                // tick and just spam the log without ever escalating.
                logger::error(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import failed for '{}': every file errored",
                        grab.torrent_name
                    ),
                    &format!(
                        "series_id={} failed_episodes={:?} failed_specials={:?}",
                        grab.series_id, failed_episodes, failed_specials
                    ),
                )
                .await;
                if grabbed_torrents::mark_failed_if_pending(&state.db, grab.id, "")
                    .await
                    .unwrap_or(false)
                {
                    fail_grab_tags(state, grab).await;
                }
            }
            Ok(ImportOutcome::NotAnUpgrade { refused_episodes }) => {
                // A release Ryokan chose itself, for episodes whose
                // files on disk it is no upgrade over. The grab fails
                // with a reason of its own: a failed grab is not
                // imported again, its row is the blocklist entry that
                // keeps the automatic paths from taking the release
                // again, and the Blocklist tab is where the user finds
                // it (removing the entry there and grabbing the
                // release by hand lands it). The download itself is
                // left in the client, as for any failed import.
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Import refused for '{}': not an upgrade over what is on disk",
                        grab.torrent_name
                    ),
                    &format!(
                        "series_id={} episodes={:?}; the files on disk were kept, the download stays in the client, and the release is on the blocklist",
                        grab.series_id, refused_episodes
                    ),
                )
                .await;
                if grabbed_torrents::mark_failed_if_pending(
                    &state.db,
                    grab.id,
                    NOT_AN_UPGRADE_REASON,
                )
                .await
                .unwrap_or(false)
                {
                    fail_grab_tags(state, grab).await;
                }
            }
            // Ended by a person while the import read up on it:
            // nothing was placed, and the row stays as they left it.
            Ok(ImportOutcome::Ended) => {}
            Ok(ImportOutcome::NotReady) => {
                // Torrent complete but no video files yet — leave as pending.
                // The caller (qBit) might still be finalizing the files,
                // or the torrent could be all samples/.nfo (pathological).
                // The next tick retries; only the #205 stall timer ends
                // the wait, once the grab has been client-complete for
                // longer than `cfg.import_stall_hours`.
                escalate_if_stalled(state, &cfg, grab).await;
            }
            Err(e) => {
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
                }
            }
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

/// Write an import's outcome onto the grab's row: `imported`, with the
/// kind of import (`mode`: the file mode, or `partial`), in one
/// statement (`grabbed_torrents::mark_imported_as`). False when the row
/// did not take it, which is said in the log, and then nothing that
/// follows an import is done for the grab: least of all its removal
/// from the client, which reads the row to know that it may.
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
/// line. It counted episodes only, and said "0 episode(s) failed" of a
/// pack whose OVA was the one file that did not land.
fn what_failed(episodes: &[i32], specials: &[String]) -> String {
    let counted = |n: usize, what: &str| format!("{n} {what}(s)");
    match (episodes.len(), specials.len()) {
        (e, 0) => counted(e, "episode"),
        (0, s) => counted(s, "special"),
        (e, s) => format!("{} and {}", counted(e, "episode"), counted(s, "special")),
    }
}

/// A grab that just failed leaves no download behind it, so the
/// `grabbed` rows it wrote at grab time fail with it: at import (every
/// file, or the part that did not land), when its client reports it
/// failed, and when the stall timer gives up on it. Left `grabbed`, the
/// library card kept saying "Downloading" and the episode kept the
/// release's quality chip with nothing on the way. Only rows still
/// `grabbed` under this release's title change: an episode that did
/// land is `completed`, and one a later grab took over is that grab's.
/// For every series the grab fed (`episode_tags::end_rows_of_grab`): a
/// pack's sibling series kept theirs, and no search takes an episode
/// that reads as downloading.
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

/// A grab that imported in full can still name episodes its download
/// did not hold (a pack shorter than its list, a file skipped as a
/// stranger). Their `grabbed` rows stayed for good, so Wanted and the
/// upgrade sweep read those episodes as downloading. Fail the rows this
/// release wrote for episodes no file in the series folder holds (every
/// episode of a multi-episode file counts); an episode on disk keeps its
/// row whatever it says. For the grab's own series and each sibling
/// series it routes files to, each read from its own folder.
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
        let files = media::scan_series_folder(&cfg.media_root, &series_row.folder_name).await;
        // An empty scan proves nothing missing: the read may have
        // failed. The library scan, which checks that the folder was
        // read whole, settles what is left (`state.rs`).
        if files.is_empty() {
            continue;
        }
        let missing: Vec<i32> = claimed
            .into_iter()
            .filter(|ep| !files.iter().any(|f| f.holds(*ep)))
            .collect();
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

/// Import robustness (#205): give up on a grab the download client has
/// reported complete for longer than `cfg.import_stall_hours` while every
/// tick still found nothing to import (`ImportOutcome::NotReady`). The
/// usual causes are a download folder Ryokan cannot see (per-client
/// download path mismatch, SAB's complete dir not mounted) or a release
/// that turned out to be all samples and extras. The grab is marked
/// failed with [`IMPORT_STALLED_REASON`], which makes it the blocklist
/// entry for that release (Downloads → Blocklist lifts it), and its
/// episode tags flip to `failed` so the series page stops showing
/// "Importing" and the next auto-search can look again.
///
/// Measured from `completed_seen_at`, never `grabbed_at`: a slow
/// download is not a stall. `0` hours disables the timer, keeping the
/// pre-#205 retry-forever behavior. Nothing escalates during the first
/// [`IMPORT_STALL_BOOT_GRACE_SECS`] after boot, so a grab that sat
/// through a shutdown gets its retries in this process before it is
/// judged. Nor does the time a missing media root keeps an import
/// waiting count.
async fn escalate_if_stalled(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
) {
    if cfg.import_stall_hours <= 0 {
        return;
    }
    // A library that is not mounted says nothing about the release,
    // however long it lasts. The clock starts over with the first tick
    // that has the folder back, so a download folder on the same server
    // gets its whole window too.
    if !media_root_is_there(&cfg.media_root).await {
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
        // No longer pending (cancelled or removed while this pass ran):
        // not a stall, and not this function's to fail.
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
    // After the write, so the line is true when it lands and fires once:
    // a failed UPDATE leaves the grab pending and this tick's error line
    // is the only record.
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

/// The end of the wait for a grab with no hash that Ryokan cannot tell
/// from the downloads its client lists (`hashless::Hashless::MayBeThere`).
/// Nothing else ends that wait: such a grab never reaches the stall
/// clock, which starts when its download is seen complete, and is never
/// "not in the client" while the client lists a download that is no
/// live grab's (one Ryokan itself left there after a refused import
/// will do). The episode read as downloading for good.
///
/// Once the grab is older than the stall window
/// (`cfg.import_stall_hours`; `0` keeps waiting, as for the stall
/// timer, and the same boot grace applies so a restart gets its own
/// tries first) it ends the way a download that is gone does: `removed`,
/// its own rows cleared, so the episode is wanted and searched again.
/// Nothing is deleted in the client, since Ryokan does not know which
/// download it would be, and nothing is blocklisted, since the release
/// did nothing wrong.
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

/// Lightweight variant of `run_once` used when post-processing is
/// disabled (or media_root is unset). Advances a qBit-complete pending
/// grab's state on `grabbed_torrents` and `episode_quality_tags` so the
/// UI checkmark can flip, without moving any files or writing an NFO.
///
/// This exists because the UI otherwise has no way to know a torrent
/// finished downloading when post-processing is off — the checkmark
/// watches `episode_quality_tags.state = 'completed'`, which only gets
/// set by the full import pass. Operators who run Ryokan alongside a
/// separate move/rename tool (or who just leave files in the qBit
/// completed dir) would see every row stuck at "Importing…" forever.
async fn advance_state_without_import(state: &AppState) -> Result<(), ()> {
    let pending = grabbed_torrents::get_all_pending(&state.db)
        .await
        .map_err(|_| ())?;
    if pending.is_empty() {
        return Ok(());
    }

    // Fan out across every configured client so SAB grabs surface
    // here too. Prior implementation called `default_download_client`
    // and missed every SAB grab, leaving Usenet completions stuck at
    // "Importing…" forever when post-processing was disabled.
    let pool = state.download_clients.read().await.clone();
    if pool.clients.is_empty() {
        return Ok(());
    }
    // Each item with what its client's row says: whether it is a
    // usenet client (only a usenet job's folder is walked below), and
    // its Download path, the same per-client mapping the import uses.
    struct Listed {
        client_id: i64,
        item: crate::services::download_client::DownloadItem,
        from_usenet: bool,
        download_path: String,
    }
    let mut all_torrents: Vec<Listed> = Vec::new();
    for (id, c) in &pool.clients {
        if let Ok(items) = c.list_scoped().await {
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

    for grab in &pending {
        let hash = if grab.hash.is_empty() {
            // As in the import pass: the download a grab with no hash
            // is, never another grab's of the same name.
            let in_its_client = |listed: &&Listed| {
                grab.download_client_id
                    .is_none_or(|id| id == listed.client_id)
            };
            let listed: Vec<&crate::services::download_client::DownloadItem> = all_torrents
                .iter()
                .filter(in_its_client)
                .map(|listed| &listed.item)
                .collect();
            let from_torrent_client = all_torrents
                .iter()
                .filter(in_its_client)
                .all(|listed| !listed.from_usenet);
            match hashless::look_for(state, grab, &listed, from_torrent_client).await {
                hashless::Hashless::Is(hash) => hash,
                _ => continue,
            }
        } else {
            grab.hash.to_lowercase()
        };
        let Some(listed) = by_hash.get(&hash).copied() else {
            continue;
        };
        let torrent = &listed.item;

        if !torrent.state_kind.is_complete() {
            continue;
        }

        // Stamp the client-side path for the episode detail modal.
        // Prefer content_path (native on qBit ≥ 2.6.1; computed from
        // save_path + files' common prefix on Deluge) and fall back
        // to save_path for pre-2.6.1 qBit. Same per-client
        // download-path mapping as the main import path above.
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

        // Post-processing-off mode never imports files but still
        // records source-side paths so the series-remove handler can
        // clean SAB's complete dir later. Walk the local-translated
        // content path for video files and stamp them. Best-effort:
        // empty list is fine (the path might not be readable from
        // Ryokan's view).
        //
        // A usenet job only, as in `import_torrent`: a torrent client
        // removes its own files, and a torrent with no content path
        // falls back to its save path, the folder every download
        // shares. Walking that wrote other downloads' videos on this
        // row for a later delete to unlink.
        let walk_root = std::path::Path::new(&client_path).to_path_buf();
        if listed.from_usenet && walk_root.is_dir() {
            // Same blocking-pool hop as the import-time call site —
            // recursive sync read_dir on a multi-file pack mustn't run
            // on the runtime thread.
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

        // Mark the grab row as finalized so we stop polling it and the
        // UI stops treating it as in-flight. Use `mark_completed_no_import`
        // rather than `mark_imported` — we never moved a file, so
        // `imported_at` stays NULL and future reports keyed on that
        // column don't see a false positive for this grab. Then flip
        // the episode tag(s) to 'completed' so the checkmark appears
        // on the next poll. Phase-2 sibling routes get the per-series
        // treatment too.
        // Only when the grab was still pending: one cancelled since the
        // pass read it stays cancelled, and its episodes are not marked.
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

    Ok(())
}

#[cfg(test)]
mod tests;
