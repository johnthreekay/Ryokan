//! The `DownloadClient` trait over the BT clients and SABnzbd.
//!
//! Contracts:
//!   - A BT `info_hash` argument is lowercase hex. Each impl converts it
//!     for its wire format (rTorrent wants uppercase). For SABnzbd it is
//!     the `nzo_id` its add returned.
//!   - Mutating operations are idempotent for a repeated `info_hash`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[cfg(test)]
pub(crate) mod test_helpers;

pub mod qbittorrent;

pub mod deluge;

pub mod rtorrent;

pub mod transmission;

pub mod sabnzbd;

/// `raw` as a lowercase info-hash, or `None` unless it is 40 (v1) or
/// 64 (v2) hex characters. Hashes come from indexers, feeds, autobrr
/// and the browser, and qBittorrent reads `hashes=` specially: `all`
/// is every torrent in the client and `a|b` is a list, so a stored
/// `all` would turn one grab's "delete with files" into deleting every
/// torrent. Sources normalize through this, and the qBittorrent client
/// refuses anything else ([`check_info_hash`]).
pub(crate) fn normalize_info_hash(raw: &str) -> Option<String> {
    let hash = raw.trim();
    ((hash.len() == 40 || hash.len() == 64) && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| hash.to_ascii_lowercase())
}

/// The protocol of the client a grab's id came from: an info-hash is a
/// torrent's, `SABnzbd_nzo_...` or a UUID (SABnzbd 5) a usenet job's.
/// `None` for an id that is neither, which rules no client out.
pub(crate) fn protocol_of_id(id: &str) -> Option<&'static str> {
    if normalize_info_hash(id).is_some() {
        return Some("torrent");
    }
    let is_uuid = id.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && id.chars().all(|c| c == '-' || c.is_ascii_hexdigit());
    (is_uuid || id.starts_with("SABnzbd_nzo_")).then_some("usenet")
}

/// Whether a grab's stored id is to be taken for a usenet job's, when one
/// client has to be chosen for it. Told by what it is not, so the shape
/// SABnzbd uses next is one too. A grab with no id is a torrent whose hash
/// is not known yet. To rule clients out, ask [`protocol_of_id`].
pub(crate) fn is_usenet_job_id(id: &str) -> bool {
    !id.trim().is_empty() && normalize_info_hash(id).is_none()
}

/// Refuse a hash [`normalize_info_hash`] wouldn't accept, before it is
/// sent to a client.
pub(crate) fn check_info_hash(hash: &str) -> Result<(), String> {
    if normalize_info_hash(hash).is_some() {
        Ok(())
    } else {
        let shown: String = hash.chars().take(80).collect();
        Err(format!(
            "refused info-hash {shown:?}: expected 40 or 64 hex characters"
        ))
    }
}

/// Whether a failed list only means the client started moments ago. It
/// answers, and lists again within the minute, so it isn't unreachable.
pub(crate) fn still_starting(err: &str) -> bool {
    err.starts_with(deluge::DAEMON_STARTING)
}

/// How the error starts when a release's link gave no torrent, as opposed
/// to a client that failed or refused one.
const LINK_ERROR: &str = "No torrent from the release's link";

/// The error of an add whose link gave no torrent, and why.
pub(crate) fn link_error(why: &str) -> String {
    format!("{LINK_ERROR}: {why}")
}

/// [`link_error`] for a link with no answer within `limit`. The client is
/// sent nothing then: it would wait on the same link, and add the torrent
/// whenever it comes, to a grab that has ended.
pub(crate) fn link_too_slow(limit: Duration) -> String {
    link_error(&format!(
        "it did not answer within {} seconds",
        limit.as_secs()
    ))
}

/// Whether a failed add is the link's doing. The same link again would
/// fail again.
pub(crate) fn is_link_error(err: &str) -> bool {
    err.starts_with(LINK_ERROR)
}

/// Why a release the client already holds under another label is not
/// grabbed. The torrent is another app's or the person's, and what Ryokan
/// follows it also removes with its files, so it is left as it is.
pub(crate) fn held_under_another_label(client: &str, held: &str, ours: &str) -> String {
    format!(
        "This release is already in {client} under the label \"{held}\", where Ryokan does not \
         follow it. Move it to \"{ours}\" in {client} or remove it there, then grab again."
    )
}

/// Refuse a release URL that isn't `magnet:`, `http://` or `https://`
/// (case-insensitive). Every add method calls this before any request.
/// The URLs come from feeds, indexers and autobrr; Transmission's
/// `filename` and rTorrent's `load.start_verbose` also take a path on
/// the client's machine, and rTorrent answers success for a string it
/// can't load.
///
/// A control character inside the URL is refused too: qBittorrent reads
/// `urls` as one source per line, so a line break in a feed's link would
/// add a second torrent past every check, a local path included. No real
/// link has one.
pub(crate) fn check_release_url(url: &str) -> Result<(), String> {
    if url.trim().contains(char::is_control) {
        return Err(format!(
            "add rejected url={}: it has a line break or another control character in it",
            crate::services::sanitize::redact_url(url)
        ));
    }
    let lowered = url.trim().to_ascii_lowercase();
    if lowered.starts_with("magnet:")
        || lowered.starts_with("http://")
        || lowered.starts_with("https://")
    {
        Ok(())
    } else {
        Err(format!(
            "add rejected url={url}: expected a magnet:, http:// or https:// scheme"
        ))
    }
}

/// Why a grab's download is not deleted from its client
/// ([`crate::AppState::client_to_delete_from`]), to follow its name.
#[derive(Debug)]
pub(crate) enum LeftThere {
    /// There is no client to ask, and why.
    NoClient(String),
    /// It is under another category or label by now.
    FiledElsewhere,
    /// The client's error.
    NoAnswer(String),
}

impl std::fmt::Display for LeftThere {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoClient(why) => f.write_str(why),
            Self::FiledElsewhere => f.write_str("it is no longer under Ryokan's category or label"),
            Self::NoAnswer(e) => write!(f, "its download client did not answer: {e}"),
        }
    }
}

