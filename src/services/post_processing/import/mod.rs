//! Importing one finished download. [`import_torrent`] takes it through
//! these stages in order, and any of them can end the import:
//!
//! 1. [`Download`]: its files, once every wanted one can be read.
//! 2. [`Reading`]: which series each file goes to, and how its number
//!    counts there.
//! 3. [`Plan`]: a pack's episodes, all resolved before one is placed.
//! 4. [`Pass`]: the files, placed one at a time.
//! 5. `finish`: what became of the grab, the downloads this one replaced
//!    and the series' own files.
//!
//! No library file is placed or replaced before the pass has the grab's gate
//! (`grabbed_torrents::begin_filing`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::AppState;
use crate::models::{config, grabbed_torrents};
use crate::services::download_client::DownloadClient;
use crate::services::{logger, source};

use super::library_refuses;

mod download;
mod finish;
mod pass;
mod place;
mod plan;
mod reading;
mod slot;

use download::Download;
use pass::Pass;
use plan::Plan;
use reading::Reading;

/// Outcome of an [`import_torrent`] call.
///
/// - `NotReady`: complete in the client but no video visible yet (still
///   finalizing, all extras, or an unmounted or unmapped download path).
///   The grab stays pending until the stall timer (`escalate_if_stalled`)
///   gives up.
/// - `Imported`: every video landed.
/// - `PartiallyImported`: some files landed, some failed or were left. The
///   row is `partial`, so the download stays, with one summary error log
///   naming the missing episodes.
/// - `AllFailed`: every file op failed. The grab ends instead of being
///   retried (and logged) every tick: failed, which blocklists the release,
///   unless all that kept its files out was a dead link in the library
///   (`behind_dead_links`).
pub(super) enum ImportOutcome {
    NotReady,
    Imported,
    /// `failed_specials`: file names of specials that could not be filed.
    /// `left`: videos the pass put nowhere and did not count as failed,
    /// whose only copy is in the download folder.
    PartiallyImported {
        failed_episodes: Vec<i32>,
        failed_specials: Vec<String>,
        left: Vec<String>,
    },
    AllFailed {
        failed_episodes: Vec<i32>,
        failed_specials: Vec<String>,
        behind_dead_links: bool,
    },
    /// Nothing landed: every file was an automatic grab's, or a batch
    /// search's, and no upgrade over the one on disk. `settings_changed`: a
    /// refusal rests on settings the user changed after the release was
    /// chosen, so it says nothing against the release. `measured`: the best
    /// resolution among its files, `Unknown` with none read.
    NotAnUpgrade {
        refused_episodes: Vec<i32>,
        settings_changed: bool,
        measured: source::Resolution,
    },
    /// Nothing landed, and a file was refused for what is in it
    /// (`playable`).
    Unusable {
        refused_episodes: Vec<i32>,
    },
    /// The grab was ended (Cancel download, Mark failed) before filing
    /// began. Nothing was placed and the row is left as it is.
    Ended,
    /// A custom script is queued or running for `file`, which holds an
    /// episode of this download. Nothing was placed; the grab waits.
    ScriptAtWork {
        file: PathBuf,
    },
    /// The library can't take a file now (a full disk, a folder Ryokan may
    /// not write to). The grab waits, and what landed before is kept on its
    /// row (`grabbed_torrents::FiledInPart`). `landed`: some of it this pass.
    LibraryRefuses {
        refusal: library_refuses::Refusal,
        landed: bool,
    },
    /// A file this download replaces can't leave the library now (a
    /// recycle bin that is down or full). Nothing was placed; the grab
    /// waits.
    CannotRetire {
        reason: String,
    },
    /// The library file at the name the new one gets is not known to be the
    /// same episode, so it is neither replaced nor overwritten. Nothing was
    /// placed; the grab waits for the name.
    NameTaken {
        file: PathBuf,
    },
}

/// Why [`import_torrent`] has no outcome.
pub(super) enum ImportError {
    /// The client or the database gave no answer. That says nothing about
    /// the release: the grab waits and is asked about again.
    NoAnswer(String),
    /// The download can't be imported as it is.
    Release(String),
}

