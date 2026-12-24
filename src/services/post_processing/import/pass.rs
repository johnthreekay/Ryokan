//! The fourth stage: the files, one at a time. Here is the loop, what it
//! keeps count of, and what a file's name makes of it: a special, an
//! episode, or nothing the import files. `slot` finds the episode's place in
//! the library and `place` puts it there.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::models::log::LogCategory;
use crate::models::{grabbed_torrents, series};
use crate::services::download_client::DownloadFile;
use crate::services::grab_commit::{
    GrabSeries, ListNumbering, grab_list_numbering, series_anchors,
};
use crate::services::library_root::media_root_is_there;
use crate::services::notifications::{self, script};
use crate::services::numbering::Reading as Numbers;
use crate::services::own_season::TakenNames;
use crate::services::release_title::{self, SeriesAnchors};
use crate::services::source_ffprobe::Probe;
use crate::services::{cour_tags, logger, media, source};

use super::super::{
    CtxError, ResolvedEpisode, SKIP_ANOTHER_ENTRYS_SEASON, SKIP_FILM, SKIP_NOT_THE_SINGLE_ENTRY,
    SKIP_OTHER_SEASON, SKIP_UNREAD_TAG, SeriesImportCtx, SpecialOutcome, film,
    film_number_explained, grab_claims_episode, import_special_file, library_refuses,
    load_series_import_ctx, name_is_an_extra, numbers_an_extra, planned_sources, resolve_episode,
    route_offset_for, single_entry, span_from_grab_episodes, validate_relative_path_fragment,
};
use super::download::Download;
use super::plan::Plan;
use super::reading::Reading;
use super::{Import, ImportOutcome, Stop};

/// Every AniList entry is its series' season 1.
pub(super) const SEASON: i32 = 1;

pub(super) struct Pass<'a> {
    pub(super) import: Import<'a>,
    pub(super) download: &'a Download,
    pub(super) reading: &'a Reading<'a>,
    pub(super) plan: &'a Plan<'a>,
    pub(super) asked: Asked,

    pub(super) to_file: VecDeque<(usize, &'a DownloadFile)>,
    /// The files put off for a held name, and how many had landed by then.
    pub(super) put_off: HashMap<usize, usize>,
    /// The ffprobe of every video this pass may land, run in parallel once,
    /// just before the first file is placed, so a grab that waits or is
    /// refused probes nothing.
    pub(super) unprobed_sources: Option<Vec<(usize, PathBuf)>>,
    pub(super) source_probes: HashMap<usize, Probe>,
    pub(super) contexts: HashMap<i64, Arc<SeriesImportCtx>>,
    /// Each series' folder as it was before the pass changed it.
    pub(super) folders_before: HashMap<i64, TakenNames>,
    own_list_numbering: OnceLock<ListNumbering>,

    /// Wanted videos this pass settled: landed, failed, or not the
    /// import's to file (a sample, a superseded version, an extra, a
    /// stranger). After the loop, every other wanted video is left behind,
    /// whatever kept it out, and the download is not imported whole. A new
    /// way out of [`Pass::file_one`] therefore keeps the download unless it
    /// adds the file here.
    pub(super) settled: HashSet<usize>,
    pub(super) landed: Landed,
    pub(super) refused: Refused,
    /// The grab's own series' videos with no episode in their name.
    pub(super) own_unread: Vec<usize>,
    /// Dedupes S00 names within the pass.
    specials_written: HashSet<PathBuf>,
    /// The episodes each special's grab claims, so the grab-time rows it
    /// never fills are cleared after the loop.
    pub(super) special_claims: Vec<Vec<i32>>,

    /// Imported grabs a file of this pass replaced an episode of, by id.
    /// Whether each leaves the client is decided once after the loop
    /// (`replaced_whole`), when everything this pass landed is known.
    pub(super) old_grabs_touched: HashMap<i64, grabbed_torrents::GrabbedTorrent>,
    /// The ones a linked library file was replaced for: the link can name
    /// the old download's own file, so that download is not deleted.
    pub(super) old_grabs_linked: HashSet<i64>,

    /// What the library would not take, and the series it was for.
    pub(super) refused_by_library: Vec<(library_refuses::Refusal, i64)>,
}