/// Why a grab's download is not among the ones its client lists as
/// Ryokan's ([`DownloadClient::why_unlisted`]).
#[derive(Debug, Clone)]
pub enum Unlisted {
    /// The client says it does not have it.
    Gone,
    /// The client has it, filed under something other than Ryokan's
    /// category or label: the setting was changed since the grab, or the
    /// label was, by a person or another app.
    Elsewhere(Box<DownloadItem>),
    /// It is Ryokan's: labeled again, or added, since the list was taken.
    Listed,
    /// The client stopped uncleanly and came back with the bare torrent.
    /// Whatever else Ryokan had asked for is lost with the label: the
    /// files kept, the seed limits.
    LostLabel,
}

#[async_trait]
pub trait DownloadClient: Send + Sync {
    /// Test connection and return the client's version string.
    async fn test(&self) -> Result<String, String>;

    /// A setting of the client's own that keeps downloads from being
    /// imported, as sentences for a person. Test shows it, and the log
    /// line for a download that is gone from the client gives it as a
    /// possible reason (`post_processing::why_gone`). `None` when there is
    /// none or it can't be read.
    async fn settings_warning(&self) -> Option<String> {
        None
    }

    /// Add a torrent by magnet or `.torrent` URL. `info_hash` is the
    /// hash Ryokan already knows for it (may be empty).
    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String>;

    /// Add and return the client's id for the item (Sonarr's
    /// `Download(...) -> string`). The id is stored on
    /// `grabbed_torrents.hash` and passed to every later call.
    ///
    /// Every client overrides it. A BT client returns the torrent's own
    /// hash: the caller has none for a link that leads to a magnet, and a
    /// grab stored without one has to read the link again to be followed.
    /// SABnzbd returns the `nzo_id` its add answers with. The default
    /// returns `info_hash`.
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        let outcome = self.add_torrent(url, info_hash).await?;
        Ok((outcome, info_hash.to_string()))
    }

    /// Add a torrent that downloads no file data until the caller
    /// resumes it. The file picker's entry point: it lists the files,
    /// then calls [`set_file_wanted`](Self::set_file_wanted) and
    /// [`resume`](Self::resume).
    ///
    /// qBit 5.x and Deluge fetch no metadata for a torrent added paused,
    /// so those impls add it running, wait up to 10 s for metadata, then
    /// stop it (qBit skips every file too). The call blocks for that wait.
    ///
    /// The default is a plain add, which downloads everything.
    async fn add_torrent_paused(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        self.add_torrent(url, info_hash).await
    }

    /// Put an item the client held before [`add_torrent_paused`](Self::add_torrent_paused)
    /// where [`list_scoped`](Self::list_scoped) lists it. The picker calls it
    /// when its grab is committed, never when it opens: the item can be
    /// another app's.
    ///
    /// An item another app has labeled by now is an error, as it is to an add.
    ///
    /// The default does nothing, for a client whose add has already labeled
    /// the item or refused it.
    async fn take_over(&self, _info_hash: &str) -> Result<(), String> {
        Ok(())
    }

    /// Add a torrent and narrow it to some of its files. `pick` gets the
    /// file names and returns the indices to keep (`None` for all).
    /// Each impl waits for metadata itself and must be idempotent: a
    /// re-narrow of a torrent an earlier grab narrowed only adds files,
    /// reading each file's `wanted` back first.
    ///
    /// Grab paths call it through [`grab_narrowing::add`], which finishes
    /// what [`SelectiveOutcome::AwaitingFiles`] leaves open.
    ///
    /// [`grab_narrowing::add`]: crate::services::grab_narrowing::add
    ///
    /// `pick` is `&mut dyn FnMut`, not generic, to keep the trait
    /// object-safe.
    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        info_hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String>;

    /// Only the items Ryokan added: qBit by category, Deluge by label,
    /// Transmission by label (3.00 or later), rTorrent by `custom1`,
    /// SABnzbd by category.
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String>;

    /// Everything the client holds, in any category or label: other apps'
    /// downloads and the user's own. Only for showing that something is not
    /// there: another app's claim on files before Ryokan deletes them, or a
    /// grab's download ([`held`](Self::held)). What is Ryokan's to remove is
    /// [`list_scoped`](Self::list_scoped).
    ///
    /// The default is an error, so that a client without it keeps the files
    /// and the grab.
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        Err("this client lists only Ryokan's downloads".to_string())
    }

    /// Where a finished usenet job was unpacked, word for word as the client
    /// reports it. [`list_scoped`](Self::list_scoped) gives the likeliest
    /// folder of the job, which is not enough to delete by. `None` for a job
    /// the client doesn't know, and for every torrent client.
    async fn finished_storage(&self, _id: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// One download by its id, whatever its category or label. `Ok(None)`
    /// is the client saying that it does not have it, which is what ends a
    /// grab, so anything less certain is an `Err`.
    async fn held(&self, id: &str) -> Result<Option<DownloadItem>, String> {
        let all = self.list_all().await?;
        Ok(all.into_iter().find(|i| i.hash.eq_ignore_ascii_case(id)))
    }

    /// Whether `item`, just answered by [`held`](Self::held), is one
    /// [`list_scoped`](Self::list_scoped) lists. The default takes the list
    /// again, which is no good for a client that answers it from a cache.
    async fn is_listed(&self, item: &DownloadItem) -> Result<bool, String> {
        let ours = self.list_scoped().await?;
        Ok(ours.iter().any(|i| i.hash.eq_ignore_ascii_case(&item.hash)))
    }

    /// Why [`list_scoped`](Self::list_scoped) missed a download last known to
    /// have its label `label_age_secs` ago. With 0 no label counts as lost.
    /// The default is a client that loses none.
    async fn why_unlisted(&self, id: &str, _label_age_secs: i64) -> Result<Unlisted, String> {
        let Some(item) = self.held(id).await? else {
            return Ok(Unlisted::Gone);
        };
        Ok(match self.is_listed(&item).await? {
            true => Unlisted::Listed,
            false => Unlisted::Elsewhere(Box::new(item)),
        })
    }

    /// Whether the client started less than `secs` ago. The default is a
    /// client that loses nothing.
    async fn started_within(&self, _secs: i64) -> Result<bool, String> {
        Ok(false)
    }

    /// Give a torrent that [lost its label](Unlisted::LostLabel) Ryokan's
    /// again.
    async fn label_again(&self, _info_hash: &str) -> Result<(), String> {
        Ok(())
    }

    /// Files inside a torrent; empty while metadata isn't in yet (qBit
    /// answers 404, Deluge and Transmission an empty list). See
    /// [`wait_for_files`].
    async fn get_files(&self, info_hash: &str) -> Result<Vec<DownloadFile>, String>;

    async fn pause(&self, info_hash: &str) -> Result<(), String>;
    async fn resume(&self, info_hash: &str) -> Result<(), String>;
    async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), String>;

    /// Mark files wanted or skipped. Native values: qBit 1 / 0, Deluge
    /// 4 / 0, Transmission `files-wanted` / `files-unwanted`, rTorrent
    /// `f.priority.set` 1 / 0 followed by `d.update_priorities`.
    async fn set_file_wanted(
        &self,
        info_hash: &str,
        files: &[usize],
        wanted: bool,
    ) -> Result<(), String>;

    /// Sonarr's implementation name for the `/api/v3/downloadclient`
    /// shim: `QBittorrent`, `Deluge`, `Transmission`, `RTorrent` or
    /// `Sabnzbd`.
    fn sonarr_impl_name(&self) -> &'static str;

    /// `"torrent"` or `"usenet"`, as the `/api/v3/downloadclient` shim
    /// reports it.
    fn protocol(&self) -> &'static str {
        "torrent"
    }

    /// Give the torrent the source indexer's seed limits, right after the
    /// add. The client enforces them; Ryokan doesn't watch seeding.
    ///
    /// - qBit: `setShareLimits` with `ratioLimit` and `seedingTimeLimit`
    ///   (minutes); `-2` = the global limit, `-1` = none.
    /// - Deluge: `stop_at_ratio` + `stop_ratio`. No time-based stop;
    ///   `time_minutes` is only logged.
    /// - Transmission: `seedRatioMode: 1` + `seedRatioLimit`, and
    ///   `seedIdleMode: 1` + `seedIdleLimit`, which counts minutes of
    ///   inactivity.
    /// - rTorrent: unsupported (ratios are per group in `.rtorrent.rc`);
    ///   returns `Err` without a call so each grab logs the gap.
    ///
    /// A `None` field leaves that limit alone on Deluge and Transmission.
    /// qBit sets both limits in one call, so `None` there resets the
    /// torrent to the global limit. That is only safe because the rules
    /// go once to a torrent Ryokan added: at the grab, or later when that
    /// failed or there was no hash (`post_processing::seed_rules`).
    ///
    /// The default does nothing.
    async fn set_seed_rules(&self, _info_hash: &str, _rules: SeedRules) -> Result<(), String> {
        Ok(())
    }

    /// False for a client with no per-torrent seed limits, whose
    /// [`set_seed_rules`](Self::set_seed_rules) can only fail.
    fn takes_seed_rules(&self) -> bool {
        true
    }
}

