//! Whether the library files a download replaces can leave the library now.
//! The recycle bin is asked before anything is placed. A grab it refuses
//! waits (`ImportOutcome::CannotRetire`), and a pack waits whole.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::old_files::{NewFile, OldFiles, Untouched};
use super::{ResolvedEpisode, files_same_content, files_share_inode};
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::{config, episode_tags, series};
use crate::process_wide::ProcessWide;
use crate::services::{media, recycle};

/// How long after an old file refused to leave the library its upgrade is
/// tried again. A lock on a share or a folder of another user's shows only
/// once the new file is staged, so each try can copy a whole file. The gap
/// doubles with each one, up to [`RETRY_MAX`].
const RETRY: Duration = Duration::from_secs(15 * 60);
const RETRY_MAX: Duration = Duration::from_secs(2 * 3600);

struct Wait {
    until: Instant,
    gap: Duration,
    reason: String,
}

/// The grabs [`refused`] was called for, by [`key`].
static WAITS: ProcessWide<Mutex<HashMap<String, Wait>>> = ProcessWide::new(Default::default);

/// One grab's name in process-wide state, until it is grabbed again.
pub(super) fn key(grab: &GrabbedTorrent) -> String {
    format!(
        "import-retire:{}:{}:{}",
        grab.id, grab.hash, grab.grabbed_at
    )
}

fn next_gap(last: Option<Duration>) -> Duration {
    last.map_or(RETRY, |gap| (gap * 2).min(RETRY_MAX))
}

/// Not to try this grab again for a while.
pub(super) fn refused(grab: &GrabbedTorrent, reason: &str) {
    let now = Instant::now();
    let mut waits = WAITS.lock().unwrap();
    // The ones long over: imported since, or gone.
    waits.retain(|_, wait| now.duration_since(wait.until) < Duration::from_secs(24 * 3600));
    let gap = next_gap(waits.get(&key(grab)).map(|wait| wait.gap));
    let wait = Wait {
        until: now + gap,
        gap,
        reason: reason.to_string(),
    };
    waits.insert(key(grab), wait);
}

/// Why this grab is not tried yet, or `None` when it may be.
fn not_yet(grab: &GrabbedTorrent) -> Option<String> {
    let waits = WAITS.lock().unwrap();
    let wait = waits.get(&key(grab))?;
    (Instant::now() < wait.until).then(|| wait.reason.clone())
}

/// Try every grab again now, as after a restart.
#[cfg(test)]
pub(super) fn retry_all() {
    WAITS.lock().unwrap().clear();
}

/// Why `old_files` can't be retired for this grab's upgrade now, or `None`
/// to go ahead.
pub(super) async fn refusal(
    cfg: &config::Config,
    grab: &GrabbedTorrent,
    old_files: &[PathBuf],
) -> Option<String> {
    if old_files.is_empty() {
        return None;
    }
    match not_yet(grab) {
        Some(reason) => Some(reason),
        None => recycle::refusal(&cfg.recycle_bin_path, &cfg.media_root, old_files).await,
    }
}

/// A file of a pack with a slot the grab claims.
pub(super) struct Claimed<'a> {
    pub(super) series_id: i64,
    pub(super) slot: &'a ResolvedEpisode,
    /// Where it is in the download.
    pub(super) source: PathBuf,
    /// It is a sibling series', so like an automatic grab's it replaces a
    /// file only as an upgrade (`automatic_replacement_refusal`).
    pub(super) came_along: bool,
}

/// A file of a pack and what the library has in its place.
struct Replacing {
    source: PathBuf,
    old: OldFiles,
}

