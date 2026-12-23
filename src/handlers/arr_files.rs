//! A library row's files as both shims report them: Sonarr's
//! `episodeFile` and Radarr's `movieFile`, which Bazarr finds subtitles by.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::handlers::arr_queue::record_id;
use crate::models::config::Config;
use crate::models::episode_tags::{self, EpisodeQualityTag};
use crate::models::series::{self, Series};
use crate::services::media::{self, EpisodeFile};
use crate::services::scoring::{DubMarker, dub_marker};
use crate::services::source::{
    ClassificationResult, Resolution, Source, WebKind, classification_from_stored_full,
    classify_release_sync,
};
use crate::services::{anibridge, datetime, own_season, release_title};

/// Which app's names a file is reported in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum App {
    Sonarr,
    Radarr,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ArrFile {
    pub id: i64,
    pub relative_path: String,
    pub path: String,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date_added: Option<String>,
    /// The release the file came as. Left out for a file of a pack, whose
    /// name says nothing of the episode, and for one Ryokan didn't grab.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scene_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_group: Option<String>,
    pub languages: Vec<Language>,
    pub quality: Value,
    pub quality_cutoff_not_met: bool,
}

/// A language by Sonarr's and Radarr's own id and name.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Language {
    pub id: i32,
    pub name: &'static str,
}

const ENGLISH: Language = Language {
    id: 1,
    name: "English",
};
const JAPANESE: Language = Language {
    id: 8,
    name: "Japanese",
};

/// The folder of a library row, as `rootFolderPath` and `path` have it.
pub(crate) fn series_path(cfg: &Config, folder_name: &str) -> String {
    let root = match cfg.media_root.as_str() {
        "" => "/media",
        root => root,
    };
    format!("{root}/{folder_name}")
}

/// Whether Bazarr gets a row's file from the Radarr side: a film TMDB lists
/// as one. Every other row's files are episodes on the Sonarr side, so no
/// file is offered twice, and a film with no TMDB id, which Bazarr can't
/// store, isn't lost.
pub(crate) async fn is_film(db: &SqlitePool, row: &Series) -> bool {
    if anibridge::resolve_tmdb_movie_id(row.anilist_id, row.mal_id).await <= 0 {
        return false;
    }
    if row.format == "MOVIE" {
        return true;
    }
    let stored = series::tvdb_ids(db, row.id).await.ok().flatten();
    let tvdb = match stored {
        Some(ids) => Some(ids),
        None => anibridge::resolve_tvdb(row.anilist_id, row.mal_id).await,
    };
    tvdb.is_none_or(|(id, _)| id <= 0)
}

/// The file of each episode of a library row that has one, as the series
/// page shows them.
pub(crate) async fn files_by_episode(
    db: &SqlitePool,
    cfg: &Config,
    row: &Series,
    known: i32,
    app: App,
) -> HashMap<i32, ArrFile> {
    let files = media::scan_series_folder(&cfg.media_root, &row.folder_name).await;
    if files.is_empty() {
        return HashMap::new();
    }
    let read = own_season::read_files(db, row.id, i64::from(known), files).await;
    let read = own_season::surest_first(db, row.id, read).await;
    let tags = episode_tags::get_for_series(db, row.id)
        .await
        .unwrap_or_default();
    let mut by_episode: HashMap<i32, &EpisodeFile> = HashMap::new();
    for file in read.shown() {
        for episode in file.episodes() {
            by_episode.entry(episode).or_insert(file);
        }
    }
    let folder = series_path(cfg, &row.folder_name);
    by_episode
        .into_iter()
        .map(|(episode, file)| {
            // Several episodes of one file have to report the same file.
            let tag = tags.get(&file.episode_number);
            (episode, arr_file(&folder, file, tag, app))
        })
        .collect()
}

