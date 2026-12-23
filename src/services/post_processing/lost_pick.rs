//! A grab from the file picker whose client lost the pick.
//!
//! The picker's add sets every file unwanted and stops the torrent, and
//! Transmission saves a torrent the moment it stops. What Confirm then asks
//! for is saved minutes later. A daemon killed before that comes back with
//! the torrent under Ryokan's label and no file wanted: nothing downloads,
//! and as all that it wants is there, it reads as complete.

use super::is_video_file;
use crate::models::log::LogCategory;
use crate::models::{episode_tags, grabbed_torrents};
use crate::services::download_client::{DownloadClient, DownloadItem, DownloadItemState};
use crate::services::{datetime, logger};

/// Tell the client the ticked files again when a restart lost them, or end
/// a grab whose row does not hold them. `true` when that settled the grab
/// for this pass.
///
/// Not when a person unticked every file in the client since. A clean
/// restart keeps that, and then looks the same as a lost pick, so the pass
/// that sees it before the restart has the row remember it. A client that
/// does not answer changes nothing.
pub(super) async fn send_again(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    grab: &grabbed_torrents::GrabbedTorrent,
    torrent: &DownloadItem,
) -> bool {
    // With no file wanted it seeds, or it is stopped.
    if !torrent.state_kind.is_complete() && torrent.state_kind != DownloadItemState::Paused {
        return false;
    }
    // One held for the person to look at is not started.
    if grab.verification.as_deref() == Some("misgrab") {
        return false;
    }
    let Ok(Some(pick)) = grabbed_torrents::pick_of(db, grab.id).await else {
        return false;
    };
    let Some(sent_secs_ago) = datetime::sqlite_age_secs(&pick.sent_at) else {
        return false;
    };
    let Ok(files) = client.get_files(&torrent.hash).await else {
        return false;
    };
    if files.is_empty() || files.iter().any(|f| f.wanted) {
        return false;
    }
    match client.started_within(sent_secs_ago).await {
        Ok(true) => {}
        // Up since it was told the pick, it lost nothing: this is a person's
        // choice.
        Ok(false) => {
            let _ = grabbed_torrents::drop_pick(db, grab.id).await;
            return false;
        }
        Err(_) => return false,
    }
    // Bits of a file can be there from before the picker's add stopped the
    // torrent. A whole video came down under a choice the client did save,
    // so a person has unticked the files since.
    if files
        .iter()
        .any(|f| is_video_file(&f.name) && f.progress >= 1.0)
    {
        return false;
    }

    let ticked = match pick.files {
        Some(ticked) if ticked.iter().all(|&id| id < files.len()) => ticked,
        _ => {
            end(db, grab).await;
            return true;
        }
    };
    // The seed limits were told after the pick, so they are lost too.
    let _ = grabbed_torrents::owe_what_the_client_lost(db, grab.id).await;
    if let Err(e) = client.set_file_wanted(&torrent.hash, &ticked, true).await {
        tracing::debug!(error = %e, grab_id = grab.id, "could not send the picked files again");
        return false;
    }
    let not_started = match client.resume(&torrent.hash).await {
        Ok(()) => String::new(),
        Err(e) => format!(" It did not start, so start it in the client ({e})."),
    };
    let _ = grabbed_torrents::set_picked_files(db, grab.id, &ticked, true).await;
    let _ = grabbed_torrents::restart_stall_clock(db, grab.id).await;
    logger::warn(
        db,
        LogCategory::PostProcess,
        &format!(
            "'{}' lost the choice of its files when the download client stopped, and has it again",
            grab.torrent_name
        ),
        &format!(
            "The client came back wanting none of its files. Files picked: {}.{not_started} grab_id={} hash={}",
            ticked.len(),
            grab.id,
            grab.hash
        ),
    )
    .await;
    true
}

/// The torrent stays in the client: it downloads nothing, and the same
/// release picked again starts it.
async fn end(db: &sqlx::SqlitePool, grab: &grabbed_torrents::GrabbedTorrent) {
    if !grabbed_torrents::mark_removed_if_pending(db, grab.id)
        .await
        .unwrap_or(false)
    {
        return;
    }
    let _ = episode_tags::end_rows_of_grab(
        db,
        grab.id,
        grab.series_id,
        &grab.torrent_name,
        episode_tags::GrabEnd::Removed,
    )
    .await;
    logger::warn(
        db,
        LogCategory::PostProcess,
        &format!(
            "'{}' lost the choice of its files when the download client stopped",
            grab.torrent_name
        ),
        &format!(
            "The client wants none of its files now, and Ryokan does not know which were picked, so the grab is ended. Grab the release again to pick its files. grab_id={} hash={}",
            grab.id, grab.hash
        ),
    )
    .await;
}