/// [`refusal`] for all a pack replaces, read once before any file is placed.
pub(super) async fn pack_refusal(
    db: &sqlx::SqlitePool,
    cfg: &config::Config,
    grab: &GrabbedTorrent,
    claimed: &[Claimed<'_>],
) -> Option<String> {
    let only_upgrades = grabbed_torrents::is_automatic(db, grab.id).await
        || grabbed_torrents::is_found_by_batch_search(db, grab.id).await;
    let replacing = replaced_by_a_pack(db, cfg, grab, claimed, only_upgrades).await;
    let replacing = without_those_there(replacing, files_share_inode).await;
    let reason = refusal(cfg, grab, &old_files(&replacing)).await?;
    if not_yet(grab).is_some() {
        return Some(reason);
    }
    // A copy is told from another file by reading both to the end, so only
    // a pack that would wait is asked, and not on every pass.
    let asked = replacing.len();
    let replacing = without_those_there(replacing, files_same_content).await;
    if replacing.len() == asked {
        return Some(reason);
    }
    let reason = refusal(cfg, grab, &old_files(&replacing)).await?;
    refused(grab, &reason);
    Some(reason)
}

fn old_files(replacing: &[Replacing]) -> Vec<PathBuf> {
    let replaced = replacing.iter().flat_map(|r| r.old.replaced());
    let files: BTreeSet<&PathBuf> = replaced.map(|old| &old.path).collect();
    files.into_iter().cloned().collect()
}

/// Leave out the files the library has already. They replace nothing.
async fn without_those_there(
    mut replacing: Vec<Replacing>,
    same: fn(&Path, &Path) -> bool,
) -> Vec<Replacing> {
    tokio::task::spawn_blocking(move || {
        replacing.retain(|r| !r.old.that_may_be_it().any(|file| same(&r.source, file)));
        replacing
    })
    .await
    .unwrap_or_default()
}

/// What the file loop finds for each of a pack's files. The ones it refuses
/// whatever the release is are left out, since the episodes beside them
/// would wait for nothing: a file that covers less than the one on disk,
/// and one that may only replace as an upgrade, on a series with Upgrades
/// off or a pinned episode. Whether it is an upgrade is not asked. That
/// takes a probe of each file, on every pass of the wait.
async fn replaced_by_a_pack(
    db: &sqlx::SqlitePool,
    cfg: &config::Config,
    grab: &GrabbedTorrent,
    claimed: &[Claimed<'_>],
    only_upgrades: bool,
) -> Vec<Replacing> {
    let mut replacing = Vec::new();
    let series_ids: BTreeSet<i64> = claimed.iter().map(|c| c.series_id).collect();
    for series_id in series_ids {
        let Ok(Some(row)) = series::get_by_id(db, series_id).await else {
            continue;
        };
        if !media::usable_folder_name(&row.folder_name) {
            continue;
        }
        let tags = episode_tags::get_for_series(db, series_id)
            .await
            .unwrap_or_default();
        let folder = Untouched::read(db, cfg, &cfg.media_root, &row).await;
        let claimed: Vec<&Claimed> = claimed
            .iter()
            .filter(|c| c.series_id == series_id)
            .collect();
        let new: Vec<NewFile> = claimed
            .iter()
            .map(|c| {
                let source = c.source.file_name().unwrap_or_default().to_string_lossy();
                let names = folder.names();
                let (name, _) =
                    names.of_import(&tags, &grab.torrent_name, c.slot.episodes(), &source);
                NewFile {
                    episodes: c.slot.episodes(),
                    path: names.season_dir.join(name.file_name),
                    named_by_template: true,
                }
            })
            .collect();
        let is_pinned = |n: i32| tags.get(&n).is_some_and(|tag| tag.manual_override);
        let found = folder.in_place_of(db, &row, &new).await;
        for (c, old) in claimed.into_iter().zip(found) {
            let slot = c.slot.episodes();
            let replaced: Vec<_> = old.replaced().map(|old| old.episodes.clone()).collect();
            if replaced.is_empty() || old.replaced().any(|old| old.holds_more_than(&slot)) {
                continue;
            }
            let only_as_an_upgrade = only_upgrades || c.came_along;
            let mut episodes = replaced.into_iter().flatten().chain(slot);
            if only_as_an_upgrade && (!row.allow_upgrades || episodes.any(is_pinned)) {
                continue;
            }
            let source = c.source.clone();
            replacing.push(Replacing { source, old });
        }
    }
    replacing
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder that stays locked costs a copy of an episode each try.
    #[test]
    fn the_tries_get_further_apart() {
        let mut gap = None;
        let minutes: Vec<u64> = std::iter::repeat_with(|| {
            gap = Some(next_gap(gap));
            gap.unwrap().as_secs() / 60
        })
        .take(5)
        .collect();
        assert_eq!(minutes, vec![15, 30, 60, 120, 120]);
    }
}
