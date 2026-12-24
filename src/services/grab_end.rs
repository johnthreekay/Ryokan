//! The end of a grab that is not imported: its own row, and the episode rows
//! it wrote. Those have to end with it, for every series the grab fed: left
//! `grabbed`, an episode reads as downloading for good and no search takes
//! it.
//!
//! [`end`] does both, and [`end_if_gone`] does for a grab its client no
//! longer has. A person's Cancel and Mark failed ask the import first
//! (`grabbed_torrents::end_unless_filing`) and end the rows themselves
//! ([`end_rows`]), as does a misgrab, which is blocklisted by hash.

use sqlx::SqlitePool;

use crate::models::episode_tags::{self, GrabEnd};
use crate::models::grabbed_torrents::{self, End, Ended, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::services::download_client::DownloadClient;
use crate::services::{datetime, logger};

/// End a `pending` grab and its episode rows; `true` when it was pending.
/// One imported or ended since the caller read it is left as it is.
pub async fn end(db: &SqlitePool, grab: &GrabbedTorrent, how: End<'_>) -> bool {
    match grabbed_torrents::end_pending(db, grab.id, how).await {
        Ok(true) => {}
        Ok(false) => return false,
        Err(e) => {
            logger::error(
                db,
                LogCategory::Grab,
                &format!("Could not end the grab of '{}'", grab.torrent_name),
                &format!("grab_id={} {how:?}: {e}", grab.id),
            )
            .await;
            return false;
        }
    }
    // Only a grab that left without a fault gives its episodes back as if it
    // had never been.
    let rows = match how {
        End::Removed => GrabEnd::Removed,
        End::GivenUp | End::NotFetched | End::Failed(_) => GrabEnd::Failed,
    };
    let _ = end_rows(db, grab, rows).await;
    true
}

/// End a grab whose client says it does not have the download; `true` when
/// that ended it. Not one whose client's entry was just deleted, nor one the
/// client was given after it was asked.
pub async fn end_if_gone(db: &SqlitePool, grab: &GrabbedTorrent) -> bool {
    if grabbed_torrents::may_get_its_client_back(db, grab.id).await
        || !grabbed_torrents::end_if_gone(db, grab)
            .await
            .unwrap_or(false)
    {
        return false;
    }
    let _ = end_rows(db, grab, GrabEnd::Removed).await;
    true
}

/// End only the episode rows a grab wrote, in its own series and in each
/// sibling a pack fed.
pub async fn end_rows(
    db: &SqlitePool,
    grab: &GrabbedTorrent,
    how: GrabEnd,
) -> Result<(), sqlx::Error> {
    episode_tags::end_rows_of_grab(db, grab.id, grab.series_id, &grab.torrent_name, how).await
}

/// How old a grab is before a client that doesn't list it has lost it.
/// qBittorrent and rTorrent fetch a `.torrent` link after answering the
/// add, so the download shows up moments later.
const GRAB_ARRIVAL_SECS: i64 = 5;

/// The `pending` grab of this release when `client` no longer has its
/// download: removed in the client's own UI a moment ago, and no reconcile
/// has ended the row yet. Asked before the release is added again, which
/// puts the hash back and hides the loss from every reconcile.
///
/// `None` when in doubt: a client that can't say (it is restarting), or a
/// grab that went to another client. A held misgrab is the misgrab
/// sweep's to end.
pub(crate) async fn without_download(
    db: &SqlitePool,
    client: &dyn DownloadClient,
    client_id: i64,
    info_hash: &str,
) -> Option<GrabbedTorrent> {
    let pending = || async {
        grabbed_torrents::get_pending_by_hash(db, info_hash)
            .await
            .ok()
            .flatten()
    };
    // A grab whose client has not answered yet has its row and no torrent.
    let series_id = pending().await?.series_id;
    drop(grabbed_torrents::close_series_gate(db, series_id).await);
    let grab = pending().await?;
    if grab.download_client_id != Some(client_id) || grab.verification.as_deref() == Some("misgrab")
    {
        return None;
    }
    let gone = || async { matches!(client.held(info_hash).await, Ok(None)) };
    if !gone().await {
        return None;
    }
    let age = datetime::sqlite_age_secs(&grab.grabbed_at)?;
    if age < GRAB_ARRIVAL_SECS {
        let wait = (GRAB_ARRIVAL_SECS - age.max(0)) as u64;
        tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        if !gone().await {
            return None;
        }
    }
    Some(grab)
}

/// End the series' own grab of a release its client no longer has, for a
/// path that grabs the release again with no picker. Called before that
/// grab's row is written: joined to the old row, the release would be added
/// plainly and all of a pack would download.
///
/// The picker also waits for its add to call the release new. An add that
/// narrows does not say, so this goes by the client's word alone.
pub(crate) async fn end_own_if_lost(
    db: &SqlitePool,
    client: &dyn DownloadClient,
    client_id: i64,
    series_id: Option<i64>,
    info_hash: &str,
) {
    let holder = grabbed_torrents::pending_series_for_hash(db, info_hash).await;
    if holder.is_none() || holder != series_id {
        return;
    }
    if let Some(grab) = without_download(db, client, client_id, info_hash).await {
        end_lost(
            db,
            &grab,
            "not found in client when the release was grabbed again",
        )
        .await;
    }
}

/// End a grab whose download has left its client, as the reconcile would.
/// `how` says in the log how that is known.
///
/// Left `pending`, it would pass for the owner of the same release picked
/// again: Confirm would skip no unticked file, closing the picker would
/// start the whole release, and the pick would go to the client the old
/// download was in.
pub(crate) async fn end_lost(db: &SqlitePool, grab: &GrabbedTorrent, how: &str) {
    let ended = grabbed_torrents::end_unless_filing(db, grab.id, End::Removed).await;
    if !matches!(ended, Ok(Ended::Yes)) {
        return;
    }
    let _ = end_rows(db, grab, GrabEnd::Removed).await;
    logger::info(
        db,
        LogCategory::Grab,
        &format!("Item removed from download client: '{}'", grab.torrent_name),
        &format!("Marking as removed ({how})"),
    )
    .await;
}
