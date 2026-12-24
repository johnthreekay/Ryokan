//! The first stage: the files of a finished download, once every wanted one
//! can be read and the library is there to take them.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::models::grabbed_torrents;
use crate::models::log::LogCategory;
use crate::services::download_client::DownloadFile;
use crate::services::health::outcomes::{Unseen, download_unseen};
use crate::services::library_root::media_root_is_there;
use crate::services::{library_root, logger, misgrab};

use super::super::{
    UsenetJobFiles, cut_short, is_sample_file, is_video_file, ready_wanted_video_indices,
    still_to_land, usenet_job_files, validate_relative_path_fragment,
};
use super::{Import, ImportError, ImportOutcome, Stop};

pub(super) struct Download {
    /// The folder the file names are relative to, as Ryokan sees it.
    pub(super) source_base: String,
    /// Every file, in the client's order, which is the one routes count in.
    pub(super) files: Vec<DownloadFile>,
    /// Ryokan listed the files itself (videos only), not the client.
    pub(super) files_from_walk: bool,
    /// The usenet job is one file in a folder other downloads share
    /// (`sabnzbd::canonical_job_path`): nothing else there is its own.
    pub(super) lone_file: bool,
    /// The rest of a download the library took a part of.
    pub(super) is_the_rest: bool,
    /// That part, by place in `files`.
    pub(super) landed_before: BTreeMap<usize, grabbed_torrents::LandedFile>,
    /// Wanted videos with a name that is never joined onto a path.
    pub(super) unsafe_videos: HashSet<usize>,
    /// Samples beside a video.
    pub(super) samples: HashSet<usize>,
    /// The wanted videos the import may file.
    wanted: Vec<usize>,
}

impl Download {
    /// The download, or why it waits.
    pub(super) async fn when_ready(
        import: Import<'_>,
        torrent_hash: &str,
        torrent_save_path: &str,
    ) -> Result<Self, Stop> {
        let mut download = Self::list(import, torrent_hash, torrent_save_path).await?;
        download.pick_videos(import).await?;
        refuse_a_misgrab(import, &download.files).await?;
        download.wait_for_its_files(import).await?;
        wait_for_the_library(import).await?;
        Ok(download)
    }

    pub(super) fn videos(&self) -> Vec<(usize, &DownloadFile)> {
        self.wanted
            .iter()
            .map(|file_idx| (*file_idx, &self.files[*file_idx]))
            .collect()
    }

    async fn list(
        import: Import<'_>,
        torrent_hash: &str,
        torrent_save_path: &str,
    ) -> Result<Self, Stop> {
        let Import {
            state,
            grab,
            client,
            ..
        } = import;
        // SAB lists a job's files only while it is queued, and names what was
        // posted, not what it unpacked, so a finished usenet job's folder is
        // walked instead. Never for a torrent client: an empty list means not
        // ready or gone (qBittorrent's 404 reads as no files), and a
        // single-file torrent's save path is the folder every download shares.
        //
        // The subtitle import needs to know whether the list is the client's
        // (every file) or the walk's (videos only).
        let files_from_walk = client.protocol() == "usenet";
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
            return Err(ImportOutcome::NotReady.into());
        }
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
                    if import.first_said("import-source-missing") {
                        let why = tokio::time::timeout(
                            Duration::from_secs(15),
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
        Ok(Self {
            source_base,
            files,
            files_from_walk,
            lone_file,
            is_the_rest,
            landed_before,
            unsafe_videos: HashSet::new(),
            samples: HashSet::new(),
            wanted: Vec::new(),
        })
    }

    /// Tell the videos to import from the rest, once all of them are whole.
    async fn pick_videos(&mut self, import: Import<'_>) -> Result<(), Stop> {
        let Import { state, grab, .. } = import;
        let files = &self.files;
        // Drop unsafe file names before readiness and batch planning, so one
        // neither blocks a sibling nor makes a single video look like a batch.
        // `files` itself stays untouched: route indices are the client's.
        let mut files_for_readiness = files.clone();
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
                self.unsafe_videos.insert(file_idx);
            }
        }

