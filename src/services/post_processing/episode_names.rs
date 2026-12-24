//! The names the episode template gives a series' files.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::{ReleaseNames, quality_from_name};
use crate::models::{config, episode_tags, local_metadata, series};
use crate::services::{media, naming, nfo, release_title};

pub(crate) struct EpisodeNames {
    template: String,
    /// Follows `title_language`. The folder's name does not: it is stored
    /// once, so a later choice renames nothing.
    pub(crate) series_title: String,
    series_year: Option<i32>,
    pub(crate) season_dir: PathBuf,
    /// For `{episode.absolute}`, which `None` leaves empty.
    absolute_offset: Option<i32>,
    pub(crate) metadata: HashMap<i32, local_metadata::CachedEpisodeMetadata>,
}

impl EpisodeNames {
    pub(crate) async fn load(
        db: &SqlitePool,
        cfg: &config::Config,
        series: &series::Series,
        series_root: &Path,
    ) -> Self {
        let season_folder = naming::season_folder(
            &cfg.season_folder_format,
            &cfg.title_language,
            &naming::SeriesNames::from_series(series),
            1,
        );
        Self {
            template: cfg.episode_file_format.clone(),
            series_title: nfo::title_for_preference(series, &cfg.title_language),
            series_year: series.season_year,
            season_dir: series_root.join(season_folder),
            absolute_offset: series::absolute_offset_if_known(db, series.id)
                .await
                .unwrap_or(None),
            metadata: local_metadata::get_episode_map_for_series(db, series.id)
                .await
                .unwrap_or_default(),
        }
    }

    pub(crate) fn title_of(&self, episode: i32) -> String {
        let Some(m) = self.metadata.get(&episode) else {
            return String::new();
        };
        [&m.title_english, &m.title, &m.title_romaji]
            .into_iter()
            .find(|title| !title.is_empty())
            .cloned()
            .unwrap_or_default()
    }

    /// `{episode.title}` for a file of several episodes joins their titles
    /// with ` + ` (Sonarr's shape). Its NFO has one block for each.
    fn joined_titles(&self, episodes: RangeInclusive<i32>) -> String {
        episodes
            .map(|ep| self.title_of(ep))
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" + ")
    }

    /// The template's values for a file. `tag` is the tag row that describes
    /// it, when there is one: a special has none of its own and must not
    /// read the main run's.
    pub(super) fn context(
        &self,
        tag: Option<&episode_tags::EpisodeQualityTag>,
        episodes: RangeInclusive<i32>,
        title: &str,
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
        let (first, last) = episodes.into_inner();
        naming::NameContext {
            series_title: self.series_title.clone(),
            series_year: self.series_year,
            season_number: 1,
            episode_number: first,
            episode_last: last,
            episode_absolute: self.absolute_offset.map(|offset| offset + first),
            episode_title: title.to_string(),
            quality_resolution: resolution,
            quality_source: source_label,
            release_group: group,
            ext: ext.to_string(),
        }
    }

    /// The name `source_name` gets as `episodes`, a file of the release
    /// `release`, and the group in that name. `tags` are the series' rows as
    /// the import found them.
    pub(super) fn of_import(
        &self,
        tags: &HashMap<i32, episode_tags::EpisodeQualityTag>,
        release: &str,
        episodes: RangeInclusive<i32>,
        source_name: &str,
    ) -> (naming::EpisodeName, String) {
        let ext = Path::new(source_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        // The quality and group tokens read the tag row (else the source
        // name). The classifying after the file landed does not rename it.
        // Only this release's row, or the quality of a pinned one: the
        // group in that is another release's.
        let tag = match tags.get(episodes.start()) {
            Some(t) if t.release_title == release => Some(t.clone()),
            Some(t) if t.manual_override => Some(episode_tags::EpisodeQualityTag {
                release_group: String::new(),
                ..t.clone()
            }),
            _ => None,
        };
        let title = self.joined_titles(episodes.clone());
        let mut context = self.context(tag.as_ref(), episodes, &title, source_name, ext);
        // Often only the torrent's title names the group.
        if context.release_group.is_empty() {
            context.release_group = release_title::release_fields(release).group;
        }
        let name = naming::episode_file(&self.template, &context);
        (name, context.release_group)
    }

    /// Whether the template gives the library file `f` the very path it has.
    /// That says which episode it is where the name alone reads as nothing
    /// (`01 [1080p BluRay].mkv`). The quality can be any the template writes:
    /// the file's tag may have changed since. The group could be any word, so
    /// it has to be the one on record for the file: a `01 [Commentary].mkv`
    /// somebody added is not the episode.
    pub(super) fn named(
        &self,
        f: &media::EpisodeFile,
        path: &Path,
        imports: &ReleaseNames,
    ) -> bool {
        if path.parent() != Some(&self.season_dir) {
            return false;
        }
        let base = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let title = self.joined_titles(f.episodes());
        let mut context = self.context(None, f.episodes(), &title, base, ext);
        context.release_group = imports.group_of(f);
        naming::QUALITY_SOURCES.into_iter().any(|source| {
            context.quality_source = source.to_string();
            // The episode's title is often known only after the file landed.
            [title.as_str(), ""].into_iter().any(|title| {
                context.episode_title = title.to_string();
                naming::episode_file(&self.template, &context).file_name == base
            })
        })
    }
}
