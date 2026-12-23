//! Grab age checks, the absolute-or-relative episode offset for an import,
//! and the classify scan that writes tag rows for library files missing a
//! confident one.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use futures_util::{StreamExt, stream};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, grabbed_torrents, series};
use crate::services::numbering::{Numbering, Reading};
use crate::services::source::{self, SeriesContext};
use crate::services::{library_root, logger, media};

use super::POST_PROC_LOCK;

/// Seconds elapsed since a SQLite `CURRENT_TIMESTAMP` value
/// (`"YYYY-MM-DD HH:MM:SS"`, UTC). `None` when the text does not parse.
pub fn sqlite_age_secs(timestamp: &str) -> Option<i64> {
    crate::services::datetime::sqlite_age_secs(timestamp)
}

pub(super) fn grab_is_stale(grabbed_at: &str, max_age_secs: i64) -> bool {
    sqlite_age_secs(grabbed_at).is_some_and(|elapsed| elapsed > max_age_secs)
}

/// [`fallback_ep_offset`], except when the grab's own episode list settles
/// a number that reads both ways. In a sequel longer than everything before
/// it, `- 12` after an 11-episode first season is either the sequel's E12 or
/// absolute 12 (its E01), and auto-search grabs it as E12. When the grab
/// claims the relative number and not the absolute one, relative wins.
///
/// The relative reading must also be an episode of the series (`raw_ep_num`
/// at most `episode_count`, 0 = unknown): a grab read off a title records
/// the title's own number, so `- 60` after 59 prior episodes is claimed as
/// `[60]` and must not land as E60 of a 12-episode sequel. An unknown count
/// keeps the absolute rule.
///
/// This applies to `Reading::Either` only. `Absolute` and `Relative` need no
/// claim, so a stale grab list is ignored and the number filed where it
/// belongs.
pub(crate) fn claimed_ep_offset(
    raw_ep_num: i32,
    numbering: impl Into<Numbering>,
    claimed: &[i32],
    episode_count: i32,
) -> i32 {
    let numbering = numbering.into();
    let cumulative_prior_episodes = match numbering.reading {
        Reading::Relative => return 0,
        Reading::Absolute => return numbering.offset,
        Reading::Either => numbering.offset,
    };
    let absolute = fallback_ep_offset(raw_ep_num, cumulative_prior_episodes);
    if absolute > 0
        && raw_ep_num <= episode_count
        && claimed.contains(&raw_ep_num)
        && !claimed.contains(&(raw_ep_num - absolute))
    {
        0
    } else {
        absolute
    }
}

pub(crate) fn fallback_ep_offset(raw_ep_num: i32, cumulative_prior_episodes: i32) -> i32 {
    if cumulative_prior_episodes > 0 && raw_ep_num > cumulative_prior_episodes {
        cumulative_prior_episodes
    } else {
        0
    }
}

/// Counts from one classify scan.
#[derive(Default)]
pub struct LibraryClassifyReport {
    pub series_scanned: usize,
    pub files_scanned: usize,
    pub files_classified: usize,
    pub files_needing_review: usize,
    /// Files left alone until it is known whose season they are.
    pub files_undecided: usize,
}

impl LibraryClassifyReport {
    /// The run in words, for System → Scheduled Tasks' Result column.
    pub fn summary(&self) -> String {
        format!(
            "{} series checked, {} {} scanned, {} classified, {} to review",
            self.series_scanned,
            self.files_scanned,
            if self.files_scanned == 1 {
                "file"
            } else {
                "files"
            },
            self.files_classified,
            self.files_needing_review,
        )
    }
}

/// Which release each library file of a series came from, per the grab
/// history, for everything that classifies a file after the fact.
///
/// A library file's name carries no source, so a grabbed file is classified
/// under the release title. The tie is the history row's
/// `FileRecord::file_name`, never the episode number alone: matching by
/// episode gave hand-placed files, files put back by Undo, and replacements
/// another grab's release.
pub(crate) struct ReleaseNames {
    records: HashMap<i32, Vec<episode_tags::FileRecord>>,
    /// Newest first, a release of specials that lists no episode left out.
    imported_grabs: Vec<(String, Vec<i32>)>,
    /// Every grab's, ended ones too: a row the scan filed under one outlives
    /// its `imported` state. `None` when they could not be read.
    grab_titles: Option<HashSet<String>>,
}

fn base_of(name: &str) -> &str {
    name.rsplit(['/', '\\']).next().unwrap_or(name)
}

fn stem_of(name: &str) -> &str {
    let base = base_of(name);
    Path::new(base)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(base)
}

/// Of `rows`, newest first, the one `file` came from. Rows name a file by
/// stem: a script may have changed its container.
///
/// Every release of an episode lands under one name, so several rows can
/// name the file. A `completed` one goes before a replaced or removed one,
/// then a single download's with the file's exact size, then the newest. A
/// batch's row holds the pack's size, which says nothing.
fn row_of_file<'a>(
    rows: impl DoubleEndedIterator<Item = &'a episode_tags::FileRecord>,
    file_name: &str,
    size_bytes: u64,
) -> Option<&'a episode_tags::FileRecord> {
    let stem = stem_of(file_name);
    // `max_by_key` keeps the last of equals.
    rows.rev()
        .filter(|r| !r.release_title.is_empty() && stem_of(&r.file_name) == stem)
        .max_by_key(|r| {
            let its_size = !r.is_batch && size_bytes > 0 && r.size_bytes as u64 == size_bytes;
            (r.state == "completed", its_size)
        })
}

/// The release the series' library file at `path` came from, by the history.
/// `None` for a file no row names, and for one with the name of an import
/// that is gone, which is another file ([`ReleaseNames::is_the_import`]).
pub(crate) async fn release_of_library_file(
    db: &sqlx::SqlitePool,
    series_id: i64,
    path: &Path,
) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let rows = episode_tags::file_records_naming(db, series_id, stem_of(name))
        .await
        .ok()?;
    let size_bytes = tokio::fs::metadata(path).await.map_or(0, |m| m.len());
    row_of_file(rows.iter(), name, size_bytes)
        .filter(|r| r.state == "completed")
        .map(|r| r.release_title.clone())
}