/// Who asked for the release, which decides what it may replace.
pub(super) struct Asked {
    /// An automatic grab replaces a file on disk only as an upgrade. The
    /// episodes it is refused are in [`Refused::episodes`] too.
    pub(super) automatic: bool,
    /// So does a pack the batch search found for the missing episodes. The
    /// other episodes' files are kept ([`Refused::kept`]), and none of that
    /// is a failure.
    pub(super) batch_search: bool,
    pub(super) picked_by_person: bool,
    for_one_entry: bool,
    /// Picked for a film or special, a pack was not picked for the series it
    /// brings along.
    pub(super) picked_for_one_entry: bool,
}

/// What is in the library, an earlier pass' part included.
#[derive(Default)]
pub(super) struct Landed {
    /// Episode files.
    pub(super) files: usize,
    /// Specials imported into (or already in) the Specials folder; they
    /// have no episode rows, so they count apart from `files`.
    pub(super) specials: usize,
    /// A special of the grab's own series is among them.
    pub(super) own_special: bool,
    /// The episodes every landed file holds, by target series.
    pub(super) episodes: BTreeMap<i64, Vec<i32>>,
    /// This pass' own, by place in the download.
    pub(super) now: BTreeMap<usize, grabbed_torrents::LandedFile>,
    /// Series with at least one episode file of this pass, for the sidecar
    /// writes after the loop. Ordered so the logs come out in a stable order.
    pub(super) series: BTreeSet<i64>,
    /// Source paths imported from (Ryokan's view), stamped on the row so
    /// client cleanup and the delete paths can remove SAB's leftovers
    /// whatever the import mode.
    pub(super) source_paths: Vec<String>,
}

/// What was not placed.
pub(super) struct Refused {
    /// Episodes (post-offset) whose file failed or was refused. Drives the
    /// `PartiallyImported` / `AllFailed` outcomes and their one summary log.
    /// Files that never reached the file op log their own warning and are
    /// not counted here.
    pub(super) episodes: Vec<i32>,
    /// Of those, the ones an automatic grab brought no upgrade for.
    pub(super) not_upgrades: Vec<i32>,
    /// And the ones whose file `playable` refused.
    pub(super) unusable: Vec<i32>,
    /// Episodes whose file on disk a batch search's pack does not improve.
    pub(super) kept: Vec<i32>,
    /// A refusal rests on the upgrade settings.
    pub(super) by_settings: bool,
    /// The best resolution among the files that were no upgrade.
    pub(super) best: source::Resolution,
    /// Specials refused (`SpecialOutcome::Occupied`) or errored: their only
    /// copy is in the download, so the grab is not imported whole.
    pub(super) specials: Vec<String>,
    /// How many of them a dead link in the library kept out.
    pub(super) dead_links: usize,
}

/// Why a file is not placed, or not now. What that means for the download is
/// noted by then.
pub(super) enum Leave {
    File,
    /// The import ends here, before anything of it landed.
    Import(ImportOutcome),
}

/// One video of the download, ready to be told what it is.
pub(super) struct Video<'a> {
    pub(super) idx: usize,
    pub(super) file: &'a DownloadFile,
    /// Its name without the folders.
    pub(super) name: &'a str,
    pub(super) src: PathBuf,
    /// The episodes its name gives.
    pub(super) span: Option<media::EpisodeSpan>,
    /// The series it goes to.
    pub(super) series_id: i64,
    pub(super) ctx: Arc<SeriesImportCtx>,
    pub(super) anchors: SeriesAnchors,
}

/// A video that is an episode the grab claims.
pub(super) struct Episode<'a> {
    pub(super) video: Video<'a>,
    pub(super) resolved: ResolvedEpisode,
    /// `S01E05`, for log lines.
    pub(super) slot: String,
}

