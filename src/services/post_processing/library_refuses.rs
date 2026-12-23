//! A library that can't take a file now: its disk is full, the share went
//! read-only, the folder is another user's. That says nothing about the
//! release, so the grab waits, as it does for a media root that is not
//! there, and is imported once the library takes it. What it took of a pack
//! before that is on the grab's row (`grabbed_torrents::FiledInPart`).

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sqlx::SqlitePool;

use crate::models::config::Config;
use crate::models::grabbed_torrents;
use crate::process_wide::ProcessWide;
use crate::services::library_root::media_root_is_there;
use crate::services::{backup, health, recycle};

/// How long the folder that refused is asked before the import is tried
/// anyway: the file can go to another one by now (a renamed season
/// folder). Also how long a file that found no room is left alone, since
/// each try can copy all of it, when the free space says it fits (a
/// quota).
const ROOM_RETRY: Duration = Duration::from_secs(15 * 60);

/// The same while the free space says it doesn't fit. Once it does the
/// file is tried at once.
const NO_ROOM_RETRY: Duration = Duration::from_secs(6 * 3600);

/// What the library did not take, and why.
#[derive(Clone, Debug)]
pub(crate) struct Refusal {
    pub(super) folder: PathBuf,
    /// What the system said.
    pub(super) reason: String,
    /// There was no room.
    full: bool,
    /// The file's size, when there was no room for it.
    needs: Option<u64>,
}

struct Waiting {
    refusal: Refusal,
    /// The media root it was refused under.
    media_root: String,
    since: Instant,
    /// The free space was measured and is less than the file needs.
    short: bool,
}

/// By grab id: what its import waits for.
static WAITING: ProcessWide<Mutex<HashMap<i64, Waiting>>> = ProcessWide::new(Default::default);

impl Refusal {
    /// A folder of the library that could not be made.
    pub(super) fn of_folder(folder: &Path, error: &io::Error) -> Self {
        Self {
            folder: folder.to_path_buf(),
            reason: error.to_string(),
            full: matches!(
                error.kind(),
                ErrorKind::StorageFull | ErrorKind::QuotaExceeded
            ),
            needs: None,
        }
    }

    /// The library's refusal of `src` at `dst`, or `None` when `error` is
    /// about the file itself (a source that is gone or can't be read).
    pub(super) async fn of_file(
        src: &Path,
        dst: &Path,
        error: &io::Error,
        media_root: &str,
    ) -> Option<Self> {
        let folder = dst.parent()?;
        let mut refusal = Self::of_folder(folder, error);
        match error.kind() {
            _ if refusal.full => {
                refusal.needs = Some(tokio::fs::metadata(src).await.map_or(0, |m| m.len()));
            }
            ErrorKind::ReadOnlyFilesystem => {}
            // Which of the two files it is about, the error doesn't say.
            _ if takes_files(folder, media_root).await => return None,
            _ => {}
        }
        Some(refusal)
    }

    /// There was no room, so no other folder of the disk takes a file either.
    pub(super) fn no_room(&self) -> bool {
        self.full
    }

    /// The refusal in words, without a full stop.
    pub(super) fn why(&self) -> String {
        let folder = self.folder.display();
        if self.no_room() {
            format!("the disk with {folder} is full")
        } else {
            let reason = self.reason.split(" (os error").next().unwrap_or_default();
            format!("Ryokan can't write to {folder} ({reason})")
        }
    }
}

/// Whether a file can be made in `folder` now or, when that is gone, in
/// what is left of its path below the media root. Makes no folder: the
/// series may have been renamed or removed since.
async fn takes_files(folder: &Path, media_root: &str) -> bool {
    let (mut at, root) = (folder.to_path_buf(), PathBuf::from(media_root));
    let there = tokio::task::spawn_blocking(move || {
        while !at.is_dir() {
            if at == root || !at.pop() {
                return None;
            }
        }
        Some(at)
    })
    .await
    .ok()
    .flatten();
    match there {
        Some(dir) => recycle::probe_writable(&dir.to_string_lossy(), media_root)
            .await
            .is_ok(),
        None => false,
    }
}

async fn free_in(folder: &Path) -> Option<u64> {
    let folder = folder.to_path_buf();
    tokio::task::spawn_blocking(move || backup::free_bytes(&folder))
        .await
        .ok()
        .flatten()
}

/// Keep what the import of `grab_id` waits for, for [`still_refuses`].
pub(super) async fn remember(grab_id: i64, refusal: &Refusal, media_root: &str) {
    let short = match refusal.needs {
        Some(needs) => free_in(&refusal.folder)
            .await
            .is_some_and(|free| free < needs),
        None => false,
    };
    let waited = WAITING.lock().unwrap().insert(
        grab_id,
        Waiting {
            refusal: refusal.clone(),
            media_root: media_root.to_string(),
            since: Instant::now(),
            short,
        },
    );
    if waited.is_none() {
        health::ask();
    }
}