/// Per-torrent seed limits; see [`DownloadClient::set_seed_rules`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SeedRules {
    /// Stop seeding at this ratio.
    pub ratio: Option<f64>,
    /// Stop seeding after this many minutes (not every client can).
    pub time_minutes: Option<u64>,
}

impl SeedRules {
    pub fn from_indexer_row(row: &crate::models::indexers::Indexer) -> Self {
        Self {
            ratio: row.seed_ratio,
            time_minutes: row.seed_time_minutes.map(|n| n.max(0) as u64),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ratio.is_none() && self.time_minutes.is_none()
    }
}

/// The name and the seed rules of a grab's indexer. `None` with no
/// indexer (Nyaa, or one deleted since), no rules, or a newznab one.
pub(crate) async fn indexer_seed_rules(
    db: &sqlx::SqlitePool,
    indexer_id: Option<i64>,
) -> Result<Option<(String, SeedRules)>, sqlx::Error> {
    let Some(id) = indexer_id else {
        return Ok(None);
    };
    let Some(row) = crate::models::indexers::get_by_id(db, id).await? else {
        return Ok(None);
    };
    // Usenet has nothing to seed. A newznab row can still hold values
    // the dialog no longer shows, and the flag would keep Ryokan from
    // ever removing the job.
    if row.kind == crate::models::indexers::KIND_NEWZNAB {
        return Ok(None);
    }
    let rules = SeedRules::from_indexer_row(&row);
    Ok((!rules.is_empty()).then_some((row.name, rules)))
}

/// Hand the client the indexer's seed rules after an add. `false` when a
/// client that has such limits does not have them yet. A client error is
/// logged, never returned: it must not fail a grab that succeeded.
async fn apply_indexer_seed_rules(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    info_hash: &str,
    name: &str,
    rules: SeedRules,
) -> bool {
    let takes_rules = client.takes_seed_rules();
    // Listed without an info-hash: no download to set them on yet.
    if info_hash.is_empty() && takes_rules {
        return false;
    }
    let Err(e) = client.set_seed_rules(info_hash, rules).await else {
        return true;
    };
    // Often only too early: qBittorrent answers an add before it has
    // fetched the .torrent.
    let (message, next) = if takes_rules {
        (
            format!("{name}'s seed rules are not set yet"),
            ". Tried again once the client lists the download.",
        )
    } else {
        (format!("{name}'s seed rules were not set"), "")
    };
    crate::services::logger::warn(
        db,
        crate::models::log::LogCategory::Grab,
        &message,
        &format!("{info_hash}: {e}{next}"),
    )
    .await;
    !takes_rules
}

/// What every grab path does once the client has taken a release and
/// its row is written: stamp the indexer and its seed rules on the row
/// and hand the client the rules ([`apply_indexer_seed_rules`]). Returns
/// `respect_seed_rules`, which holds for rules the client doesn't have
/// too: the user's intent stands, so Ryokan's own deletes skip the
/// torrent.
///
/// The row says the rules are owed before the client is asked, and stops
/// saying so once it has them. Asking can take ten seconds (qBittorrent
/// still fetching the link), and a page closed or a process stopped
/// meanwhile would leave a row that knows of no rules: the finished-seed
/// sweep then deletes the torrent at the client's own limit. Rules still
/// owed are set by `post_processing::seed_rules`.
///
/// A new grab path calls this, never the two steps apart, so a
/// tracker's ratio holds whichever path grabbed
/// (`tests/grab_paths_audit.rs`).
pub async fn stamp_seed_rules(
    db: &sqlx::SqlitePool,
    client: &dyn DownloadClient,
    grab_id: i64,
    info_hash: &str,
    indexer_id: Option<i64>,
) -> bool {
    use crate::models::grabbed_torrents;
    let rules = indexer_seed_rules(db, indexer_id).await.ok().flatten();
    let owed = rules.is_some() && client.takes_seed_rules();
    let _ =
        grabbed_torrents::set_indexer_attribution(db, grab_id, indexer_id, rules.is_some(), owed)
            .await;
    let Some((name, rules)) = rules else {
        return false;
    };
    let told = apply_indexer_seed_rules(db, client, info_hash, &name, rules).await;
    if told && owed {
        let _ = grabbed_torrents::clear_seed_rules_owed(db, grab_id).await;
    }
    true
}

/// Outcome of an [`DownloadClient::add_torrent`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddOutcome {
    /// Client accepted the torrent fresh.
    Added,
    /// The client already had this item. Callers treat it as success.
    AlreadyPresent,
}

