//! Lifecycle + classification-gap scanning for the post-processing loop.
//!
//! `grab_is_stale` drives the age-based failure sweep, `fallback_ep_offset`
//! picks between absolute and relative episode numbering for SubsPlease-style
//! releases (issue #30), and the `scan_*_for_unclassified` family surfaces
//! episodes whose quality-tag row is missing so the UI can prompt a
//! classifier re-run.

use std::collections::HashMap;
use std::path::Path;

use futures_util::{StreamExt, stream};

use crate::AppState;
use crate::models::log::LogCategory;
use crate::models::{config, episode_tags, grabbed_torrents, series};
use crate::services::numbering::{Numbering, Reading};
use crate::services::source::{self, SeriesContext};
use crate::services::{logger, media};

use super::POST_PROC_LOCK;

/// Seconds elapsed since a SQLite `CURRENT_TIMESTAMP` value
/// (`"YYYY-MM-DD HH:MM:SS"`, UTC). `None` when the text does not parse.
pub fn sqlite_age_secs(timestamp: &str) -> Option<i64> {
    crate::services::datetime::sqlite_age_secs(timestamp)
}

pub fn grab_is_stale(grabbed_at: &str, max_age_secs: i64) -> bool {
    sqlite_age_secs(grabbed_at).is_some_and(|elapsed| elapsed > max_age_secs)
}

/// [`fallback_ep_offset`], except when the grab's own episode list
/// settles a number that could be read both ways. A sequel longer than
/// everything before it makes the numbers past `cumulative_prior_episodes`
/// ambiguous: after an 11-episode first season, `- 12` is either the
/// sequel's own E12 or absolute 12 (its E01). Auto-search grabs it as
/// E12 (`auto_search::episode_match` accepts the relative number), so
/// reading it as absolute filed it over E01, recycling the real E01,
/// and E12 stayed wanted to be grabbed again. When the grab claims the
/// relative reading and not the absolute one, the relative one wins;
/// with no claim, or both, the absolute rule stands as before.
///
/// The relative reading also has to be an episode of the series:
/// `raw_ep_num` at most `episode_count` (0 = unknown). A grab read off
/// a title (the Search page, an RSS or autobrr grab of a series with no
/// count) records the title's own number, so `- 60` after 59 prior
/// episodes is claimed as `[60]` and would otherwise land as E60 of a
/// 12-episode sequel. An unknown count keeps the absolute rule (#30).
///
/// That is `Reading::Either`. A series with one reading (#303) needs no
/// claim to settle anything: a split part reads every bare number as
/// absolute (its `- 01` comes out as episode 0, an earlier part's), and
/// AniList numbering never subtracts. A grab row written before the
/// reading existed (`- 06` claimed as `[6]` for a split part) is filed
/// where the number really belongs.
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

/// Per-series derived state used during an import. Built once per target
/// series_id on demand inside [`import_torrent`] so a multi-series batch
/// grab doesn't re-fetch the same rows or re-create the same directories
/// for every file. The single-series case fills exactly one entry; a

#[derive(Default)]
pub struct LibraryClassifyReport {
    pub series_scanned: usize,
    pub files_scanned: usize,
    pub files_classified: usize,
    pub files_needing_review: usize,
}

