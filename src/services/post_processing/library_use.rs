//! Whether a download's own file is a file of the library.
//!
//! A client can save into the series folder, and an episode in the library
//! can be a link into the download folder (or its season folder can). There
//! is one file then, and a client told to delete the download with its
//! files deletes the library's. For rTorrent that is Ryokan's own doing: it
//! removes the files on the download's list, wherever they are.
//!
//! [`delete_download`] is the one way post-processing asks a client to
//! delete an imported download: with its files, or without them while the
//! library uses one. A second hardlink or a copy is a file of its own and
//! keeps nothing.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::models::log::LogCategory;
use crate::models::{config, download_clients, grabbed_torrents};
use crate::services::download_client::{DownloadClient, DownloadItem};
use crate::services::{library_root, logger, media};

use super::client_paths;

/// As deep below a series folder as the library scan reads.
const MAX_DEPTH: usize = 6;

/// Deletes a download from its client: with its files, or without them
/// while the library uses one of them. The library file that kept them is
/// the answer, and the log says so. An `Err` deleted nothing: the client
/// refused, or the library could not be read.
///
/// `listed` is where the client says the download is now, as Ryokan sees
/// it ([`listed_place`]). The row's own stamp can be older than a move.
pub(super) async fn delete_download(
    db: &sqlx::SqlitePool,
    grab_id: i64,
    hash: &str,
    client: &Arc<dyn DownloadClient>,
    listed: Option<String>,
) -> Result<Option<PathBuf>, String> {
    let used = library_file_of(db, grab_id, listed)
        .await
        .map_err(|e| format!("could not check whether the library uses its files: {e}"))?;
    client.delete(hash, used.is_none()).await?;
    if let Some(file) = &used {
        let name = grabbed_torrents::get_by_id(db, grab_id)
            .await
            .ok()
            .flatten()
            .map(|grab| grab.torrent_name)
            .unwrap_or_else(|| hash.to_string());
        logger::info(
            db,
            LogCategory::DownloadClient,
            &format!("Kept the files of '{name}': the library uses them"),
            &format!(
                "{} is the download's own file, so only the download was removed from the client. hash={hash}",
                file.display()
            ),
        )
        .await;
    }
    Ok(used)
}

/// Where the client says `item` is, as Ryokan sees it.
pub(super) async fn listed_place(
    db: &sqlx::SqlitePool,
    client_id: i64,
    item: &DownloadItem,
    usenet: bool,
) -> String {
    let download_path = download_clients::get_by_id(db, client_id)
        .await
        .ok()
        .flatten()
        .map(|row| row.download_path)
        .unwrap_or_default();
    let map = client_paths::resolve(&item.save_path, &item.content_path, &download_path, usenet);
    map.await.apply(if item.content_path.is_empty() {
        &item.save_path
    } else {
        &item.content_path
    })
}

/// A video in the folder of a series the grab was for that is one of the
/// download's own files.
async fn library_file_of(
    db: &sqlx::SqlitePool,
    grab_id: i64,
    listed: Option<String>,
) -> Result<Option<PathBuf>, String> {
    let folders = grabbed_torrents::series_folders(db, grab_id)
        .await
        .map_err(|e| e.to_string())?;
    let mut places = grabbed_torrents::get_imported_source_paths(db, grab_id).await;
    places.push(grabbed_torrents::get_client_content_path(db, grab_id).await);
    places.extend(listed);
    library_file_in(db, folders, places).await
}

/// [`library_file_of`] for a download known by its hash alone and lying at
/// `path`: a job in the queue, whatever became of its grabs.
pub(super) async fn library_file_at(
    db: &sqlx::SqlitePool,
    hash: &str,
    path: &Path,
) -> Result<Option<PathBuf>, String> {
    let folders = grabbed_torrents::series_folders_of_hash(db, hash)
        .await
        .map_err(|e| e.to_string())?;
    library_file_in(db, folders, vec![path.display().to_string()]).await
}