/// Outcome of an [`DownloadClient::add_torrent_with_file_filter`] call.
#[derive(Debug)]
pub enum SelectiveOutcome {
    /// Narrowed to these file indices (a strict subset).
    Filtered(Vec<usize>),
    /// Downloading every file: `pick` returned `None` or every file.
    FullDownload,
    /// The client has the release but not its file list yet, so nothing
    /// is narrowed and every file still counts as wanted.
    AwaitingFiles,
}

/// A torrent (or usenet job) as seen through the `DownloadClient` trait.
#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct DownloadItem {
    pub hash: String,
    pub name: String,
    pub size: i64,
    pub progress: f64,
    pub dlspeed: i64,
    /// The client's own state string, shown as is; logic reads
    /// `state_kind`.
    pub state: String,
    pub category: String,
    pub eta: i64,
    #[serde(default)]
    pub save_path: String,
    /// Top-level path of the content (qBit reports it; the others derive
    /// it with [`compute_content_path`]). Empty until metadata is in.
    #[serde(default)]
    pub content_path: String,
    /// The state in one vocabulary for every client.
    #[serde(default)]
    pub state_kind: DownloadItemState,
    /// The client stopped this item because its own seeding limits are
    /// met. Never true for a user's pause, and always false for usenet:
    /// post-processing's finished-seed sweep deletes the item with its
    /// files once this is set.
    #[serde(default)]
    pub seeding_done: bool,
}

impl DownloadItem {
    /// Seconds until the download is whole at its present speed. `None`
    /// while nothing comes in.
    pub fn secs_left(&self) -> Option<i64> {
        if self.progress >= 1.0 {
            return Some(0);
        }
        // Not `eta`: a stalled torrent's is 0, less, or 100 days, by client.
        (self.size > 0 && self.dlspeed > 0).then(|| {
            let left = self.size as f64 * (1.0 - self.progress);
            (left / self.dlspeed as f64) as i64
        })
    }
}

/// One file inside a torrent.
#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
pub struct DownloadFile {
    /// Path within the torrent, relative to the save path. A pack's own
    /// folder comes first (`Pack/01.mkv`): readers of the name count it as
    /// part of the title. Missing only when the client keeps the files
    /// without one.
    pub name: String,
    pub size: i64,
    pub progress: f64,
    /// `false` when the client was told to skip the file.
    pub wanted: bool,
}

/// Every client's states mapped into one vocabulary. Serialized as a
/// kebab-case slug (`"downloading-stalled"`), which the Downloads page's
/// label and badge maps key on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DownloadItemState {
    #[default]
    Downloading,
    DownloadingStalled,
    DownloadingQueued,
    CheckingDownload,
    Seeding,
    SeedingStalled,
    SeedingQueued,
    CheckingSeed,
    /// Paused while still incomplete.
    Paused,
    /// Paused or stopped after completion; complete for post-processing.
    PausedComplete,
    /// A problem the client may recover from, with the item not moving:
    /// qBittorrent's `error` (a full disk) and `missingFiles` (an
    /// unmounted download path), a Transmission local error, Deluge's
    /// `Error`, an rTorrent item stopped with a message, a SABnzbd job
    /// that failed without a word against the release (no room to unpack
    /// or move). Sonarr's `Warning`. Post-processing waits on it, so a
    /// dropped mount never becomes a blocklisted grab whose data is
    /// deleted.
    Warning,
    /// The client never got the download's file from the indexer (only
    /// SABnzbd, which fetches the NZB itself): a daily grab limit, an
    /// indexer that is down. Ends the grab like [`Self::Errored`], but
    /// says nothing about the release, which stays off the blocklist.
    NotFetched,
    /// The client's own failed-download verdict (only a SABnzbd `Failed`
    /// that blames the release): the grab fails, the release is
    /// blocklisted, the item is removed with its data, and a replacement
    /// is searched for. A state Sonarr does not fail belongs in
    /// [`Self::Warning`].
    Errored,
}

impl DownloadItemState {
    /// Downloaded, verified, and safe to import.
    pub fn is_complete(self) -> bool {
        matches!(
            self,
            Self::Seeding
                | Self::SeedingStalled
                | Self::SeedingQueued
                | Self::CheckingSeed
                | Self::PausedComplete
        )
    }

    pub fn is_errored(self) -> bool {
        matches!(self, Self::Errored)
    }
}