impl LibraryClassifyReport {
    /// The run in words, for System → Scheduled Tasks' Result column,
    /// whether the schedule or Run now started it. The scheduled run
    /// wrote `series=46, files_scanned=630, classified=0,
    /// needs_review=0` there.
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

/// Which release each library file of a series came from, as far as
/// the grab history says, for everything that classifies a file after
/// the fact (the classify scan, Reclassify, a restore from the recycle
/// bin, the import's own refusals).
///
/// A library file carries Ryokan's name, which has no source in it, so
/// a file from a grab is classified under the release's title. It used
/// to be looked up by episode alone, falling back to the series'
/// newest imported grab: a file Ryokan never grabbed took another
/// episode's release (three hand-placed web episodes came out BD-1080p
/// beside one BD grab), a file put back by Undo took its neighbor's,
/// and a file that replaced the grabbed one was read under the old
/// grab's name. The history row knows the file each import left
/// (`FileRecord::file_name`), and that is what ties a release to a file.
pub(crate) struct ReleaseNames {
    records: HashMap<i32, Vec<episode_tags::FileRecord>>,
    imported_grabs: Vec<(String, Vec<i32>)>,
}

fn stem_of(name: &str) -> &str {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    Path::new(base)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(base)
}

impl ReleaseNames {
    pub(crate) async fn load(db: &sqlx::SqlitePool, series_id: i64) -> Self {
        ReleaseNames {
            records: episode_tags::file_records_for_series(db, series_id)
                .await
                .unwrap_or_default(),
            imported_grabs: grabbed_torrents::imported_grabs_for_series(db, series_id)
                .await
                .unwrap_or_default(),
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

    /// A history row that names this very file (by stem: a script may
    /// have changed its container since). Every release of an episode
    /// lands under the same name, so a row still `completed` goes before
    /// one whose file has been replaced or removed since.
    fn names(&self, file: &media::EpisodeFile) -> Option<&episode_tags::FileRecord> {
        let stem = stem_of(&file.filename);
        let naming = || {
            self.records(file.episode_number)
                .iter()
                .filter(|r| !r.release_title.is_empty() && stem_of(&r.file_name) == stem)
        };
        naming()
            .find(|r| r.state == "completed")
            .or_else(|| naming().next())
    }

    /// True when the file Ryokan imported for the episode is known to
    /// be another one than `file`: nothing in the history names
    /// `file`, and the imported file's size, known exactly for a
    /// single-file grab, is not this file's. A file renamed by hand
    /// keeps its size and is still the same file; a batch's rows hold
    /// the pack's size, which says nothing either way.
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
    /// 3. else, only for an episode with no history at all (rows from
    ///    before the history existed), the imported grab that lists the
    ///    episode, or the newest one that lists none (a batch recorded
    ///    before grabs listed theirs: the series' files came from it;
    ///    a special lists none either, and no episode came from one).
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
            .or_else(|| {
                self.imported_grabs
                    .iter()
                    .find(|(name, eps)| eps.is_empty() && !media::is_special_release(name))
            })
            .map(|(name, _)| name.as_str())
    }
}

/// One file queued up by the lock-held enumeration phase, carried over
/// into the unlocked classification phase of `scan_library_for_unclassified`.
struct PendingClassification {
    series_id: i64,
    series_status: String,
    series_season_year: Option<i32>,
    series_end_year: Option<i32>,
    series_root: std::path::PathBuf,
    file_path: std::path::PathBuf,
    /// Sanitized on-disk filename. Used as a fallback title for L1
    /// classification when `original_torrent_name` is empty (externally
    /// imported files that Ryokan never grabbed).
    title: String,
    /// Original torrent name from `grabbed_torrents`, if a Ryokan grab
    /// exists for this episode. Passed to `classify_post_download` as
    /// the L1 input when non-empty: the post-processing import step
    /// sanitizes release tags out of filenames (e.g. "[SubsPlease] Foo
    /// (1080p) [Batch]" becomes "Foo - S01E05 - Title.mkv"), so
    /// classifying against the on-disk name yields `rule=empty` and
    /// the episode shows as UNKNOWN forever. Looking up the original
    /// grab lets us classify against the unsanitized release name.
    original_torrent_name: String,
    /// The episodes of the file's span that need a row written, each
    /// with whether an `episode_quality_tags` row already exists (the
    /// persist step goes through `update_classification` for those and
    /// `record_grab` + `mark_completed` otherwise). Pinned episodes and
    /// confidently classified ones are not in the list, so the issue
    /// #53 skip holds per episode.
    episodes_to_write: Vec<(i32, bool)>,
}

/// Walk every tracked series and (re-)classify on-disk video files that
/// don't yet have a confident classification row. This is the Phase 2
/// "library scan path" — it catches files that were imported outside of
/// Ryokan's own grab pipeline (pre-existing rips, manual drops, migrations
/// from another PVR), AND it self-heals rows that the classifier first
/// saw as `Unknown` (low-confidence filename-only result) now that the
/// file is actually on disk and the full ffprobe/dir-walk pipeline can
/// run against it.
///
/// Skips files whose tag row is:
///  - already classified with a confident non-empty, non-"unknown" source,
///  - flagged `needs_review = 1` (user should resolve via the review
///    queue — we don't want to race against them),
///  - flagged `manual_override = 1` (user pinned the classification).
///
/// **Locking:** the enumeration phase (config read, `scan_series_folder`,
/// existing-tag lookup, disk-existence filter) holds `POST_PROC_LOCK` so
/// the work list is a consistent snapshot that can't be invalidated by a
/// parallel `run_once`. Once the list is built, the lock is released
/// before we shell out to ffprobe via `classify_post_download` — those
/// calls can take hundreds of ms per file and would otherwise block the
/// 1-minute `process_completed_downloads` background loop for the full
/// duration of a large scan. The DB writes in the second phase rely on
/// SQLite's normal write serialization; the worst-case race (a real
/// import landing between our classify and persist steps on the same
/// episode) leaves a single row briefly stale and self-heals on the
/// next scan.
pub async fn scan_library_for_unclassified(state: &AppState) -> LibraryClassifyReport {
    scan_for_unclassified(state, None).await
}

/// Issue #53: same enumeration + classify pipeline as
/// [`scan_library_for_unclassified`] but scoped to a single series.
/// Called from the import flow (`handlers/library/crud::add_series`) as a
/// one-shot tokio::spawn so a freshly-imported series with pre-existing
/// files on disk gets a classification pass within seconds instead of
/// waiting up to six hours for the next periodic sweep.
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