impl<'a> Pass<'a> {
    pub(super) async fn new(
        import: Import<'a>,
        download: &'a Download,
        reading: &'a Reading<'a>,
        plan: &'a Plan<'a>,
    ) -> Self {
        let Import { state, grab, .. } = import;
        let unprobed_sources = planned_sources(
            Path::new(&download.source_base),
            &plan.to_land,
            &plan.batch,
            grab,
            &reading.routes_by_file,
        );
        let for_one_entry = series::get_by_id(&state.db, grab.series_id)
            .await
            .ok()
            .flatten()
            .is_some_and(|row| single_entry::has_one_slot(&row));
        let asked = Asked {
            automatic: grabbed_torrents::is_automatic(&state.db, grab.id).await,
            batch_search: grabbed_torrents::is_found_by_batch_search(&state.db, grab.id).await,
            picked_by_person: grabbed_torrents::is_picked_by_person(&state.db, grab.id).await,
            for_one_entry,
            picked_for_one_entry: for_one_entry && !reading.routes_by_file.is_empty(),
        };
        // By episode, whatever order the download lists them in: an old file
        // that can be episode 13 or a second part's first goes with the new 13
        // once the new first one is there (`own_season::TakenNames`). A special
        // goes last.
        let mut to_file: VecDeque<_> = plan.to_land.iter().copied().collect();
        to_file.make_contiguous().sort_by_key(|(file_idx, _)| {
            let slot = plan.batch.slots.get(file_idx);
            slot.map_or(i32::MAX, |slot| slot.episode)
        });
        let mut pass = Self {
            import,
            download,
            reading,
            plan,
            asked,
            to_file,
            put_off: HashMap::new(),
            unprobed_sources: Some(unprobed_sources),
            source_probes: HashMap::new(),
            contexts: HashMap::new(),
            folders_before: HashMap::new(),
            own_list_numbering: OnceLock::new(),
            settled: download.samples.clone(),
            landed: Landed::default(),
            refused: Refused {
                episodes: Vec::new(),
                not_upgrades: Vec::new(),
                unusable: Vec::new(),
                kept: Vec::new(),
                by_settings: false,
                best: source::Resolution::Unknown,
                specials: Vec::new(),
                dead_links: 0,
            },
            own_unread: Vec::new(),
            specials_written: HashSet::new(),
            special_claims: Vec::new(),
            old_grabs_touched: HashMap::new(),
            old_grabs_linked: HashSet::new(),
            refused_by_library: Vec::new(),
        };
        pass.count_the_part_landed_before();
        if download.is_the_rest {
            pass.landed.source_paths =
                grabbed_torrents::get_imported_source_paths(&state.db, grab.id).await;
        }
        pass
    }

    /// What an earlier pass filed counts as if this one had.
    fn count_the_part_landed_before(&mut self) {
        let grab = self.import.grab;
        for (file_idx, landed) in &self.download.landed_before {
            self.settled.insert(*file_idx);
            if landed.episodes.is_empty() {
                self.landed.specials += 1;
                self.landed.own_special |= landed.series_id == grab.series_id;
                self.special_claims.push(grab.episode_numbers.clone());
                self.specials_written.insert(PathBuf::from(&landed.path));
                continue;
            }
            self.landed.files += 1;
            if !grab.is_batch
                && !self.reading.routes_by_file.contains_key(file_idx)
                && landed
                    .episodes
                    .iter()
                    .any(|n| !grab.episode_numbers.contains(n))
            {
                self.special_claims.push(grab.episode_numbers.clone());
            }
            self.landed
                .episodes
                .entry(landed.series_id)
                .or_default()
                .extend(&landed.episodes);
        }
    }

    pub(super) fn nothing_landed(&self) -> bool {
        self.landed.files + self.landed.specials == 0
    }

