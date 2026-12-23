//! Whether the library files a download replaces can leave the library now.
//! The recycle bin is asked before anything is placed. A grab it refuses
//! waits (`ImportOutcome::CannotRetire`), and a pack waits whole.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{
    ReleaseNames, ResolvedEpisode, files_same_content, files_share_inode, split_by_own_name,
};
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::{config, episode_tags, series};
use crate::process_wide::ProcessWide;
use crate::services::own_season::TakenNames;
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

/// A file of a pack and the library files it replaces.
struct Replacing {
    source: PathBuf,
    old_files: Vec<PathBuf>,
    /// The commentaries kept beside them, which stay.
    commentaries: Vec<PathBuf>,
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
    let replacing = replaced_by_a_pack(db, &cfg.media_root, claimed, only_upgrades).await;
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
    let files: BTreeSet<&PathBuf> = replacing.iter().flat_map(|r| &r.old_files).collect();
    files.into_iter().cloned().collect()
}

/// Leave out the files the library has already. They replace nothing.
async fn without_those_there(
    mut replacing: Vec<Replacing>,
    same: fn(&Path, &Path) -> bool,
) -> Vec<Replacing> {
    tokio::task::spawn_blocking(move || {
        replacing.retain(|r| {
            let mut there = r.old_files.iter().chain(&r.commentaries);
            !there.any(|file| same(&r.source, file))
        });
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
    media_root: &str,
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
        let claimed = || claimed.iter().filter(|c| c.series_id == series_id);
        let files = media::scan_series_folder(media_root, &row.folder_name).await;
        let imports = ReleaseNames::load(db, series_id).await;
        let known = TakenNames::load(db, &row, &files, &imports).await;
        let is_in = |f: &media::EpisodeFile, slot: &ResolvedEpisode| {
            f.episode_number <= slot.episode_last
                && f.episode_last >= slot.episode
                && !known.is_something_else(&f.filename, slot.episodes(), &files, &imports)
        };
        let (commentaries, mut held): (Vec<_>, Vec<_>) = known
            .own(&files, &imports)
            .into_iter()
            .partition(|f| known.is_commentary_beside(f, &files, &imports));
        held.retain(|f| claimed().any(|c| is_in(f, c.slot)));
        let (named, _) = split_by_own_name(db, &row, held).await;
        if named.is_empty() {
            continue;
        }
        let pinned: HashSet<i32> = episode_tags::get_for_series(db, series_id)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, tag)| tag.manual_override)
            .map(|(episode, _)| episode)
            .collect();
        let folder = Path::new(media_root).join(&row.folder_name);
        for Claimed {
            slot,
            source,
            came_along,
            ..
        } in claimed()
        {
            let there: Vec<&media::EpisodeFile> = named.iter().filter(|f| is_in(f, slot)).collect();
            let covers_more = |f: &&media::EpisodeFile| {
                f.episode_number < slot.episode || f.episode_last > slot.episode_last
            };
            let mut episodes = there
                .iter()
                .flat_map(|f| f.episodes())
                .chain(slot.episodes());
            if there.iter().any(covers_more)
                || (only_upgrades || *came_along)
                    && (!row.allow_upgrades || episodes.any(|n| pinned.contains(&n)))
            {
                continue;
            }
            if !there.is_empty() {
                replacing.push(Replacing {
                    source: source.clone(),
                    old_files: there.iter().map(|f| folder.join(&f.filename)).collect(),
                    commentaries: commentaries
                        .iter()
                        .filter(|f| slot.episodes().any(|n| f.holds(n)))
                        .map(|f| folder.join(&f.filename))
                        .collect(),
                });
            }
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
