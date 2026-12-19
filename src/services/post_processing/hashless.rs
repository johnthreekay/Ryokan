//! A grab recorded with no info-hash: a torznab result that gives none,
//! with a `.torrent` link. The client knows the download by a hash the
//! grab's row does not have, and lists it under the torrent's own name,
//! which is often not the title the indexer showed.

use std::collections::HashMap;

use crate::AppState;
use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::services::download_client::DownloadItem;
use crate::services::{logger, torrent_file};

/// What the clients' lists say about a grab with no hash.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Hashless {
    /// This download is the grab's. Its row carries the hash from here
    /// on and is found by it like any other.
    Is(String),
    /// Not recognized, but a listed download is no other grab's, so it
    /// may be this one: the grab waits.
    MayBeThere,
    /// Every listed download is another grab's.
    NotThere,
}

/// Look for a grab with no hash among the downloads of the clients it
/// can be in.
///
/// It is the one download that has its name and is no other grab's.
/// Failing that, its link says which: a magnet names the hash, and a
/// `.torrent` is read for it (at most once an hour for each grab, and
/// never for a usenet client, where a fetch can count against an
/// indexer's daily limit).
///
/// The name alone used to decide both ways. A miss marked the grab
/// removed while its torrent, named after its file, went on
/// downloading; and a hit took the download of another grab of the
/// same title.
pub(super) async fn look_for(
    state: &AppState,
    grab: &GrabbedTorrent,
    listed: &[&DownloadItem],
    from_torrent_client: bool,
) -> Hashless {
    let Ok(live) = grabbed_torrents::live_hashes(&state.db).await else {
        return Hashless::MayBeThere;
    };
    if let Some(item) = named_like(grab, listed, &live)
        && adopt(state, grab, &item.hash).await
    {
        return Hashless::Is(item.hash.to_lowercase());
    }
    if from_torrent_client
        && let Some(hash) = hash_of_its_link(grab).await
        // A grab that is still pending has the download already.
        && live.get(&hash) != Some(&true)
        && adopt(state, grab, &hash).await
    {
        return Hashless::Is(hash);
    }
    if listed
        .iter()
        .all(|item| live.contains_key(&item.hash.to_lowercase()))
    {
        return Hashless::NotThere;
    }
    if super::grab_is_stale(&grab.grabbed_at, 60)
        && logger::first_in_window(
            &format!("hashless-grab:{}:{}", grab.id, grab.grabbed_at),
            std::time::Duration::from_secs(6 * 3600),
        )
    {
        logger::warn(
            &state.db,
            LogCategory::PostProcess,
            &format!(
                "Cannot tell which download is '{}', so it is not imported yet",
                grab.torrent_name
            ),
            &format!(
                "The indexer gave no info-hash, its link could not be read for one, and no download in the client has its name. series_id={} grab_id={}",
                grab.series_id, grab.id
            ),
        )
        .await;
    }
    Hashless::MayBeThere
}

/// The download a grab with no hash is, for a caller that is about to
/// remove it (Cancel download): the one listed download with its name
/// that no live grab holds, else the one its magnet names.
/// [`look_for`]'s rules, with nothing fetched, adopted or logged. `None`
/// leaves it open, and the caller must not say the download is gone.
pub(crate) async fn download_of<'a>(
    db: &sqlx::SqlitePool,
    grab: &GrabbedTorrent,
    listed: &[&'a DownloadItem],
) -> Option<&'a DownloadItem> {
    let live = grabbed_torrents::live_hashes(db).await.ok()?;
    if let Some(item) = named_like(grab, listed, &live) {
        return Some(item);
    }
    let hash = torrent_file::magnet_info_hash(&grab.source_url)?;
    if live.contains_key(&hash) {
        return None;
    }
    listed
        .iter()
        .copied()
        .find(|item| item.hash.eq_ignore_ascii_case(&hash))
}

/// The one listed download named like the grab that no live grab holds.
/// Two of them leave it open which is meant.
fn named_like<'a>(
    grab: &GrabbedTorrent,
    listed: &[&'a DownloadItem],
    live: &HashMap<String, bool>,
) -> Option<&'a DownloadItem> {
    let title = grab.torrent_name.to_lowercase();
    let mut named = listed.iter().copied().filter(|item| {
        !item.hash.is_empty()
            && item.name.to_lowercase() == title
            && !live.contains_key(&item.hash.to_lowercase())
    });
    let only = named.next()?;
    named.next().is_none().then_some(only)
}

async fn hash_of_its_link(grab: &GrabbedTorrent) -> Option<String> {
    if let Some(hash) = torrent_file::magnet_info_hash(&grab.source_url) {
        return Some(hash);
    }
    if !logger::first_in_window(
        &format!("hashless-link:{}:{}", grab.id, grab.grabbed_at),
        std::time::Duration::from_secs(3600),
    ) {
        return None;
    }
    torrent_file::fetch_torrent_info_hash(&grab.source_url).await
}

async fn adopt(state: &AppState, grab: &GrabbedTorrent, hash: &str) -> bool {
    grabbed_torrents::adopt_hash(&state.db, grab.id, hash)
        .await
        .unwrap_or(false)
}
