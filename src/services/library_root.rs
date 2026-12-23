//! Whether the library can be seen. A share that is not mounted leaves a
//! media root that is missing, or one that is there and empty: a mount
//! point, or the folder Docker makes for a bind source it cannot find. Such
//! a folder may also hold a few series, from an import that ran while the
//! share was away. Read as the library, it says every other episode is
//! missing, and an import into it lands on the local disk, hidden once the
//! share is back.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sqlx::SqlitePool;

use crate::models::config::{self, LibraryRoot};
use crate::models::episode_tags;
use crate::models::log::LogCategory;
use crate::services::own_season::{self, SeriesFiles};
use crate::services::post_processing::folder_read_whole;
use crate::services::{backup, logger, media};

const SAY_AGAIN_AFTER: Duration = Duration::from_secs(6 * 3600);

/// The media root as it is now, `None` when it is not a folder Ryokan can
/// list. What Ryokan may have made in it since the share went away is not
/// counted: a hidden entry, a backup's archive, one of `own_folders`.
fn look_at(media_root: &str, own_folders: &[PathBuf]) -> Option<LibraryRoot> {
    let root = Path::new(media_root);
    let meta = std::fs::metadata(root).ok().filter(|m| m.is_dir())?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta) as i64;
    #[cfg(not(unix))]
    let inode = {
        let _ = meta;
        0
    };
    let mut held = Vec::new();
    for entry in std::fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with('.')
            && !backup::is_archive_name(&name)
            && !own_folders.iter().any(|own| own.starts_with(entry.path()))
        {
            held.push(entry.path());
        }
    }
    // Only a root with next to nothing in it is worth asking where its
    // folders lead: one of `own_folders` can be on another disk, and a disk
    // that hangs would hold up every search and import.
    let only_own = held.len() <= own_folders.len()
        && held
            .iter()
            .all(|entry| own_folders.iter().any(|own| leads_into(own, entry)));
    Some(LibraryRoot {
        path: media_root.to_string(),
        inode,
        entries: if only_own { 0 } else { held.len() as i64 },
    })
}

/// Whether `own` is the folder `entry` or lies in it, though its path does
/// not say so: it goes through a link or `..`, or is a second mount of the
/// folder, as another Docker volume is. An `entry` that is itself a link is
/// not followed: a show kept on the disk the backups go to is a show.
fn leads_into(own: &Path, entry: &Path) -> bool {
    let (Ok(own), Some(entry)) = (std::fs::canonicalize(own), folder_id(entry)) else {
        return false;
    };
    own.ancestors()
        .any(|at| folder_id(at).as_ref() == Some(&entry))
}

#[cfg(unix)]
fn folder_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    (meta.is_dir() && meta.ino() != 0).then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn folder_id(path: &Path) -> Option<PathBuf> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.is_dir()
        .then(|| std::fs::canonicalize(path).ok())
        .flatten()
}

/// Whether `now` looks like what an unmounted share leaves, going by the
/// folder that was last taken for the library.
///
/// That very folder never does, whatever was deleted from it by hand. It is
/// told by its inode, since a device number changes from one mount to the
/// next. Nor does a folder at a path that was set since. Any other does
/// when it is empty, or holds no more than half of what the library did.
fn looks_unmounted(now: &LibraryRoot, last: Option<&LibraryRoot>) -> bool {
    let Some(last) = last else {
        return now.entries == 0;
    };
    if last.path != now.path || (now.inode != 0 && now.inode == last.inode) {
        return false;
    }
    // Without an inode there is no telling a tidied library from another
    // folder.
    now.entries == 0 || (now.inode != 0 && now.entries * 2 <= last.entries)
}

/// Whether the media root is the library now. A missing root is an
/// unmounted share, and is never created: one made in its place is on the
/// wrong disk. Once a library file is on record, a root that
/// [`looks_unmounted`] is the same. `cfg` is the whole saved config: a folder
/// of Ryokan's own that it leaves out counts as a show, and the mount point is
/// then stored as the library.
pub async fn media_root_is_there(db: &SqlitePool, cfg: &config::Config) -> bool {
    let root = cfg.media_root.clone();
    let own_folders =
        [&cfg.recycle_bin_path, &cfg.backup_directory].map(|p| PathBuf::from(p.trim()));
    let look = tokio::task::spawn_blocking(move || look_at(&root, &own_folders))
        .await
        .ok()
        .flatten();
    let Some(now) = look else {
        return false;
    };
    let last = config::get_library_root_seen(db).await;
    if looks_unmounted(&now, last.as_ref()) && episode_tags::any_library_file_on_record(db).await {
        return false;
    }
    if last.as_ref() != Some(&now) {
        let _ = config::set_library_root_seen(db, &now).await;
    }
    true
}

