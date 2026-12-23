//! A grab whose download its client has but no longer lists as Ryokan's.
//! Transmission saves a torrent's label minutes after the add, so one
//! stopped uncleanly before that (a power cut, a crash) comes back with
//! the torrent and without the label. Read as removed by hand, it would
//! download on, in full, with nobody to import it.

use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::services::download_client::{DownloadClient, Unlisted};
use crate::services::{datetime, logger};

/// Ask the client for a grab that is about to be ended because the list
/// lacks it. `true` when it is not to be ended now: the client has it and
/// it is Ryokan's again, or the answer is not in.
///
/// Not for a grab whose files a person picked. A client that lost the label
/// wants every file, and a hand-picked grab replaces what the library
/// holds: the files they had unticked would land over better ones. The
/// picker's own add leaves the label saved, and what is lost then is only
/// the pick (`lost_pick`).
pub(crate) async fn take_back(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    grab: &GrabbedTorrent,
) -> bool {
    let Some(age) = datetime::sqlite_age_secs(&grab.grabbed_at) else {
        return false;
    };
    if grab.hash.is_empty() {
        return false;
    }
    match client.why_unlisted(&grab.hash, age).await {
        Ok(Unlisted::NotOurs) => return false,
        Ok(Unlisted::Listed) => return true,
        Ok(Unlisted::LostLabel) => {}
        Err(e) => return wait(grab, &e),
    }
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
