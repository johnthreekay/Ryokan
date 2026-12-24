//! A grab whose download its client has but does not list as Ryokan's.
//!
//! The list goes by category or label, and a download leaves it while it is
//! still there: the setting was changed while it ran, the label was removed
//! in the client, a person filed it somewhere else. So a missing grab is
//! asked for by its own id, and only a client that says it does not have it
//! ends the grab ([`ask`]). One found elsewhere is followed to its import
//! and left alone otherwise: it may be somebody else's by now, so it is
//! never relabeled, moved out of its folder or removed.
//!
//! Transmission saves a torrent's label minutes after the add, so one
//! stopped uncleanly before that (a power cut, a crash) comes back with
//! the torrent and without the label. That one gets its label back
//! ([`take_back`]). A label a person took off looks the same once
//! Transmission has restarted, so the row remembers when the label was last
//! there, and that it was gone with no restart in between.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::services::download_client::{DownloadClient, DownloadItem, Unlisted};
use crate::services::logger;

/// What became of a grab's download that no list has.
pub(crate) enum Missing {
    /// Every client it could be in says it does not have it.
    Gone,
    /// Listed again from the next pass on, or the answer is not in.
    Wait,
    /// This client (by its pool id) has it, filed elsewhere.
    Elsewhere(i64, Box<DownloadItem>),
}

/// Ask `clients`, all the grab could be in, for a download their lists
/// lack.
pub(crate) async fn ask(
    db: &sqlx::SqlitePool,
    clients: &[(i64, Arc<dyn DownloadClient>)],
    grab: &GrabbedTorrent,
) -> Missing {
    if grab.hash.is_empty() {
        return Missing::Gone;
    }
    if grabbed_torrents::is_being_sent(db, grab.id) {
        return Missing::Wait;
    }
    let label_age = grabbed_torrents::label_age_secs(db, grab).await;
    let mut answer = Missing::Gone;
    for (id, client) in clients {
        match client.why_unlisted(&grab.hash, label_age).await {
            Ok(Unlisted::Gone) => {}
            Ok(Unlisted::Elsewhere(item)) => {
                let _ = grabbed_torrents::label_taken_off(db, grab.id).await;
                say_followed(db, grab, &item).await;
                return Missing::Elsewhere(*id, item);
            }
            Ok(Unlisted::Listed) => {
                let _ = grabbed_torrents::label_seen(db, grab.id, 0).await;
                answer = Missing::Wait;
            }
            Ok(Unlisted::LostLabel) if grab.download_client_id == Some(*id) => {
                if take_back(db, &**client, grab).await {
                    answer = Missing::Wait;
                }
            }
            // Nothing says that the label it had there was Ryokan's.
            Ok(Unlisted::LostLabel) => {
                let why = "A client has it without a label, but not the one it was sent to";
                say_no_answer(db, grab, why).await;
                answer = Missing::Wait;
            }
            Err(e) => {
                say_no_answer(db, grab, &e).await;
                answer = Missing::Wait;
            }
        }
    }
    answer
}

/// The download was in the list its client gave at `taken_at`. A label lost
/// after that is given back.
pub(crate) async fn listed(db: &sqlx::SqlitePool, grab: &GrabbedTorrent, taken_at: Instant) {
    // Rounded up: a client that started right after that is younger.
    let secs_ago = taken_at.elapsed().as_secs() as i64 + 1;
    let _ = grabbed_torrents::label_seen(db, grab.id, secs_ago).await;
}

async fn say_followed(db: &sqlx::SqlitePool, grab: &GrabbedTorrent, item: &DownloadItem) {
    if !once_a_day("elsewhere", grab) {
        return;
    }
    let under = match item.category.as_str() {
        "" => "none".to_string(),
        label => format!("\"{label}\""),
    };
    logger::info(
        db,
        LogCategory::PostProcess,
        &format!(
            "'{}' is no longer under Ryokan's category or label, but it is still in the download client",
            grab.torrent_name
        ),
        &format!(
            "The client has it under {under}. Ryokan still follows it, and leaves it in the client when it is done. grab_id={} hash={}",
            grab.id, grab.hash
        ),
    )
    .await;
}

async fn say_no_answer(db: &sqlx::SqlitePool, grab: &GrabbedTorrent, error: &str) {
    if !once_a_day("no-answer", grab) {
        return;
    }
    logger::warn(
        db,
        LogCategory::PostProcess,
        &format!(
            "Can't tell whether the download client still has '{}', so the grab is kept",
            grab.torrent_name
        ),
        &format!(
            "{error}. If it is gone, cancel the download on the series page. grab_id={} hash={}",
            grab.id, grab.hash
        ),
    )
    .await;
}

fn once_a_day(what: &str, grab: &GrabbedTorrent) -> bool {
    logger::first_in_window(
        &format!("unlisted-{what}:{}:{}", grab.id, grab.grabbed_at),
        Duration::from_secs(24 * 3600),
    )
}

/// Give a torrent that lost its label with its client's crash the label
/// back. `true` when the grab is not to be ended now.
///
/// Not for a grab whose files a person picked. A client that lost the label
/// wants every file, and a hand-picked grab replaces what the library
/// holds: the files they had unticked would land over better ones. This one
/// grab ends though its download is there. The picker's own add leaves the
/// label saved, and what is lost then is only the pick (`lost_pick`).
async fn take_back(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    grab: &GrabbedTorrent,
) -> bool {
    match grabbed_torrents::files_were_picked(db, grab.id).await {
        Ok(false) => {}
        Ok(true) => {
            logger::warn(
                db,
                LogCategory::PostProcess,
                &format!(
                    "'{}' lost its label and the choice of its files when the download client stopped",
                    grab.torrent_name
                ),
                &format!(
                    "The client now downloads every file of it, so it is not imported. Grab the release again to pick its files. grab_id={} hash={}",
                    grab.id, grab.hash
                ),
            )
            .await;
            return false;
        }
        Err(e) => return wait(grab, &e.to_string()),
    }
    // Before the label: listed again and owing nothing, a pack that had
    // been narrowed would be imported whole.
    if let Err(e) = grabbed_torrents::owe_what_the_client_lost(db, grab.id).await {
        return wait(grab, &e.to_string());
    }
    if let Err(e) = client.label_again(&grab.hash).await {
        return wait(grab, &e);
    }
    logger::warn(
        db,
        LogCategory::PostProcess,
        &format!(
            "'{}' lost its label when the download client stopped, and has it again",
            grab.torrent_name
        ),
        &format!(
            "The client came back without the label, the file selection and the seed limits it had been given. grab_id={} hash={}",
            grab.id, grab.hash
        ),
    )
    .await;
    true
}

/// The next pass asks again.
fn wait(grab: &GrabbedTorrent, error: &str) -> bool {
    tracing::debug!(
        error,
        grab_id = grab.id,
        "could not take back a missing download"
    );
    true
}
