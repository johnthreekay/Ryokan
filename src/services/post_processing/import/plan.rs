//! The third stage: the episodes of a whole pack, resolved before one of its
//! files is placed, and the waits that hold it whole.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::models::log::LogCategory;
use crate::models::series;
use crate::services::download_client::DownloadFile;
use crate::services::grab_commit::series_anchors;
use crate::services::notifications::script;
use crate::services::numbering::Numbering;
use crate::services::release_title::SeriesAnchors;
use crate::services::{anilist, logger, media};

use super::super::{
    BatchPlan, PackSeries, film, first_season_only, grab_claims_episode, is_sample_file,
    is_video_file, release_title_span, requires_episode_map_preflight, retire, route_offset_for,
    single_entry, still_to_land, validate_batch_episode_map_with_anchors,
};
use super::download::Download;
use super::reading::Reading;
use super::{Import, ImportOutcome, Stop};

pub(super) struct Plan<'a> {
    /// The files were read together (`validate_batch_episode_map`). Without
    /// it `batch` is empty and the pass reads the one file by its name.
    pub(super) preflight_ran: bool,
    pub(super) batch: BatchPlan,
    /// The videos an earlier pass has not filed.
    pub(super) to_land: Vec<(usize, &'a DownloadFile)>,
}

impl<'a> Plan<'a> {
    pub(super) async fn make(
        import: Import<'_>,
        download: &'a Download,
        reading: &Reading<'a>,
    ) -> Result<Self, Stop> {
        let Import { state, grab, .. } = import;
        let videos = &reading.videos;
        // Resolve the whole batch before anything is changed
        // (`validate_batch_episode_map`). Decided by the files received, not
        // the stored batch flag: a multi-video download through the
        // single-file path could put two files on one slot.
        //
        // So is the one file ticked of a pack, for a film or one-episode
        // entry: the files beside it say whether it is that.
        let ticked_of_a_pack = videos.len() == 1
            && download.files.iter().enumerate().any(|(idx, file)| {
                idx != videos[0].0 && is_video_file(&file.name) && !is_sample_file(&file.name)
            });
        let preflight_ran = requires_episode_map_preflight(grab.is_batch, videos.len())
            || ticked_of_a_pack
                && series::get_by_id(&state.db, grab.series_id)
                    .await?
                    .is_some_and(|row| single_entry::has_one_slot(&row));
        let mut folders = HashMap::new();
        let mut batch = BatchPlan::default();
        if preflight_ran {
            let mut preflight = Preflight::new(import, download, reading);
            batch = preflight.run().await?;
            folders = preflight.folders;
        }
        wait_for_the_library_files(import, download, reading, &batch, &folders).await?;
        Ok(Self {
            preflight_ran,
            batch,
            to_land: still_to_land(videos, &download.landed_before),
        })
    }
}

/// Resolves the batch, with what it reads once for each series of the pack.
struct Preflight<'a> {
    import: Import<'a>,
    download: &'a Download,
    reading: &'a Reading<'a>,
    /// The videos to file, by place in the download.
    videos: Vec<usize>,
    numbering: HashMap<i64, Numbering>,
    anchors: HashMap<i64, SeriesAnchors>,
    facts: HashMap<i64, PackSeries>,
    tv_series: HashSet<i64>,
    /// The series' folders, where the name on the row can be used.
    folders: HashMap<i64, PathBuf>,
    /// Nothing says for sure which file is the film.
    film_unclear: bool,
}

impl<'a> Preflight<'a> {
    fn new(import: Import<'a>, download: &'a Download, reading: &'a Reading<'a>) -> Self {
        Self {
            import,
            download,
            reading,
            videos: reading.videos.iter().map(|(idx, _)| *idx).collect(),
            numbering: HashMap::new(),
            anchors: HashMap::new(),
            facts: HashMap::new(),
            tv_series: HashSet::new(),
            folders: HashMap::new(),
            film_unclear: false,
        }
    }

    async fn run(&mut self) -> Result<BatchPlan, Stop> {
        let reading = self.reading;
        let mut batch_files = Vec::with_capacity(reading.videos.len());
        for (file_idx, file) in &reading.videos {
            let target_series_id = reading.target_of(*file_idx);
            let numbering = match self.numbering.get(&target_series_id) {
                Some(numbering) => *numbering,
                None => self.read_series(target_series_id).await?,
            };
            batch_files.push((
                *file_idx,
                target_series_id,
                route_offset_for(
                    reading.routes_by_file.get(file_idx).copied(),
                    self.import.grab.series_id,
                    numbering,
                ),
                numbering,
                file.name.clone(),
            ));
        }
        let plan = validate_batch_episode_map_with_anchors(
            &batch_files,
            &self.tv_series,
            &self.anchors,
            &self.facts,
        )?;
        if self.film_unclear {
            self.wait_for_the_film(&plan).await?;
        }
        Ok(plan)
    }