impl ReleaseNames {
    pub(crate) async fn load(db: &sqlx::SqlitePool, series_id: i64) -> Self {
        let mut imported_grabs = grabbed_torrents::imported_grabs_for_series(db, series_id)
            .await
            .unwrap_or_default();
        // A release of specials lists no episode and holds none.
        if imported_grabs.iter().any(|(_, eps)| eps.is_empty()) {
            let anchors = match series::get_by_id(db, series_id).await {
                Ok(Some(row)) => crate::services::grab_commit::series_anchors(&row),
                _ => Default::default(),
            };
            imported_grabs.retain(|(name, eps)| {
                !eps.is_empty() || !media::is_special_release_for(name, &anchors)
            });
        }
        ReleaseNames {
            records: episode_tags::file_records_for_series(db, series_id)
                .await
                .unwrap_or_default(),
            imported_grabs,
            grab_titles: grabbed_torrents::titles_for_series(db, series_id)
                .await
                .ok(),
        }
    }

    fn records(&self, episode: i32) -> &[episode_tags::FileRecord] {
        self.records.get(&episode).map_or(&[], Vec::as_slice)
    }

    /// The file an import left for the episode and that Ryokan still
    /// counts as its file: the newest `completed` row.
    pub(crate) fn imported_file(&self, episode: i32) -> Option<&episode_tags::FileRecord> {
        self.records(episode)
            .iter()
            .find(|r| r.state == "completed" && !r.file_name.is_empty())
    }

    /// The history row that names this file ([`row_of_file`]).
    fn names(&self, file: &media::EpisodeFile) -> Option<&episode_tags::FileRecord> {
        let rows = self.records(file.episode_number).iter();
        row_of_file(rows, &file.filename, file.size_bytes)
    }

    /// The group of the release `file` came from, empty for a file that is
    /// on record under its own name only.
    pub(crate) fn group_of(&self, file: &media::EpisodeFile) -> String {
        let base = file.filename.rsplit('/').next().unwrap_or(&file.filename);
        let Some(row) = self
            .names(file)
            .filter(|r| r.release_title != base && r.release_title != stem_of(base))
        else {
            return String::new();
        };
        if !row.release_group.is_empty() {
            return row.release_group.clone();
        }
        crate::services::source_filename::classify_filename(&row.release_title)
            .release_group
            .unwrap_or_default()
    }

    /// The history rows that name the file at `path` as `episode` under a
    /// release that is not the file's own name, and may be an import's.
    ///
    /// The library scan and Reclassify file what they find in an episode's
    /// place under that episode's release ([`Self::release_of`]), which is no
    /// word on what the file is, or under its own name or path. Their rows say
    /// who wrote them, except those older than that mark.
    fn under_a_release(
        &self,
        path: &str,
        episode: i32,
    ) -> impl Iterator<Item = &episode_tags::FileRecord> {
        let stem = stem_of(path);
        self.records(episode).iter().filter(move |r| {
            // Its own name in this container, or in the one on record.
            let own_names = [base_of(path), base_of(&r.file_name), stem];
            stem_of(&r.file_name) == stem
                && r.written_by != "scan"
                && !r.release_title.is_empty()
                && !own_names.contains(&base_of(&r.release_title))
        })
    }

    /// Whether a person said in Library Import that this file is the series'.
    /// A row that has ended says it too: Undo puts the same file back. Which
    /// episode it is they did not say, so where the name leaves that open the
    /// file is still not to be taken for the one it reads as.
    ///
    /// The file keeps the name it came with, and another season's can have
    /// the same (`Overlord - 05.mkv`, in another folder or put there later),
    /// so the size has to be the picked file's. Whatever deletes or replaces
    /// by this needs `media::scan_series_folder`: a names-only scan has no
    /// sizes, and a link whose drive is gone has none either.
    pub(crate) fn picked_by_hand(&self, file: &media::EpisodeFile) -> bool {
        self.picks_of_its_name(file)
            .any(|r| u64::try_from(r.size_bytes) == Ok(file.size_bytes))
    }

    /// [`Self::picked_by_hand`] by the name alone, for a names-only scan.
    pub(crate) fn picked_by_its_name(&self, file: &media::EpisodeFile) -> bool {
        self.picks_of_its_name(file).next().is_some()
    }