/// The single-client-era `<client>_download_path` for
/// `config.active_client`. Empty means no rewrite. Only the episode
/// delete's fallback still reads it; post-processing uses the
/// `download_clients` rows.
pub fn per_client_download_path(config: &crate::models::config::Config) -> &str {
    match config.active_client.as_str() {
        "deluge" => &config.deluge_download_path,
        "transmission" => &config.transmission_download_path,
        "rtorrent" => &config.rtorrent_download_path,
        _ => &config.qbit_download_path,
    }
}

/// Swap the client's `client_save_path` prefix on `path` for
/// `local_download_path`, Ryokan's view of the same folder
/// (`/downloads/Show.mkv` with `/downloads` and `/mnt/dl` gives
/// `/mnt/dl/Show.mkv`). Trailing slashes on the prefixes don't matter.
///
/// An empty prefix, or a path outside `client_save_path`, comes back
/// unchanged: a silent rewrite of an unexpected path would hide a wrong
/// setting behind a later "file not found".
pub fn translate_client_path(
    path: &str,
    client_save_path: &str,
    local_download_path: &str,
) -> String {
    let remote = client_save_path.trim_end_matches('/');
    let local = local_download_path.trim_end_matches('/');
    if local.is_empty() {
        return path.to_string();
    }
    if remote.is_empty() {
        return path.to_string();
    }
    if let Some(rest) = path.strip_prefix(remote) {
        format!("{local}{rest}")
    } else {
        path.to_string()
    }
}

/// `"torrent"` or `"usenet"` for a `download_clients.kind`, so an
/// indexer can only be pinned to a client of its protocol. `None` for an
/// unknown kind, which callers let through (`rebuild_clients_cache`
/// already drops it).
pub fn protocol_for_client_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "qbittorrent" | "deluge" | "transmission" | "rtorrent" => Some("torrent"),
        "sabnzbd" => Some("usenet"),
        _ => None,
    }
}

/// The same for an `indexers.kind`.
pub fn protocol_for_indexer_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "torznab" => Some("torrent"),
        "newznab" => Some("usenet"),
        _ => None,
    }
}

/// Build a client for every enabled `download_clients` row, keyed by
/// row id, with the per-protocol defaults, and swap the pool in. Call it
/// after any change to the table. A row that can't be built is logged
/// and dropped.
pub async fn rebuild_clients_cache(cache: &crate::DownloadClientsCache, db: &sqlx::SqlitePool) {
    use crate::DownloadClientPool;
    use crate::models::download_clients;
    use std::collections::HashMap;
    use std::sync::Arc;
    // One rebuild at a time, from the table read to the swap. Otherwise
    // an earlier save's rebuild, which read the table before a later
    // save committed, can swap in last, and grabs use the stale pool
    // until the next save or a restart.
    static REBUILD_ORDER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _in_order = REBUILD_ORDER.lock().await;
    let rows = match download_clients::list_enabled(db).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("download_clients: failed to load from DB: {e}");
            Vec::new()
        }
    };
    let mut clients: HashMap<i64, Arc<dyn DownloadClient>> = HashMap::new();
    // At most one default per protocol; see the lowest-id fallback below.
    let mut default_torrent_id: Option<i64> = None;
    let mut default_usenet_id: Option<i64> = None;
    let mut all_torrent_ids: Vec<i64> = Vec::new();
    let mut all_usenet_ids: Vec<i64> = Vec::new();
    for row in rows {
        let client: Option<Arc<dyn DownloadClient>> = match row.kind.as_str() {
            "deluge" if !row.url.is_empty() => Some(Arc::new(
                deluge::DelugeClient::new(&row.url, &row.password, &row.label)
                    .with_last_daemon(&row.deluge_daemon)
                    .saved_as(db, row.id),
            )),
            "transmission" if !row.url.is_empty() => {
                Some(Arc::new(transmission::TransmissionClient::new(
                    &row.url,
                    &row.username,
                    &row.password,
                    &row.label,
                )))
            }
            // The one client whose files Ryokan deletes itself.
            "rtorrent" if !row.url.is_empty() => Some(Arc::new(
                rtorrent::RtorrentClient::new(&row.url, &row.username, &row.password, &row.label)
                    .with_download_path(&row.download_path),
            )),
            "qbittorrent" if !row.url.is_empty() => Some(Arc::new(qbittorrent::QbitClient::new(
                &row.url,
                &row.username,
                &row.password,
                &row.label,
            ))),
            // The `password` column holds SABnzbd's API key, its only
            // credential.
            "sabnzbd" if !row.url.is_empty() => Some(Arc::new(sabnzbd::SabClient::new(
                &row.url,
                &row.username,
                &row.password,
                &row.label,
            ))),
            other => {
                tracing::warn!(
                    "download_clients: skipping #{} ({}) — unknown / unsupported kind {:?}",
                    row.id,
                    row.name,
                    other,
                );
                None
            }
        };
        if let Some(c) = client {
            match protocol_for_client_kind(&row.kind) {
                Some("torrent") => {
                    all_torrent_ids.push(row.id);
                    if row.is_default && default_torrent_id.is_none() {
                        default_torrent_id = Some(row.id);
                    }
                }
                Some("usenet") => {
                    all_usenet_ids.push(row.id);
                    if row.is_default && default_usenet_id.is_none() {
                        default_usenet_id = Some(row.id);
                    }
                }
                _ => {}
            }
            clients.insert(row.id, c);
        }
    }
    // When no built row of a protocol is the default (the default failed
    // to build, or every flag was cleared), the lowest id stands in, with
    // a warning so "grabs land on the wrong client" has a trail.
    if default_torrent_id.is_none()
        && let Some(min) = all_torrent_ids.iter().min().copied()
    {
        default_torrent_id = Some(min);
        tracing::warn!(
            "download_clients: no torrent row marked is_default=1; \
             picking client id {min} as fallback torrent default"
        );
    }
    if default_usenet_id.is_none()
        && let Some(min) = all_usenet_ids.iter().min().copied()
    {
        default_usenet_id = Some(min);
        tracing::warn!(
            "download_clients: no usenet row marked is_default=1; \
             picking client id {min} as fallback usenet default"
        );
    }
    let pool = Arc::new(DownloadClientPool {
        clients,
        default_torrent_id,
        default_usenet_id,
    });
    *cache.write().await = pool;
}

