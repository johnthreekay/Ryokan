//! An episode's place in the library: the name it gets, and the files that
//! hold the episode or the name already.

use std::collections::hash_map::Entry;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use crate::models::log::LogCategory;
use crate::services::own_season::TakenNames;
use crate::services::{logger, media, nfo};

use super::super::old_files::{Folder, NewFile, OldFile, OldFiles, Standing};
use super::super::{EpisodeNames, ReleaseNames, files_same_content, files_share_inode};
use super::Import;
use super::pass::{Episode, Pass};

/// The name an episode gets.
pub(super) struct Destination {
    pub(super) video: PathBuf,
    pub(super) nfo: PathBuf,
    /// The group in the name, which the tag row gets too.
    pub(super) release_group: String,
}

/// Where an episode's file goes, and what goes for it.
pub(super) struct Place {
    pub(super) dest: Destination,
    /// The file is in the library already, at `dest`.
    pub(super) already_there: bool,
    pub(super) replaces: Vec<OldFile>,
    pub(super) name_held: bool,
}

impl Place {
    pub(super) fn is_upgrade(&self) -> bool {
        !self.replaces.is_empty()
    }

    pub(super) fn old_files(&self) -> Vec<PathBuf> {
        self.replaces.iter().map(|old| old.path.clone()).collect()
    }
}

pub(super) fn nfo_entries(
    names: &EpisodeNames,
    episodes: RangeInclusive<i32>,
) -> Vec<nfo::EpisodeNfoEntry> {
    episodes
        .map(|ep| nfo::EpisodeNfoEntry {
            episode: ep,
            title: names.title_of(ep),
            aired: names
                .metadata
                .get(&ep)
                .map(|m| m.aired.clone())
                .unwrap_or_default(),
        })
        .collect()
}

impl Pass<'_> {
    pub(super) async fn destination_of(&self, episode: &Episode<'_>) -> Destination {
        let Import { state, grab, .. } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        let (name, release_group) = ctx.names.of_import(
            &ctx.existing_tags,
            &grab.torrent_name,
            resolved.episodes(),
            video.name,
        );
        if name.truncated {
            logger::info(
                &state.db,
                LogCategory::PostProcess,
                &format!(
                    "Shortened the file name for {} of '{}' to fit the filesystem limit",
                    slot, ctx.series.title
                ),
                &name.file_name,
            )
            .await;
        }
        let season_dir = &ctx.names.season_dir;
        Destination {
            video: season_dir.join(&name.file_name),
            nfo: season_dir.join(format!("{}.nfo", name.stem)),
            release_group,
        }
    }

    /// What the library has in the episode's place (`old_files`). Found by a
    /// scan for each file: this pass has put some there and taken others.
    /// NFOs and subtitles go with their file through the recycle bin's
    /// companion sweep. A `.strm` stub counts as the episode's file.
    pub(super) async fn old_files_of(
        &mut self,
        episode: &Episode<'_>,
        dest_video: &Path,
    ) -> OldFiles {
        let Import { state, cfg, .. } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        // With sizes, which `ReleaseNames::picked_by_hand` tells two files
        // of one name apart by.
        let now = media::scan_series_folder(&cfg.media_root, &ctx.folder_name).await;
        let imports = ReleaseNames::load(&state.db, ctx.series.id).await;
        let before = match self.folders_before.entry(ctx.series.id) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(TakenNames::load(&state.db, &ctx.series, &now, &imports).await)
            }
        };
        let folder = Folder {
            row: &ctx.series,
            root: &Path::new(&cfg.media_root).join(&ctx.folder_name),
            names: &ctx.names,
            now: &now,
            imports: &imports,
            before,
        };
        let new = NewFile {
            episodes: resolved.episodes(),
            path: dest_video.to_path_buf(),
            named_by_template: true,
        };
        let found = folder.in_place_of(&state.db, &[new]).await;
        let old = found.into_iter().next().unwrap_or_default();
        // A wait comes back every tick, so no line for each file that stays.
        if !old.name_held {
            old.log_left(&state.db, LogCategory::PostProcess, &ctx.series, slot)
                .await;
        }
        old
    }

    /// The file can be in the library already (same inode or same bytes: a
    /// release grabbed again). It is no upgrade of itself: it stays
    /// under the name it has, and the bookkeeping runs as for a file
    /// that landed. A commentary beside the episode is asked too:
    /// grabbed again, it would replace the episode.
    pub(super) async fn place_for(
        &self,
        episode: &Episode<'_>,
        dest: Destination,
        old: OldFiles,
    ) -> Place {
        let Import { state, grab, .. } = self.import;
        let Episode { video, slot, .. } = episode;
        let name_held = old.name_held;
        let src = video.src.clone();
        let candidates: Vec<PathBuf> = old
            .that_may_be_it()
            .map(Path::to_path_buf)
            .chain(name_held.then(|| dest.video.clone()))
            .collect();
        let already_there = tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .find(|path| files_share_inode(&src, path) || files_same_content(&src, path))
        })
        .await
        .unwrap_or(None);
        let Some(held) = already_there else {
            return Place {
                dest,
                already_there: false,
                replaces: old
                    .files
                    .into_iter()
                    .filter(|f| f.standing == Standing::Replaced)
                    .collect(),
                name_held,
            };
        };
        logger::info(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "{} of '{}' is in the library already. Nothing was replaced.",
                slot, video.ctx.series.title
            ),
            &format!("file={} grab_id={}", held.display(), grab.id),
        )
        .await;
        Place {
            dest: Destination {
                nfo: held.with_extension("nfo"),
                video: held,
                ..dest
            },
            already_there: true,
            replaces: Vec::new(),
            name_held,
        }
    }
}
