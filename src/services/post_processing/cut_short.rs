//! An upgrade a hard kill cut short in move mode.
//!
//! The new file is moved to its staging name beside the old one
//! (`staging_path`) and takes the episode's name only once the old file is
//! retired, which for a recycle bin on another disk is a copy of the whole
//! episode. A process killed in between leaves the download's only copy
//! under the staging name, and its place in the download empty.
//!
//! [`put_back`] moves it back there, and the import then runs as if it had
//! never begun: the file is judged, placed and swapped in like any other.

use std::path::{Path, PathBuf};

use crate::models::log::LogCategory;
use crate::models::{config, grabbed_torrents};
use crate::services::download_client::DownloadFile;
use crate::services::{logger, media};

/// A staged file sits in the series folder or a season folder of it.
const MAX_DEPTH: usize = 3;

/// Moves each of the grab's staged files back to where the download is
/// missing it. `videos` are the wanted ones of the client's list.
///
/// A staged name says the episode and not the download, so the size does:
/// a file goes back only as the one missing file and the one staged file
/// with exactly that many bytes. Any other is left to the temp file sweep,
/// which recycles it. Nothing is touched while Library Import runs: it
/// stages files under the same names.
pub(super) async fn put_back(
    db: &sqlx::SqlitePool,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
    source_base: &str,
    videos: &[(usize, &DownloadFile)],
) {
    let base = PathBuf::from(source_base);
    let wanted: Vec<(PathBuf, u64)> = videos
        .iter()
        .filter_map(|(_, file)| Some((base.join(&file.name), u64::try_from(file.size).ok()?)))
        .filter(|(_, size)| *size > 0)
        .collect();
    let missing = tokio::task::spawn_blocking(move || {
        wanted
            .into_iter()
            // With its folder gone too, the download isn't there to see.
            .filter(|(path, _)| {
                std::fs::symlink_metadata(path).is_err() && path.parent().is_some_and(Path::is_dir)
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    if missing.is_empty() {
        return;
    }
    let Ok(_no_library_import) = crate::services::manual_import::import::IMPORT_LOCK.try_lock()
    else {
        return;
    };
    let media_root = PathBuf::from(cfg.media_root.trim());
    let folders: Vec<PathBuf> = grabbed_torrents::series_folders(db, grab.id)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|folder| media::usable_folder_name(folder))
        .map(|folder| media_root.join(folder))
        .collect();
    let found = tokio::task::spawn_blocking(move || pairs(missing, &staged_in(&folders)))
        .await
        .unwrap_or_default();
    for (staged, source) in found {
        match super::do_file_op("move", &staged, &source).await {
            Ok(()) => {
                logger::info(
                    db,
                    LogCategory::PostProcess,
                    &format!(
                        "Taking up the import of '{}' again: it was stopped while it replaced a file",
                        grab.torrent_name
                    ),
                    &format!("from={} to={}", staged.display(), source.display()),
                )
                .await;
            }
            Err(e) => {
                logger::warn(
                    db,
                    LogCategory::PostProcess,
                    &format!(
                        "Could not take up the import of '{}' again: its file could not be moved back into the download",
                        grab.torrent_name
                    ),
                    &format!("from={} to={}: {e}", staged.display(), source.display()),
                )
                .await;
            }
        }
    }
}

/// The staged files below `folders`, with their sizes.
fn staged_in(folders: &[PathBuf]) -> Vec<(PathBuf, u64)> {
    folders
        .iter()
        .flat_map(|folder| {
            walkdir::WalkDir::new(folder)
                .max_depth(MAX_DEPTH)
                .into_iter()
                .flatten()
        })
        .filter(|entry| entry.file_type().is_file() && staged_video(entry.path()).is_some())
        .filter_map(|entry| Some((entry.path().to_path_buf(), entry.metadata().ok()?.len())))
        .collect()
}

/// The extension of the video a staged name stands for.
fn staged_video(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let video = name.strip_prefix('.')?.strip_suffix(".ryokan-new")?;
    super::is_video_file(video).then(|| extension(Path::new(video)))
}

fn extension(path: &Path) -> String {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Which staged file is which missing one, where only one can be.
fn pairs(missing: Vec<(PathBuf, u64)>, staged: &[(PathBuf, u64)]) -> Vec<(PathBuf, PathBuf)> {
    let only = |list: &[(PathBuf, u64)], size: u64| -> Option<PathBuf> {
        let mut of_size = list.iter().filter(|(_, s)| *s == size);
        match (of_size.next(), of_size.next()) {
            (Some((path, _)), None) => Some(path.clone()),
            _ => None,
        }
    };
    missing
        .iter()
        .filter_map(|(source, size)| {
            only(&missing, *size)?;
            let file = only(staged, *size)?;
            (staged_video(&file)? == extension(source)).then_some((file, source.clone()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_staged_file_goes_back_only_where_its_size_leaves_no_doubt() {
        let file = |name: &str, size: u64| (PathBuf::from(name), size);
        let staged = [file("/lib/.Show - S01E01.mkv.ryokan-new", 700)];
        let back = |missing: &[(PathBuf, u64)], staged: &[(PathBuf, u64)]| {
            pairs(missing.to_vec(), staged).len()
        };
        assert_eq!(back(&[file("/dl/Show - 01.mkv", 700)], &staged), 1);
        assert_eq!(back(&[file("/dl/Show - 01.mkv", 701)], &staged), 0);
        assert_eq!(back(&[file("/dl/Show - 01.mp4", 700)], &staged), 0);
        // Two files it could be, and two that could be it.
        let two = [
            file("/dl/Show - 01.mkv", 700),
            file("/dl/Show - 02.mkv", 700),
        ];
        assert_eq!(back(&two, &staged), 0);
        let both = [
            staged[0].clone(),
            file("/lib/.Show - S01E02.mkv.ryokan-new", 700),
        ];
        assert_eq!(back(&two[..1], &both), 0);
    }

    #[test]
    fn only_a_staged_video_counts() {
        for (name, extension) in [
            (".Show - S01E01.mkv.ryokan-new", Some("mkv")),
            (".Show - S01E01.MP4.ryokan-new", Some("mp4")),
            (".Show - S01E01.mkv.ryokan-new.ryokan-tmp", None),
            (".Show - S01E01.ass.ryokan-new", None),
            ("Show - S01E01.mkv", None),
        ] {
            assert_eq!(staged_video(Path::new(name)).as_deref(), extension);
        }
    }
}
