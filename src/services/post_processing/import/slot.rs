//! An episode's place in the library: the name it gets, and the files that
//! hold the episode or the name already.

use std::collections::hash_map::Entry;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use crate::models::episode_tags;
use crate::models::log::LogCategory;
use crate::services::own_season::TakenNames;
use crate::services::{logger, media, naming, nfo, release_title};

use super::super::{
    ReleaseNames, SeriesImportCtx, episode_name_context, files_same_content, files_share_inode,
    files_to_retire, log_left_in_folder, named_by_the_template, split_by_own_name,
};
use super::Import;
use super::pass::{Episode, Pass, SEASON};

/// The name an episode gets.
pub(super) struct Destination {
    pub(super) video: PathBuf,
    pub(super) nfo: PathBuf,
    /// The group in the name, which the tag row gets too.
    pub(super) release_group: String,
}

/// What the library has in an episode's place.
pub(super) struct Holders {
    /// The files the new one replaces, with the episodes each holds.
    replaced: Vec<(PathBuf, media::EpisodeSpan)>,
    /// The file at exactly the new one's name is not known to be the
    /// episode, so nothing is placed over it.
    pub(super) name_held: bool,
    /// The files read as the episode that may be another one.
    left_unsure: Vec<PathBuf>,
    /// The commentaries kept beside it.
    commentaries: Vec<PathBuf>,
}

/// Where an episode's file goes, and what goes for it.
pub(super) struct Place {
    pub(super) dest: Destination,
    /// The file is in the library already, at `dest`.
    pub(super) already_there: bool,
    pub(super) replaces: Vec<(PathBuf, media::EpisodeSpan)>,
    pub(super) name_held: bool,
}

impl Place {
    pub(super) fn is_upgrade(&self) -> bool {
        !self.replaces.is_empty()
    }
}

fn title_of(ctx: &SeriesImportCtx, ep: i32) -> String {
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
}

/// The file name's `{episode.title}` joins every held episode's
/// title with ` + ` (Sonarr's multi-episode shape); the NFO gets
/// one block per episode ([`nfo_entries`]).
fn joined_titles(ctx: &SeriesImportCtx, episodes: RangeInclusive<i32>) -> String {
    episodes
        .map(|ep| title_of(ctx, ep))
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" + ")
}

pub(super) fn nfo_entries(
    ctx: &SeriesImportCtx,
    episodes: RangeInclusive<i32>,
) -> Vec<nfo::EpisodeNfoEntry> {
    episodes
        .map(|ep| nfo::EpisodeNfoEntry {
            episode: ep,
            title: title_of(ctx, ep),
            aired: ctx
                .ep_meta
                .get(&ep)
                .map(|m| m.aired.clone())
                .unwrap_or_default(),
        })
        .collect()
}

