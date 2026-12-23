//! What a Replace does with the library's own files.
//!
//! The quality tags say a file is better than what the library has. Which
//! files on disk that is (`post_processing::old_files`), and whether any may
//! go, is asked here: by the review before it says Replace, and by the import
//! again before the first file of a card lands.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use sqlx::SqlitePool;

use super::{CandidateFile, ExistingSeries, preview};
use crate::models::{config, series};
use crate::services::post_processing::old_files::{NewFile, OldFile, OldFiles, Untouched};
use crate::services::{library_root, naming, post_processing};

/// What importing a file that beats the library's quality does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replacement {
    /// These files go, and the new one takes their place.
    Retires(Vec<PathBuf>),
    /// Nothing goes and the new file is added. `keeps_old`: a file numbered
    /// like the episode is there, and is not known to be the episode.
    Adds { keeps_old: bool },
    /// The library's file is the one being imported.
    SameFile,
    /// The library's file holds these episodes, more than the new one does.
    HoldsMore(String),
    /// The library's file for these episodes has no quality on record, so
    /// nothing compared it with the new one.
    NotJudged(String),
}

impl Replacement {
    /// Whether the import, which asks again, takes what the review `showed`
    /// would go, less what is gone by now. Another card of the series can
    /// have landed files since, which changes how the old ones read.
    pub fn is_as_shown(&self, showed: &Replacement) -> bool {
        let Replacement::Retires(showed) = showed else {
            return !matches!(self, Replacement::Retires(_));
        };
        let taken: &[PathBuf] = match self {
            Replacement::Retires(old) => old,
            Replacement::Adds { .. } => &[],
            _ => return true,
        };
        taken.iter().all(|path| showed.contains(path))
            && showed
                .iter()
                .all(|path| taken.contains(path) || !post_processing::name_is_taken(path))
    }
}

/// What the library has in the place of each of `files`, in their order. Each
/// is a file with an episode.
///
/// For all of a card's files at once, before any of them lands: files named
/// alike are read together, and once a second part's new `S01E01` is there,
/// its old `S01E13` no longer reads as episode 2.
pub(crate) async fn old_files(
    db: &SqlitePool,
    cfg: &config::Config,
    media_root: &str,
    row: &series::Series,
    files: &[&CandidateFile],
) -> Vec<OldFiles> {
    let new: Vec<NewFile> = files
        .iter()
        .map(|f| {
            let path = destination(cfg, media_root, row, f);
            NewFile {
                episodes: held_by(f),
                named_by_template: path.file_name() != Some(OsStr::new(&f.file_name)),
                path,
            }
        })
        .collect();
    let folder = Untouched::read(db, cfg, media_root, row).await;
    folder.in_place_of(db, row, &new).await
}

fn held_by(f: &CandidateFile) -> RangeInclusive<i32> {
    let episodes = f.episodes();
    episodes.start..=episodes.end - 1
}

/// Where the import puts `f`, a file of the library series `row`.
pub fn destination(
    cfg: &config::Config,
    media_root: &str,
    row: &series::Series,
    f: &CandidateFile,
) -> PathBuf {
    let names = naming::SeriesNames::from_series(row);
    Path::new(media_root)
        .join(&row.folder_name)
        .join(naming::season_folder(
            &cfg.season_folder_format,
            &cfg.title_language,
            &names,
            1,
        ))
        .join(preview::import_file_name(
            f,
            &names,
            &cfg.title_language,
            &cfg.episode_file_format,
        ))
}

/// What importing `f` at `dest` does with the `old` files there. `on_record`:
/// the episodes the tags have a quality for. Blocking, a few stats.
pub(crate) fn decide(
    f: &CandidateFile,
    dest: &Path,
    old: &OldFiles,
    on_record: &HashSet<i32>,
) -> Replacement {
    // A rescan of a hardlinked import whose tag reads lower than its name.
    let there = old.files.iter().map(|old| old.path.as_path());
    if there
        .chain([dest])
        .any(|path| post_processing::files_share_inode(&f.path, path))
    {
        return Replacement::SameFile;
    }
    let replaced: Vec<&OldFile> = old.replaced().collect();
    if replaced.is_empty() {
        return Replacement::Adds {
            keeps_old: !old.files.is_empty(),
        };
    }
    // As in post-processing: the episodes the new file does not hold would
    // go with the old one.
    let episodes = held_by(f);
    if let Some(wider) = replaced.iter().find(|old| old.holds_more_than(&episodes)) {
        return Replacement::HoldsMore(wider.label());
    }
    if let Some(unjudged) = replaced
        .iter()
        .find(|old| old.episodes.clone().any(|n| !on_record.contains(&n)))
    {
        return Replacement::NotJudged(unjudged.label());
    }
    Replacement::Retires(replaced.into_iter().map(|old| old.path.clone()).collect())
}

/// [`decide`] for each of a group's files whose quality beats the library's,
/// by the file's path. One that is left out was not settled: the library
/// could not be read, and the tags' word stands until the import asks.
pub(super) async fn decide_all(
    db: &SqlitePool,
    row: &series::Series,
    files: &[CandidateFile],
    existing: &ExistingSeries,
) -> HashMap<PathBuf, Replacement> {
    let better: Vec<&CandidateFile> = files
        .iter()
        .filter(|f| preview::would_replace(f, Some(existing)))
        .collect();
    if better.is_empty() {
        return HashMap::new();
    }
    let Some(cfg) = config::get_config(db).await.ok().flatten() else {
        return HashMap::new();
    };
    let media_root = cfg.media_root.trim();
    let old = old_files(db, &cfg, media_root, row, &better).await;
    let all_found = old.iter().all(|old| !old.files.is_empty());
    let is_known = all_found || {
        let folder =
            (!row.folder_name.is_empty()).then(|| Path::new(media_root).join(&row.folder_name));
        library_root::media_root_is_there(db, &cfg).await
            && post_processing::folder_is_known(media_root, folder.as_deref()).await
    };
    let better: Vec<(CandidateFile, PathBuf, OldFiles)> = better
        .into_iter()
        .zip(old)
        .map(|(f, old)| (f.clone(), destination(&cfg, media_root, row, f), old))
        .collect();
    let on_record = existing.on_record();
    tokio::task::spawn_blocking(move || {
        better
            .into_iter()
            .filter(|(_, _, old)| is_known || !old.files.is_empty())
            .map(|(f, dest, old)| {
                let decision = decide(&f, &dest, &old, &on_record);
                (f.path, decision)
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}
