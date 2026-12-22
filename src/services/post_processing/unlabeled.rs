//! A grab whose download its client has but no longer lists as Ryokan's.
//! Transmission saves a torrent's label minutes after the add, so one
//! stopped uncleanly before that (a power cut, a crash) comes back with
//! the torrent and without the label. Read as removed by hand, it would
//! download on, in full, with nobody to import it.

use crate::models::grabbed_torrents::{self, GrabbedTorrent};
use crate::models::log::LogCategory;
use crate::services::download_client::DownloadClient;
use crate::services::{datetime, logger};

/// Ask the client for a grab that is about to be ended because the list
/// lacks it. `true` when it is not to be ended now: the client has it and
/// it is Ryokan's again, or the client did not answer.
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
    match client.reclaim(&grab.hash, age).await {
        Ok(false) => false,
        Ok(true) => {
            let owed = grabbed_torrents::owe_what_the_client_lost(db, grab.id).await;
            logger::warn(
                db,
                LogCategory::PostProcess,
                &format!(
                    "'{}' lost its label when the download client stopped, and has it again",
                    grab.torrent_name
                ),
                &format!(
                    "The client came back without the label, the file selection and the seed limits it had been given. grab_id={} hash={}{}",
                    grab.id,
                    grab.hash,
                    owed.err()
                        .map(|e| format!(". The last two could not be marked as owed: {e}"))
                        .unwrap_or_default()
                ),
            )
            .await;
            true
        }
        Err(e) => {
            tracing::debug!(error = %e, grab_id = grab.id, "could not ask the client for a missing download");
            true
        }
    }
}