        // A sample beside the episode (`Sample/<name>.sample.mkv`) is left
        // out: it would make a one-episode grab a pack of two on one slot,
        // and the tie fails the grab. A download that is only a sample is
        // imported.
        let is_wanted_video = |file: &DownloadFile| file.wanted && is_video_file(&file.name);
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
                self.samples.insert(file_idx);
            }
        }
        self.wanted = match ready_wanted_video_indices(&files_for_readiness) {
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
                return Err(ImportOutcome::NotReady.into());
            }
        };
        Ok(())
    }

    /// Wait until one of the videos can be seen where the client says it is.
    async fn wait_for_its_files(&self, import: Import<'_>) -> Result<(), Stop> {
        let Import {
            state, cfg, grab, ..
        } = import;
        let to_land = still_to_land(&self.videos(), &self.landed_before);
        // What a killed pass had moved out of the download and not yet put in
        // place counts as there again.
        if !self.files_from_walk {
            cut_short::put_back(&state.db, cfg, grab, &self.source_base, &to_land).await;
        }

        // A client file list is not proof the files are there. With none of
        // the wanted videos visible (download folder unmounted or unmapped),
        // every file op would fail and the release be blocklisted for a setup
        // problem: wait, and let the stall timer give up. With some visible,
        // the missing ones fail as usual.
        if self.files_from_walk && !self.is_the_rest {
            return Ok(());
        }
        let sources: Vec<PathBuf> = to_land
            .iter()
            .map(|(_, file)| Path::new(&self.source_base).join(&file.name))
            .collect();
        let expected = sources.first().cloned();
        let any_visible = tokio::task::spawn_blocking(move || sources.iter().any(|p| p.exists()))
            .await
            .unwrap_or(true);
        if any_visible {
            return Ok(());
        }
        let looked_for = expected.as_deref().unwrap_or(Path::new(&self.source_base));
        download_unseen(
            grab.id,
            Unseen {
                client: grab.download_client_id,
                path: looked_for.display().to_string(),
            },
        );
        if import.first_said("import-source-missing") {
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
        Err(ImportOutcome::NotReady.into())
    }
}

/// A fast download can finish before the misgrab sweep's first look:
/// judge the file list now if nobody has. A misgrab is never imported.
///
/// The verdict is read back after judging, since the sweep may have
/// stamped first, and a stored `misgrab` stops the import whoever wrote
/// it. A stored verdict never becomes `misgrab` later
/// (`stamp_verification` writes a NULL only), so one read is enough.
async fn refuse_a_misgrab(import: Import<'_>, files: &[DownloadFile]) -> Result<(), Stop> {
    let Import { state, grab, .. } = import;
    // A verdict the sweep gave without a file list is reopened here, now
    // that the files can be read.
    misgrab::reopen_verdict_given_without_files(&state.db, grab.id).await;
    if grabbed_torrents::get_verification(&state.db, grab.id)
        .await
        .is_none()
    {
        let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
        misgrab::assess_grab(&state.db, grab, &names).await;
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
        return Err(ImportOutcome::NotReady.into());
    }
    Ok(())
}

/// A media root that is not there is an unmounted share, and nothing under
/// it is ever created. Wait for as long as it takes (`escalate_if_stalled`
/// does not count it): the release did nothing wrong.
async fn wait_for_the_library(import: Import<'_>) -> Result<(), Stop> {
    let Import {
        state, cfg, grab, ..
    } = import;
    if media_root_is_there(&state.db, cfg).await {
        return Ok(());
    }
    if import.first_said("import-media-root-missing") {
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Import waiting for '{}': the media root is not there",
                grab.torrent_name
            ),
            &format!(
                "{} Retrying every tick. hash={}",
                library_root::describe_not_there(cfg),
                grab.hash
            ),
        )
        .await;
    }
    Err(ImportOutcome::NotReady.into())
}