    /// Rate limit for per-file lines: a download that waits comes back
    /// every tick.
    pub(super) fn first_said(&self, file_idx: usize) -> bool {
        let grab = self.import.grab;
        logger::first_in_window(
            &format!(
                "import-left:{}:{}:{}:{}",
                grab.id, grab.hash, grab.grabbed_at, file_idx
            ),
            std::time::Duration::from_secs(6 * 3600),
        )
    }

    /// Whether a file the pass cannot place is the grab's by its name's
    /// numbers (`grab_claims_episode`). One that is not is a stranger
    /// (another job's file in a shared usenet folder), not a file left
    /// behind.
    fn claims_by_name(&self, file_idx: usize, span: Option<media::EpisodeSpan>) -> bool {
        let grab = self.import.grab;
        let routed = self.reading.routes_by_file.contains_key(&file_idx);
        match span {
            Some(span) => span
                .episodes()
                .any(|n| grab_claims_episode(grab.is_batch, routed, &grab.episode_numbers, n)),
            None => grab.is_batch || routed || grab.episode_numbers.is_empty(),
        }
    }

    /// Which numbering the grab's own list is in under the absolute
    /// reading (`grab_commit::grab_list_numbering`). Only for the grab's
    /// own series: a routed sibling never takes the list.
    fn list_numbering(&self, series: &series::Series) -> ListNumbering {
        let grab = self.import.grab;
        if series.id != grab.series_id {
            return ListNumbering::Series;
        }
        *self.own_list_numbering.get_or_init(|| {
            grab_list_numbering(
                &grab.torrent_name,
                &grab.episode_numbers,
                &GrabSeries::from_row(series).with_numbering(self.reading.numbering_of(series)),
                grab.is_batch,
            )
        })
    }

    pub(super) async fn file_all(&mut self) -> Result<(), Stop> {
        let Import { state, cfg, .. } = self.import;
        while let Some((file_idx, file)) = self.to_file.pop_front() {
            debug_assert!(!self.download.unsafe_videos.contains(&file_idx));
            // The rest waits with the file the library refused. Another series'
            // folder can still take files, unless the disk is full.
            if self.refused_by_library.iter().any(|(refusal, series_id)| {
                refusal.no_room() || *series_id == self.reading.target_of(file_idx)
            }) {
                continue;
            }
            // A share that drops mid-pack ends the pass. The rest is filed
            // once it is back.
            if !media_root_is_there(&state.db, cfg).await {
                let gone =
                    std::io::Error::new(std::io::ErrorKind::NotFound, "the folder was not there");
                let refusal =
                    library_refuses::Refusal::of_folder(Path::new(&cfg.media_root), &gone);
                let series_id = self.reading.target_of(file_idx);
                self.refused_by_library.push((refusal, series_id));
                break;
            }
            match self.file_one(file_idx, file).await {
                Ok(()) | Err(Leave::File) => {}
                Err(Leave::Import(outcome)) => return Err(outcome.into()),
            }
        }
        Ok(())
    }

    async fn file_one(&mut self, file_idx: usize, file: &'a DownloadFile) -> Result<(), Leave> {
        let video = self.open(file_idx, file).await?;
        self.leave_what_the_plan_skips(&video).await?;
        if self.is_special(&video) {
            self.file_special(&video).await;
            return Ok(());
        }
        let resolved = match self.plan.batch.slots.get(&file_idx) {
            Some(resolved) => *resolved,
            None => self.resolve_by_name(&video).await?,
        };
        let episode = Episode {
            slot: resolved.slot_label(SEASON),
            video,
            resolved,
        };
        self.claim(&episode).await?;
        self.place(&episode).await
    }

    /// The file with its series' context, once its path is known to stay in
    /// the download.
    async fn open(&mut self, file_idx: usize, file: &'a DownloadFile) -> Result<Video<'a>, Leave> {
        let series_id = self.reading.target_of(file_idx);
        let ctx = self.context_of(series_id, file_idx).await?;
        let src = self.source_of(file).await?;
        let name = Path::new(&file.name)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&file.name);
        let anchors = series_anchors(&ctx.series);
        Ok(Video {
            idx: file_idx,
            file,
            name,
            src,
            span: media::parse_file_path_for(&file.name, &anchors),
            series_id,
            ctx,
            anchors,
        })
    }

