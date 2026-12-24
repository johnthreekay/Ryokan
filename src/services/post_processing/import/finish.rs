//! The last stage: what became of the grab, the downloads it replaced, and
//! the files of each series an episode landed in.

use std::collections::HashSet;
use std::path::Path;

use crate::models::log::LogCategory;
use crate::models::{episode_tags, grabbed_torrents};
use crate::services::jellyfin::MetadataFiles;
use crate::services::library_root::media_root_is_there;
use crate::services::{logger, nfo, notifications, plexmatch};

use super::super::{
    SeriesImportCtx, client_cleanup, copy_series_and_season_poster,
    copy_series_banner_and_backdrop, is_video_file, replaced_whole, unticked,
};
use super::pass::Pass;
use super::{Import, ImportOutcome};

impl Pass<'_> {
    pub(super) async fn finish(mut self) -> ImportOutcome {
        let Import { state, grab, .. } = self.import;
        let refused_by_library = std::mem::take(&mut self.refused_by_library)
            .into_iter()
            .next()
            .map(|(first, _)| first);
        if self.landed.now.is_empty()
            && let Some(refusal) = refused_by_library
        {
            return ImportOutcome::LibraryRefuses {
                refusal,
                landed: false,
            };
        }

        let left = self.left_behind();
        if refused_by_library.is_none() {
            self.clear_claims_never_filled().await;
            if self.landed.files == 0 {
                return self.no_episode_landed(left).await;
            }
            self.undo_unticked().await;
        }

        let _ = grabbed_torrents::stamp_imported_source_paths(
            &state.db,
            grab.id,
            &self.landed.source_paths,
        )
        .await;
        if refused_by_library.is_some() {
            self.record_the_part_landed().await;
        }
        self.retire_old_grabs().await;
        self.write_series_files().await;

        if let Some(refusal) = refused_by_library {
            return ImportOutcome::LibraryRefuses {
                refusal,
                landed: true,
            };
        }

        // A row written ahead of a send its process did not survive
        // (`AheadGrab`) has no episode list. The import above went by the
        // files' own names; what landed for the grab's own series goes onto
        // the row, so the lookups that find a grab by its episodes (an
        // upgrade's old torrent, an episode delete) find this one too.
        if grab.episode_numbers.is_empty()
            && let Some(episodes) = self.landed.episodes.get(&grab.series_id)
        {
            let _ = grabbed_torrents::fill_episode_numbers(&state.db, grab.id, episodes).await;
        }

        if self.refused.episodes.is_empty() && self.refused.specials.is_empty() && left.is_empty() {
            ImportOutcome::Imported
        } else {
            ImportOutcome::PartiallyImported {
                failed_episodes: self.refused.episodes,
                failed_specials: self.refused.specials,
                left,
            }
        }
    }

    /// One rule for every video that ended up nowhere: a wanted video the
    /// pass did not settle is left behind, and the download is not
    /// imported whole (`PartiallyImported.left`), so it stays in the
    /// client. Counted whole, it would be deleted with the file's only
    /// copy in it.
    fn left_behind(&mut self) -> Vec<String> {
        let grab = self.import.grab;
        // A pack that filled only the series it brought along: what could not
        // be read may be the very file it was picked for (a special numbered
        // `S02E08.5`), so it is no extra.
        if !self.landed.own_special && !self.landed.episodes.contains_key(&grab.series_id) {
            for file_idx in &self.own_unread {
                self.settled.remove(file_idx);
            }
        }
        self.download
            .files
            .iter()
            .enumerate()
            .filter(|(file_idx, file)| {
                file.wanted && is_video_file(&file.name) && !self.settled.contains(file_idx)
            })
            .map(|(_, file)| {
                Path::new(&file.name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&file.name)
                    .to_string()
            })
            .collect()
    }

    /// The `grabbed` tag rows written for the claimed episodes: a file that
    /// landed as a special, or in another slot than the list named, never
    /// fills them, and nothing else would clear them. Not while the library
    /// refuses files: the rest of a download still goes by what the grab
    /// claims.
    async fn clear_claims_never_filled(&mut self) {
        let Import { state, grab, .. } = self.import;
        if self.special_claims.is_empty() {
            return;
        }
        let imported: HashSet<i32> = self
            .landed
            .episodes
            .get(&grab.series_id)
            .map(|eps| eps.iter().copied().collect())
            .unwrap_or_default();
        let mut claimed: Vec<i32> = std::mem::take(&mut self.special_claims)
            .into_iter()
            .flatten()
            .collect();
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

    /// The outcome of a pass that placed no episode, with nothing left to
    /// wait for in the library.
    async fn no_episode_landed(self, left: Vec<String>) -> ImportOutcome {
        let Import { state, grab, .. } = self.import;
        // Another pass may still take a file.
        if self.landed.specials == 0
            && self.refused.episodes.is_empty()
            && self.refused.specials.is_empty()
            && self.refused.kept.is_empty()
        {
            self.say_none_is_its_own(&left).await;
            return ImportOutcome::NotReady;
        }
        // The grab ends here, and what is still `grabbed` ends with it.
        self.undo_unticked().await;
        let refused = self.refused;
        let no_specials = self.landed.specials == 0 && refused.specials.is_empty();
        if !refused.episodes.is_empty() {
            if no_specials && refused.episodes.len() == refused.not_upgrades.len() {
                return ImportOutcome::NotAnUpgrade {
                    refused_episodes: refused.not_upgrades,
                    measured: refused.best,
                    settings_changed: refused.by_settings
                        && grabbed_torrents::upgrade_settings_changed(&state.db, grab.id).await,
                };
            }
            if no_specials
                && refused.episodes.len() == refused.not_upgrades.len() + refused.unusable.len()
            {
                return ImportOutcome::Unusable {
                    refused_episodes: refused.episodes,
                };
            }
            return ImportOutcome::AllFailed {
                failed_episodes: refused.episodes,
                failed_specials: refused.specials,
                behind_dead_links: false,
            };
        }
        if self.landed.specials > 0 {
            // A release of specials only. Stamp its sources for client
            // cleanup. A refused special keeps the grab partial.
            let _ = grabbed_torrents::stamp_imported_source_paths(
                &state.db,
                grab.id,
                &self.landed.source_paths,
            )
            .await;
            if !refused.specials.is_empty() || !left.is_empty() {
                return ImportOutcome::PartiallyImported {
                    failed_episodes: Vec::new(),
                    failed_specials: refused.specials,
                    left,
                };
            }
            return ImportOutcome::Imported;
        }
        if !refused.specials.is_empty() {
            // Nothing landed: every special's name holds a different
            // file. Failed keeps the download in the client.
            return ImportOutcome::AllFailed {
                failed_episodes: Vec::new(),
                behind_dead_links: refused.dead_links == refused.specials.len(),
                failed_specials: refused.specials,
            };
        }
        // Every file of the batch search's pack was kept out, and no later
        // pass would take one.
        notifications::emit_import_failed(
            state,
            grab.series_id,
            None,
            &self.download.source_base,
            "Nothing in this batch is an upgrade over the files in the library.",
        )
        .await;
        ImportOutcome::NotAnUpgrade {
            refused_episodes: refused.kept,
            measured: refused.best,
            settings_changed: refused.by_settings
                && grabbed_torrents::upgrade_settings_changed(&state.db, grab.id).await,
        }
    }

    /// A download that holds none of what it was grabbed for waits until the
    /// stall timer ends it, and its files were settled without a word. Not
    /// in the folder every usenet job shares, whose other files say nothing of
    /// this one's.
    async fn say_none_is_its_own(&self, left: &[String]) {
        let Import { state, grab, .. } = self.import;
        if !left.is_empty()
            || self.download.files_from_walk
            || !self.import.first_said_of_this_grab("import-none-its-own")
        {
            return;
        }
        let files: Vec<&str> = self
            .reading
            .videos
            .iter()
            .map(|(_, file)| file.name.as_str())
            .collect();
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Nothing of '{}' was imported: none of its files reads as the episode it was grabbed for",
                grab.torrent_name
            ),
            &format!(
                "series_id={} grab_episodes={:?} files={files:?}",
                grab.series_id, grab.episode_numbers
            ),
        )
        .await;
    }

    async fn undo_unticked(&self) {
        let Import { state, grab, .. } = self.import;
        let reading = self.reading;
        let ticked: HashSet<(i64, i32)> = self
            .plan
            .batch
            .slots
            .iter()
            .flat_map(|(file_idx, slot)| {
                let series_id = reading.target_of(*file_idx);
                slot.episodes().map(move |episode| (series_id, episode))
            })
            .collect();
        unticked::undo_rows(
            &state.db,
            grab,
            &self.download.files,
            &reading.routes_by_file,
            |file_idx| !reading.routed_only && reading.named_elsewhere[file_idx].is_none(),
            // As the preflight reads the pack's own files.
            reading.own_numbering_in_a_pack(),
            &ticked,
        )
        .await;
    }

    /// Put what is in the library on the grab's row, for the pass that
    /// imports the rest.
    async fn record_the_part_landed(&mut self) {
        let Import { state, grab, .. } = self.import;
        let mut in_library = self.download.landed_before.clone();
        in_library.extend(self.landed.now.clone());
        let part = grabbed_torrents::FiledInPart {
            files: self.download.files.clone(),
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

    /// Retire the old grabs this pass replaced whole (`replaced_whole`):
    /// out of the client, and `replaced` with a pointer to this grab (not
    /// `removed`, which is a cancel). A grab only partly replaced stays
    /// `imported`, so the finished-seed sweep still removes it once its
    /// seeding rules are met; `replaced` would leave it in the client for
    /// good. Only once something landed, so a pass that landed nothing
    /// touches no old grab. Nor does what an earlier pass landed count:
    /// whether that replaced a link (`old_grabs_linked`) is not known any more.
    async fn retire_old_grabs(&self) {
        let Import { state, grab, .. } = self.import;
        // What this pass landed, by series and episode.
        let landed: HashSet<(i64, i32)> = self
            .landed
            .now
            .values()
            .flat_map(|file| file.episodes.iter().map(|n| (file.series_id, *n)))
            .collect();
        let mut deleter = client_cleanup::DownloadDeleter::default();
        for old_grab in self.old_grabs_touched.values() {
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
                self.remove_from_client(old_grab, &mut deleter).await;
            }
            let _ = grabbed_torrents::mark_replaced(&state.db, old_grab.id, grab.id).await;
        }
    }

    /// Delete an upgraded torrent from its client, where that is Ryokan's to
    /// do.
    async fn remove_from_client(
        &self,
        old_grab: &grabbed_torrents::GrabbedTorrent,
        deleter: &mut client_cleanup::DownloadDeleter,
    ) {
        let state = self.import.state;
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
            return;
        }
        if self.old_grabs_linked.contains(&old_grab.id) {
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
            return;
        }
        if grabbed_torrents::respects_seed_rules(&state.db, &old_grab.hash).await {
            // Keep a private tracker's seed rules: the old torrent
            // seeds on. It is still `mark_replaced`.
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
            return;
        }
        // The old grab's own client, not this grab's: an upgrade
        // can cross protocols.
        let target = state
            .resolve_grab_client_with_id(old_grab.download_client_id, &old_grab.hash)
            .await;
        let Some((client_id, client)) = target else {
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
            return;
        };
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
    }

    /// Series-level files once for each series a file landed in. Not into
    /// a library that went away during the pass: the artwork copy makes
    /// its destination's folders, the media root included.
    async fn write_series_files(&self) {
        let Import { state, cfg, .. } = self.import;
        if !media_root_is_there(&state.db, cfg).await {
            return;
        }
        for series_id in &self.landed.series {
            if let Some(ctx) = self.contexts.get(series_id) {
                self.write_files_of_series(ctx).await;
            }
        }
    }

    async fn write_files_of_series(&self, ctx: &SeriesImportCtx) {
        let Import { state, cfg, .. } = self.import;
        let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);

        // Artwork before the NFOs, whose `<art>` blocks name only the
        // files that are there: a missing one makes Jellyfin log an error
        // every scan.
        let poster_dest = series_root.join("poster.jpg");
        let season_poster_dest = ctx.names.season_dir.join("folder.jpg");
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
            return;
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

        let season_nfo = ctx.names.season_dir.join("season.nfo");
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
}
