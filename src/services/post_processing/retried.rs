//! A usenet job a person sent through SABnzbd's Retry, after freeing disk
//! space for one. SABnzbd runs it again under a new id and drops the old
//! one, so the grab's own id is gone while its download is under way.

use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::services::download_client::{DownloadItem, normalize_info_hash};
use crate::services::logger;

/// Remember the name the client gives this grab's job, which the Retry
/// keeps. SABnzbd names a job after the NZB file, and an indexer can serve
/// that as `%5BGroup%5D Show - 05.nzb`.
pub(crate) async fn remember(db: &sqlx::SqlitePool, grab: &GrabbedTorrent, item: &DownloadItem) {
    // Until SABnzbd has the NZB, the job is listed by its link.
    if normalize_info_hash(&item.hash).is_none() && !item.name.contains("://") {
        let _ = grabbed_torrents::set_client_name(db, grab.id, &item.name).await;
    }
}

/// Look for the listed job that is this grab's run again, for a grab whose
/// own id is not listed. On `true` the row carries the new id.
///
/// It is the one usenet job with the name the grab's own job had, or the
/// release's, whose id no grab of Ryokan's ever had, whatever became of
/// that grab: a job of a failed or cancelled grab can stay in SABnzbd's
/// history under the same name.
pub(crate) async fn follow<'a>(
    db: &sqlx::SqlitePool,
    grab: &GrabbedTorrent,
    listed: impl IntoIterator<Item = &'a DownloadItem>,
) -> bool {
    // A torrent keeps its hash, and a job just sent may not be listed yet.
    if grab.hash.is_empty()
        || normalize_info_hash(&grab.hash).is_some()
        || !super::grab_is_stale(&grab.grabbed_at, 30)
    {
        return false;
    }
    let known = grabbed_torrents::client_name(db, grab.id)
        .await
        .ok()
        .flatten();
    // For a job that was never listed before its Retry.
    let release = letters_and_digits(&grab.torrent_name);
    let named: Vec<&str> = listed
        .into_iter()
        .filter(|item| {
            known.as_deref() == Some(item.name.as_str())
                || letters_and_digits(&item.name) == release
        })
        .map(|item| item.hash.as_str())
        .filter(|id| !id.is_empty() && normalize_info_hash(id).is_none())
        .collect();
    let mut unclaimed = Vec::new();
    for id in named {
        if !grabbed_torrents::was_ever_grabbed(db, id).await {
            unclaimed.push(id);
        }
    }
    let [new_id] = unclaimed[..] else {
        return false;
    };
    if !grabbed_torrents::follow_to_new_id(db, grab, new_id)
        .await
        .unwrap_or(false)
    {
        return false;
    }
    logger::info(
        db,
        LogCategory::PostProcess,
        &format!(
            "Following '{}', which was retried in the download client",
            grab.torrent_name
        ),
        &format!("grab_id={} old={} new={new_id}", grab.id, grab.hash),
    )
    .await;
    true
}

/// A name without its separators: an NZB's file name can have dots, or
/// percent escapes, where the indexer's title has spaces and brackets.
fn letters_and_digits(name: &str) -> String {
    urlencoding::decode(name)
        .unwrap_or(name.into())
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