/// What comes before the warnings in a client's `test` answer.
const TEST_WARNING: &str = " (warning: ";

/// A `test` answer with what the user has to change.
/// The client can be reached, so the answer is no error.
pub(crate) fn with_test_warnings(answer: String, warnings: &[String]) -> String {
    if warnings.is_empty() {
        return answer;
    }
    format!("{answer}{TEST_WARNING}{})", warnings.join(". "))
}

/// The warnings of a `test` answer ([`with_test_warnings`]), and the
/// answer without them.
pub(crate) fn split_test_warnings(answer: &str) -> (&str, Option<&str>) {
    match answer.split_once(TEST_WARNING) {
        Some((answer, warnings)) => (answer, Some(warnings.strip_suffix(')').unwrap_or(warnings))),
        None => (answer, None),
    }
}

/// Poll `get_files` until it lists files or `timeout` passes, from
/// 500 ms doubling to 2 s.
pub async fn wait_for_files(
    client: &dyn DownloadClient,
    info_hash: &str,
    timeout: Duration,
) -> Result<Vec<DownloadFile>, String> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(500);
    loop {
        match client.get_files(info_hash).await {
            Ok(files) if !files.is_empty() => return Ok(files),
            Ok(_) => {}
            Err(e) => {
                if start.elapsed() >= timeout {
                    return Err(format!("metadata fetch error after {:?}: {}", timeout, e));
                }
            }
        }
        if start.elapsed() >= timeout {
            return Err(format!("metadata fetch timed out after {:?}", timeout));
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

/// A torrent's content path for a client that doesn't report one: the
/// file of a single-file torrent, the shared top folder of a multi-file
/// one, else `save_path` itself. Empty while `files` is empty.
pub fn compute_content_path(save_path: &str, files: &[DownloadFile]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let save = save_path.trim_end_matches('/');
    if files.len() == 1 && !files[0].name.contains('/') {
        return format!("{save}/{}", files[0].name);
    }
    let first = &files[0].name;
    let Some(slash_idx) = first.find('/') else {
        return save.to_string();
    };
    let candidate = &first[..=slash_idx];
    if files.iter().all(|f| f.name.starts_with(candidate)) {
        return format!("{save}/{}", candidate.trim_end_matches('/'));
    }
    save.to_string()
}

#[cfg(test)]
mod rebuild_order_tests {
    use super::rebuild_clients_cache;
    use crate::models::download_clients::{DownloadClientForm, insert, update};
    use std::sync::Arc;

    fn form(enabled: bool) -> DownloadClientForm<'static> {
        DownloadClientForm {
            name: "client",
            kind: "qbittorrent",
            url: "http://127.0.0.1:1",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled,
            is_default: true,
        }
    }

    /// Two saves of one client a moment apart, one turning it off and the
    /// other on: whichever committed last, the pool agrees with the table.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_pool_is_never_older_than_the_table() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(tmp.path().join("pool.db"))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5));
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(6)
            .connect_with(options)
            .await
            .expect("open the database file");
        crate::models::migrations::migrate(&db)
            .await
            .expect("run migrations");
        let id = insert(&db, form(true)).await.unwrap();
        let cache: crate::DownloadClientsCache = Arc::new(tokio::sync::RwLock::new(Arc::new(
            crate::DownloadClientPool {
                clients: Default::default(),
                default_torrent_id: None,
                default_usenet_id: None,
            },
        )));

        for round in 0..150 {
            let mut saves = Vec::new();
            for enabled in [round % 2 == 0, round % 2 != 0] {
                let (db, cache) = (db.clone(), cache.clone());
                saves.push(tokio::spawn(async move {
                    update(&db, id, form(enabled)).await.unwrap();
                    rebuild_clients_cache(&cache, &db).await;
                }));
            }
            for save in saves {
                save.await.unwrap();
            }
            let saved: bool =
                sqlx::query_scalar("SELECT enabled FROM download_clients WHERE id = ?")
                    .bind(id)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            let live = cache.read().await.clients.contains_key(&id);
            assert_eq!(
                live, saved,
                "round {round}: the pool is not what was saved last"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `set_seed_rules` call: the hash, the ratio, the minutes.
    type SeedCall = (String, Option<f64>, Option<u64>);

    /// A client that only remembers what it was told about seeding.
    #[derive(Default)]
    struct SeedRecorder {
        rules: std::sync::Mutex<Vec<SeedCall>>,
    }

    #[async_trait::async_trait]
    impl DownloadClient for SeedRecorder {
        async fn test(&self) -> Result<String, String> {
            Ok("mock".into())
        }
        async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
            Ok(AddOutcome::Added)
        }
        async fn add_torrent_with_file_filter(
            &self,
            _url: &str,
            _hash: &str,
            _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
        ) -> Result<SelectiveOutcome, String> {
            Ok(SelectiveOutcome::FullDownload)
        }
        async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
            Ok(vec![])
        }
        async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
            Ok(vec![])
        }
        async fn pause(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn resume(&self, _hash: &str) -> Result<(), String> {
            Ok(())
        }
        async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
            Ok(())
        }
        async fn set_file_wanted(
            &self,
            _hash: &str,
            _files: &[usize],
            _wanted: bool,
        ) -> Result<(), String> {
            Ok(())
        }
        fn sonarr_impl_name(&self) -> &'static str {
            "QBittorrent"
        }
        fn protocol(&self) -> &'static str {
            "torrent"
        }
        async fn set_seed_rules(&self, hash: &str, rules: SeedRules) -> Result<(), String> {
            self.rules
                .lock()
                .unwrap()
                .push((hash.to_string(), rules.ratio, rules.time_minutes));
            Ok(())
        }
    }

    /// The indexer's seed rules go to the client, and the row records the
    /// indexer and whether a limit was given.
    #[tokio::test]
    async fn a_grab_is_stamped_with_its_indexers_seed_rules() {
        use crate::models::indexers::{IndexerForm, KIND_NEWZNAB, KIND_TORZNAB, insert};
        let db = crate::test_support::in_memory_pool().await;
        let series = crate::test_support::seed_series(&db, 1, "Show").await;
        let indexer = |name: &'static str, kind: &'static str, ratio: Option<f64>| {
            let db = db.clone();
            async move {
                insert(
                    &db,
                    IndexerForm {
                        name,
                        kind,
                        url: "http://indexer.test/api",
                        api_key: "key",
                        priority: 25,
                        enabled: true,
                        is_private_tracker: false,
                        seed_ratio: ratio,
                        seed_time_minutes: ratio.map(|_| 90),
                        min_seeders: 0,
                        request_timeout_secs: None,
                        download_client_id: None,
                        rss_enabled: false,
                        categories: "",
                    },
                )
                .await
                .unwrap()
            }
        };
        let tracker = indexer("tracker", KIND_TORZNAB, Some(1.5)).await;
        let plain = indexer("plain", KIND_TORZNAB, None).await;
        // Usenet: nothing to seed, whatever the row holds.
        let usenet = indexer("usenet", KIND_NEWZNAB, Some(1.5)).await;

        let client = SeedRecorder::default();
        let cases = [
            ("a", Some(tracker), true),
            ("b", Some(plain), false),
            ("c", Some(usenet), false),
            // Nyaa, a direct feed, a release with no indexer.
            ("d", None, false),
        ];
        for (hash, indexer_id, expected) in cases {
            let hash = hash.repeat(40);
            let grab =
                crate::test_support::seed_grabbed_torrent(&db, series, &hash, "name", &[1]).await;
            let respected = stamp_seed_rules(&db, &client, grab, &hash, indexer_id).await;
            assert_eq!(respected, expected, "{indexer_id:?}");
            let row: (Option<i64>, bool) = sqlx::query_as(
                "SELECT indexer_id, respect_seed_rules FROM grabbed_torrents WHERE id = ?",
            )
            .bind(grab)
            .fetch_one(&db)
            .await
            .unwrap();
            assert_eq!(row, (indexer_id, expected), "the row for {indexer_id:?}");
        }
        assert_eq!(
            *client.rules.lock().unwrap(),
            vec![("a".repeat(40), Some(1.5), Some(90))]
        );
    }

    #[test]
    fn normalize_info_hash_accepts_only_v1_and_v2_hex() {
        let v1 = "AABBCCDDEEFF00112233445566778899AABBCCDD";
        assert_eq!(
            normalize_info_hash(v1).as_deref(),
            Some(&*v1.to_ascii_lowercase())
        );
        let v2 = "ab".repeat(32);
        assert_eq!(normalize_info_hash(&v2).as_deref(), Some(v2.as_str()));
        for bad in [
            "all",
            "aabbccddeeff00112233445566778899aabbccdd|ffeeddccbbaa00112233445566778899aabbccdd",
            "zzbbccddeeff00112233445566778899aabbccdd",
            "aabbccddeeff00112233445566778899aabbccd",
            "SABnzbd_nzo_abc123",
            "",
        ] {
            assert_eq!(normalize_info_hash(bad), None, "{bad}");
            assert!(check_info_hash(bad).is_err(), "{bad}");
        }
    }

    fn f(name: &str) -> DownloadFile {
        DownloadFile {
            name: name.to_string(),
            size: 0,
            progress: 0.0,
            wanted: true,
        }
    }

    #[test]
    fn content_path_single_file_points_at_file() {
        let files = vec![f("release.mkv")];
        assert_eq!(
            compute_content_path("/downloads", &files),
            "/downloads/release.mkv"
        );
    }

    #[test]
    fn content_path_multi_file_with_wrapper_points_at_folder() {
        let files = vec![
            f("[Group] Show/01.mkv"),
            f("[Group] Show/02.mkv"),
            f("[Group] Show/03.mkv"),
        ];
        assert_eq!(
            compute_content_path("/downloads", &files),
            "/downloads/[Group] Show"
        );
    }

    #[test]
    fn content_path_multi_file_dumped_at_root_is_save_path() {
        let files = vec![f("01.mkv"), f("02.mkv"), f("03.mkv")];
        assert_eq!(compute_content_path("/downloads", &files), "/downloads");
    }

    #[test]
    fn content_path_mixed_folders_no_common_prefix() {
        let files = vec![f("folder_a/01.mkv"), f("folder_b/02.mkv"), f("bare.mkv")];
        assert_eq!(compute_content_path("/downloads", &files), "/downloads");
    }

    #[test]
    fn content_path_normalizes_trailing_slash_on_save_path() {
        let files = vec![f("release.mkv")];
        assert_eq!(
            compute_content_path("/downloads/", &files),
            "/downloads/release.mkv"
        );
    }

    #[test]
    fn content_path_empty_files_returns_empty() {
        assert_eq!(compute_content_path("/downloads", &[]), "");
    }

    #[test]
    fn translate_client_path_rewrites_matching_prefix() {
        assert_eq!(
            translate_client_path("/downloads/anime/file.mkv", "/downloads", "/mnt/seedbox"),
            "/mnt/seedbox/anime/file.mkv"
        );
    }

    #[test]
    fn translate_client_path_trims_trailing_slashes() {
        assert_eq!(
            translate_client_path("/downloads/x.mkv", "/downloads/", "/mnt/seedbox/"),
            "/mnt/seedbox/x.mkv"
        );
        assert_eq!(
            translate_client_path("/downloads/x.mkv", "/downloads", "/mnt/seedbox"),
            "/mnt/seedbox/x.mkv"
        );
    }

    #[test]
    fn translate_client_path_empty_local_passes_through() {
        assert_eq!(
            translate_client_path("/downloads/x.mkv", "/downloads", ""),
            "/downloads/x.mkv"
        );
    }

    #[test]
    fn translate_client_path_non_matching_prefix_unchanged() {
        assert_eq!(
            translate_client_path("/other/path.mkv", "/downloads", "/mnt/seedbox"),
            "/other/path.mkv"
        );
    }

    #[test]
    fn translate_client_path_empty_remote_passes_through() {
        assert_eq!(
            translate_client_path("/downloads/x.mkv", "", "/mnt/seedbox"),
            "/downloads/x.mkv"
        );
    }

    #[test]
    fn translate_client_path_exact_match_collapses_to_local() {
        assert_eq!(
            translate_client_path("/downloads", "/downloads", "/mnt/seedbox"),
            "/mnt/seedbox"
        );
        assert_eq!(
            translate_client_path("/downloads/", "/downloads", "/mnt/seedbox"),
            "/mnt/seedbox/"
        );
    }

    #[test]
    fn state_is_complete_catches_all_seed_variants() {
        use DownloadItemState::*;
        assert!(Seeding.is_complete());
        assert!(SeedingStalled.is_complete());
        assert!(SeedingQueued.is_complete());
        assert!(CheckingSeed.is_complete());
        assert!(PausedComplete.is_complete());
    }

    #[test]
    fn state_is_complete_rejects_download_variants() {
        use DownloadItemState::*;
        assert!(!Downloading.is_complete());
        assert!(!DownloadingStalled.is_complete());
        assert!(!DownloadingQueued.is_complete());
        assert!(!CheckingDownload.is_complete());
        assert!(!Paused.is_complete());
        assert!(!NotFetched.is_complete());
        assert!(!Errored.is_complete());
    }

    #[test]
    fn state_is_errored_only_errored_variant() {
        use DownloadItemState::*;
        assert!(Errored.is_errored());
        for v in [
            Downloading,
            DownloadingStalled,
            DownloadingQueued,
            CheckingDownload,
            Seeding,
            SeedingStalled,
            SeedingQueued,
            CheckingSeed,
            Paused,
            PausedComplete,
            Warning,
            NotFetched,
        ] {
            assert!(!v.is_errored(), "{v:?} should not be errored");
        }
    }

    // The exhaustive match makes a new variant fail to compile until its
    // slug is added here (the list below must be extended by hand).
    fn all_variants_with_slugs() -> Vec<(DownloadItemState, &'static str)> {
        fn _slug(v: DownloadItemState) -> &'static str {
            match v {
                DownloadItemState::Downloading => "downloading",
                DownloadItemState::DownloadingStalled => "downloading-stalled",
                DownloadItemState::DownloadingQueued => "downloading-queued",
                DownloadItemState::CheckingDownload => "checking-download",
                DownloadItemState::Seeding => "seeding",
                DownloadItemState::SeedingStalled => "seeding-stalled",
                DownloadItemState::SeedingQueued => "seeding-queued",
                DownloadItemState::CheckingSeed => "checking-seed",
                DownloadItemState::Paused => "paused",
                DownloadItemState::PausedComplete => "paused-complete",
                DownloadItemState::Warning => "warning",
                DownloadItemState::NotFetched => "not-fetched",
                DownloadItemState::Errored => "errored",
            }
        }
        use DownloadItemState::*;
        let list = [
            Downloading,
            DownloadingStalled,
            DownloadingQueued,
            CheckingDownload,
            Seeding,
            SeedingStalled,
            SeedingQueued,
            CheckingSeed,
            Paused,
            PausedComplete,
            Warning,
            NotFetched,
            Errored,
        ];
        list.into_iter().map(|v| (v, _slug(v))).collect()
    }

    #[test]
    fn state_kebab_slugs_are_stable_and_distinct() {
        let variants = all_variants_with_slugs();
        let mut seen = std::collections::HashSet::new();
        for (v, expected_slug) in &variants {
            let actual = serde_json::to_value(v).unwrap();
            let actual_slug = actual
                .as_str()
                .unwrap_or_else(|| panic!("{v:?} didn't serialize to a string"));
            assert_eq!(
                actual_slug, *expected_slug,
                "{v:?} slug drifted — JS state-label map keys off the kebab vocabulary"
            );
            assert!(
                seen.insert(actual_slug.to_string()),
                "duplicate slug {actual_slug:?}"
            );
        }
    }

    #[test]
    fn state_kebab_slugs_roundtrip_through_serde() {
        // The Downloads page's JS keys on these slugs; a rename breaks it
        // with no compile error.
        for (v, slug) in all_variants_with_slugs() {
            let json = serde_json::json!(slug);
            let parsed: DownloadItemState = serde_json::from_value(json).unwrap_or_else(|e| {
                panic!("slug {slug:?} failed to deserialize back into {v:?}: {e}")
            });
            assert_eq!(parsed, v);
        }
    }

    #[test]
    fn secs_left_is_known_only_while_something_comes_in() {
        let left = |size: i64, progress: f64, dlspeed: i64, eta: i64| {
            DownloadItem {
                hash: "a".repeat(40),
                name: "Some.Release.mkv".to_string(),
                size,
                progress,
                dlspeed,
                state: String::new(),
                category: String::new(),
                eta,
                save_path: String::new(),
                content_path: String::new(),
                state_kind: DownloadItemState::Downloading,
                seeding_done: false,
            }
            .secs_left()
        };
        // Finished, whatever the eta says (a seeding torrent's is the time
        // to its limit).
        assert_eq!(left(1_000, 1.0, 0, 8_640_000), Some(0));
        assert_eq!(left(1_000, 0.75, 50, 0), Some(5));
        assert_eq!(left(1_000, 0.99, 0, 8_640_000), None, "stalled");
    }

    #[test]
    fn download_item_wire_shape_carries_state_kind() {
        // Without `state_kind` on the wire every Downloads row shows as
        // "Downloading" with no badge.
        let item = DownloadItem {
            hash: "a".repeat(40),
            name: "Some.Release.mkv".to_string(),
            size: 1024,
            progress: 0.5,
            dlspeed: 0,
            state: "stalledUP".to_string(),
            category: "anime".to_string(),
            eta: 0,
            save_path: "/downloads".to_string(),
            content_path: "/downloads/Some.Release.mkv".to_string(),
            state_kind: DownloadItemState::SeedingStalled,
            seeding_done: false,
        };
        let v = serde_json::to_value(&item).unwrap();
        assert_eq!(v["state_kind"], "seeding-stalled");
        assert_eq!(v["state"], "stalledUP");
    }
}