    /// None for a `.strm` stub: two of one name are often equally long.
    fn picks_of_its_name<'a>(
        &'a self,
        file: &'a media::EpisodeFile,
    ) -> impl Iterator<Item = &'a episode_tags::FileRecord> {
        let stem = stem_of(&file.filename);
        let is_stub = media::is_stream_stub(&file.filename);
        self.records(file.episode_number)
            .iter()
            .filter(move |r| !is_stub && r.picked_by_hand && stem_of(&r.file_name) == stem)
    }

    /// True when an import of the series may have left this file, by the
    /// history.
    pub(crate) fn imported(&self, file: &media::EpisodeFile) -> bool {
        self.release_on_record(file).is_some()
    }

    /// The release the history has this file under, by a row that may be an
    /// import's.
    pub(crate) fn release_on_record(&self, file: &media::EpisodeFile) -> Option<&str> {
        self.under_a_release(&file.filename, file.episode_number)
            .next()
            .map(|row| row.release_title.as_str())
    }

    /// Whether an import wrote `row`, one of [`Self::under_a_release`]'s.
    ///
    /// One with no mark can be the scan's, which writes no group, where a
    /// grab's row has its release's. Without one it counts where its title is
    /// no grab's and no other file's: Library Import's, which keeps the name
    /// the file came with. The scan's row outlives the grab (its pack handed
    /// to another series, its blocklist entry removed), so the other files are
    /// asked too.
    fn is_an_imports(&self, row: &episode_tags::FileRecord) -> bool {
        row.written_by == "import"
            || !row.release_group.is_empty()
            || self
                .grab_titles
                .as_ref()
                .is_some_and(|titles| !titles.contains(&row.release_title))
                && !self.is_shared(row)
    }

    /// The episode list of each imported grab of the row's release.
    fn episodes_grabbed<'a>(
        &'a self,
        row: &'a episode_tags::FileRecord,
    ) -> impl Iterator<Item = &'a [i32]> {
        self.imported_grabs
            .iter()
            .filter(|(title, _)| *title == row.release_title)
            .map(|(_, episodes)| episodes.as_slice())
    }

    /// Whether the history has another file under the row's release.
    fn is_shared(&self, row: &episode_tags::FileRecord) -> bool {
        self.records.values().flatten().any(|r| {
            r.release_title == row.release_title && stem_of(&r.file_name) != stem_of(&row.file_name)
        })
    }

    /// [`Self::imported`] by a row only an import can have written, for a
    /// file whose name leaves its episode open. Once the import's file is
    /// gone, what has its name can be another, so then the size has to be the
    /// file's too. A pack's row has the pack's, and two stubs are often equally
    /// long.
    pub(crate) fn imported_for_sure(&self, file: &media::EpisodeFile) -> bool {
        let episode = file.episode_number;
        let is_back = |row: &episode_tags::FileRecord| {
            file.size_bytes > 0
                && u64::try_from(row.size_bytes) == Ok(file.size_bytes)
                && !media::is_stream_stub(&file.filename)
        };
        self.under_a_release(&file.filename, episode)
            .any(|row| self.is_an_imports(row) && (row.state == "completed" || is_back(row)))
    }

    /// Whether the file at `path` is the one an import left for `episode`,
    /// whatever the scan reads off its name, asked before it is replaced.
    ///
    /// Only a row that still stands counts: a `removed` or `replaced` one
    /// says that Ryokan's file is gone, and what has its name now is
    /// another. A row with no mark and no group is known by its grab, where
    /// that is of this one episode. An old batch's list says nothing: it can
    /// be empty, or the whole series.
    pub(crate) fn is_the_import(&self, path: &str, episode: i32) -> bool {
        self.under_a_release(path, episode).any(|row| {
            let of_this_one = || {
                let mut grabbed = self.episodes_grabbed(row).peekable();
                grabbed.peek().is_some()
                    && grabbed.all(|episodes| episodes == [episode])
                    && !self.is_shared(row)
            };
            row.state == "completed" && (self.is_an_imports(row) || of_this_one())
        })
    }

    /// Whether another file than the one at `path` is there `now` that an
    /// import left for `episode`.
    pub(crate) fn has_another_import(
        &self,
        episode: i32,
        path: &str,
        now: &[media::EpisodeFile],
    ) -> bool {
        now.iter().any(|f| {
            stem_of(&f.filename) != stem_of(path) && self.is_the_import(&f.filename, episode)
        })
    }

    /// Whether `file` is called exactly as an import of its episode was,
    /// container included.
    pub(crate) fn has_the_recorded_name(&self, file: &media::EpisodeFile) -> bool {
        let base = |path: &str| path.rsplit(['/', '\\']).next().map(String::from);
        let own = base(&file.filename);
        self.records(file.episode_number)
            .iter()
            .any(|r| r.written_by != "scan" && base(&r.file_name) == own)
    }

    /// Whether the file is the series' whatever its name says of the show.
    pub(crate) fn is_the_series(&self, file: &media::EpisodeFile) -> bool {
        self.picked_by_hand(file) || self.imported_for_sure(file)
    }

    /// True when the file Ryokan imported for the episode is known to be
    /// another one: nothing in the history names `file`, and the imported
    /// size (exact only for a single-file grab) differs. A hand rename keeps
    /// the size. A batch's rows hold the pack's size, which says nothing.
    pub(crate) fn another_file_took_its_place(&self, file: &media::EpisodeFile) -> bool {
        if self.names(file).is_some() {
            return false;
        }
        self.imported_file(file.episode_number).is_some_and(|r| {
            !r.is_batch
                && r.size_bytes > 0
                && file.size_bytes > 0
                && r.size_bytes as u64 != file.size_bytes
        })
    }

    /// The release title `file` is classified under, `None` for its own
    /// name:
    ///
    /// 1. the release of the history row that names this file;
    /// 2. else the release of the file Ryokan imported for the episode,
    ///    unless that is known to be another file
    ///    ([`Self::another_file_took_its_place`]);
    /// 3. else, only for an episode with no history at all, the imported
    ///    grab that lists the episode, or the newest non-special one that
    ///    lists none (an old batch with no episode list).
    ///
    /// Never the release of another episode's grab.
    pub(crate) fn release_of(&self, file: &media::EpisodeFile) -> Option<&str> {
        if let Some(row) = self.names(file) {
            return Some(&row.release_title);
        }
        let episode = file.episode_number;
        if let Some(row) = self.imported_file(episode) {
            return (!self.another_file_took_its_place(file) && !row.release_title.is_empty())
                .then_some(row.release_title.as_str());
        }
        if !self.records(episode).is_empty() {
            return None;
        }
        self.imported_grabs
            .iter()
            .find(|(_, eps)| eps.contains(&episode))
            .or_else(|| self.imported_grabs.iter().find(|(_, eps)| eps.is_empty()))
            .map(|(name, _)| name.as_str())
    }
}

/// One file from the locked enumeration phase, classified after the lock is
/// released.
struct PendingClassification {
    series_id: i64,
    series_status: String,
    series_season_year: Option<i32>,
    series_end_year: Option<i32>,
    series_root: std::path::PathBuf,
    file_path: std::path::PathBuf,
    /// On-disk file name, the L1 title when `original_torrent_name` is
    /// empty (a file Ryokan never grabbed).
    title: String,
    /// The release title the file came from ([`ReleaseNames::release_of`]),
    /// or empty. Preferred as the L1 input: the import renames files
    /// without release tags, and the renamed file classifies as unknown.
    original_torrent_name: String,
    /// The file's size and modification time when it was listed.
    stamp: FileStamp,
    /// The span's episodes that need a row, each with its tag row as it was
    /// listed, `None` for one with no row. Pinned and confidently
    /// classified episodes are left out.
    episodes_to_write: Vec<(i32, Option<episode_tags::EpisodeQualityTag>)>,
}

type FileStamp = (u64, Option<std::time::SystemTime>);

fn file_stamp(meta: &std::fs::Metadata) -> FileStamp {
    (meta.len(), meta.modified().ok())
}

/// Classify every tracked series' video files that lack a confident tag
/// row: files placed outside Ryokan's grabs, and rows first classified as
/// unknown from the name alone, now that ffprobe can read the file.
///
/// Skips a pinned row, a confidently classified one, and an unknown one the
/// full pipeline already tried (`classification_attempted_at`). A file put
/// in place of an imported one is written again whatever its row says.
///
/// Locking: enumeration holds `POST_PROC_LOCK` so the work list is a
/// consistent snapshot. The lock is released before ffprobe, which can take
/// hundreds of ms a file and would otherwise stall the one-minute
/// post-processing loop. So a grab or an import can come between the
/// listing and the write, minutes later on a slow disk: a verdict is
/// written only while its file is the one listed and the episode's row
/// still says what it said then. A dropped one is left to the next scan.
pub async fn scan_library_for_unclassified(state: &AppState) -> LibraryClassifyReport {
    scan_for_unclassified(state, None).await
}

/// [`scan_library_for_unclassified`] for one series, so a newly added series
/// with files on disk is classified at once instead of at the next
/// six-hourly sweep.
pub async fn scan_series_for_unclassified(
    state: &AppState,
    series_id: i64,
) -> LibraryClassifyReport {
    scan_for_unclassified(state, Some(series_id)).await
}