        let tracked = match only_series_id {
            // Single-series fast path used by the import hook — skip the
            // full library enumeration when we know which series to look
            // at. Bail silently when the id doesn't resolve (deleted
            // between spawn and run).
            Some(id) => match series::get_by_id(&state.db, id).await.ok().flatten() {
                Some(row) => vec![row],
                None => return report,
            },
            None => series::get_all(&state.db).await.unwrap_or_default(),
        };
        let mut pending = Vec::new();

        // `grabbed` rows that nothing is downloading for, by series:
        // one query for the pass, and only a series that has one is
        // looked at for them.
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
            // Whose each file is (`own_season`): what the series has on
            // disk is its own files and those whose season is unclear,
            // never another season's, here as in every search.
            let files = crate::services::own_season::read_files(
                &state.db,
                row.id,
                i64::from(row.episodes.unwrap_or(0)),
                disk_files.clone(),
            )
            .await;
            let present = files.present();
            settle_rows_with_no_download(state, &cfg, row, Some(&series_root), &present, dead_rows)
                .await;
            let mut existing = episode_tags::get_for_series(&state.db, row.id)
                .await
                .unwrap_or_default();
            if disk_files.is_empty() && !existing.values().any(|t| t.state == "completed") {
                continue;
            }

            // One read of the series' history and imported grabs, used
            // for every file below (it was a pair of queries per file,
            // inside the held POST_PROC_LOCK: ~4800 round-trips per
            // pass on a 100-series, 24-ep library).
            let names = ReleaseNames::load(&state.db, row.id).await;

            // An imported episode whose file is no longer in the folder
            // (deleted by hand, by the media server, with a lost disk).
            // Its `completed` row went on counting as the file: the
            // library card, Wanted and the calendar all read the
            // episode as downloaded, and nothing searched for it again.
            let gone =
                forget_files_that_are_gone(state, row, &series_root, &present, &existing, &names)
                    .await;
            for episode in gone {
                existing.remove(&episode);
            }
            if disk_files.is_empty() {
                continue;
            }
            report.series_scanned += 1;