/// What the import of `grab_id` still waits for, asked before anything of
/// its download is read. `None`: it is worth a try.
pub(super) async fn still_refuses(db: &SqlitePool, cfg: &Config, grab_id: i64) -> Option<Refusal> {
    let media_root = cfg.media_root.as_str();
    let (refusal, waited, short, moved) = {
        let waiting = WAITING.lock().unwrap();
        let w = waiting.get(&grab_id)?;
        (
            w.refusal.clone(),
            w.since.elapsed(),
            w.short,
            w.media_root != media_root,
        )
    };
    let waits = match refusal.needs {
        // The folder that refused is not where the file goes now.
        _ if moved => false,
        // The import has its own wait for a root that is gone.
        _ if !media_root_is_there(db, cfg).await => false,
        None => waited < ROOM_RETRY && !takes_files(&refusal.folder, media_root).await,
        Some(needs) if short => {
            waited < NO_ROOM_RETRY
                && free_in(&refusal.folder)
                    .await
                    .is_none_or(|free| free < needs)
        }
        Some(_) => waited < ROOM_RETRY,
    };
    if !waits {
        WAITING.lock().unwrap().remove(&grab_id);
    }
    waits.then_some(refusal)
}

/// An import that waits because the library takes no files.
#[derive(Clone, Debug)]
pub struct WaitingImport {
    pub hash: String,
    pub client_id: Option<i64>,
    pub torrent_name: String,
    /// What is wrong, naming the folder. No full stop.
    pub why: String,
}

/// The imports that wait because the library takes no files, the oldest grab
/// first. Kept in memory: after a start the first import pass has to find out
/// again.
pub async fn waiting(db: &SqlitePool) -> Vec<WaitingImport> {
    let why: HashMap<i64, String> = WAITING
        .lock()
        .unwrap()
        .iter()
        .map(|(grab_id, w)| (*grab_id, w.refusal.why()))
        .collect();
    if why.is_empty() {
        return Vec::new();
    }
    // A grab that was cancelled meanwhile is no longer asked about.
    grabbed_torrents::get_all_pending(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|grab| {
            Some(WaitingImport {
                why: why.get(&grab.id)?.clone(),
                hash: grab.hash,
                client_id: grab.download_client_id,
                torrent_name: grab.torrent_name,
            })
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod test_seams {
    use super::*;

    /// As if the import had found no room for a file bigger than any disk.
    /// `folder` is a season folder: the media root is two folders up.
    pub(crate) async fn found_no_room(grab_id: i64, folder: &Path) {
        remember(
            grab_id,
            &Refusal {
                folder: folder.to_path_buf(),
                reason: "No space left on device (os error 28)".to_string(),
                full: true,
                needs: Some(u64::MAX),
            },
            folder.ancestors().nth(2).unwrap().to_str().unwrap(),
        )
        .await;
    }

    /// What a restart does to it.
    pub(in crate::services::post_processing) fn forget(grab_id: i64) {
        WAITING.lock().unwrap().remove(&grab_id);
    }

    /// As if the grab had begun to wait `by` earlier.
    pub(in crate::services::post_processing) fn age(grab_id: i64, by: Duration) {
        let mut waiting = WAITING.lock().unwrap();
        let w = waiting.get_mut(&grab_id).expect("a waiting grab");
        w.since = w.since.checked_sub(by).expect("an earlier instant");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_file_that_found_no_room_is_tried_when_it_fits_or_after_a_while() {
        let root = tempfile::TempDir::new().unwrap();
        let media_root = root.path().to_str().unwrap();
        let db = crate::test_support::in_memory_pool().await;
        let cfg = Config {
            media_root: media_root.to_string(),
            ..Default::default()
        };
        let found_no_room = |bytes| Refusal {
            folder: root.path().join("Show Title").join("Season 01"),
            reason: "No space left on device (os error 28)".to_string(),
            full: true,
            needs: Some(bytes),
        };

        // Bigger than the disk: waits until there is room.
        remember(1, &found_no_room(u64::MAX), media_root).await;
        test_seams::age(1, ROOM_RETRY);
        assert!(still_refuses(&db, &cfg, 1).await.is_some());
        WAITING.lock().unwrap().get_mut(&1).unwrap().refusal.needs = Some(1);
        assert!(still_refuses(&db, &cfg, 1).await.is_none());

        // It should have fitted (a quota): not copied again every minute.
        remember(2, &found_no_room(1), media_root).await;
        assert!(still_refuses(&db, &cfg, 2).await.is_some());
        test_seams::age(2, ROOM_RETRY);
        assert!(still_refuses(&db, &cfg, 2).await.is_none());

        // The measure can be wrong, so it is not the last word.
        remember(3, &found_no_room(u64::MAX), media_root).await;
        test_seams::age(3, NO_ROOM_RETRY);
        assert!(still_refuses(&db, &cfg, 3).await.is_none());

        assert!(!root.path().join("Show Title").exists(), "asked, not made");
        assert!(still_refuses(&db, &cfg, 4).await.is_none(), "never waited");
    }
}