async fn scan_for_unclassified(
    state: &AppState,
    only_series_id: Option<i64>,
) -> LibraryClassifyReport {
    let mut report = LibraryClassifyReport::default();

    let pending: Vec<PendingClassification> = {
        // Lock scope: enumerate only. Dropped before the classify loop.
        let _guard = POST_PROC_LOCK.lock().await;

        let cfg = match config::get_config(&state.db).await.ok().flatten() {
            Some(c) => c,
            None => return report,
        };
        if cfg.media_root.is_empty() {
            return report;
        }
        // Read as the library, the empty folder an unmounted share leaves
        // says every file is gone.
        if !library_root::media_root_is_there(&state.db, &cfg).await {
            library_root::warn_not_there(&state.db, &cfg).await;
            return report;
        }

        let tracked = match only_series_id {
            // Deleted between spawn and run: nothing to do.
            Some(id) => match series::get_by_id(&state.db, id).await.ok().flatten() {
                Some(row) => vec![row],
                None => return report,
            },
            None => series::get_all(&state.db).await.unwrap_or_default(),
        };
        let mut pending = Vec::new();

        // `grabbed` rows nothing is downloading for, by series, in one
        // query for the pass.
        let mut with_no_download: HashMap<i64, Vec<episode_tags::GrabbedRowWithNoDownload>> =
            HashMap::new();
        for dead in episode_tags::grabbed_rows_with_no_download(&state.db, only_series_id)
            .await
            .unwrap_or_default()
        {
            with_no_download
                .entry(dead.series_id)
                .or_default()
                .push(dead);
        }

        for row in &tracked {
            let dead_rows = with_no_download.get(&row.id).map_or(&[][..], Vec::as_slice);
            if row.folder_name.is_empty() {
                settle_rows_with_no_download(state, &cfg, row, None, &[], dead_rows).await;
                continue;
            }
            let disk_files = media::scan_series_folder(&cfg.media_root, &row.folder_name).await;
            let series_root = Path::new(&cfg.media_root).join(&row.folder_name);
            // The series' own files and those whose season is unclear,
            // never another season's nor a special numbered like an episode
            // (`own_season`).
            let files = crate::services::own_season::read_files(
                &state.db,
                row.id,
                i64::from(row.episodes.unwrap_or(0)),
                disk_files.clone(),
            )
            .await;
            let files = crate::services::own_season::surest_first(&state.db, row.id, files).await;
            let present = files.own_or_maybe();
            settle_rows_with_no_download(state, &cfg, row, Some(&series_root), &present, dead_rows)
                .await;
            let mut existing = episode_tags::get_for_series(&state.db, row.id)
                .await
                .unwrap_or_default();
            if disk_files.is_empty() && !existing.values().any(|t| t.state == "completed") {
                continue;
            }

            // Read once per series, not per file: this runs under
            // POST_PROC_LOCK.
            let names = ReleaseNames::load(&state.db, row.id).await;

            // An imported episode whose file is gone would otherwise keep
            // reading as downloaded and never be searched again.
            let gone = forget_files_that_are_gone(
                state,
                &cfg,
                row,
                &series_root,
                &present,
                &existing,
                &names,
            )
            .await;
            for episode in gone {
                existing.remove(&episode);
            }
            if disk_files.is_empty() {
                continue;
            }
            report.series_scanned += 1;

            // Where several files read as one episode, its row is about one
            // whose name says it is the episode, not about the `Picture
            // Drama 02` beside it. A commentary's name says so too, and it
            // leaves the row to a `02.mkv`.
            let mut copies: HashMap<i32, usize> = HashMap::new();
            for ep in files.held().flat_map(|f| f.episodes()) {
                *copies.entry(ep).or_default() += 1;
            }
            let shared: Vec<media::EpisodeFile> = files
                .held()
                .filter(|f| f.episodes().any(|ep| copies[&ep] > 1))
                .cloned()
                .collect();
            let (mut named, doubtful) = if shared.is_empty() {
                Default::default()
            } else {
                super::split_by_own_name(&state.db, row, shared).await
            };
            named.retain(|f| !f.is_commentary());

            // Another season's file and a special's are not in `held`. One
            // that may yet turn out to be keeps a row that is there and
            // writes none: a tag row says the episode is here.
            let own_files = files.own.len();
            for (at, file) in files.held().enumerate() {
                if files.is_undecided(file) {
                    report.files_undecided += 1;
                    continue;
                }
                report.files_scanned += 1;

                // An episode needs a row when it has none, or an empty or
                // "unknown" source the full pipeline has not tried yet.
                // Pinned rows are never touched, nor is a download's: it
                // describes a file that is not here yet. `needs_review` is not
                // checked on purpose: an unknown row in review holds no
                // user decision (resolving it pins the row). A
                // multi-episode file is picked up when any episode needs a
                // row.
                let needs_row = |ep: i32| -> bool {
                    match existing.get(&ep) {
                        None => true,
                        Some(t) => {
                            let downloading = t.state == "grabbed"
                                && !dead_rows.iter().any(|d| d.episode_number == ep);
                            if t.manual_override || downloading {
                                return false;
                            }
                            let src = t.source.trim();
                            let is_unknown = src.is_empty() || src.eq_ignore_ascii_case("unknown");
                            // An unknown the full pipeline already tried won't
                            // change on the same bytes: don't re-ffprobe it
                            // every six hours.
                            is_unknown && t.classification_attempted_at.is_none()
                        }
                    }
                };
                // The imported file is gone and this one, put in by hand,
                // holds the episode: the row describes the old file, so it
                // is written again from this one. Pinned rows stay.
                let pinned = |ep: i32| existing.get(&ep).is_some_and(|t| t.manual_override);
                let replaced_by_hand = at < own_files
                    && !file.episodes().any(pinned)
                    && existing
                        .get(&file.episode_number)
                        .is_some_and(|t| t.state == "completed")
                    && names.another_file_took_its_place(file)
                    && !names
                        .imported_file(file.episode_number)
                        .is_some_and(|recorded| {
                            let stem = stem_of(&recorded.file_name);
                            disk_files.iter().any(|f| stem_of(&f.filename) == stem)
                        });
                let is_doubtful = doubtful.iter().any(|f| f.filename == file.filename);
                let writes_row =
                    |ep: i32| needs_row(ep) && !(is_doubtful && named.iter().any(|f| f.holds(ep)));
                if !replaced_by_hand && !file.episodes().any(writes_row) {
                    continue;
                }

                let file_path = series_root.join(&file.filename);
                let Ok(meta) = std::fs::metadata(&file_path) else {
                    continue;
                };

                let title = Path::new(&file.filename)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&file.filename)
                    .to_string();

                let original_torrent_name = names.release_of(file).unwrap_or_default().to_string();

                if replaced_by_hand {
                    for ep in file.episodes() {
                        let _ = episode_tags::clear_episode_tag(&state.db, row.id, ep).await;
                        let _ =
                            episode_tags::mark_file_history_removed(&state.db, row.id, ep).await;
                    }
                }

                pending.push(PendingClassification {
                    series_id: row.id,
                    series_status: row.status.clone(),
                    series_season_year: row.season_year,
                    series_end_year: row.end_year,
                    series_root: series_root.clone(),
                    file_path,
                    title,
                    original_torrent_name,
                    stamp: file_stamp(&meta),
                    episodes_to_write: file
                        .episodes()
                        .filter(|ep| replaced_by_hand || writes_row(*ep))
                        // A hand-replaced file's rows were cleared above.
                        .map(|ep| (ep, existing.get(&ep).filter(|_| !replaced_by_hand).cloned()))
                        .collect(),
                });
            }
        }

        pending
    };

    // Unlocked phase. Up to `source_ffprobe::parallelism()` files classify
    // at once; `buffered` keeps results in list order. Each classify is its
    // own task, so one waiting its turn still finishes and returns its pool
    // connection while a persist runs.
    let mut classified = stream::iter(pending)
        .map(|item| {
            let state = state.clone();
            tokio::spawn(async move {
                let (is_batch, result) = classify_pending(&state, &item).await;
                (item, is_batch, result)
            })
        })
        .buffered(crate::services::source_ffprobe::parallelism());
    while let Some(joined) = classified.next().await {
        let (item, is_batch, result) = match joined {
            Ok(done) => done,
            Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
            Err(_) => continue,
        };
        let classify_title = item.classify_title();

        // The file may have been replaced or recycled during the probe,
        // and the verdict is then the old one's.
        let as_listed = tokio::fs::metadata(&item.file_path)
            .await
            .is_ok_and(|now| file_stamp(&now) == item.stamp);
        if !as_listed {
            continue;
        }
        let library_name = item
            .file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(classify_title);

        // One verdict per file, written to each episode in its list.
        let mut written: Vec<i32> = Vec::new();
        for (ep, listed) in &item.episodes_to_write {
            let wrote = match listed {
                Some(row) => {
                    episode_tags::update_classification(
                        &state.db,
                        item.series_id,
                        *ep,
                        &result,
                        row,
                    )
                    .await
                }
                None => {
                    episode_tags::record_file_on_disk(
                        &state.db,
                        item.series_id,
                        *ep,
                        &result,
                        classify_title,
                        library_name,
                        item.stamp.0 as i64,
                        is_batch,
                    )
                    .await
                }
            };
            if wrote.unwrap_or(false) {
                written.push(*ep);
            }
        }
        if written.is_empty() {
            continue;
        }

        report.files_classified += 1;
        if result.needs_review {
            report.files_needing_review += 1;
            // Off by default in the event matrix: one sweep can flip dozens
            // of rows.
            let verdict = result.label();
            for ep in written {
                crate::services::notifications::emit_classifier_needs_review(
                    state,
                    item.series_id,
                    ep,
                    result.confidence,
                    &verdict,
                )
                .await;
            }
        }
    }

    logger::info(
        &state.db,
        LogCategory::PostProcess,
        "Library classify scan finished",
        &format!(
            "series={}, files_scanned={}, classified={}, needs_review={}",
            report.series_scanned,
            report.files_scanned,
            report.files_classified,
            report.files_needing_review
        ),
    )
    .await;

    report
}