            // A tag row says the episode is here, to the card, Wanted and
            // the calendar, so another season's file writes none. The
            // sequel's `S02E03` in a first season's folder marked episode
            // 3 as downloaded.
            let own_files = files.own.len();
            for (at, file) in present.iter().enumerate() {
                report.files_scanned += 1;

                // Decide whether to (re-)classify this file.
                //
                // Skip when:
                //  - `manual_override = 1`: the user explicitly pinned
                //    this classification — never touch.
                //  - a tag exists with a non-empty source that isn't
                //    "unknown". Already confidently classified. If such
                //    a row is *also* flagged `needs_review`, we respect
                //    that pending user decision and leave it alone.
                //
                // Pick up when:
                //  - no tag exists yet (externally-imported file).
                //  - the source column is empty (pre-Phase-1b rows).
                //  - the source is literally "unknown" (case-insensitive)
                //    — the classifier couldn't decide at grab time but
                //    the file exists now, so retry with the full
                //    ffprobe/dir-walk pipeline. This is the background
                //    self-healing path for rows that started as Unknown.
                //
                // Note: unknown rows are retried **even when
                // `needs_review = 1`**. That used to trap stale bad
                // classifications — a row that was classified
                // against the sanitized post-import filename before
                // the original-torrent-name lookup landed produces
                // `rule=empty` and gets flagged for review, and the
                // old guard then refused to retry it even after the
                // bug was fixed. An unknown needs-review row carries
                // no useful user decision to stomp on (the user
                // resolves via `set_manual_override`, which sets
                // `manual_override = 1` and clears `needs_review`),
                // so retrying is safe.
                //
                // A multi-episode file (issue #246) is picked up when any
                // episode it holds needs a row; each episode is judged on
                // its own tag, and the persist step skips the pinned ones.
                let needs_row = |ep: i32| -> bool {
                    match existing.get(&ep) {
                        None => true,
                        Some(t) => {
                            if t.manual_override {
                                return false;
                            }
                            let src = t.source.trim();
                            let is_unknown = src.is_empty() || src.eq_ignore_ascii_case("unknown");
                            // Issue #53: an UNKNOWN row that was already attempted
                            // by the full-pipeline classifier (ffprobe + dir +
                            // group + temporal + filename) won't change verdict
                            // on the same bytes. Skip it so we don't re-ffprobe
                            // every six hours forever — the user can still force
                            // a fresh attempt by clearing/re-applying a manual
                            // override or running the sweep manually after
                            // updating the source-pipeline rules.
                            is_unknown && t.classification_attempted_at.is_none()
                        }
                    }
                };
                // The row describes a file that is no longer the one
                // on disk: the imported file is gone and this one, put
                // in by hand, holds the episode. The row is the old
                // file's (its release, its quality), so it is written
                // again from this file. Pinned rows are the user's and
                // stay.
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
                if !replaced_by_hand && !file.episodes().any(needs_row) {
                    continue;
                }

                // Reconstruct the absolute path so ffprobe can read the file.
                let file_path = series_root.join(&file.filename);
                if !file_path.exists() {
                    continue;
                }

                // Use the sanitized on-disk filename as the fallback
                // title. For Ryokan-grabbed files we'll override this
                // with the original torrent name in the unlocked
                // classify phase below so L1 sees the full release tag
                // set instead of the tags-stripped post-import name.
                let title = Path::new(&file.filename)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&file.filename)
                    .to_string();