    async fn context_of(
        &mut self,
        series_id: i64,
        file_idx: usize,
    ) -> Result<Arc<SeriesImportCtx>, Leave> {
        let Import { state, cfg, .. } = self.import;
        if let Some(ctx) = self.contexts.get(&series_id) {
            return Ok(ctx.clone());
        }
        match load_series_import_ctx(state, cfg, series_id).await {
            Ok(ctx) => {
                let ctx = Arc::new(ctx);
                self.contexts.insert(series_id, ctx.clone());
                return Ok(ctx);
            }
            Err(CtxError::Library(refusal)) => {
                self.refused_by_library.push((refusal, series_id));
            }
            Err(e) => {
                // Not settled: the file counts as left behind.
                if self.first_said(file_idx) {
                    logger::error(
                        &state.db,
                        LogCategory::PostProcess,
                        &format!("Failed to load series context for id={}", series_id),
                        &e.to_string(),
                    )
                    .await;
                }
            }
        }
        Err(Leave::File)
    }

    async fn source_of(&self, file: &DownloadFile) -> Result<PathBuf, Leave> {
        let Import { state, grab, .. } = self.import;
        let source_base = Path::new(&self.download.source_base);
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
            return Err(Leave::File);
        }

        let src = source_base.join(&file.name);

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
        if let (Ok(canon_src), Ok(canon_base)) = (src.canonicalize(), source_base.canonicalize())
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
            return Err(Leave::File);
        }

        Ok(src)
    }

    async fn leave_what_the_plan_skips(&mut self, video: &Video<'_>) -> Result<(), Leave> {
        let state = self.import.state;
        let plan = &self.plan.batch;
        let series_title = &video.ctx.series.title;
        // A lower version of a file that won the same slot in the
        // preflight. The higher version lands instead.
        if let Some(winner) = plan.superseded.get(&video.idx) {
            let winner_name = self
                .reading
                .videos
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
                    video.name, winner_name
                ),
                &format!("series={series_title}"),
            )
            .await;
            self.settled.insert(video.idx);
            return Err(Leave::File);
        }

        // A file the preflight found to be no episode of this series. It
        // is left behind (keeping the download) unless it is a stranger.
        if let Some(reason) = plan.skipped.get(&video.idx) {
            // A film's grab claims no number of the season packed with it,
            // nor an episode's grab the film. Each is the download's all
            // the same where the client lists what it holds.
            let the_downloads_own = matches!(*reason, SKIP_NOT_THE_SINGLE_ENTRY | SKIP_FILM)
                && !self.download.files_from_walk;
            if !the_downloads_own && !self.claims_by_name(video.idx, video.span) {
                self.settled.insert(video.idx);
                return Err(Leave::File);
            }
            if self.first_said(video.idx) {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Skipping '{}': {}", video.name, reason),
                    &format!("series={series_title}"),
                )
                .await;
            }
            return Err(Leave::File);
        }
        Ok(())
    }

    /// A special of a TV series: the preflight set it aside for a
    /// batch; the single-file path reads the name here. It goes to the
    /// Specials folder as `S00Exx`, with no tag or history row.
    fn is_special(&self, video: &Video<'_>) -> bool {
        self.plan.batch.specials.contains(&video.idx)
            || (!self.plan.preflight_ran
                && media::is_tv_format(&video.ctx.series.format)
                && (video.span.is_some_and(|s| s.special)
                    || (video.span.is_none()
                        && media::has_special_marker(&video.name.to_lowercase()))
                    || (media::path_names_specials(Path::new(&video.file.name))
                        && !name_is_an_extra(&video.file.name, &video.anchors))))
    }

    async fn file_special(&mut self, video: &Video<'_>) {
        let Import {
            state, cfg, grab, ..
        } = self.import;
        let ctx = &*video.ctx;
        let src = &video.src;
        // Filed, a stranger, or one of `refused.specials`.
        self.settled.insert(video.idx);
        // `grab_claims_episode`'s rule, with a single-episode grab
        // claiming a special only when its release is one: a `- 05`
        // grab's folder-mate OVAs are strangers.
        let claimed = grab.is_batch
            || self.reading.routes_by_file.contains_key(&video.idx)
            || grab.episode_numbers.is_empty()
            || media::is_special_release_for(&grab.torrent_name, &video.anchors);
        if !claimed {
            logger::debug(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Skipping stranger special '{}': grab #{} is for {:?}, not a special",
                    video.name, grab.id, grab.episode_numbers
                ),
                "",
            )
            .await;
            return;
        }
        // A bare `- OVA` with no number is the show's one special.
        let span = video
            .span
            .or_else(|| media::parse_special_span_for(&video.name.to_lowercase(), &video.anchors))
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
            src,
            video.name,
            span,
            &mut self.specials_written,
        )
        .await
        {
            Ok(SpecialOutcome::Imported(dest)) => {
                self.landed.specials += 1;
                self.landed.own_special |= video.series_id == grab.series_id;
                self.special_claims.push(grab.episode_numbers.clone());
                self.landed.source_paths.push(src.display().to_string());
                self.landed.now.insert(
                    video.idx,
                    grabbed_torrents::LandedFile {
                        series_id: video.series_id,
                        episodes: Vec::new(),
                        path: dest.display().to_string(),
                    },
                );
                notifications::emit_imported(
                    state,
                    ctx.series.id,
                    span.first,
                    true,
                    false,
                    &src.display().to_string(),
                    &dest.display().to_string(),
                )
                .await;
                return;
            }
            Ok(SpecialOutcome::AlreadyThere) => {
                self.landed.specials += 1;
                self.landed.own_special |= video.series_id == grab.series_id;
                self.special_claims.push(grab.episode_numbers.clone());
                return;
            }
            Ok(SpecialOutcome::Occupied(existing)) => format!(
                "this special is already in the library as a different file, {}. Not replacing it",
                existing.display()
            ),
            Ok(SpecialOutcome::DeadLink(existing)) => {
                self.refused.dead_links += 1;
                format!(
                    "this special is in the library as a link to a file that can't be reached, {}. Not replacing it",
                    existing.display()
                )
            }
            Err((dest, e)) => {
                if let Some(refusal) =
                    library_refuses::Refusal::of_file(src, &dest, &e, &cfg.media_root).await
                {
                    self.refused_by_library.push((refusal, video.series_id));
                    return;
                }
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Could not import special '{}': {}", video.name, e),
                    &format!("series={}", ctx.series.title),
                )
                .await;
                e.to_string()
            }
        };
        self.refused.specials.push(video.name.to_string());
        // A later file can make the download wait for the library, and
        // this one is then met again.
        if self.first_said(video.idx) {
            notifications::emit_import_failed(
                state,
                ctx.series.id,
                None,
                &src.display().to_string(),
                &refused,
            )
            .await;
        }
    }

    /// The episode of a file the preflight gave no slot: a lone video, by
    /// its name or by the grab's list.
    async fn resolve_by_name(&mut self, video: &Video<'_>) -> Result<ResolvedEpisode, Leave> {
        let Import { state, grab, .. } = self.import;
        let reading = self.reading;
        let ctx = &*video.ctx;
        let numbering = reading.numbering_of(&ctx.series);
        let routed = reading.routes_by_file.contains_key(&video.idx);
        let is_alone = reading.videos.len() == 1 && reading.routes_by_file.is_empty();
        let is_half = release_title::parse(video.name).half_episode;
        // A one-episode entry's one video is its film when its number
        // is a film's: `Made in Abyss Movie 3 - Dawn of the Deep Soul`
        // is the franchise's third film, not an episode 3 the grab
        // never claimed. It takes the slot as it stands. So does an episode
        // 0 with the film's title behind it (`S06E00 Show Recap Part 2`). Any
        // other number stays a stranger: a TV single of the same name must
        // not replace the entry's file.
        let may_be_the_film = is_alone
            && !grab.is_batch
            && ctx.series.id == grab.series_id
            && grab.episode_numbers == [1]
            && ctx.known_episode_count() == 1;
        let the_film = may_be_the_film
            && match video.span {
                Some(span) if (span.first, span.last) == (0, 0) => {
                    let files = single_entry::PackFile::all_of([video.file.name.as_str()]);
                    single_entry::read_for_series(&state.db, &ctx.series, files)
                        .await
                        .is_some_and(|read| read.entry.is_some())
                }
                Some(span) => {
                    span.first == span.last
                        && span.first != 1
                        && film_number_explained(&ctx.series, video.name, span.first)
                }
                None => false,
            };
        let parsed = if the_film {
            Some(media::EpisodeSpan::single(None, 1))
        } else {
            video.span
        };
        // An extra the client kept alone (the episode unticked) is
        // still no episode, whatever its label. Nor is a half episode
        // (`S01E13.5`), except for a one-episode entry: its own file can
        // be numbered by its place in the parent series (`- 14.5 -
        // Special`).
        let fallback = if is_alone
            && !name_is_an_extra(&video.file.name, &video.anchors)
            && !media::path_names_extras(&video.file.name)
            && !numbers_an_extra(&video.file.name, &video.anchors)
            && (ctx.series.episodes == Some(1) || !is_half)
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
                && numbering.reading == Numbers::Absolute
                && self.list_numbering(&ctx.series) != ListNumbering::TitlesOwn;
        let Some(span) = parsed.or(fallback) else {
            // An extra: not the import's to place, so not left behind
            // (but see `own_unread` after the loop). Two kinds of file
            // are one only when a folder or label says so. Beside a
            // film or special the next film's has no number either, and
            // a half episode (`S02E08.5`) is often a special.
            let maybe_wanted = self.asked.for_one_entry || is_half;
            let a_stranger = self.download.files_from_walk && !self.claims_by_name(video.idx, None);
            if !maybe_wanted || a_stranger || film::is_an_extra(video.file, &video.anchors) {
                self.settled.insert(video.idx);
                if video.series_id == grab.series_id {
                    self.own_unread.push(video.idx);
                }
            }
            if self.first_said(video.idx) {
                logger::warn(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!("Could not parse episode number from '{}'", video.name),
                    &format!("series={}", ctx.series.title),
                )
                .await;
            }
            return Err(Leave::File);
        };
        // The preflight's season rules for a lone file: a tag nobody can
        // read, a later season's tag for a first season, and one file
        // ticked of several seasons is of the season it names.
        let is_unread = reading.own_numbering.is_none()
            && ctx.series.id == grab.series_id
            && !routed
            && span.season.or(span.marked_season).is_some();
        let is_of_a_later_season = span
            .season
            .is_some_and(|season| season > 1 && !numbering.tag_counts_on(season));
        let other_season = if is_unread {
            Some(SKIP_UNREAD_TAG)
        } else if ctx.first_season_only && is_of_a_later_season {
            Some(SKIP_OTHER_SEASON)
        } else {
            video
                .span
                .filter(|named| cour_tags::is_another_seasons(&numbering, &video.file.name, named))
                .map(|_| SKIP_ANOTHER_ENTRYS_SEASON)
        };
        if let Some(reason) = other_season {
            return Err(self
                .leave_unplaced(video, span, &format!(": {reason}"))
                .await);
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
                reading.routes_by_file.get(&video.idx).copied(),
                grab.series_id,
                numbering,
            )
        };
        match resolve_episode(
            span,
            route_offset,
            numbering,
            claimed,
            ctx.known_episode_count(),
        ) {
            Ok(resolved) => Ok(resolved),
            // An earlier part's number, or an episode 0.
            Err(reason) => Err(self
                .leave_unplaced(video, span, &format!(" — {reason}"))
                .await),
        }
    }

    /// Leave a file whose number is no episode of its series. A stranger is
    /// settled with that.
    async fn leave_unplaced(
        &mut self,
        video: &Video<'_>,
        span: media::EpisodeSpan,
        why: &str,
    ) -> Leave {
        if !self.claims_by_name(video.idx, Some(span)) {
            self.settled.insert(video.idx);
        } else if self.first_said(video.idx) {
            logger::warn(
                &self.import.state.db,
                LogCategory::PostProcess,
                &format!("Skipping '{}'{why}", video.name),
                &format!("series={}", video.ctx.series.title),
            )
            .await;
        }
        Leave::File
    }

    /// Whether the episode is the grab's to file, and may be filed now. From
    /// here it lands, or it is one of `refused.episodes`.
    async fn claim(&mut self, episode: &Episode<'_>) -> Result<(), Leave> {
        let Import {
            state, cfg, grab, ..
        } = self.import;
        let Episode {
            video, resolved, ..
        } = episode;
        let series = &video.ctx.series;
        let routed = self.reading.routes_by_file.contains_key(&video.idx);
        // Skip stranger files (`grab_claims_episode`). A multi-episode file
        // is claimed when any episode it holds is. A grab list can be
        // series-relative or in the title's own numbering, so by default
        // both the raw and the resolved numbers count. Under the absolute
        // reading only the numbering the title shows counts: with both, a
        // grab for `[6]` (`- 07`) would claim a stray `- 06` and replace
        // E05. A title naming no episode counts both while the download
        // holds one video, and only the series' reading once it holds more.
        let (raw_counts, resolved_counts) = {
            let absolute_only = self.reading.numbering_of(series).reading == Numbers::Absolute;
            match self.list_numbering(series) {
                ListNumbering::TitlesOwn => (true, false),
                ListNumbering::Undecided if self.reading.videos.len() == 1 => (true, true),
                ListNumbering::Series | ListNumbering::Undecided if absolute_only => (false, true),
                ListNumbering::Series | ListNumbering::Undecided => (true, true),
            }
        };
        let mut claim_numbers = resolved
            .raw_episodes()
            .filter(|_| raw_counts)
            .chain(resolved.episodes().filter(|_| resolved_counts));
        let claims_this_episode = claim_numbers
            .any(|n| grab_claims_episode(grab.is_batch, routed, &grab.episode_numbers, n));
        if !claims_this_episode {
            logger::debug(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Skipping stranger file '{}' (parsed ep {}) — grab #{} only claims {:?}",
                    video.name, resolved.raw_episode, grab.id, grab.episode_numbers
                ),
                "",
            )
            .await;
            self.settled.insert(video.idx);
            return Err(Leave::File);
        }
        // The preflight asked this for a whole pack.
        if !self.plan.batch.slots.contains_key(&video.idx)
            && let Some(file) = script::at_work_on(
                &Path::new(&cfg.media_root).join(&video.ctx.folder_name),
                resolved.episodes(),
            )
        {
            if self.nothing_landed() {
                return Err(Leave::Import(ImportOutcome::ScriptAtWork { file }));
            }
            // Others of the download landed already: left behind.
            return Err(Leave::File);
        }
        self.settled.insert(video.idx);
        // A list recorded before the split was stored names the title's
        // own number (`- 07` as `[7]`), as does its `grabbed` tag row, and
        // the file lands lower (E06). The cleanup after the loop clears
        // the rows this pass did not fill.
        if !grab.is_batch
            && !routed
            && resolved
                .episodes()
                .any(|n| !grab.episode_numbers.contains(&n))
        {
            self.special_claims.push(grab.episode_numbers.clone());
        }
        Ok(())
    }
}