/// Whether every folder under `dir` could be listed, as far down as the
/// library scan reads. Only then does "the scan did not find it" mean a
/// file is not there: the scan itself skips what it cannot read.
pub(crate) fn folder_read_whole(dir: &Path, depth: usize) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let is_dir = match entry.file_type() {
            Ok(t) if t.is_dir() => true,
            // A link is followed as the scan follows it; one that leads
            // nowhere may be a mount that dropped.
            Ok(t) if t.is_symlink() => match std::fs::metadata(entry.path()) {
                Ok(target) => target.is_dir(),
                Err(_) => return false,
            },
            Ok(_) => false,
            Err(_) => return false,
        };
        if is_dir && depth < 6 && !folder_read_whole(&entry.path(), depth + 1) {
            return false;
        }
    }
    true
}

/// Whether a scan of a series' folder that found no file for an episode
/// shows there is none: the media root is a folder, and the series' own is
/// either absent (`None`: the series has none yet) or was listed whole. Only
/// under a media root that `library_root::media_root_is_there`.
pub(crate) async fn folder_is_known(media_root: &str, series_root: Option<&Path>) -> bool {
    let media_root = std::path::PathBuf::from(media_root);
    let root = series_root.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        media_root.is_dir()
            && match &root {
                None => true,
                Some(root) => library_root::series_folder_says_all(root),
            }
    })
    .await
    .unwrap_or(false)
}