                // The release this file came from, when the history
                // says so (`ReleaseNames::release_of`): the library
                // name has no release tags left in it. Empty for a file
                // Ryokan did not import, which is classified by its own
                // name, never by another episode's grab.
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
                    episodes_to_write: file
                        .episodes()
                        .filter(|ep| replaced_by_hand || needs_row(*ep))
                        // The rows of a file replaced by hand were
                        // cleared just above.
                        .map(|ep| (ep, !replaced_by_hand && existing.contains_key(&ep)))
                        .collect(),
                });
            }
        }

        pending
    };

    // Unlocked classification + persist phase. ffprobe shell-outs are the
    // slow part; doing them here instead of under the lock lets
    // `process_completed_downloads` keep running in parallel. Up to
    // `source_ffprobe::parallelism()` files are classified at once
    // (`buffered`, so results still arrive, persist and count in the
    // list's order), each persisted as it arrives. Each classify is its
    // own task, so one waiting its turn in the queue below still finishes
    // and hands back its pool connection while a persist runs.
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

        // The row may not exist yet for externally-imported files, so
        // we can't rely on `update_classification` alone (it's an
        // UPDATE, not an UPSERT). Use `record_grab` with synthetic
        // release metadata to insert-or-upsert, then flip state to
        // 'completed' since the file is already on disk.
        //
        // One row per episode the file holds (issue #246): the file is
        // classified once and every episode that needs a row gets the
        // verdict; pinned and already-confident episodes were left out
        // of the list at enumeration time.
        // Best-effort single stat, only when a row is inserted; failure
        // just leaves size at 0.
        let file_size = if item.episodes_to_write.iter().any(|(_, exists)| !exists) {
            tokio::fs::metadata(&item.file_path)
                .await
                .map(|m| m.len() as i64)
                .unwrap_or(0)
        } else {
            0
        };
        let imported_basename = item
            .file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(classify_title)
            .to_string();
        for (ep, row_exists) in item.episodes_to_write.iter().copied() {
            if !row_exists {
                // Externally-imported file — we're creating both the quality
                // tag and the grab history row from thin air. `is_batch` is
                // looked up above from the optional matching grabbed_torrents
                // row; falls back to false for truly external files.
                let _ = episode_tags::record_grab(
                    &state.db,
                    item.series_id,
                    ep,
                    &result,
                    classify_title,
                    "",
                    file_size,
                    is_batch,
                )
                .await;
                let _ = episode_tags::mark_completed(&state.db, item.series_id, &[ep]).await;
                // Issue #53: stamp classification_attempted_at so the next
                // sweep skips this row if `result` came back UNKNOWN. The
                // grab-time path of `record_grab` deliberately leaves the
                // column NULL, so we set it explicitly here for the
                // post-classify path.
                let _ = episode_tags::stamp_classification_attempted(&state.db, item.series_id, ep)
                    .await;
                // Flip the fresh grab history row to 'completed' and stamp
                // in the on-disk file basename for the episode detail modal.
                let _ = episode_tags::mark_grab_history_completed(
                    &state.db,
                    item.series_id,
                    ep,
                    &imported_basename,
                    file_size,
                )
                .await;
            } else {
                // `update_classification` already sets
                // classification_attempted_at internally — no extra stamp
                // needed on this branch.
                let _ = episode_tags::update_classification(&state.db, item.series_id, ep, &result)
                    .await;
            }
        }

        report.files_classified += 1;
        if result.needs_review {
            report.files_needing_review += 1;
            // Issue #118 — fire `ClassifierNeedsReview` for the
            // reclassify-sweep path (Settings → Reclassify all). Same
            // event the post-download classifier fires; default-off
            // in the matrix because this sweep can flip dozens of
            // rows in one shot. Users opt in by enabling the event
            // for a provider.
            let verdict = result.label();
            for (ep, _) in item.episodes_to_write.iter().copied() {
                crate::services::notifications::emit_classifier_needs_review(
                    state,
                    item.series_id,
                    ep,
                    result.confidence as i32,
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

/// Put right the `grabbed` rows of a series that nothing is downloading
/// for (`episode_tags::grabbed_rows_with_no_download`). Every search,
/// Wanted and the upgrade sweep skip an episode that reads as
/// downloading, so such a row keeps its episode from ever being looked
/// for again. They come from a pack that failed after writing rows for a
/// sibling series, from an imported pack that never held an episode its
/// grab named, and from a write that was cut between a grab's row and
/// its episodes'. Each path that ends a grab ends its rows too; this is
/// the check that does not depend on every one of them having done so,
/// and it is what puts right the rows an older version left.
///
/// The folder decides, so nothing is done unless it can be read: the
/// media root is there, and the series' folder is either absent (no
/// file, then) or was listed whole. `present` is the series' files as
/// the searches count them (`own_season`).
///
/// * A file holds the episode: the row goes back to the file it
///   displaced, or is dropped for the scan to write again from the file
///   under the release the history names for it. A pinned row keeps its
///   classification and becomes `completed`.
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
    let media_root = std::path::PathBuf::from(&cfg.media_root);
    let root = series_root.map(Path::to_path_buf);
    let folder_known = tokio::task::spawn_blocking(move || {
        media_root.is_dir()
            && match &root {
                None => true,
                // Not there at all is known. A link that leads nowhere
                // is there, and may be a mount that dropped: listing it
                // fails, like any folder that cannot be read.
                Some(root) => match std::fs::symlink_metadata(root) {
                    Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                    Ok(_) => folder_read_whole(root, 0),
                },
            }
    })
    .await
    .unwrap_or(false);
    if !folder_known {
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
/// Only what can be shown: the row came from an import into the library
/// (the history names the file it left; a download that finished with
/// post-processing off has a `completed` row and no library file by
/// design), no file of the series holds the episode under any name
/// (`present`: its own files and those whose season is unclear, as the
/// searches count them; a file known to be another season's is not the
/// episode, and used to keep the row, and the episode off Wanted, for
/// good), and the folder was read whole. A folder that is not there,
/// or that could not be listed, says nothing (a share that is not
/// mounted looks the same), and the rows stay. A pinned row keeps its
/// classification and loses only its state (`clear_episode_tag`). The
/// grab's own row is left alone: its download may still be seeding.
async fn forget_files_that_are_gone(
    state: &AppState,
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
    let read_whole = tokio::task::spawn_blocking(move || folder_read_whole(&root, 0))
        .await
        .unwrap_or(false);
    if !read_whole {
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
    /// Prefer the original torrent name from `grabbed_torrents`
    /// (carries full release tags like "[SubsPlease] Foo (01-12)
    /// [BD 1080p]"), fall back to the sanitized on-disk filename
    /// for externally-imported files that Ryokan never grabbed.
    /// This is the difference between L1 producing useful
    /// evidence and producing `rule=empty` on a release that
    /// landed via post-processing's rename step.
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

    // ── #30 fallback offset selection ─────────────────────────────────

    #[test]
    fn fallback_offset_absolute_jjk_s3_subsplease() {
        // Motivating case: [SubsPlease] Jujutsu Kaisen - 56 → S3 E9.
        // S1 (24) + S2 (23) = 47 prior-cour episodes. Parsed 56 > 47,
        // so the filename is absolute-numbered and offset = 47.
        assert_eq!(fallback_ep_offset(56, 47), 47);
    }

    #[test]
    fn fallback_offset_relative_release_within_cour() {
        // Erai-raws / cour-specific releases number from 1: raw 9 is
        // relative, 9 ≤ 47, offset = 0. Subtracting zero leaves E9.
        assert_eq!(fallback_ep_offset(9, 47), 0);
    }

    #[test]
    fn fallback_offset_zero_for_first_season_entry() {
        // First-season entry has no prior cours (cumulative = 0), so
        // the legacy behavior is preserved regardless of parsed number.
        assert_eq!(fallback_ep_offset(56, 0), 0);
        assert_eq!(fallback_ep_offset(1, 0), 0);
    }

    #[test]
    fn fallback_offset_mis_grabbed_prior_cour_number() {
        // Pathological: parsed 25 (S2 E1) somehow downloaded into the
        // S3 series folder. 25 ≤ 47 → offset = 0, file lands as E25 of
        // S3. S3 doesn't have E25 so the subsequent rename step fails
        // — the right loud failure rather than silently translating to
        // a plausible-looking E-22.
        assert_eq!(fallback_ep_offset(25, 47), 0);
    }

    #[test]
    fn fallback_offset_equal_to_cumulative() {
        // Boundary: raw exactly equals cumulative. That value would be
        // ambiguous (last episode of the prior cour, or legitimate
        // relative E47 of a show with 47+ episodes). Without more
        // signal we keep it as relative (offset 0) — the alternative
        // (offset = cumulative) would silently map legitimate E47
        // releases of a 48-episode show to E0.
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
        // A grab read off the title records the title's own number:
        // `- 60` after 59 prior episodes is claimed as `[60]`. The
        // sequel has 12 episodes, so 60 can only be absolute (E01).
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
        // 5 minutes old, threshold 1 minute → stale.
        let ts = ts_secs_ago(300);
        assert!(grab_is_stale(&ts, 60));
    }

    #[test]
    fn grab_is_stale_false_for_age_within_threshold() {
        // 30 seconds old, threshold 5 minutes → fresh.
        let ts = ts_secs_ago(30);
        assert!(!grab_is_stale(&ts, 300));
    }

    #[test]
    fn grab_is_stale_boundary_exactly_at_threshold_is_not_stale() {
        // Strictly `>` in the impl, so `elapsed == max_age_secs` does
        // NOT count as stale. Pin this so a future tweak of the operator
        // can't silently change the boundary semantics.
        let ts = ts_secs_ago(60);
        // Allow ±1s slack for the inevitable wallclock advance between
        // `ts_secs_ago(60)` and the clock read inside `grab_is_stale`.
        assert!(grab_is_stale(&ts, 58));
        assert!(!grab_is_stale(&ts, 62));
    }

    #[test]
    fn grab_is_stale_returns_false_on_unparseable_timestamp() {
        // SQLite always emits "YYYY-MM-DD HH:MM:SS"; an unparseable
        // value (corruption, manual edit, ISO-8601 with a `T`) returns
        // false rather than panicking — staleness is an optimization,
        // not a correctness gate.
        assert!(!grab_is_stale("not a date", 60));
        assert!(!grab_is_stale("2026-04-25T12:00:00Z", 60));
        assert!(!grab_is_stale("", 60));
    }

    // ── scan_for_unclassified — early returns and empty cases ────────

    #[tokio::test]
    async fn scan_for_unclassified_returns_zero_when_no_config() {
        // Fresh DB has no `config` row → early-return with all counters at zero.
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
        // Config row exists but `media_root` is "" → second early return.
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
        // Single-series fast path with an id that doesn't resolve →
        // early return without touching the filesystem.
        let db = crate::test_support::in_memory_pool().await;
        sqlx::query("INSERT INTO config (id, media_root, post_processing_mode) VALUES (1, '/nonexistent', 'hardlink')")
            .execute(&db).await.unwrap();
        let state = crate::test_support::build_test_app_state(db, None);
        let report = scan_series_for_unclassified(&state, 9999).await;
        assert_eq!(report.series_scanned, 0);
    }

    #[tokio::test]
    async fn scan_for_unclassified_skips_series_with_empty_folder_name() {
        // Tracked series with `folder_name = ''` is skipped without
        // bumping any counter — the loop's first guard.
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
        // The seed helper sets a non-empty folder by default; force it
        // to empty so we hit the guard branch deterministically.
        sqlx::query("UPDATE series SET folder_name = ''")
            .execute(&db)
            .await
            .unwrap();

        let state = crate::test_support::build_test_app_state(db, None);
        let report = scan_for_unclassified(&state, None).await;
        assert_eq!(report.series_scanned, 0);
        assert_eq!(report.files_scanned, 0);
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
}
