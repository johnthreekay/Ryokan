//! Placing one episode: the reasons not to, the swap with the file it
//! replaces, and what is written once it landed.

use std::path::{Path, PathBuf};

use crate::models::log::LogCategory;
use crate::models::{episode_tags, grabbed_torrents};
use crate::services::jellyfin::MetadataFiles;
use crate::services::source::{self, SeriesContext};
use crate::services::{logger, nfo, notifications, recycle};

use super::super::{
    automatic_replacement_refusal, do_file_op_below, extras, give_back_episodes, is_file,
    is_video_file, library_refuses, mode_used, playable, probe_sources, resolves_to_file_inside,
    retire, staging_path, unstage_upgrade, validate_relative_path_fragment,
};
use super::pass::{Episode, Leave, Pass, SEASON};
use super::slot::{Holders, Place, nfo_entries};
use super::{Import, ImportOutcome};

impl Pass<'_> {
    pub(super) async fn place(&mut self, episode: &Episode<'_>) -> Result<(), Leave> {
        let cfg = self.import.cfg;
        let dest = self.destination_of(episode).await;
        let holders = self.holders_of(episode, &dest.video).await;
        self.put_off_for_a_name(episode, &holders)?;
        let place = self.place_for(episode, dest, holders).await;

        self.refuse_fewer_episodes(episode, &place).await?;
        self.probe(episode, &place).await;
        self.refuse_unusable(episode, &place).await?;
        self.refuse_no_upgrade(episode, &place).await?;
        self.refuse_a_held_name(episode, &place).await?;
        self.wait_for_the_old_file(&place).await?;

        // Place-then-swap: an upgrade lands at `staging_path` first and
        // only then retires the old file, so a failed placement (disk
        // full, interrupted copy) changes nothing. The swap is a
        // same-directory rename, and the old torrent leaves the client
        // only after it.
        let landing = if place.is_upgrade() {
            staging_path(&place.dest.video)
        } else {
            place.dest.video.clone()
        };
        let placed = if place.already_there {
            Ok(None)
        } else {
            do_file_op_below(
                Path::new(&cfg.media_root),
                &cfg.post_processing_mode,
                &episode.video.src,
                &landing,
            )
            .await
        };
        match placed {
            Ok(link_error) => {
                if place.is_upgrade() {
                    self.swap(episode, &place, &landing).await?;
                }
                self.record_landed(episode, &place, link_error.as_ref())
                    .await;
                Ok(())
            }
            Err(e) => self.not_placed(episode, &place, &landing, e).await,
        }
    }

    /// The file at the name can be the one another file of the pack
    /// replaces, so the rest go first, and again as long as some of them
    /// land: the one it waits for may itself wait for a name. Not settled
    /// until it is its turn again: the pass can stop before.
    fn put_off_for_a_name(
        &mut self,
        episode: &Episode<'_>,
        holders: &Holders,
    ) -> Result<(), Leave> {
        let file_idx = episode.video.idx;
        let landed = self.landed.files;
        if holders.name_held
            && !self.to_file.is_empty()
            && self.put_off.insert(file_idx, landed) != Some(landed)
        {
            self.settled.remove(&file_idx);
            self.to_file
                .push_back((file_idx, &self.download.files[file_idx]));
            return Err(Leave::File);
        }
        Ok(())
    }

    /// Say why the episode is not imported. Once: a later file can make the
    /// download wait for the library, and this one is then met again.
    async fn say_refused(&self, episode: &Episode<'_>, message: &str, detail: &str, reason: &str) {
        if !self.first_said(episode.video.idx) {
            return;
        }
        logger::warn(
            &self.import.state.db,
            LogCategory::PostProcess,
            message,
            detail,
        )
        .await;
        self.notify_failed(episode, reason).await;
    }

    async fn notify_failed(&self, episode: &Episode<'_>, reason: &str) {
        notifications::emit_import_failed(
            self.import.state,
            episode.video.series_id,
            Some(episode.resolved.episode),
            &episode.video.src.display().to_string(),
            reason,
        )
        .await;
    }

    /// The other direction of the overlap rule: a release covering
    /// fewer episodes than a file it would retire is refused, as in
    /// Sonarr. The grab ends failed, which blocklists it.
    async fn refuse_fewer_episodes(
        &mut self,
        episode: &Episode<'_>,
        place: &Place,
    ) -> Result<(), Leave> {
        let Import { state, grab, .. } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        let target_series_id = video.series_id;
        let Some((wider, wider_span)) = place
            .replaces
            .iter()
            .find(|(_, s)| s.first < resolved.episode || s.last > resolved.episode_last)
        else {
            return Ok(());
        };
        let reason = format!(
            "the file on disk holds {} and this release only covers {}; not replacing it",
            wider_span.label(),
            slot
        );
        self.say_refused(
            episode,
            &format!(
                "Import of '{}' for '{}' skipped: {}",
                video.name, ctx.series.title, reason
            ),
            &format!("existing={}", wider.display()),
            &reason,
        )
        .await;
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
                resolved.episode,
            )
            .await;
        }
        self.refused.episodes.extend(refused);
        Err(Leave::File)
    }

    /// Probe the file, and the rest of the pack with the first one.
    async fn probe(&mut self, episode: &Episode<'_>, place: &Place) {
        let source_base = &self.download.source_base;
        if let Some(candidates) = self.unprobed_sources.take() {
            self.source_probes = probe_sources(source_base, candidates).await;
        }
        let video = &episode.video;
        if !place.already_there && !self.source_probes.contains_key(&video.idx) {
            let this_one = vec![(video.idx, video.src.clone())];
            self.source_probes
                .extend(probe_sources(source_base, this_one).await);
        }
    }

    /// The file is another series' than the one the grab is for.
    fn came_along(&self, episode: &Episode<'_>) -> bool {
        episode.video.series_id != self.import.grab.series_id
    }

    /// A sibling's file came along with a pack picked for this series, and
    /// so did a series packed with a film, or the film.
    fn nobody_picked(&self, episode: &Episode<'_>) -> bool {
        self.came_along(episode)
            && (!self.asked.automatic
                || self.asked.picked_for_one_entry
                || self.plan.batch.named_entries.contains(&episode.video.idx))
    }

    /// What is in the file, before what its release is worth.
    async fn refuse_unusable(&mut self, episode: &Episode<'_>, place: &Place) -> Result<(), Leave> {
        let Import { state, grab, .. } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        if place.already_there {
            return Ok(());
        }
        let picked = self.asked.picked_by_person && !self.nobody_picked(episode);
        let Some(why) = self.source_probes.get(&video.idx).and_then(|probe| {
            playable::refusal(probe, video.file.size, ctx.runtime_minutes, picked)
        }) else {
            return Ok(());
        };
        self.say_refused(
            episode,
            &format!(
                "Import of '{}' for '{}' skipped: it is not {}. {}",
                video.name, ctx.series.title, slot, why
            ),
            &format!("file={} grab_id={}", video.src.display(), grab.id),
            &why,
        )
        .await;
        let refused: Vec<i32> = resolved.episodes().collect();
        if place.is_upgrade() {
            give_back_episodes(state, ctx, &grab.torrent_name, &refused).await;
        }
        self.refused.unusable.extend(refused.iter().copied());
        self.refused.episodes.extend(refused);
        Err(Leave::File)
    }

    /// An automatic grab replaces a file only as an upgrade (never a
    /// pinned one). A person's pick lands whatever it is, in the series
    /// they picked it for: a sibling's files came along with the pack.
    /// Those of episodes that were not missing came along with a batch
    /// search's. Judged before anything is placed.
    async fn refuse_no_upgrade(
        &mut self,
        episode: &Episode<'_>,
        place: &Place,
    ) -> Result<(), Leave> {
        let Import {
            state,
            cfg,
            grab,
            client,
        } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        let batch_search = self.asked.batch_search;
        let is_judged = self.asked.automatic || batch_search || self.came_along(episode);
        if !is_judged || !place.is_upgrade() {
            return Ok(());
        }
        let refusal = automatic_replacement_refusal(
            state,
            cfg,
            ctx,
            grab,
            resolved,
            &place.replaces,
            &video.src,
            video.name,
            video.file.size,
            self.source_probes
                .get(&video.idx)
                .cloned()
                .and_then(|p| p.json()),
        )
        .await;
        let Some((rejection, measured)) = refusal else {
            return Ok(());
        };
        let existing = place.replaces[0].0.display();
        let refused: Vec<i32> = resolved.episodes().collect();
        if measured.rank() > self.refused.best.rank() {
            self.refused.best = measured;
        }
        // The import is whole without the file, whose episode the
        // library has: no failure, and what the grab wrote for that
        // episode is undone.
        if self.nobody_picked(episode) || batch_search {
            if batch_search {
                self.refused.by_settings |= rejection.rests_on_settings();
                self.refused.kept.extend(refused.iter().copied());
            }
            if self.first_said(video.idx) {
                logger::info(
                    &state.db,
                    LogCategory::PostProcess,
                    &format!(
                        "Keeping the file of '{}': '{}' came with '{}' and does not replace it. {}",
                        ctx.series.title,
                        video.name,
                        grab.torrent_name,
                        rejection.message()
                    ),
                    &format!("existing={existing} grab_id={}", grab.id),
                )
                .await;
            }
            let _ = episode_tags::clear_grab_rows_for_removal(
                &state.db,
                video.series_id,
                &grab.torrent_name,
                Some(&refused),
            )
            .await;
            // Where a whole import deletes the download at once
            // (`client_cleanup::remove_after_import`), the file would
            // go with it. Left behind, it stays.
            if cfg.post_processing_mode == "move" || client.protocol() == "usenet" {
                self.settled.remove(&video.idx);
            }
            return Err(Leave::File);
        }
        let reason = format!("{} is not replaced. {}", slot, rejection.message());
        self.say_refused(
            episode,
            &format!(
                "Import of '{}' for '{}' skipped: {}",
                video.name, ctx.series.title, reason
            ),
            &format!("existing={existing} grab_id={}", grab.id),
            &reason,
        )
        .await;
        give_back_episodes(state, ctx, &grab.torrent_name, &refused).await;
        self.refused.by_settings |= rejection.rests_on_settings();
        self.refused.not_upgrades.extend(refused.iter().copied());
        self.refused.episodes.extend(refused);
        Err(Leave::File)
    }

    async fn refuse_a_held_name(
        &mut self,
        episode: &Episode<'_>,
        place: &Place,
    ) -> Result<(), Leave> {
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        if !place.name_held || place.already_there {
            return Ok(());
        }
        // Once some of a pack is dealt with, the pass is never repeated for
        // the rest.
        if self.nothing_landed()
            && self.refused.episodes.is_empty()
            && self.refused.specials.is_empty()
        {
            return Err(Leave::Import(ImportOutcome::NameTaken {
                file: place.dest.video.clone(),
            }));
        }
        let held = place.dest.video.display();
        self.say_refused(
            episode,
            &format!(
                "Import of '{}' for '{}' skipped: another video has the name it would get",
                video.name, video.ctx.series.title
            ),
            &format!("existing={held} grab_id={}", self.import.grab.id),
            &format!(
                "{held} in the library has the name it would get, and is not known to be {slot}"
            ),
        )
        .await;
        self.refused.episodes.extend(resolved.episodes());
        Err(Leave::File)
    }

    /// The preflight asked this for a whole pack. Once a file of the
    /// download has landed, the rest can't wait any more.
    async fn wait_for_the_old_file(&self, place: &Place) -> Result<(), Leave> {
        if !self.nothing_landed() {
            return Ok(());
        }
        let old_files: Vec<PathBuf> = place.replaces.iter().map(|(p, _)| p.clone()).collect();
        match retire::refusal(self.import.cfg, self.import.grab, &old_files).await {
            Some(reason) => Err(Leave::Import(ImportOutcome::CannotRetire { reason })),
            None => Ok(()),
        }
    }

    /// Retire the files the staged one replaces and give it their place.
    async fn swap(
        &mut self,
        episode: &Episode<'_>,
        place: &Place,
        landing: &Path,
    ) -> Result<(), Leave> {
        let Import {
            state, cfg, grab, ..
        } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        let target_series_id = video.series_id;
        // The imported grabs being replaced, by the routed series
        // (`find_imported_for_episode` reads routes too).
        let mut old_grabs: Vec<grabbed_torrents::GrabbedTorrent> = Vec::new();
        for ep in resolved.episodes() {
            for old in grabbed_torrents::find_imported_for_episode(&state.db, target_series_id, ep)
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
                    video.name, slot
                ),
                &format!(
                    "series_id={}, existing_files={}, grab_id={}",
                    target_series_id,
                    place.replaces.len(),
                    grab.id
                ),
            )
            .await;
        }

        // Retire the old files through the recycle bin, each with its
        // companions by its own stem (an old NFO's stem may differ
        // from the new one): all of them, or none.
        let old_files: Vec<PathBuf> = place
            .replaces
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
            unstage_upgrade(&state.db, &cfg.post_processing_mode, landing, &video.src).await;
            // With nothing landed the grab waits for it, like for a bin
            // that is down, and a try costs this one file.
            if self.nothing_landed() {
                retire::refused(grab, &e);
                return Err(Leave::Import(ImportOutcome::CannotRetire { reason: e }));
            }
            self.notify_failed(
                episode,
                "the old file could not be recycled, so the upgrade was skipped",
            )
            .await;
            self.refused.episodes.extend(resolved.episodes());
            return Err(Leave::File);
        }

        // The swap. A failure leaves the new file at the staged path,
        // named in the log.
        if let Err(e) = tokio::fs::rename(landing, &place.dest.video).await {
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
            self.notify_failed(
                episode,
                &format!(
                    "the new file is staged at {} but could not be renamed into place: {e}",
                    landing.display()
                ),
            )
            .await;
            self.refused.episodes.extend(resolved.episodes());
            return Err(Leave::File);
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
                self.old_grabs_linked.insert(old_grab.id);
            }
            self.old_grabs_touched
                .entry(old_grab.id)
                .or_insert(old_grab);
        }

        // The old file's history rows become `replaced`, so the
        // episode's history shows the upgrade chain.
        for ep in resolved.episodes() {
            let _ = episode_tags::mark_grab_history_replaced(&state.db, target_series_id, ep).await;
        }
        Ok(())
    }

    /// Everything that goes with a file that is in its place: the NFO, the
    /// subtitles, the tag and history rows, the notification.
    async fn record_landed(
        &mut self,
        episode: &Episode<'_>,
        place: &Place,
        link_error: Option<&std::io::Error>,
    ) {
        let Import { state, cfg, .. } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        let dest = &place.dest;
        // The NFO beside a file that was there before can be
        // somebody's own. An upgrade's old one went with its file.
        let kept_nfo = place.already_there && is_file(&dest.nfo).await;
        if MetadataFiles::of(cfg) == MetadataFiles::Nfo && !kept_nfo {
            let _ = nfo::write_multi_episode_nfo(
                &dest.nfo,
                &ctx.series_title,
                SEASON,
                &nfo_entries(ctx, resolved.episodes()),
                ctx.runtime_minutes,
            )
            .await;
        }
        self.landed.files += 1;
        if cfg.import_extra_files {
            self.import_subtitles(episode, &dest.video).await;
        }
        self.landed
            .source_paths
            .push(video.src.display().to_string());
        self.landed.series.insert(video.series_id);
        self.landed.now.insert(
            video.idx,
            grabbed_torrents::LandedFile {
                series_id: video.series_id,
                episodes: resolved.episodes().collect(),
                path: dest.video.display().to_string(),
            },
        );
        logger::info(
            &state.db,
            LogCategory::PostProcess,
            &format!("Imported {} of '{}'", slot, ctx.series.title),
            &format!(
                "mode={} dest={}",
                mode_used(&cfg.post_processing_mode, link_error),
                dest.video.display()
            ),
        )
        .await;
        self.record_episodes(episode, place).await;
        // `Imported` once per file (as Sonarr), keyed on the first
        // episode. After the tag writes, which it reads.
        notifications::emit_imported(
            state,
            video.series_id,
            resolved.episode,
            false,
            place.is_upgrade(),
            &video.src.display().to_string(),
            &dest.video.display().to_string(),
        )
        .await;
    }

    async fn import_subtitles(&self, episode: &Episode<'_>, dest_video: &Path) {
        let Import { state, cfg, .. } = self.import;
        let Episode { video, slot, .. } = episode;
        let extensions = extras::parse_extensions(&cfg.extra_file_extensions);
        let candidates = self.subtitle_candidates(&video.src, &extensions).await;
        // Every video, wanted or not: a subtitle named after
        // one left unticked is still that one's, and the lone
        // video rule must not fire for a pack narrowed to one.
        let videos: Vec<&Path> = self
            .download
            .files
            .iter()
            .filter(|f| is_video_file(&f.name))
            .map(|f| Path::new(&f.name))
            .collect();
        let report = extras::import_subtitles(
            &cfg.post_processing_mode,
            &video.src,
            dest_video,
            video.span,
            &video.anchors,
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
                    video.ctx.series.title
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
                    slot, video.ctx.series.title
                ),
                error,
            )
            .await;
        }
    }

    /// From the client's list, or a walk of the video's folder when Ryokan
    /// listed the videos itself.
    async fn subtitle_candidates(&self, src: &Path, extensions: &[String]) -> Vec<PathBuf> {
        let source_base = Path::new(&self.download.source_base);
        if self.download.lone_file {
            return Vec::new();
        }
        if self.download.files_from_walk {
            let Some(dir) = src.parent() else {
                return Vec::new();
            };
            let dir = dir.to_path_buf();
            let exts = extensions.to_vec();
            return tokio::task::spawn_blocking(move || extras::walk_extras(&dir, &exts))
                .await
                .unwrap_or_default();
        }
        // Only files the client downloaded (`wanted`),
        // with the video loop's path checks: the name is
        // the client's.
        self.download
            .files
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
                        grab_id = self.import.grab.id,
                        reason,
                        "rejected suspicious subtitle entry in the client's file list"
                    );
                    false
                }
            })
            .map(|f| source_base.join(&f.name))
            .filter(|p| resolves_to_file_inside(p, source_base))
            .collect()
    }

    /// Post-download classification of the landed file, onto one tag row and
    /// one history row per episode it holds, all with the file's one verdict.
    /// Pinned rows are left alone by the tag helpers. The source's
    /// probe stands for the landed file (same inode or same
    /// bytes); a file with none is probed here.
    async fn record_episodes(&mut self, episode: &Episode<'_>, place: &Place) {
        let Import {
            state, cfg, grab, ..
        } = self.import;
        let Episode {
            video, resolved, ..
        } = episode;
        let ctx = &*video.ctx;
        let dest_video = &place.dest.video;
        let release_group = &place.dest.release_group;
        let target_series_id = video.series_id;
        let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);
        let post = source::classify_post_download_with_probe(
            &state.db,
            dest_video,
            Some(&series_root),
            &grab.torrent_name,
            Some(SeriesContext {
                status: &ctx.series.status,
                season_year: ctx.series.season_year,
                end_year: ctx.series.end_year,
            }),
            grab.is_batch,
            self.source_probes.remove(&video.idx).and_then(|p| p.json()),
        )
        .await;
        let post = source::with_cached_page(&state.db, post, &grab.hash).await;
        let dest_basename = dest_video
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(video.name)
            .to_string();
        for ep in resolved.episodes() {
            let pre_source = ctx
                .existing_tags
                .get(&ep)
                .map(|t| t.source.clone())
                .unwrap_or_default();
            if post.needs_review {
                let verdict = post.label();
                notifications::emit_classifier_needs_review(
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
                release_group,
            )
            .await;
            let _ = episode_tags::complete_grab_history(
                &state.db,
                target_series_id,
                ep,
                &episode_tags::LandedFile {
                    release_title: &grab.torrent_name,
                    release_group,
                    quality_tag: &post.label(),
                    file_name: &dest_basename,
                    size_bytes: video.file.size,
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
                        SEASON, ep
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
                        SEASON,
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
                            ctx.series.title, SEASON, ep
                        ),
                        &format!(
                            "post-download classification {} flagged for review",
                            post.label()
                        ),
                    )
                    .await;
                }
            }

            self.landed
                .episodes
                .entry(target_series_id)
                .or_default()
                .push(ep);
        }
    }

    async fn not_placed(
        &mut self,
        episode: &Episode<'_>,
        place: &Place,
        landing: &Path,
        e: std::io::Error,
    ) -> Result<(), Leave> {
        let Import {
            state, cfg, grab, ..
        } = self.import;
        let video = &episode.video;
        let dest_video = &place.dest.video;
        // The episode had no file when this one was weighed and has one
        // now. The next pass weighs it again, as an upgrade.
        if e.kind() == std::io::ErrorKind::AlreadyExists
            && !place.is_upgrade()
            && dest_video.exists()
        {
            logger::warn(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Not importing '{}' over a file that turned up in the library meanwhile",
                    video.name
                ),
                &format!("existing={} grab_id={}", dest_video.display(), grab.id),
            )
            .await;
            if self.nothing_landed() {
                return Err(Leave::Import(ImportOutcome::NotReady));
            }
            self.settled.remove(&video.idx);
            return Err(Leave::File);
        }
        let refusal =
            library_refuses::Refusal::of_file(&video.src, landing, &e, &cfg.media_root).await;
        if let Some(refusal) = refusal {
            self.refused_by_library.push((refusal, video.series_id));
            return Err(Leave::File);
        }
        // Met again when the rest of the download waits for the
        // library.
        if self.first_said(video.idx) {
            logger::error(
                &state.db,
                LogCategory::PostProcess,
                &format!("File op failed for '{}'", video.name),
                &e.to_string(),
            )
            .await;
            self.notify_failed(episode, &e.to_string()).await;
        }
        // Whatever is at the landing path was there before: a file
        // op that fails leaves nothing under that name. A
        // `.ryokan-new` can be the only copy of a file a killed
        // pass had moved out of its download (`cut_short`).
        self.refused.episodes.extend(episode.resolved.episodes());
        Err(Leave::File)
    }
}