/// Put right a series' `grabbed` rows that nothing is downloading for
/// (`episode_tags::grabbed_rows_with_no_download`). Every search skips an
/// episode that reads as downloading, so such a row would keep it from
/// ever being searched again. Every path that ends a grab ends its rows
/// too; this is the net that doesn't depend on all of them having done so.
///
/// The folder decides, so nothing is done unless it can be read: the
/// media root is there, and the series' folder is either absent (no
/// file, then) or was listed whole. `present` is the series' files as
/// the searches count them (`own_season`).
///
/// * A file holds the episode: the row goes back to the file it
///   displaced, or is dropped for the scan to write again from the file
///   under the release the history names for it. A pinned row keeps its
///   classification and becomes `completed`, under the release it
///   displaced if it did.
/// * No file holds it: the row fails when a grab of its release failed
///   or was imported without it, and is undone like a cancelled grab's
///   otherwise. Nothing is given back to a file that is not there.
///
/// A row behind an imported grab is left alone while post-processing is
/// off: a download that finished then has no library file by design.
async fn settle_rows_with_no_download(
    state: &AppState,
    cfg: &config::Config,
    row: &series::Series,
    series_root: Option<&Path>,
    present: &[media::EpisodeFile],
    dead_rows: &[episode_tags::GrabbedRowWithNoDownload],
) {
    if dead_rows.is_empty() {
        return;
    }
    if !folder_is_known(&cfg.media_root, series_root).await {
        return;
    }
    let mut settled: Vec<i32> = Vec::new();
    for dead in dead_rows {
        if dead.behind_imported && !cfg.post_processing_enabled {
            continue;
        }
        let ep = dead.episode_number;
        let written = if present.iter().any(|f| f.holds(ep)) {
            if dead.pinned {
                let _ = episode_tags::give_back_displaced_tag(
                    &state.db,
                    row.id,
                    &dead.release_title,
                    ep,
                )
                .await;
                let _ = episode_tags::mark_completed(&state.db, row.id, &[ep]).await;
            }
            episode_tags::clear_grab_rows_for_removal(
                &state.db,
                row.id,
                &dead.release_title,
                Some(&[ep]),
            )
            .await
        } else {
            let _ = episode_tags::forget_displaced_tag(&state.db, row.id, ep).await;
            // Its history says so too, or the next start would give the
            // row back to the file.
            let _ = episode_tags::mark_file_history_removed(&state.db, row.id, ep).await;
            if dead.behind_imported || dead.behind_failed {
                episode_tags::mark_grab_failed_for_episodes(
                    &state.db,
                    row.id,
                    &dead.release_title,
                    &[ep],
                )
                .await
                .map(|_| ())
            } else {
                episode_tags::clear_grab_rows_for_removal(
                    &state.db,
                    row.id,
                    &dead.release_title,
                    Some(&[ep]),
                )
                .await
            }
        };
        if written.is_ok() {
            settled.push(ep);
        }
    }
    if settled.is_empty() {
        return;
    }
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "{} episode(s) of '{}' read as downloading with nothing downloading",
            settled.len(),
            row.title
        ),
        &format!(
            "series_id={} episodes={:?}; no download is under way for them, so they can be searched for again",
            row.id, settled
        ),
    )
    .await;
}

/// Clear the `completed` rows of episodes whose imported file is no
/// longer in the series folder, and say which they were.
///
/// Only when it can be shown: the history names a file the import left (a
/// download finished with post-processing off has no library file by
/// design), no file in `present` holds the episode, and the series' folder is
/// absent or was read whole. A pinned row keeps its classification. The grab's
/// own row is left alone: its download may still be seeding.
///
/// The media root is looked at again: a share that drops during the scan takes
/// every series folder with it.
async fn forget_files_that_are_gone(
    state: &AppState,
    cfg: &config::Config,
    row: &series::Series,
    series_root: &Path,
    present: &[media::EpisodeFile],
    existing: &HashMap<i32, episode_tags::EpisodeQualityTag>,
    names: &ReleaseNames,
) -> Vec<i32> {
    let mut gone: Vec<i32> = existing
        .iter()
        .filter(|(ep, tag)| {
            tag.state == "completed"
                && names.imported_file(**ep).is_some()
                && !present.iter().any(|f| f.holds(**ep))
        })
        .map(|(ep, _)| *ep)
        .collect();
    if gone.is_empty() {
        return gone;
    }
    let root = series_root.to_path_buf();
    let says_all = tokio::task::spawn_blocking(move || library_root::series_folder_says_all(&root))
        .await
        .unwrap_or(false);
    if !says_all || !library_root::media_root_is_there(&state.db, cfg).await {
        return Vec::new();
    }
    gone.sort_unstable();
    for ep in &gone {
        let _ = episode_tags::clear_episode_tag(&state.db, row.id, *ep).await;
        let _ = episode_tags::mark_file_history_removed(&state.db, row.id, *ep).await;
    }
    logger::info(
        &state.db,
        LogCategory::Library,
        &format!(
            "{} episode(s) of '{}' are no longer on disk",
            gone.len(),
            row.title
        ),
        &format!(
            "series_id={} episodes={:?}; their files were deleted outside Ryokan, so they count as missing again",
            row.id, gone
        ),
    )
    .await;
    gone
}

impl PendingClassification {
    /// The release title when known (it carries the release tags the
    /// library name lost), else the on-disk name.
    fn classify_title(&self) -> &str {
        if !self.original_torrent_name.is_empty() {
            &self.original_torrent_name
        } else {
            &self.title
        }
    }
}