/// Make a file in `folder` and take it away again.
pub async fn try_writing(folder: &Path) -> std::io::Result<()> {
    // A random name: the PID is always 1 in Docker, so a PID-named probe
    // a crash left behind would fail `create_new` forever.
    let probe = folder.join(format!(
        ".ryokan-write-test-{}",
        hex::encode(rand::random::<[u8; 8]>())
    ));
    tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .await?;
    let _ = tokio::fs::remove_file(&probe).await;
    Ok(())
}

/// Whether a series' folder says what the series has: it is not there at
/// all, or every folder in it could be listed. A link that leads nowhere is
/// there, and may be a mount that dropped. Only under a media root that
/// [`media_root_is_there`]. Blocking.
pub(crate) fn series_folder_says_all(series_root: &Path) -> bool {
    match std::fs::symlink_metadata(series_root) {
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        Ok(_) => folder_read_whole(series_root, 0),
    }
}

/// A series' files as a search or RSS counts them, and why it had to go by
/// the record, if it did.
pub struct HeldFiles {
    pub files: SeriesFiles,
    pub unseen: Option<String>,
}

/// The series' folder scan. While the library or the folder cannot be read,
/// the episodes on record as completed count as on disk too: not downloaded
/// again, and never replaced (`SeriesFiles::hold`). The same without a
/// media root, where a finished download stays in its client.
pub async fn held_files(
    db: &SqlitePool,
    cfg: &config::Config,
    series_id: i64,
    folder_name: &str,
    known_total: i64,
) -> HeldFiles {
    let scan = media::scan_series_folder(&cfg.media_root, folder_name).await;
    let mut files = own_season::read_files(db, series_id, known_total, scan).await;
    let present = files.present_episodes();
    let mut missing: Vec<i32> = episode_tags::completed_episodes(db, series_id)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|ep| !present.contains(ep))
        .collect();
    missing.sort_unstable();
    if missing.is_empty() || !media::usable_folder_name(folder_name) {
        return HeldFiles {
            files,
            unseen: None,
        };
    }
    let unseen = if cfg.media_root.is_empty() {
        None
    } else if !media_root_is_there(db, cfg).await {
        warn_not_there(db, cfg).await;
        Some(
            "The library isn't in the media root now. Check that the library is mounted."
                .to_string(),
        )
    } else {
        let folder = Path::new(&cfg.media_root).join(folder_name);
        let shown = folder.display().to_string();
        let says_all = tokio::task::spawn_blocking(move || series_folder_says_all(&folder))
            .await
            .unwrap_or(false);
        if says_all {
            return HeldFiles {
                files,
                unseen: None,
            };
        }
        if logger::first_in_window(
            &format!("series-folder-unreadable:{series_id}"),
            SAY_AGAIN_AFTER,
        ) {
            logger::warn(
                db,
                LogCategory::Library,
                &format!("The series folder '{folder_name}' can't be read whole"),
                &format!(
                    "series_id={series_id} folder={shown} episodes={missing:?}; the episodes on record count as on disk until it can"
                ),
            )
            .await;
        }
        Some("The series folder can't be read. Check that its disk is mounted.".to_string())
    };
    files.hold(missing);
    HeldFiles { files, unseen }
}

/// Say in the log that the library is not there, every few hours at most.
pub(crate) async fn warn_not_there(db: &SqlitePool, cfg: &config::Config) {
    if !logger::first_in_window(
        &format!("media-root-not-there:{}", cfg.media_root),
        SAY_AGAIN_AFTER,
    ) {
        return;
    }
    logger::warn(
        db,
        LogCategory::Library,
        "The media root is not there",
        &format!(
            "{} The episodes on record count as on disk until it is back.",
            describe_not_there(cfg)
        ),
    )
    .await;
}

/// What the log and an answer to the user say about a media root that is
/// not there. Another path saved in between makes it one that was set since
/// (`config::save_config`). It has to be a path that does not exist: an
/// import may start between the two saves, and it waits only there. Another
/// folder would take the finished downloads, and a blank path ends them with
/// nothing imported.
pub(crate) fn describe_not_there(cfg: &config::Config) -> String {
    format!(
        "{} can't be read, is empty, or holds far fewer folders than it did, while Ryokan has files in it on record. Check that the library is mounted. If this folder is right, set the media root under Settings → General to a path that doesn't exist, such as /none, and save. Then set it back.",
        cfg.media_root
    )
}

#[cfg(test)]
mod tests;