    async fn read_series(&mut self, target_series_id: i64) -> Result<Numbering, Stop> {
        let Import {
            state, cfg, grab, ..
        } = self.import;
        let reading = self.reading;
        let row = series::get_by_id(&state.db, target_series_id)
            .await?
            .ok_or_else(|| format!("series {} not found", target_series_id))?;
        if media::is_tv_format(&row.format) {
            self.tv_series.insert(target_series_id);
        }
        if media::usable_folder_name(&row.folder_name) {
            self.folders.insert(
                target_series_id,
                Path::new(&cfg.media_root).join(&row.folder_name),
            );
        }
        let anchors = series_anchors(&row);
        // A film's own file is told by what lies beside it, so
        // files routed to a series are read with the film's.
        let mut read_together = HashSet::from([target_series_id]);
        if target_series_id == grab.series_id && single_entry::has_one_slot(&row) {
            for sibling in reading.routes.iter().map(|r| r.series_id) {
                if series::get_by_id(&state.db, sibling)
                    .await?
                    .is_some_and(|row| !single_entry::has_one_slot(&row))
                {
                    read_together.insert(sibling);
                }
            }
        }
        // The download's whole list, not only what may land.
        let own_files: Vec<single_entry::PackFile> = self
            .download
            .files
            .iter()
            .enumerate()
            .filter(|(idx, file)| {
                is_video_file(&file.name)
                    && !self.download.unsafe_videos.contains(idx)
                    && read_together.contains(&reading.target_of(*idx))
            })
            .map(|(idx, file)| single_entry::PackFile {
                idx,
                name: file.name.clone(),
                wanted: self.videos.contains(&idx),
            })
            .collect();
        let read = single_entry::read_for_series(&state.db, &row, own_files).await;
        // Only for the entry the grab was made for, and never
        // beside files auto-expand gave to another series.
        let single = match read {
            Some(read)
                if target_series_id == grab.series_id && reading.routes_by_file.is_empty() =>
            {
                let read = film::complete(read, &self.download.files, &self.videos, &row, &anchors);
                self.film_unclear = !read.decided();
                Some(read)
            }
            read => read,
        };
        self.facts.insert(
            target_series_id,
            PackSeries {
                episode_count: row
                    .episodes
                    .and_then(|n| anilist::plausible_episode_count(n.into()))
                    .unwrap_or(0),
                first_season_only: first_season_only(&state.db, &row).await,
                release_span: (grab.is_batch && target_series_id == grab.series_id)
                    .then(|| release_title_span(&grab.torrent_name, &row))
                    .flatten(),
                single,
                unread_tags: row.id == grab.series_id && reading.own_numbering.is_none(),
            },
        );
        self.anchors.insert(target_series_id, anchors);
        let numbering = if target_series_id == grab.series_id {
            reading.own_numbering_in_a_pack()
        } else {
            row.numbering()
        };
        self.numbering.insert(target_series_id, numbering);
        Ok(numbering)
    }

    /// Filed as the film, an extra replaces the one on disk and, in move
    /// mode, takes the download with the film in it out of the client.
    async fn wait_for_the_film(&self, plan: &BatchPlan) -> Result<(), Stop> {
        let Import { state, grab, .. } = self.import;
        let files = &self.download.files;
        let Some(first) = plan
            .slots
            .iter()
            .find(|(_, slot)| slot.episodes().contains(&1))
            .map(|(idx, _)| *idx)
        else {
            return Ok(());
        };
        let unplaced: Vec<usize> = self
            .videos
            .iter()
            .copied()
            .filter(|idx| !plan.specials.contains(idx))
            .collect();
        let anchors = &self.anchors[&grab.series_id];
        let Some(bigger) = film::bigger_than_the_first(files, &unplaced, first, anchors) else {
            return Ok(());
        };
        if self.import.first_said("import-film-unclear") {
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
        Err(ImportOutcome::NotReady.into())
    }
}

/// A script still at work on one of the pack's episodes holds the whole
/// pack: a file left out of an import is never come back for. So does a file
/// it replaces that can't go now.
async fn wait_for_the_library_files(
    import: Import<'_>,
    download: &Download,
    reading: &Reading<'_>,
    batch: &BatchPlan,
    folders: &HashMap<i64, PathBuf>,
) -> Result<(), Stop> {
    let Import {
        state, cfg, grab, ..
    } = import;
    let claimed_slots: Vec<retire::Claimed> = batch
        .slots
        .iter()
        .filter(|(file_idx, _)| !download.landed_before.contains_key(file_idx))
        .filter_map(|(file_idx, slot)| {
            let series_id = reading.target_of(*file_idx);
            let routed = reading.routes_by_file.contains_key(file_idx);
            slot.raw_episodes()
                .chain(slot.episodes())
                .any(|n| grab_claims_episode(grab.is_batch, routed, &grab.episode_numbers, n))
                .then(|| retire::Claimed {
                    series_id,
                    slot,
                    source: Path::new(&download.source_base).join(&download.files[*file_idx].name),
                    came_along: series_id != grab.series_id,
                })
        })
        .collect();
    for claimed in &claimed_slots {
        let folder = folders.get(&claimed.series_id);
        if let Some(file) = folder.and_then(|dir| script::at_work_on(dir, claimed.slot.episodes()))
        {
            return Err(ImportOutcome::ScriptAtWork { file }.into());
        }
    }
    if let Some(reason) = retire::pack_refusal(&state.db, cfg, grab, &claimed_slots).await {
        return Err(ImportOutcome::CannotRetire { reason }.into());
    }
    Ok(())
}