/// The classify half of the sweep for one file: the grab's batch flag
/// and the post-download verdict. Nothing here writes a tag row.
async fn classify_pending(
    state: &AppState,
    item: &PendingClassification,
) -> (bool, source::ClassificationResult) {
    let classify_title = item.classify_title();
    let is_batch = crate::models::grabbed_torrents::get_is_batch_by_name(
        &state.db,
        item.series_id,
        classify_title,
    )
    .await
    .unwrap_or(false);
    let result = source::classify_post_download(
        &state.db,
        &item.file_path,
        Some(&item.series_root),
        classify_title,
        Some(SeriesContext {
            status: &item.series_status,
            season_year: item.series_season_year,
            end_year: item.series_end_year,
        }),
        is_batch,
    )
    .await;
    (is_batch, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── fallback offset selection ─────────────────────────────────────

    #[test]
    fn fallback_offset_absolute_jjk_s3_subsplease() {
        // [SubsPlease] Jujutsu Kaisen - 56 is S3 E9: 47 prior episodes.
        assert_eq!(fallback_ep_offset(56, 47), 47);
    }

    #[test]
    fn fallback_offset_relative_release_within_cour() {
        // Cour-relative releases number from 1.
        assert_eq!(fallback_ep_offset(9, 47), 0);
    }

    #[test]
    fn fallback_offset_zero_for_first_season_entry() {
        assert_eq!(fallback_ep_offset(56, 0), 0);
        assert_eq!(fallback_ep_offset(1, 0), 0);
    }

    #[test]
    fn fallback_offset_mis_grabbed_prior_cour_number() {
        // S2's E1 (absolute 25) in S3's folder stays E25, which S3 lacks:
        // a loud failure rather than a plausible-looking wrong episode.
        assert_eq!(fallback_ep_offset(25, 47), 0);
    }

    #[test]
    fn fallback_offset_equal_to_cumulative() {
        // Ambiguous. Read as relative, since absolute would make it E0.
        assert_eq!(fallback_ep_offset(47, 47), 0);
    }

    #[test]
    fn claimed_offset_follows_the_grab_when_a_number_reads_both_ways() {
        // 11-episode first season, 13-episode sequel: `- 12`.
        assert_eq!(claimed_ep_offset(12, 11, &[12], 13), 0, "grabbed as E12");
        assert_eq!(claimed_ep_offset(12, 11, &[1], 13), 11, "grabbed as E01");
        assert_eq!(claimed_ep_offset(12, 11, &[], 13), 11, "no claim keeps #30");
        assert_eq!(
            claimed_ep_offset(12, 11, &[1, 12], 13),
            11,
            "both claimed keeps #30"
        );
        // JJK S3 `- 56`: only the absolute reading is a real episode.
        assert_eq!(claimed_ep_offset(56, 47, &[9], 12), 47);
        // Nothing to settle at or below the prior count.
        assert_eq!(claimed_ep_offset(9, 47, &[9], 12), 0);
    }

    #[test]
    fn claimed_offset_keeps_the_absolute_reading_past_the_series_count() {
        // `- 60` after 59 prior episodes, claimed as `[60]` from the
        // title: a 12-episode sequel has no E60, so it is absolute (E01).
        assert_eq!(claimed_ep_offset(60, 59, &[60], 12), 59);
        // With no count to check against, the absolute rule stands.
        assert_eq!(claimed_ep_offset(60, 59, &[60], 0), 59);
        assert_eq!(claimed_ep_offset(12, 11, &[12], 0), 11);
        // The series' last episode still reads relative; one past it
        // does not.
        assert_eq!(claimed_ep_offset(13, 11, &[13], 13), 0);
        assert_eq!(claimed_ep_offset(14, 11, &[14], 13), 11);
    }

    // ── grab_is_stale ────────────────────────────────────────────────

    fn ts_secs_ago(secs: i64) -> String {
        use crate::services::datetime;
        datetime::format_sqlite(datetime::now() - time::SignedDuration::seconds(secs))
    }

    #[test]
    fn grab_is_stale_true_for_age_beyond_threshold() {
        let ts = ts_secs_ago(300);
        assert!(grab_is_stale(&ts, 60));
    }

    #[test]
    fn grab_is_stale_false_for_age_within_threshold() {
        let ts = ts_secs_ago(30);
        assert!(!grab_is_stale(&ts, 300));
    }

    #[test]
    fn grab_is_stale_boundary_exactly_at_threshold_is_not_stale() {
        // Strictly `>`. The thresholds leave slack for the clock moving
        // during the test.
        let ts = ts_secs_ago(60);
        assert!(grab_is_stale(&ts, 58));
        assert!(!grab_is_stale(&ts, 62));
    }

    #[test]
    fn grab_is_stale_returns_false_on_unparseable_timestamp() {
        // Unparseable (including ISO-8601 with a `T`) is not stale.
        assert!(!grab_is_stale("not a date", 60));
        assert!(!grab_is_stale("2026-04-25T12:00:00Z", 60));
        assert!(!grab_is_stale("", 60));
    }

    // ── scan_for_unclassified: early returns and empty cases ─────────

    #[tokio::test]
    async fn scan_for_unclassified_returns_zero_when_no_config() {
        let state = crate::test_support::build_test_app_state(
            crate::test_support::in_memory_pool().await,
            None,
        );
        let report = scan_for_unclassified(&state, None).await;
        assert_eq!(report.series_scanned, 0);
        assert_eq!(report.files_scanned, 0);
        assert_eq!(report.files_classified, 0);
        assert_eq!(report.files_needing_review, 0);
    }

    #[tokio::test]
    async fn scan_for_unclassified_returns_zero_when_media_root_empty() {
        let db = crate::test_support::in_memory_pool().await;
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode) VALUES (1, '', 'hardlink')",
        )
        .execute(&db)
        .await
        .unwrap();
        let state = crate::test_support::build_test_app_state(db, None);
        let report = scan_for_unclassified(&state, None).await;
        assert_eq!(report.series_scanned, 0);
        assert_eq!(report.files_scanned, 0);
    }

    #[tokio::test]
    async fn scan_series_for_unclassified_bails_on_unknown_series_id() {
        let db = crate::test_support::in_memory_pool().await;
        sqlx::query("INSERT INTO config (id, media_root, post_processing_mode) VALUES (1, '/nonexistent', 'hardlink')")
            .execute(&db).await.unwrap();
        let state = crate::test_support::build_test_app_state(db, None);
        let report = scan_series_for_unclassified(&state, 9999).await;
        assert_eq!(report.series_scanned, 0);
    }

    #[tokio::test]
    async fn scan_for_unclassified_skips_series_with_empty_folder_name() {
        let db = crate::test_support::in_memory_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode) VALUES (1, ?, 'hardlink')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        crate::test_support::seed_series(&db, 1, "Show").await;
        sqlx::query("UPDATE series SET folder_name = ''")
            .execute(&db)
            .await
            .unwrap();

        let state = crate::test_support::build_test_app_state(db, None);
        let report = scan_for_unclassified(&state, None).await;
        assert_eq!(report.series_scanned, 0);
        assert_eq!(report.files_scanned, 0);
    }

    /// A Picture Drama reads as an episode by its number. Beside that
    /// episode's file, whichever is scanned last, the row is about the
    /// episode's.
    #[tokio::test]
    async fn an_episode_is_tagged_from_its_own_file_and_not_a_special_s() {
        let db = crate::test_support::in_memory_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode) VALUES (1, ?, 'hardlink')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        let series_id = crate::test_support::seed_series(&db, 1, "Princess Principal").await;
        let folder = dir.path().join("Princess Principal");
        std::fs::create_dir_all(folder.join("Season 01")).unwrap();
        let episode = "[HorribleSubs] Princess Principal - 02 [1080p].mkv";
        // Only a special for episode 3: it is still counted, as before.
        for name in [
            episode,
            "Season 01/[Kametsu] Princess Principal Picture Drama - 02 (BD 1080p Hi10 FLAC) [3D80A3AA].mkv",
            "Season 01/[Kametsu] Princess Principal Picture Drama - 03 (BD 1080p Hi10 FLAC).mkv",
        ] {
            std::fs::write(folder.join(name), b"video").unwrap();
        }
        let scanned = media::scan_series_folder(&media_root, "Princess Principal").await;
        assert_eq!(scanned.len(), 3, "{scanned:?}");

        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let report = scan_series_for_unclassified(&state, series_id).await;
        assert_eq!(report.files_classified, 2);

        let tags = episode_tags::get_for_series(&db, series_id).await.unwrap();
        assert_eq!(tags[&2].release_title, episode);
        assert!(tags.contains_key(&3));
    }

    /// The sweep classifies several files at once, yet writes their rows
    /// in the folder's order, each with its own file's verdict.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_classify_sweep_persists_in_file_order() {
        let db = crate::test_support::in_memory_pool().await;
        let dir = tempfile::tempdir().unwrap();
        let media_root = dir.path().to_string_lossy().into_owned();
        sqlx::query(
            "INSERT INTO config (id, media_root, post_processing_mode) VALUES (1, ?, 'hardlink')",
        )
        .bind(&media_root)
        .execute(&db)
        .await
        .unwrap();
        let series_id = crate::test_support::seed_series(&db, 1, "Show").await;
        let season = dir.path().join("Show").join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        // Odd episodes probe as a 1080p web file, even ones as a 720p BD
        // encode; the cached probe stands in for ffprobe.
        let web = r#"{"streams":[{"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"pix_fmt":"yuv420p"},{"codec_type":"audio","codec_name":"aac"}]}"#;
        let bd = r#"{"streams":[{"codec_type":"video","codec_name":"hevc","width":1280,"height":720,"pix_fmt":"yuv420p10le"},{"codec_type":"audio","codec_name":"flac"}]}"#;
        for ep in 1..=12 {
            let path = season.join(format!("Show - S01E{ep:02}.mkv"));
            std::fs::write(&path, b"video").unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let mtime = meta
                .modified()
                .unwrap()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let json = if ep % 2 == 1 { web } else { bd };
            crate::models::media_probe_cache::upsert(
                &db,
                path.to_str().unwrap(),
                mtime,
                meta.len() as i64,
                json,
            )
            .await;
        }
        let expected: Vec<i32> = media::scan_series_folder(&media_root, "Show")
            .await
            .iter()
            .map(|f| f.episode_number)
            .collect();
        assert_eq!(expected.len(), 12);

        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let report = scan_series_for_unclassified(&state, series_id).await;
        assert_eq!(report.files_classified, 12);

        let written: Vec<(i32, String)> = sqlx::query_as(
            "SELECT episode_number, quality_tag FROM episode_grab_history \
             WHERE series_id = ? ORDER BY id",
        )
        .bind(series_id)
        .fetch_all(&db)
        .await
        .unwrap();
        let order: Vec<i32> = written.iter().map(|(ep, _)| *ep).collect();
        assert_eq!(order, expected);
        for (ep, tag) in &written {
            let want = if ep % 2 == 1 { "1080p" } else { "720p" };
            assert!(tag.contains(want), "episode {ep} tagged {tag}");
        }
    }

    // ── files that are gone ───────────────────────────────────────────

    /// The share drops after the scan found the library there, and every
    /// series folder is gone with it.
    #[tokio::test]
    async fn a_share_that_drops_during_the_scan_forgets_no_file() {
        const NAME: &str = "Show - S01E01.mkv";
        let disk = tempfile::TempDir::new().unwrap();
        let root = disk.path().join("library");
        std::fs::create_dir_all(root.join("Show")).unwrap();
        let db = crate::test_support::in_memory_pool().await;
        // The folder last taken for the library is kept on this row.
        sqlx::query("INSERT INTO config (id) VALUES (1)")
            .execute(&db)
            .await
            .unwrap();
        let id = crate::test_support::seed_series(&db, 1, "Show").await;
        let unknown = source::ClassificationResult::unknown();
        episode_tags::record_file_on_disk(&db, id, 1, &unknown, NAME, NAME, 1, false)
            .await
            .unwrap();
        let state = crate::test_support::build_test_app_state(db.clone(), None);
        let cfg = config::Config {
            media_root: root.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let row = series::get_by_id(&db, id).await.unwrap().unwrap();
        let existing = episode_tags::get_for_series(&db, id).await.unwrap();
        let names = ReleaseNames::load(&db, id).await;
        let forget = async || {
            let folder = root.join("Show");
            forget_files_that_are_gone(&state, &cfg, &row, &folder, &[], &existing, &names).await
        };
        assert!(library_root::media_root_is_there(&db, &cfg).await);

        let away = disk.path().join("away");
        std::fs::rename(&root, &away).unwrap();
        assert_eq!(forget().await, Vec::<i32>::new());
        // The mount point it leaves.
        std::fs::create_dir(&root).unwrap();
        assert_eq!(forget().await, Vec::<i32>::new());
        assert!(episode_tags::is_completed(&db, id, 1).await);

        std::fs::remove_dir(&root).unwrap();
        std::fs::rename(&away, &root).unwrap();
        std::fs::remove_dir(root.join("Show")).unwrap();
        assert_eq!(forget().await, [1]);
    }

    // ── who wrote a history row ───────────────────────────────────────

    /// The scan's row names the release a file likely is, and says nothing of
    /// whether Ryokan put it there. An import that lands under the same name
    /// makes the row its own.
    #[tokio::test]
    async fn only_an_imports_row_makes_a_file_ryokans_own() {
        const RELEASE: &str = "Show (BD 1080p)";
        const NAME: &str = "Show - S01E05.mkv";
        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 1, "Show").await;
        crate::test_support::seed_grabbed_torrent(&db, id, "h", RELEASE, &[4, 5]).await;
        let file = media::EpisodeFile::at(NAME).unwrap();
        let is_ours = async || {
            let names = ReleaseNames::load(&db, id).await;
            assert_eq!(names.release_of(&file), Some(RELEASE));
            [
                names.imported(&file),
                names.imported_for_sure(&file),
                names.is_the_import(NAME, 5),
                names.has_the_recorded_name(&file),
            ]
        };
        let unknown = source::ClassificationResult::unknown();
        episode_tags::record_file_on_disk(&db, id, 5, &unknown, RELEASE, NAME, 1, false)
            .await
            .unwrap();
        assert_eq!(is_ours().await, [false; 4]);

        let landed = episode_tags::LandedFile {
            release_title: RELEASE,
            release_group: "",
            quality_tag: "BD-1080p",
            file_name: NAME,
            size_bytes: 1,
            is_batch: false,
        };
        for _ in 0..2 {
            episode_tags::complete_grab_history(&db, id, 5, &landed)
                .await
                .unwrap();
            assert_eq!(is_ours().await, [true; 4]);
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM episode_grab_history")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(rows, 1);

        // Once the file is gone, another can have its name. An older
        // version's row can be the scan's.
        for sql in [
            "UPDATE episode_grab_history SET state = 'removed'",
            "UPDATE episode_grab_history SET state = 'completed', written_by = ''",
        ] {
            sqlx::query(sql).execute(&db).await.unwrap();
            assert_eq!(is_ours().await, [true, false, false, true], "{sql}");
        }
    }
}