impl Pass<'_> {
    pub(super) async fn destination_of(&self, episode: &Episode<'_>) -> Destination {
        let Import {
            state, cfg, grab, ..
        } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        let ext = Path::new(video.name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");

        // The quality and group tokens read the tag row (else the source
        // name). The post-download reclassify below does not rename.
        // Only this release's row, or the quality of a pinned one: the
        // group in that is another release's.
        let tag = match ctx.existing_tags.get(&resolved.episode) {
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
            resolved.episode,
            resolved.episode_last,
            &joined_titles(ctx, resolved.episodes()),
            video.name,
            ext,
        );
        // Often only the torrent's title names the group.
        if name_ctx.release_group.is_empty() {
            name_ctx.release_group = release_title::release_fields(&grab.torrent_name).group;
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
        Destination {
            video: ctx.season_dir.join(&episode_name.file_name),
            nfo: ctx.season_dir.join(format!("{}.nfo", episode_name.stem)),
            release_group: name_ctx.release_group,
        }
    }

    /// Existing files for this slot, found by the library scan over the
    /// whole series folder, never only the folder the season template
    /// names now (a flat library, `Season 1`, an edited template). Any
    /// overlapping span counts: `S01E05-E06` and a lone `S01E06` retire
    /// each other. Specials, extras and other seasons' files are not
    /// this episode's (the scan and `own_season`, then each name read
    /// again with the series' names, `files_to_retire`); a file whose
    /// season is unclear is not replaced, and neither is one whose name
    /// does not say it is the episode: it stays beside the new one.
    /// A name the template gives says it, to no other episode: the new
    /// file's, whatever the extension, or the one it has for the old
    /// file's quality and group (`named_by_the_template`). Without the
    /// series' name (`{episode.number:00}{ext}`) it reads as nothing
    /// alone, and that is enough unless the file is known to be something
    /// else (`TakenNames`) or another one says by its own name that it is
    /// the episode. A file at exactly the new one's name is then not
    /// replaced, and nothing can be placed over it (`name_held`). Else it
    /// is among them even when the scan reads nothing off it: unlisted it
    /// would be overwritten, unjudged and past the recycle bin.
    /// A commentary kept beside the episode stays
    /// (`SeriesFiles::is_commentary_beside`), and so beside a file under
    /// that name.
    /// NFOs and subtitles go with their file through the recycle bin's
    /// companion sweep. A `.strm` stub counts as the episode's file.
    pub(super) async fn holders_of(&mut self, episode: &Episode<'_>, dest_video: &Path) -> Holders {
        let Import { state, cfg, .. } = self.import;
        let Episode {
            video,
            resolved,
            slot,
        } = episode;
        let ctx = &*video.ctx;
        let (ep_num, ep_last) = (resolved.episode, resolved.episode_last);
        let mut name_held = false;
        let series_root = Path::new(&cfg.media_root).join(&ctx.folder_name);
        // With sizes, which `ReleaseNames::picked_by_hand` tells two files
        // of one name apart by.
        let files = media::scan_series_folder(&cfg.media_root, &ctx.folder_name).await;
        let names = ReleaseNames::load(&state.db, ctx.series.id).await;
        let known = match self.folders_before.entry(ctx.series.id) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(entry) => {
                entry.insert(TakenNames::load(&state.db, &ctx.series, &files, &names).await)
            }
        };
        let is_else = |path: &str| known.is_something_else(path, ep_num..=ep_last, &files, &names);
        // Links are not followed, and only "not found" means the name is
        // free: a link whose drive is offline is still the episode's
        // file, and placing the new one would replace the link.
        let taken = match tokio::fs::symlink_metadata(dest_video).await {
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
                    && (known.is_commentary_beside(f, &files, &names) || taken && f.is_commentary())
            });
        let commentaries = beside
            .iter()
            .map(|f| series_root.join(&f.filename))
            .collect();
        let (unsure, holding): (Vec<_>, Vec<_>) =
            holding.into_iter().partition(|f| is_else(&f.filename));
        let new_name = dest_video.with_extension("");
        let (by_template, mut others): (Vec<_>, Vec<_>) = holding.into_iter().partition(|f| {
            series_root.join(&f.filename).with_extension("") == new_name
                || named_by_the_template(cfg, ctx, &names, f, &joined_titles(ctx, f.episodes()))
        });
        let mut existing: Vec<media::EpisodeFile> = Vec::new();
        if taken || !by_template.is_empty() {
            let own_name = dest_video
                .strip_prefix(&series_root)
                .unwrap_or(dest_video)
                .to_string_lossy();
            let (named, unread) = split_by_own_name(&state.db, &ctx.series, by_template).await;
            let (others_named, _) = split_by_own_name(&state.db, &ctx.series, others.clone()).await;
            let one_says_it = !named.is_empty() || !others_named.is_empty();
            let is_ours =
                |path: &str| !one_says_it || known.is_the_import(path, ep_num..=ep_last, &names);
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
                slot,
                true,
            )
            .await;
        }
        existing.extend(
            files_to_retire(
                &state.db,
                LogCategory::PostProcess,
                &ctx.series,
                others,
                slot,
            )
            .await,
        );
        let mut replaced: Vec<(PathBuf, media::EpisodeSpan)> = existing
            .into_iter()
            .map(|f| (series_root.join(&f.filename), f.span()))
            .filter(|(path, _)| *path != dest_video)
            .collect();
        if taken && !name_held {
            let span = media::EpisodeSpan {
                season: Some(SEASON),
                first: ep_num,
                last: ep_last,
                special: false,
                marked_season: None,
            };
            replaced.push((dest_video.to_path_buf(), span));
        }
        Holders {
            replaced,
            name_held,
            left_unsure: unsure
                .iter()
                .map(|f| series_root.join(&f.filename))
                .collect(),
            commentaries,
        }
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
        holders: Holders,
    ) -> Place {
        let Import { state, grab, .. } = self.import;
        let Episode { video, slot, .. } = episode;
        let Holders {
            replaced,
            name_held,
            left_unsure,
            commentaries,
        } = holders;
        let src = video.src.clone();
        let candidates: Vec<PathBuf> = replaced
            .iter()
            .map(|(path, _)| path.clone())
            .chain(left_unsure)
            .chain(name_held.then(|| dest.video.clone()))
            .chain(commentaries)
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
                replaces: replaced,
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