fn arr_file(
    folder: &str,
    file: &EpisodeFile,
    tag: Option<&EpisodeQualityTag>,
    app: App,
) -> ArrFile {
    let path = format!("{folder}/{}", file.filename);
    let name = file.filename.rsplit('/').next().unwrap_or(&file.filename);
    // An episode's tag is the file's only once its download is in. Until
    // then it can be an upgrade's that is still coming.
    let tag = tag.filter(|t| t.state == "completed" || t.manual_override);
    let release = tag
        .filter(|t| t.grabbed_release && !t.release_title.is_empty())
        .map(|t| t.release_title.as_str());
    let quality = tag
        .map(|t| {
            classification_from_stored_full(
                &t.source,
                &t.resolution,
                t.is_remux,
                t.is_bdmv,
                WebKind::from_str(&t.web_kind),
                t.classification_confidence,
                t.needs_review,
                "",
            )
        })
        .filter(|c| c.source != Source::Unknown || c.resolution != Resolution::Unknown)
        .unwrap_or_else(|| classify_release_sync(name, None));
    ArrFile {
        // The same file keeps its id and another one in its place gets a new
        // one: Bazarr keeps what it read of a file by id.
        id: record_id(
            &format!("{path}-{}", file.modified_secs.unwrap_or(0)),
            i64::try_from(file.size_bytes).unwrap_or(0),
            0,
        ),
        relative_path: file.filename.clone(),
        size: i64::try_from(file.size_bytes).unwrap_or(0),
        date_added: file
            .modified_secs
            .and_then(datetime::from_unix)
            .map(datetime::rfc3339),
        scene_name: release
            .filter(|title| !release_title::release_fields(title).is_batch)
            .map(str::to_string),
        release_group: tag
            .map(|t| t.release_group.clone())
            .filter(|group| !group.is_empty())
            .or_else(|| Some(release_title::release_fields(name).group))
            .filter(|group| !group.is_empty()),
        languages: languages(release.unwrap_or(name)),
        quality: quality_resource(&quality, app),
        quality_cutoff_not_met: false,
        path,
    }
}

/// The audio a release says it has. An anime release that says nothing has
/// the original audio.
fn languages(title: &str) -> Vec<Language> {
    match dub_marker(title) {
        None => vec![JAPANESE],
        Some(DubMarker::WithOriginal) => vec![JAPANESE, ENGLISH],
        Some(DubMarker::DubOnly) => vec![ENGLISH],
    }
}

/// `quality` with the app's own name for it, which Bazarr reads the source
/// and the resolution from.
fn quality_resource(quality: &ClassificationResult, app: App) -> Value {
    let height = match quality.resolution {
        Resolution::Unknown => 0,
        resolution => resolution
            .as_str()
            .trim_end_matches('p')
            .parse()
            .unwrap_or(0),
    };
    let (source, name) = match (quality.source, height) {
        (Source::Dvd, _) => ("dvd", "DVD".to_string()),
        (Source::BluRay, 1..) if quality.is_remux => match app {
            App::Sonarr => ("blurayRaw", format!("Bluray-{height}p Remux")),
            App::Radarr => ("bluray", format!("Remux-{height}p")),
        },
        (Source::BluRay, 1..) => ("bluray", format!("Bluray-{height}p")),
        (Source::Web, 1..) if quality.web_kind == WebKind::WebRip => {
            ("webRip", format!("WEBRip-{height}p"))
        }
        (Source::Web, 1..) => ("web", format!("WEBDL-{height}p")),
        // What both apps call a release that names only its resolution.
        (Source::Tv | Source::Hdtv | Source::Unknown, 720..) => {
            ("television", format!("HDTV-{height}p"))
        }
        (Source::Tv | Source::Hdtv | Source::Unknown, 1..) => ("television", "SDTV".to_string()),
        (_, _) => ("unknown", "Unknown".to_string()),
    };
    json!({
        "quality": { "name": name, "source": source, "resolution": height },
        "revision": { "version": 1, "real": 0, "isRepack": false },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(title: &str, app: App) -> String {
        let quality = quality_resource(&classify_release_sync(title, None), app);
        quality["quality"]["name"].as_str().unwrap().to_string()
    }

    #[test]
    fn a_quality_goes_by_each_apps_name_for_it() {
        for (title, sonarr) in [
            ("Show - 01 [WEB-DL 1080p]", "WEBDL-1080p"),
            ("Show - 01 [WEBRip 720p]", "WEBRip-720p"),
            ("Show - 01 [BD 1080p]", "Bluray-1080p"),
            ("Show - 01 [BD Remux 1080p]", "Bluray-1080p Remux"),
            ("Show - 01 [1080p]", "HDTV-1080p"),
            ("Show - 01 [480p]", "SDTV"),
            ("Show - 01 [DVDRip 480p]", "DVD"),
            ("Show - 01", "Unknown"),
        ] {
            assert_eq!(named(title, App::Sonarr), sonarr, "{title}");
        }
        assert_eq!(named("Show [BD Remux 1080p]", App::Radarr), "Remux-1080p");
    }

    #[test]
    fn the_audio_is_the_original_unless_the_name_says_more() {
        assert_eq!(languages("[Group] Show - 01 [1080p]"), [JAPANESE]);
        assert_eq!(
            languages("[Group] Show - 01 [1080p][Dual Audio]"),
            [JAPANESE, ENGLISH]
        );
        assert_eq!(languages("[Group] Show - 01 [English Dub]"), [ENGLISH]);
    }
}