impl From<sqlx::Error> for ImportError {
    fn from(e: sqlx::Error) -> Self {
        Self::NoAnswer(e.to_string())
    }
}

impl From<String> for ImportError {
    fn from(e: String) -> Self {
        Self::Release(e)
    }
}

/// How a stage ends the import before the last one.
enum Stop {
    Outcome(ImportOutcome),
    Error(ImportError),
}

impl From<ImportOutcome> for Stop {
    fn from(outcome: ImportOutcome) -> Self {
        Self::Outcome(outcome)
    }
}

impl From<ImportError> for Stop {
    fn from(e: ImportError) -> Self {
        Self::Error(e)
    }
}

impl From<sqlx::Error> for Stop {
    fn from(e: sqlx::Error) -> Self {
        Self::Error(e.into())
    }
}

impl From<String> for Stop {
    fn from(e: String) -> Self {
        Self::Error(e.into())
    }
}

/// What every stage works with.
#[derive(Clone, Copy)]
struct Import<'a> {
    state: &'a AppState,
    cfg: &'a config::Config,
    grab: &'a grabbed_torrents::GrabbedTorrent,
    /// The client this grab is on (`run_once` resolved it), never the
    /// default.
    client: &'a Arc<dyn DownloadClient>,
}

impl Import<'_> {
    /// Whether `what` was not said of this grab in the last six hours: a
    /// download that waits comes back every tick.
    fn first_said(&self, what: &str) -> bool {
        logger::first_in_window(
            &format!("{what}:{}:{}", self.grab.id, self.grab.hash),
            Duration::from_secs(6 * 3600),
        )
    }

    /// The same, said again when the release is grabbed again.
    fn first_said_of_this_grab(&self, what: &str) -> bool {
        self.first_said_for(what, Duration::from_secs(6 * 3600))
    }

    fn first_said_for(&self, what: &str, window: Duration) -> bool {
        let grab = self.grab;
        logger::first_in_window(
            &format!("{what}:{}:{}:{}", grab.id, grab.hash, grab.grabbed_at),
            window,
        )
    }
}

/// Import one completed download. Files with a route in
/// `grabbed_torrent_series` (auto-expand) go to the sibling series'
/// folder; every other file targets `grab.series_id`.
///
/// `filing` is the hold on the grab while its files are placed
/// (`grabbed_torrents::begin_filing`), taken here once every client and
/// provider question is answered, and kept by the caller until the outcome
/// is on the row.
pub(super) async fn import_torrent(
    state: &AppState,
    cfg: &config::Config,
    grab: &grabbed_torrents::GrabbedTorrent,
    torrent_hash: &str,
    torrent_save_path: &str,
    client: &Arc<dyn DownloadClient>,
    filing: &mut Option<grabbed_torrents::Filing>,
) -> Result<ImportOutcome, ImportError> {
    let import = Import {
        state,
        cfg,
        grab,
        client,
    };
    match import_in_stages(import, torrent_hash, torrent_save_path, filing).await {
        Ok(outcome) | Err(Stop::Outcome(outcome)) => Ok(outcome),
        Err(Stop::Error(e)) => Err(e),
    }
}

async fn import_in_stages(
    import: Import<'_>,
    torrent_hash: &str,
    torrent_save_path: &str,
    filing: &mut Option<grabbed_torrents::Filing>,
) -> Result<ImportOutcome, Stop> {
    let download = Download::when_ready(import, torrent_hash, torrent_save_path).await?;
    let reading = Reading::of(import, &download).await?;
    let plan = Plan::make(import, &download, &reading).await?;
    let mut pass = Pass::new(import, &download, &reading, &plan).await;

    // Every client and provider question is answered; from here the pass
    // changes the library. Claim the grab: a person can no longer end it
    // (`grabbed_torrents::end_unless_filing`), and one ended while the
    // file list was being read is not filed.
    match grabbed_torrents::begin_filing(&import.state.db, import.grab.id).await {
        Some(claim) => *filing = Some(claim),
        None => return Ok(ImportOutcome::Ended),
    }
    pass.file_all().await?;
    Ok(pass.finish().await)
}