/// A video in one of the series `folders` that lies at one of `places`.
async fn library_file_in(
    db: &sqlx::SqlitePool,
    folders: Vec<String>,
    places: Vec<String>,
) -> Result<Option<PathBuf>, String> {
    let cfg = config::get_config(db)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let media_root = cfg.media_root.trim();
    if media_root.is_empty() {
        return Ok(None);
    }
    // The empty folder an unmounted share leaves would say that no library
    // file is the download's.
    if !library_root::media_root_is_there(db, &cfg).await {
        return Err(library_root::describe_not_there(&cfg));
    }
    let folders: Vec<PathBuf> = folders
        .into_iter()
        .filter(|folder| media::usable_folder_name(folder))
        .map(|folder| Path::new(media_root).join(folder))
        .collect();
    tokio::task::spawn_blocking(move || {
        let own = OwnFiles::at(&places);
        let mut inside = HashMap::new();
        for folder in folders {
            for (path, file) in library_videos(&folder)? {
                if own.hold(&file, &mut inside) {
                    return Ok(Some(path));
                }
            }
        }
        Ok(None)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Names one directory whatever path it is reached by (a link, a second
/// bind mount of the same disk).
#[cfg(unix)]
type DirKey = (u64, u64);
#[cfg(not(unix))]
type DirKey = PathBuf;

#[cfg(unix)]
fn dir_key(dir: &Path) -> Option<DirKey> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(dir).ok().map(|m| (m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn dir_key(dir: &Path) -> Option<DirKey> {
    dir.canonicalize().ok()
}

/// What deleting a download removes, as far as it is there: everything in
/// its folder, and single files by the name they have in theirs. By name,
/// since another hardlink of the file has another name and outlives it.
struct OwnFiles {
    folders: HashSet<DirKey>,
    files: HashSet<(DirKey, OsString)>,
}

impl OwnFiles {
    fn at(places: &[String]) -> Self {
        let mut own = Self {
            folders: HashSet::new(),
            files: HashSet::new(),
        };
        for place in places.iter().filter(|p| !p.is_empty()).map(Path::new) {
            if place.is_dir() {
                own.folders.extend(dir_key(place));
            } else if std::fs::symlink_metadata(place).is_ok()
                && let (Some(dir), Some(name)) = (place.parent(), place.file_name())
                && let Some(dir) = dir_key(dir)
            {
                own.files.insert((dir, name.to_owned()));
            }
        }
        own
    }

    /// `file` has its links resolved. `inside` remembers the folders asked
    /// about.
    fn hold(&self, file: &Path, inside: &mut HashMap<PathBuf, bool>) -> bool {
        let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
            return false;
        };
        let in_a_folder = *inside.entry(dir.to_path_buf()).or_insert_with(|| {
            !self.folders.is_empty()
                && dir
                    .ancestors()
                    .filter_map(dir_key)
                    .any(|key| self.folders.contains(&key))
        });
        in_a_folder
            || !self.files.is_empty()
                && dir_key(dir).is_some_and(|dir| self.files.contains(&(dir, name.to_owned())))
    }
}

/// The videos below `folder`: each path there, and the file it names with
/// its links resolved. A folder that is not there has none, and one that
/// can't be read is an error, not an empty one.
fn library_videos(folder: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    fn walk(
        dir: &Path,
        depth: usize,
        seen: &mut HashSet<DirKey>,
        out: &mut Vec<(PathBuf, PathBuf)>,
    ) -> Result<(), String> {
        // Each real folder once, so a link to a parent can't go round.
        if depth > MAX_DEPTH || !dir_key(dir).is_some_and(|key| seen.insert(key)) {
            return Ok(());
        }
        let unreadable = |e: std::io::Error| format!("{}: {e}", dir.display());
        for entry in std::fs::read_dir(dir).map_err(unreadable)? {
            let path = entry.map_err(unreadable)?.path();
            // A link that leads nowhere holds no file to lose.
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                walk(&path, depth + 1, seen, out)?;
            } else if path
                .file_name()
                .is_some_and(|name| super::is_video_file(&name.to_string_lossy()))
                && let Ok(file) = path.canonicalize()
            {
                out.push((path, file));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if folder.is_dir() {
        walk(folder, 0, &mut HashSet::new(), &mut out)?;
    }
    Ok(out)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn places(paths: &[&Path]) -> Vec<String> {
        paths.iter().map(|p| p.display().to_string()).collect()
    }

    fn holds(own: &OwnFiles, folder: &Path) -> bool {
        library_videos(folder)
            .unwrap()
            .iter()
            .any(|(_, file)| own.hold(file, &mut HashMap::new()))
    }

    /// The download is a folder or one file, and the library reaches it by
    /// a linked file or a linked season folder.
    #[test]
    fn a_link_into_the_download_is_its_own_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let (downloads, library) = (dir.path().join("dl"), dir.path().join("Show"));
        let pack = downloads.join("pack");
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::create_dir_all(library.join("Season 01")).unwrap();
        let source = pack.join("Show - 01.mkv");
        std::fs::write(&source, "video").unwrap();
        let both = [
            OwnFiles::at(&places(&[&pack])),
            OwnFiles::at(&places(&[&source])),
        ];
        for own in &both {
            assert!(!holds(own, &library));
        }

        let link = library.join("Season 01/Show - S01E01.mkv");
        symlink(&source, &link).unwrap();
        for own in &both {
            assert!(holds(own, &library));
        }

        std::fs::remove_file(&link).unwrap();
        symlink(&pack, library.join("Season 02")).unwrap();
        for own in &both {
            assert!(holds(own, &library));
        }
    }

    #[test]
    fn a_hardlink_or_a_copy_is_a_file_of_its_own() {
        let dir = tempfile::TempDir::new().unwrap();
        let (pack, library) = (dir.path().join("dl"), dir.path().join("Show"));
        std::fs::create_dir_all(&pack).unwrap();
        std::fs::create_dir_all(&library).unwrap();
        let source = pack.join("Show - 01.mkv");
        std::fs::write(&source, "video").unwrap();
        std::fs::hard_link(&source, library.join("Show - S01E01.mkv")).unwrap();
        std::fs::copy(&source, library.join("Show - S01E02.mkv")).unwrap();
        // Under the download's own name too.
        std::fs::hard_link(&source, library.join("Show - 01.mkv")).unwrap();
        let own = OwnFiles::at(&places(&[&pack, &source]));
        assert!(!holds(&own, &library));
        // The same name again, in the folder the client saves into.
        let own = OwnFiles::at(&places(&[&library.join("Show - 01.mkv")]));
        assert!(holds(&own, &library));
    }

    #[test]
    fn a_link_that_goes_round_ends() {
        let dir = tempfile::TempDir::new().unwrap();
        let library = dir.path().join("Show");
        std::fs::create_dir_all(library.join("Season 01")).unwrap();
        std::fs::write(library.join("Season 01/Show - S01E01.mkv"), "video").unwrap();
        symlink(&library, library.join("Season 01/again")).unwrap();
        symlink("nowhere.mkv", library.join("dead.mkv")).unwrap();
        assert_eq!(library_videos(&library).unwrap().len(), 1);
        assert!(library_videos(&dir.path().join("gone")).unwrap().is_empty());
    }
}
