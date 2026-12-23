//! qBittorrent implementation of [`DownloadClient`] over the v2 Web API.
//! Logs in through `/auth/login` with a session cookie and logs in again
//! on a 403.
//!
//! Wire quirks:
//!   - `content_path` is reported (Web API 2.6.1 and later).
//!   - Scoping is by category (`?category=`), the client row's label.
//!   - File priorities are 0 / 1 / 6 / 7; Ryokan writes 0 and 1.
//!   - qBit 5.x renamed pause / resume to stop / start. The new names
//!     are tried first, then the old, with no version probe.
//!   - `list_scoped` is served from a 2 s cache. Its mutex is never held
//!     across the HTTP call, so other calls don't queue behind a slow
//!     seedbox.
//!   - `torrents/add` answers an http(s) link before fetching it, so its
//!     answer says nothing about the link. Ryokan fetches the link and
//!     uploads the `.torrent`; see `add`.
//!   - qBit 5.x answers a duplicate `torrents/add` with `200 "Fails."`
//!     (5.3: 409), the same as for a malformed magnet; see `add_answer`.

use async_trait::async_trait;
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};

use super::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use crate::services::torrent_file::{self, FetchedRelease, LinkError, TorrentFile};

/// How long a `/torrents/info` result is served from the cache. The
/// Downloads page and every open series tab poll every 5 s, each a full
/// round trip to a remote seedbox; 2 s collapses a burst into one fetch.
const TORRENTS_CACHE_TTL: Duration = Duration::from_secs(2);

/// The cached `/torrents/info` result and when it was fetched. Never
/// locked across I/O.
type TorrentsCacheSlot = Option<(Instant, Vec<DownloadItem>)>;

/// How long a refused login is answered from memory (`login_failed`).
/// qBittorrent bans an address for an hour after five failed logins by
/// default, and an open Activity tab polls every 5 s: without the hold a
/// wrong password earned the ban in 15 s, with it in about four minutes.
/// Only a good login or a served ban resets qBittorrent's count, so this
/// slows the ban rather than preventing it.
const LOGIN_FAILURE_HOLD: Duration = Duration::from_secs(60);

/// A refused login's error and when it came back.
type LoginFailureSlot = Option<(Instant, String)>;

/// qBittorrent Web API client with automatic re-authentication.
pub struct QbitClient {
    base_url: String,
    user: String,
    pass: String,
    category: String,
    http: Client,
    logged_in: Arc<Mutex<bool>>,
    /// The last refused login (`Fails.`, HTTP 401 or 403), answered by
    /// `ensure_login` for [`LOGIN_FAILURE_HOLD`]. A transport error isn't
    /// kept (qBittorrent never counted it). A good login clears it,
    /// `test()` always asks, and a Settings save builds a new client, so
    /// a corrected password works at once.
    login_failed: Arc<Mutex<LoginFailureSlot>>,
    torrents_cache: Arc<Mutex<TorrentsCacheSlot>>,
    /// Single-flight flag for the `/torrents/info` fetch. Atomic so
    /// `FetchFlightGuard` can clear it from a sync `Drop`, which keeps a
    /// panicking fetch from leaving every later caller waiting forever.
    torrents_fetch_in_flight: Arc<AtomicBool>,
    torrents_fetch_done: Arc<Notify>,
    /// How long `set_seed_rules` waits for a fresh add to appear in the
    /// session ([`SESSION_WAIT`]; tests shorten it).
    session_wait: Duration,
    /// [`torrent_file::LINK_TIMEOUT`], shorter in tests.
    link_timeout: Duration,
    /// How long an add waits for a link qBittorrent fetches itself
    /// ([`LINK_WAIT`]; tests shorten it).
    link_wait: Duration,
}

/// `torrents/add` answers before the torrent is in the session: the
/// add is queued. It is there within a few hundred milliseconds, and one
/// slower than this wait is left to `post_processing::seed_rules`.
const SESSION_WAIT: Duration = Duration::from_secs(10);

/// Metadata wait for the narrowing and paused adds: a person may be
/// waiting on the grab.
const METADATA_WAIT: Duration = Duration::from_secs(10);

/// A `torrents/add` parameter.
type AddOption = (&'static str, &'static str);

/// How long a fresh add of the picker's gets to leave qBittorrent's
/// download queue by itself: every torrent starts out queued, and one
/// with a free slot is started within a second.
const QUEUE_CHECK: Duration = Duration::from_millis(1500);

/// Sent with every `torrents/add` (`paused` is the name before 5.0), for a
/// user whose qBittorrent adds torrents stopped: nothing would start the
/// grab, and a stopped magnet never fetches its file list.
const START: [AddOption; 2] = [("stopped", "false"), ("paused", "false")];

/// `torrents/add` parameters that stop the torrent once its file list is
/// in, whether from a `.torrent` link or from peers, before any of its
/// files download. An older qBittorrent ignores it (4.5 stops a magnet
/// only, 4.4 nothing) and downloads until the files are picked.
const STOP_AT_FILE_LIST: [AddOption; 1] = [("stopCondition", "MetadataReceived")];

/// qBittorrent 5.x gives a link 30 s to answer.
const LINK_WAIT: Duration = Duration::from_secs(35);

/// Keep the torrent's own folder, whatever the user's "Torrent content
/// layout" is. "Don't create subfolder" lists a pack's files without it,
/// and the folder is often all that names the series: the misgrab check
/// then takes a correct pack for another show's and deletes it.
const CONTENT_LAYOUT: &str = "Original";

/// How long the upload of a `.torrent` may take.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// Clears the in-flight flag and wakes waiters on drop, panics
/// included. Built right after the compare-and-swap that elects the
/// fetcher.
struct FetchFlightGuard<'a> {
    flag: &'a AtomicBool,
    notify: &'a Notify,
}

impl Drop for FetchFlightGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// One torrent from `/torrents/info`.
#[derive(Debug, Deserialize)]
struct QbitRawTorrent {
    hash: String,
    name: String,
    size: i64,
    progress: f64,
    dlspeed: i64,
    state: String,
    category: String,
    eta: i64,
    #[serde(default)]
    save_path: String,
    #[serde(default)]
    content_path: String,
    /// Share-limit progress. `max_ratio`, `max_seeding_time` (minutes)
    /// and `max_inactive_seeding_time` (minutes) are the effective
    /// limits (the torrent's own, else the global one), `-1` for none.
    /// `seeding_time` is seconds; `last_activity` a unix time. A field a
    /// build lacks (inactive limits arrived in 4.6) reads as no limit.
    #[serde(default)]
    ratio: f64,
    #[serde(default = "no_limit_f64")]
    max_ratio: f64,
    #[serde(default)]
    seeding_time: i64,
    #[serde(default = "no_limit_i64")]
    max_seeding_time: i64,
    #[serde(default = "no_limit_i64")]
    max_inactive_seeding_time: i64,
    #[serde(default)]
    last_activity: i64,
}

fn no_limit_f64() -> f64 {
    -1.0
}

fn no_limit_i64() -> i64 {
    -1
}

/// One file from `/torrents/files`. Priority 0 means not wanted.
#[derive(Debug, Deserialize)]
struct QbitRawFile {
    name: String,
    size: i64,
    progress: f64,
    /// 0 = skip, 1 = normal, 6 = high, 7 = max. A missing field reads as
    /// 1: a 0 would make the narrowing think the torrent was narrowed
    /// before.
    #[serde(default = "default_file_priority")]
    priority: i32,
}

/// One entry of `/log/main`.
#[derive(Debug, Deserialize)]
struct QbitLogEntry {
    /// Counts up from 0, from when qBittorrent started.
    id: i64,
    message: String,
}

/// Whether `message` holds `link` itself, not a longer link that starts or
/// ends with it.
fn names_link(message: &str, link: &str) -> bool {
    let in_link = |c: char| c.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(c);
    message.match_indices(link).any(|(at, _)| {
        !message[..at].ends_with(in_link) && !message[at + link.len()..].starts_with(in_link)
    })
}

/// The seeding limits in `/app/preferences`. Times are minutes. A build
/// without one of them (inactive limits arrived in 4.6) has no such limit.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct QbitSeedingLimits {
    max_ratio_enabled: bool,
    max_seeding_time_enabled: bool,
    max_seeding_time: i64,
    max_inactive_seeding_time_enabled: bool,
    max_inactive_seeding_time: i64,
    /// 0 stop, 1 remove, 2 super seeding, 3 remove with the files.
    max_ratio_act: i64,
}

impl QbitSeedingLimits {
    /// Whether qBittorrent may remove a finished torrent before the import
    /// has seen it. Any ratio can be met while the download still runs. A
    /// time of a day or more leaves the import, which runs every minute,
    /// long enough.
    fn can_outrun_the_import(&self) -> bool {
        const DAY: i64 = 24 * 60;
        matches!(self.max_ratio_act, 1 | 3)
            && (self.max_ratio_enabled
                || (self.max_seeding_time_enabled && self.max_seeding_time < DAY)
                || (self.max_inactive_seeding_time_enabled && self.max_inactive_seeding_time < DAY))
    }
}

fn default_file_priority() -> i32 {
    1
}

/// Why qBittorrent would drop this category, or `None`. It answers an add
/// with a category name it does not allow as a success and adds the torrent
/// with no category, where Ryokan never finds it again. The rule is
/// qBittorrent's own (`isValidCategoryName`).
pub(crate) fn category_error(category: &str) -> Option<&'static str> {
    let refused = category.starts_with('/')
        || category.ends_with('/')
        || category.contains("//")
        || category.contains('\\');
    refused.then_some(
        "qBittorrent doesn't allow this category: it can't start or end with \"/\", or contain \"//\" or \"\\\"",
    )
}

impl QbitClient {
    pub fn new(base_url: &str, user: &str, pass: &str, category: &str) -> Self {
        let http = Client::builder()
            .cookie_store(true)
            .timeout(Duration::from_secs(10))
            .build()
            .expect("Failed to build HTTP client");

        Self {
            base_url: normalize_base_url(base_url),
            user: user.to_string(),
            pass: pass.to_string(),
            category: category.to_string(),
            http,
            logged_in: Arc::new(Mutex::new(false)),
            login_failed: Arc::new(Mutex::new(None)),
            torrents_cache: Arc::new(Mutex::new(None)),
            torrents_fetch_in_flight: Arc::new(AtomicBool::new(false)),
            torrents_fetch_done: Arc::new(Notify::new()),
            session_wait: SESSION_WAIT,
            link_timeout: torrent_file::LINK_TIMEOUT,
            link_wait: LINK_WAIT,
        }
    }

    /// Shorter waits for a torrent to appear, for a test of the case
    /// where it never does.
    #[cfg(test)]
    pub(crate) fn with_session_wait(mut self, wait: Duration) -> Self {
        self.session_wait = wait;
        self.link_wait = wait;
        self
    }

    /// Wait until qBittorrent holds `info_hash`, for as long as
    /// `session_wait`. True once it does.
    async fn wait_until_in_session(&self, info_hash: &str) -> bool {
        let deadline = tokio::time::Instant::now() + self.session_wait;
        loop {
            if self.has_torrent(info_hash).await {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn invalidate_torrents_cache(&self) {
        *self.torrents_cache.lock().await = None;
    }

    async fn login(&self) -> Result<(), String> {
        let resp = self
            .http
            .post(format!("{}/api/v2/auth/login", self.base_url))
            .form(&[("username", &self.user), ("password", &self.pass)])
            .send()
            .await
            .map_err(|e| format!("qbit login failed: {}", e))?;

        // qBittorrent answers a login with 200 either way (`Ok.` or
        // `Fails.`). 403 is its ban on an address after repeated bad
        // passwords; a 401 / 404 / 5xx is a proxy or another server at
        // this URL. None of those is a login.
        let status = resp.status();
        if !status.is_success() {
            let hint = if status == StatusCode::FORBIDDEN {
                " (qBittorrent blocks an address after repeated failed logins)"
            } else {
                ""
            };
            let err = format!("qbit login failed: HTTP {status}{hint}");
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
                *self.login_failed.lock().await = Some((Instant::now(), err.clone()));
            }
            return Err(err);
        }
        let body = resp.text().await.unwrap_or_default();
        if body == "Fails." {
            let err = "qbit auth failed: invalid credentials".to_string();
            *self.login_failed.lock().await = Some((Instant::now(), err.clone()));
            return Err(err);
        }

        *self.login_failed.lock().await = None;
        *self.logged_in.lock().await = true;
        Ok(())
    }

    async fn ensure_login(&self) -> Result<(), String> {
        let logged_in = *self.logged_in.lock().await;
        if !logged_in {
            let refused = self.login_failed.lock().await.clone();
            if let Some((at, err)) = refused
                && at.elapsed() < LOGIN_FAILURE_HOLD
            {
                return Err(err);
            }
            self.login().await?;
        }
        Ok(())
    }

    async fn do_get(&self, endpoint: &str) -> Result<reqwest::Response, String> {
        self.ensure_login().await?;

        let url = format!("{}{}", self.base_url, endpoint);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("request failed: {}", e))?;

        if resp.status() == StatusCode::FORBIDDEN {
            *self.logged_in.lock().await = false;
            self.login().await?;
            self.http
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("retry failed: {}", e))
        } else {
            Ok(resp)
        }
    }

    async fn do_post_form(
        &self,
        endpoint: &str,
        form: &[(&str, &str)],
    ) -> Result<reqwest::Response, String> {
        self.do_post(endpoint, |req| req.form(form)).await
    }

    /// `with_body` puts the body on the request; it runs again for the
    /// retry after a new login.
    async fn do_post(
        &self,
        endpoint: &str,
        with_body: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder + Send + Sync,
    ) -> Result<reqwest::Response, String> {
        self.ensure_login().await?;

        let url = format!("{}{}", self.base_url, endpoint);
        let resp = with_body(self.http.post(&url))
            .send()
            .await
            .map_err(|e| format!("request failed: {}", e))?;

        if resp.status() == StatusCode::FORBIDDEN {
            *self.logged_in.lock().await = false;
            self.login().await?;
            with_body(self.http.post(&url))
                .send()
                .await
                .map_err(|e| format!("retry failed: {}", e))
        } else {
            Ok(resp)
        }
    }

    /// Set file priority on qBit's 0 / 1 / 6 / 7 scale.
    async fn set_file_priority(
        &self,
        hash: &str,
        file_ids: &[usize],
        priority: i32,
    ) -> Result<(), String> {
        super::check_info_hash(hash)?;
        if file_ids.is_empty() {
            return Ok(());
        }
        let id_str = file_ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("|");
        let prio_str = priority.to_string();
        let form = [
            ("hash", hash),
            ("id", id_str.as_str()),
            ("priority", prio_str.as_str()),
        ];
        let resp = self
            .do_post_form("/api/v2/torrents/filePrio", &form)
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("qbit filePrio failed: {} {}", status, body.trim()));
        }
        Ok(())
    }

    /// Wait for a torrent's metadata and return its files. Callers
    /// outside this impl use [`super::wait_for_files`].
    async fn wait_for_metadata(
        &self,
        hash: &str,
        timeout: Duration,
    ) -> Result<Vec<QbitRawFile>, String> {
        let start = Instant::now();
        let mut delay = Duration::from_millis(500);
        loop {
            match self.get_torrent_files_raw(hash).await {
                Ok(files) if !files.is_empty() => return Ok(files),
                Ok(_) => {}
                Err(e) => {
                    if start.elapsed() >= timeout {
                        return Err(format!(
                            "qbit metadata fetch error after {:?}: {}",
                            timeout, e
                        ));
                    }
                }
            }
            if start.elapsed() >= timeout {
                return Err(format!("qbit metadata fetch timed out after {:?}", timeout));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }

    /// The picker's wait for a fresh add's file list, at most `wait`, and
    /// then every file to priority 0. With no list by then the torrent is
    /// left running with every file wanted; the picker sees no files and
    /// shows its timeout dialog.
    ///
    /// A magnet behind a full download queue (three downloads by default,
    /// stalled ones included) is not started and never fetches its list,
    /// so it is forced past the queue for the wait. Then it goes back
    /// under it, list or no list: what is downloaded is the user's choice
    /// and waits its turn, and a preview nobody comes back to leaves its
    /// torrent in the client.
    async fn skip_files_once_listed(&self, hash: &str, wait: Duration) -> Result<(), String> {
        let mut listed = self.wait_for_metadata(hash, QUEUE_CHECK.min(wait)).await;
        let forced = listed.is_err()
            && self.is_queued(hash).await
            && self.set_force_start(hash, true).await.is_ok();
        if listed.is_err() {
            listed = self.wait_for_metadata(hash, wait).await;
        }
        let skipped = match listed {
            Ok(files) => {
                let all_ids: Vec<usize> = (0..files.len()).collect();
                self.set_file_priority(hash, &all_ids, 0).await
            }
            Err(_) => Ok(()),
        };
        if forced {
            // A failure here ends at the picker's Confirm: `start` puts a
            // torrent back under the queue as well.
            let _ = self.set_force_start(hash, false).await;
        }
        skipped
    }

    /// Whether the torrent waits in qBittorrent's download queue. A
    /// lookup that fails reads as "no".
    async fn is_queued(&self, hash: &str) -> bool {
        self.lookup(hash)
            .await
            .is_some_and(|t| map_qbit_state(&t.state) == DownloadItemState::DownloadingQueued)
    }

    /// Start a torrent whatever the queue holds, or put it back under it.
    async fn set_force_start(&self, hash: &str, forced: bool) -> Result<(), String> {
        super::check_info_hash(hash)?;
        let value = if forced { "true" } else { "false" };
        let form = [("hashes", hash), ("value", value)];
        let resp = self
            .do_post_form("/api/v2/torrents/setForceStart", &form)
            .await?;
        if !resp.status().is_success() {
            return Err(format!("qbit setForceStart failed: {}", resp.status()));
        }
        self.invalidate_torrents_cache().await;
        Ok(())
    }

    /// Whether qBittorrent holds `info_hash` (any category). A lookup
    /// that fails reads as "no", leaving the add to answer for itself.
    async fn has_torrent(&self, info_hash: &str) -> bool {
        self.held_category(info_hash).await.is_some()
    }

    /// The category qBittorrent holds `info_hash` under (empty for
    /// none), or `None` when it does not hold it or the lookup failed.
    async fn held_category(&self, info_hash: &str) -> Option<String> {
        self.lookup(info_hash).await.map(|t| t.category)
    }

    /// The torrent as qBittorrent lists it, in any category, or `None`
    /// when it does not hold it or the lookup failed.
    async fn lookup(&self, info_hash: &str) -> Option<QbitRawTorrent> {
        self.try_lookup(info_hash).await.ok().flatten()
    }

    /// [`lookup`](Self::lookup), with a failed one told from "not here".
    async fn try_lookup(&self, info_hash: &str) -> Result<Option<QbitRawTorrent>, String> {
        let hash_lc = info_hash.to_ascii_lowercase();
        let lookup = format!("/api/v2/torrents/info?hashes={hash_lc}");
        let resp = self.do_get(&lookup).await?;
        if !resp.status().is_success() {
            return Err(format!("qBittorrent returned HTTP {}", resp.status()));
        }
        let found: Vec<QbitRawTorrent> = resp
            .json()
            .await
            .map_err(|e| format!("failed to parse torrents: {e}"))?;
        Ok(found
            .into_iter()
            .find(|t| t.hash.eq_ignore_ascii_case(&hash_lc)))
    }

    /// Whether an add of `info_hash` would find it already there:
    /// `Ok(true)` when qBittorrent holds it where this client lists it
    /// (its own category, or any when it has none), `Ok(false)` when it
    /// does not hold it. Held under another category is an error.
    ///
    /// Ryokan lists its own category only, so a release held under
    /// another one would be "already there" to the add and missing to
    /// everything after: recorded, then marked removed a minute later,
    /// on every search. Unlike the clients that re-label a duplicate,
    /// this one leaves it alone: it may be another app's, and what Ryokan
    /// follows it also removes.
    async fn already_present(&self, info_hash: &str) -> Result<bool, String> {
        match self.held_category(info_hash).await {
            None => Ok(false),
            Some(held) if self.category.is_empty() || held == self.category => Ok(true),
            Some(held) => {
                let under = if held.is_empty() {
                    "with no category".to_string()
                } else {
                    format!("under the category \"{held}\"")
                };
                Err(format!(
                    "This release is already in qBittorrent {under}, where Ryokan does not follow it. \
                     Move it to \"{}\" in qBittorrent or remove it there, then grab again.",
                    self.category
                ))
            }
        }
    }

    /// Every add ends here. Returns the torrent's id in qBittorrent, read
    /// from the release itself where that is possible, else `info_hash`.
    ///
    /// An http(s) link is fetched here and its `.torrent` uploaded, as
    /// Sonarr does. qBittorrent answers a link before it fetches it, so a
    /// link it can't use would read as added, and a magnet behind a
    /// redirect would leave the grab without a hash.
    ///
    /// `options` are more `torrents/add` parameters.
    async fn add(
        &self,
        url: &str,
        info_hash: &str,
        options: &[AddOption],
    ) -> Result<(AddOutcome, String), String> {
        super::check_release_url(url)?;
        // qBittorrent would add it with no category, where Ryokan never
        // finds it again.
        if let Some(e) = category_error(&self.category) {
            return Err(e.to_string());
        }
        let url = url.trim();
        if !info_hash.is_empty() {
            super::check_info_hash(info_hash)?;
            // qBittorrent 4.x answers `Ok.` to a duplicate add too, so the
            // answer can't say whether this call created the torrent, and
            // the file picker's cancel would delete another grab's download
            // with its data. Ask first.
            if self.already_present(info_hash).await? {
                return Ok((AddOutcome::AlreadyPresent, info_hash.to_string()));
            }
        }
        if torrent_file::is_magnet(url) {
            let outcome = self.add_url(url, info_hash, options).await?;
            return Ok((outcome, info_hash.to_string()));
        }
        // An indexer counts every fetch: none for a client that would not
        // let Ryokan in.
        self.ensure_login().await?;
        match torrent_file::fetch_release(url, self.link_timeout).await {
            Ok(FetchedRelease::Torrent(file)) => {
                // A torrent with a v2 hash can be listed under that one, so
                // its v1 hash is not an id to go by.
                let id = if file.v2 {
                    info_hash.to_string()
                } else {
                    file.hash.clone()
                };
                if self.is_a_duplicate(&id, info_hash).await? {
                    return Ok((AddOutcome::AlreadyPresent, id));
                }
                let outcome = self.add_file(url, &file, &id, options).await?;
                Ok((outcome, id))
            }
            Ok(FetchedRelease::Magnet(magnet)) => {
                super::check_release_url(&magnet)?;
                let id = torrent_file::magnet_info_hash(&magnet)
                    .unwrap_or_else(|| info_hash.to_string());
                if self.is_a_duplicate(&id, info_hash).await? {
                    return Ok((AddOutcome::AlreadyPresent, id));
                }
                let outcome = self.add_url(&magnet, &id, options).await?;
                Ok((outcome, id))
            }
            Ok(FetchedRelease::Nzb) => Err(super::link_error(
                "it is an NZB, and qBittorrent takes torrents",
            )),
            // With a hash the indexer does know a torrent here, so the
            // page may be a login that qBittorrent holds the cookie for.
            Ok(FetchedRelease::NoRelease) if info_hash.is_empty() => {
                Err(super::link_error("it is a web page"))
            }
            Ok(FetchedRelease::NoRelease) => {
                self.add_unread_link(url, info_hash, options, "it is a web page")
                    .await
            }
            Err(e @ LinkError::Refused(_)) => Err(super::link_error(&e.to_string())),
            Err(LinkError::TooSlow) => Err(super::link_too_slow(self.link_timeout)),
            Err(e) => {
                self.add_unread_link(url, info_hash, options, &e.to_string())
                    .await
            }
        }
    }

    /// Let qBittorrent fetch a link whose torrent Ryokan could not give it
    /// (`why`): it may hold the site's cookie or reach a host Ryokan can't.
    /// Added only once a torrent turns up, since its answer comes before
    /// the fetch. The wait ends early when its log says that the link failed
    /// (5.0 and later).
    async fn add_unread_link(
        &self,
        url: &str,
        info_hash: &str,
        options: &[AddOption],
        why: &str,
    ) -> Result<(AddOutcome, String), String> {
        let listed = || async {
            let items = self.list_scoped_uncached().await?;
            Ok::<HashSet<String>, String>(items.into_iter().map(|t| t.hash).collect())
        };
        let before = if info_hash.is_empty() {
            listed().await?
        } else {
            HashSet::new()
        };
        let logged = self.last_warning().await;
        let outcome = self.add_url(url, info_hash, options).await?;
        if outcome == AddOutcome::AlreadyPresent {
            return Ok((outcome, info_hash.to_string()));
        }
        let deadline = tokio::time::Instant::now() + self.link_wait;
        loop {
            // Asked before the look below, which is then the last one.
            let failed = match logged {
                Some(id) => self.warned_of(url, id).await,
                None => false,
            };
            let arrived = if info_hash.is_empty() {
                // A new torrent shows that something came. Whether it is
                // this release's can't be told (another add may be
                // running), so its hash is not given as the id.
                listed()
                    .await
                    .is_ok_and(|now| now.iter().any(|hash| !before.contains(hash)))
            } else {
                self.has_torrent(info_hash).await
            };
            if arrived {
                self.invalidate_torrents_cache().await;
                return Ok((outcome, info_hash.to_string()));
            }
            if failed {
                return Err(super::link_error(&format!(
                    "{why}, and qBittorrent could not use the link either (its log says why)"
                )));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(super::link_error(&format!(
                    "{why}, and qBittorrent did not get it from the link within {} seconds",
                    self.link_wait.as_secs()
                )));
            }
            tokio::time::sleep(Duration::from_secs(1).min(self.link_wait)).await;
        }
    }

    /// The warnings and errors in qBittorrent's log after the entry `after`,
    /// oldest first. `None` when the log can't be read.
    async fn warnings(&self, after: i64) -> Option<Vec<QbitLogEntry>> {
        let log = format!("/api/v2/log/main?normal=false&info=false&last_known_id={after}");
        let resp = self.do_get(&log).await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        resp.json().await.ok()
    }

    /// The id of the last warning in qBittorrent's log, -1 when it has none.
    async fn last_warning(&self) -> Option<i64> {
        let warnings = self.warnings(-1).await?;
        Some(warnings.iter().map(|entry| entry.id).max().unwrap_or(-1))
    }

    /// Whether qBittorrent has logged a warning about `link` after the entry
    /// `after`: it could not fetch it, or found no torrent there. In the
    /// user's language, but with the link as it was given. A torrent that is
    /// there already is no warning.
    async fn warned_of(&self, link: &str, after: i64) -> bool {
        self.warnings(after)
            .await
            .is_some_and(|new| new.iter().any(|entry| names_link(&entry.message, link)))
    }

    /// [`already_present`](Self::already_present) for the hash a link
    /// turned out to hold, unless it is the caller's, already asked about.
    async fn is_a_duplicate(&self, hash: &str, asked: &str) -> Result<bool, String> {
        if hash.is_empty() || hash.eq_ignore_ascii_case(asked) {
            return Ok(false);
        }
        self.already_present(hash).await
    }

    /// Give qBittorrent a magnet, or a link to fetch itself.
    async fn add_url(
        &self,
        url: &str,
        info_hash: &str,
        options: &[AddOption],
    ) -> Result<AddOutcome, String> {
        let mut form = vec![
            ("urls", url),
            ("category", self.category.as_str()),
            ("contentLayout", CONTENT_LAYOUT),
        ];
        form.extend_from_slice(&START);
        form.extend_from_slice(options);
        let resp = self.do_post_form("/api/v2/torrents/add", &form).await?;
        self.add_answer(resp, url, info_hash).await
    }

    /// Upload a `.torrent` that was fetched from `url`.
    async fn add_file(
        &self,
        url: &str,
        file: &TorrentFile,
        info_hash: &str,
        options: &[AddOption],
    ) -> Result<AddOutcome, String> {
        use reqwest::multipart::{Form, Part};
        let resp = self
            .do_post("/api/v2/torrents/add", |req| {
                let part = Part::bytes(file.bytes.clone()).file_name("release.torrent");
                let form = Form::new()
                    .part("torrents", part)
                    .text("category", self.category.clone())
                    .text("contentLayout", CONTENT_LAYOUT);
                let form = START
                    .iter()
                    .chain(options)
                    .fold(form, |form, &(name, value)| form.text(name, value));
                // Up to 10 MB, to a seedbox perhaps.
                req.multipart(form).timeout(UPLOAD_TIMEOUT)
            })
            .await?;
        // A proxy in front of qBittorrent can refuse a large upload
        // (nginx: over 1 MB by default). The link is short.
        if resp.status() == StatusCode::PAYLOAD_TOO_LARGE {
            let why = "the server in front of qBittorrent refused the file as too large";
            return Ok(self.add_unread_link(url, info_hash, options, why).await?.0);
        }
        self.add_answer(resp, url, info_hash).await
    }

    /// Read the answer to a `torrents/add`.
    async fn add_answer(
        &self,
        resp: reqwest::Response,
        url: &str,
        info_hash: &str,
    ) -> Result<AddOutcome, String> {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();

        // `200 "Fails."` (checked on 5.1.4) or 409 (5.3), both for a
        // release qBittorrent can't use and for a duplicate already in the
        // session (one that arrived between the check before the add and
        // the add). Look the hash up: present is `AlreadyPresent`, missing
        // is a real rejection.
        if body.trim() == "Fails." || status == StatusCode::CONFLICT {
            if !info_hash.is_empty() && self.already_present(info_hash).await? {
                return Ok(AddOutcome::AlreadyPresent);
            }
            return Err(format!(
                "qbit add rejected url={}: qBit returned '{}'",
                crate::services::sanitize::redact_url(url),
                body.trim()
            ));
        }
        if !status.is_success() {
            return Err(format!("qbit add failed (HTTP {status}): {body}"));
        }
        self.invalidate_torrents_cache().await;
        Ok(AddOutcome::Added)
    }

    /// `/torrents/files`. qBit 5.x answers 404 `"Not Found"` while the
    /// torrent is still fetching metadata, read here as an empty list so
    /// the wait loops keep polling.
    ///
    /// 404 is also the answer for a hash the session doesn't hold, so a
    /// torrent removed a moment ago reads as empty too. That stays `Ok`
    /// on purpose: the import fails and blocklists a grab whose file
    /// list errored, and a vanished torrent is for the next listing to
    /// mark removed. (An empty list from a torrent client is never a
    /// finished job; post-processing walks a folder for usenet only.)
    async fn get_torrent_files_raw(&self, hash: &str) -> Result<Vec<QbitRawFile>, String> {
        super::check_info_hash(hash)?;
        let endpoint = format!("/api/v2/torrents/files?hash={}", hash);
        let resp = self.do_get(&endpoint).await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "qbit torrent files fetch failed: {} {}",
                status,
                body.trim()
            ));
        }
        let files: Vec<QbitRawFile> = resp
            .json()
            .await
            .map_err(|e| format!("failed to parse torrent files: {}", e))?;
        Ok(files)
    }

    async fn list_scoped_uncached(&self) -> Result<Vec<DownloadItem>, String> {
        let endpoint = if self.category.is_empty() {
            "/api/v2/torrents/info".to_string()
        } else {
            // Encoded: unencoded, `Anime & Co+1#x` asks for category
            // `Anime`, another category's torrents.
            format!(
                "/api/v2/torrents/info?category={}",
                urlencoding::encode(&self.category)
            )
        };

        let resp = self.do_get(&endpoint).await?;
        let raw: Vec<QbitRawTorrent> = resp
            .json()
            .await
            .map_err(|e| format!("failed to parse torrents: {}", e))?;

        // qBittorrent answers a category with its subcategories too. A
        // torrent the user filed in one (`anime/keep`) left Ryokan's
        // category like any other move, and what is listed here Ryokan
        // also removes, files included.
        let subcategories = format!("{}/", self.category);
        Ok(raw
            .into_iter()
            .filter(|t| self.category.is_empty() || !t.category.starts_with(&subcategories))
            .map(to_download_item)
            .collect())
    }
}

#[async_trait]
impl DownloadClient for QbitClient {
    async fn test(&self) -> Result<String, String> {
        // Always ask: a remembered refusal would report a password fixed
        // on qBittorrent's side, or a lifted ban, as still failing.
        *self.login_failed.lock().await = None;
        let resp = self.do_get("/api/v2/app/version").await?;
        // An error page's body is not a version: a 500, a proxy's 401 or
        // another web app would show as "Connected: <its text>".
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("qBittorrent returned HTTP {status}"));
        }
        let version = resp.text().await.unwrap_or_default();
        let version = version.trim();
        if version.is_empty() || version.len() > 64 || version.contains('<') {
            return Err(
                "the server answered, but not like qBittorrent's Web API; check the URL".into(),
            );
        }
        // A warning and not an error, which reads as "Unreachable" on the
        // pill.
        let warning = category_error(&self.category).map(str::to_string);
        Ok(super::with_test_warnings(
            version.to_string(),
            warning.as_slice(),
        ))
    }

    /// Not an error of [`test`](Self::test): the upgrade sweep and Wanted
    /// ask that before they search, and a limit that is met late (or
    /// overridden on the category) works.
    async fn settings_warning(&self) -> Option<String> {
        let resp = self.do_get("/api/v2/app/preferences").await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let limits: QbitSeedingLimits = resp.json().await.ok()?;
        limits.can_outrun_the_import().then(|| {
            "qBittorrent is set to remove torrents that reach a seeding limit, which can happen \
             before Ryokan has imported them. In qBittorrent's options, under BitTorrent > \
             Seeding Limits, choose to stop the torrent instead."
                .to_string()
        })
    }

    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        Ok(self.add(url, info_hash, &[]).await?.0)
    }

    /// The id is the hash read from the release, so a grab whose indexer
    /// gave no hash is still found by it.
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        self.add(url, info_hash, &[]).await
    }

    /// The file picker's add. A stopped torrent on qBit 5.x never
    /// publishes its file list, so instead: add running, wait up to 10 s
    /// for metadata, then set every file to priority 0. The torrent stays
    /// running; the picker's `resume` is harmless here.
    ///
    /// On a metadata timeout the torrent is left running with every file
    /// wanted. The picker waits on, and stops it when its files come
    /// (`handlers::grab::stop_until_confirmed`), or offers a grab with
    /// defaults.
    async fn add_torrent_paused(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        super::check_release_url(url)?;
        if !info_hash.is_empty() {
            super::check_info_hash(info_hash)?;
        }
        if info_hash.is_empty() {
            return Err("qBit paused add requires a pre-computed info hash".into());
        }
        let hash_lc = info_hash.to_ascii_lowercase();

        let outcome = self.add_torrent(url, &hash_lc).await?;

        // Leave an existing torrent's priorities alone: skipping every
        // file would wipe an earlier grab's selection.
        if outcome == AddOutcome::AlreadyPresent {
            return Ok(outcome);
        }

        // A fresh add can land stopped, which fetches no metadata.
        let _ = self.resume(&hash_lc).await;

        self.skip_files_once_listed(&hash_lc, METADATA_WAIT).await?;

        Ok(outcome)
    }

    /// Add running (a torrent added stopped on qBit 5.x never publishes
    /// its file list) but to be stopped once the list is in
    /// ([`STOP_AT_FILE_LIST`]), run `pick`, skip the rest, start it.
    ///
    /// The add answers before a `.torrent` link is even fetched, which
    /// qBittorrent allows 30 s, and a magnet's list waits on peers. Past
    /// [`METADATA_WAIT`] the answer is `AwaitingFiles`: the torrent stops
    /// at its file list with nothing downloaded, for the caller to narrow
    /// and start.
    ///
    /// A file already at priority 0 in a torrent that was there means an
    /// earlier grab narrowed it: then only the new picks go from skip to
    /// normal, and files already wanted are left alone. In a fresh add it
    /// is qBittorrent's own doing (its "Excluded file names").
    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        info_hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        super::check_release_url(url)?;
        if info_hash.is_empty() {
            return Err("selective download requires a known info hash".into());
        }
        let hash_lc = info_hash.to_ascii_lowercase();

        let (outcome, id) = self.add(url, &hash_lc, &STOP_AT_FILE_LIST).await?;
        // Waited for under the wrong hash, it would stay stopped for good.
        // The caller asks for the right one (`grab_narrowing::add`).
        if !id.eq_ignore_ascii_case(&hash_lc) {
            return Err(format!(
                "the release's torrent has the hash {id}, not the {hash_lc} its indexer gave"
            ));
        }
        // One that was there and sits stopped without its file list
        // fetches it only once started.
        if outcome == AddOutcome::AlreadyPresent
            && self.get_torrent_files_raw(&hash_lc).await?.is_empty()
        {
            self.resume(&hash_lc).await?;
        }

        let Ok(files) = self.wait_for_metadata(&hash_lc, METADATA_WAIT).await else {
            return Ok(SelectiveOutcome::AwaitingFiles);
        };

        let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
        let keep = pick(&names);

        let new_keep_ids = match keep {
            Some(ids) if !ids.is_empty() && ids.len() < files.len() => ids,
            _ => {
                self.resume(&hash_lc).await?;
                return Ok(SelectiveOutcome::FullDownload);
            }
        };

        let already_narrowed =
            outcome == AddOutcome::AlreadyPresent && files.iter().any(|f| f.priority == 0);

        if already_narrowed {
            let to_bump: Vec<usize> = new_keep_ids
                .iter()
                .copied()
                .filter(|&i| files.get(i).map(|f| f.priority == 0).unwrap_or(false))
                .collect();
            if !to_bump.is_empty() {
                self.set_file_priority(&hash_lc, &to_bump, 1).await?;
            }
        } else {
            let skip_ids: Vec<usize> = (0..files.len())
                .filter(|i| !new_keep_ids.contains(i))
                .collect();
            self.set_file_priority(&hash_lc, &skip_ids, 0).await?;
            self.set_file_priority(&hash_lc, &new_keep_ids, 1).await?;
        }
        self.resume(&hash_lc).await?;
        Ok(SelectiveOutcome::Filtered(new_keep_ids))
    }

    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        {
            let guard = self.torrents_cache.lock().await;
            if let Some((stamped, torrents)) = guard.as_ref()
                && stamped.elapsed() < TORRENTS_CACHE_TTL
            {
                return Ok(torrents.clone());
            }
        }

        // Register for the wake-up before the compare-and-swap, or a fast
        // fetcher can finish and notify in between and this caller hangs.
        let notified = self.torrents_fetch_done.notified();
        tokio::pin!(notified);

        let is_fetcher = self
            .torrents_fetch_in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok();

        if !is_fetcher {
            notified.as_mut().await;
            {
                let guard = self.torrents_cache.lock().await;
                if let Some((stamped, torrents)) = guard.as_ref()
                    && stamped.elapsed() < TORRENTS_CACHE_TTL
                {
                    return Ok(torrents.clone());
                }
            }
            // The fetcher failed: fetch directly rather than return
            // nothing.
            return self.list_scoped_uncached().await;
        }

        // Clears the flag and wakes waiters on drop, a panic included.
        let _flight_guard = FetchFlightGuard {
            flag: &self.torrents_fetch_in_flight,
            notify: &self.torrents_fetch_done,
        };

        let result = self.list_scoped_uncached().await;
        if let Ok(ref torrents) = result {
            let mut guard = self.torrents_cache.lock().await;
            *guard = Some((Instant::now(), torrents.clone()));
        }
        result
    }

    /// No category, and not through the cache `list_scoped` answers from.
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        let resp = self.do_get("/api/v2/torrents/info").await?;
        let raw: Vec<QbitRawTorrent> = resp
            .json()
            .await
            .map_err(|e| format!("failed to parse torrents: {e}"))?;
        Ok(raw.into_iter().map(to_download_item).collect())
    }

    async fn held(&self, info_hash: &str) -> Result<Option<DownloadItem>, String> {
        super::check_info_hash(info_hash)?;
        Ok(self.try_lookup(info_hash).await?.map(to_download_item))
    }

    async fn is_listed(&self, item: &DownloadItem) -> Result<bool, String> {
        Ok(self.category.is_empty() || item.category == self.category)
    }

    async fn get_files(&self, info_hash: &str) -> Result<Vec<DownloadFile>, String> {
        super::check_info_hash(info_hash)?;
        let raw = self.get_torrent_files_raw(info_hash).await?;
        Ok(raw
            .into_iter()
            .map(|f| DownloadFile {
                name: f.name,
                size: f.size,
                progress: f.progress,
                wanted: f.priority != 0,
            })
            .collect())
    }

    /// qBit 5.x renamed `/torrents/pause` to `/torrents/stop`: the new
    /// name first, then the old.
    async fn pause(&self, info_hash: &str) -> Result<(), String> {
        if info_hash.is_empty() {
            return Ok(());
        }
        super::check_info_hash(info_hash)?;
        let form = [("hashes", info_hash)];
        let resp = self.do_post_form("/api/v2/torrents/stop", &form).await?;
        if resp.status().is_success() {
            self.invalidate_torrents_cache().await;
            return Ok(());
        }
        let resp = self.do_post_form("/api/v2/torrents/pause", &form).await?;
        if resp.status().is_success() {
            self.invalidate_torrents_cache().await;
            return Ok(());
        }
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(format!("qbit pause failed: {} {}", status, body.trim()))
    }

    /// qBit 5.x renamed `/torrents/resume` to `/torrents/start`.
    async fn resume(&self, info_hash: &str) -> Result<(), String> {
        if info_hash.is_empty() {
            return Ok(());
        }
        super::check_info_hash(info_hash)?;
        let form = [("hashes", info_hash)];
        let resp = self.do_post_form("/api/v2/torrents/start", &form).await?;
        if resp.status().is_success() {
            self.invalidate_torrents_cache().await;
            return Ok(());
        }
        let resp = self.do_post_form("/api/v2/torrents/resume", &form).await?;
        if resp.status().is_success() {
            self.invalidate_torrents_cache().await;
            return Ok(());
        }
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(format!("qbit resume failed: {} {}", status, body.trim()))
    }

    async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), String> {
        if info_hash.is_empty() {
            return Ok(());
        }
        super::check_info_hash(info_hash)?;
        let delete_str = if delete_files { "true" } else { "false" };
        let form = [("hashes", info_hash), ("deleteFiles", delete_str)];
        let resp = self.do_post_form("/api/v2/torrents/delete", &form).await?;
        if !resp.status().is_success() {
            return Err("Failed to delete torrent".into());
        }
        self.invalidate_torrents_cache().await;
        Ok(())
    }

    async fn set_file_wanted(
        &self,
        info_hash: &str,
        files: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        let priority = if wanted { 1 } else { 0 };
        self.set_file_priority(info_hash, files, priority).await
    }

    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }

    /// `POST /torrents/setShareLimits`. Per the Web API docs `-2` = the
    /// global limit, `-1` = no limit, anything else the torrent's own.
    ///
    /// A `None` field and the untracked `inactiveSeedingTimeLimit` go as
    /// `-2`, keeping the user's global limits. Don't send `-1` there: it
    /// switched off the global seeding-time and inactivity limits on
    /// every grab from a ratio-only indexer.
    async fn set_seed_rules(&self, info_hash: &str, rules: super::SeedRules) -> Result<(), String> {
        if info_hash.is_empty() {
            return Ok(());
        }
        super::check_info_hash(info_hash)?;
        // A fresh add may not be in the session yet (the add is queued),
        // and `setShareLimits` for a hash the session doesn't hold
        // answers 200 and changes nothing. Seen on qBittorrent 5.3.0.
        if !self.wait_until_in_session(info_hash).await {
            return Err(format!(
                "qbit: the torrent was not in the session after {:?}, so its seed limits were not set",
                self.session_wait
            ));
        }
        let ratio = rules
            .ratio
            .map(|r| r.to_string())
            .unwrap_or_else(|| "-2".to_string());
        let seeding_time = rules
            .time_minutes
            .map(|m| m.to_string())
            .unwrap_or_else(|| "-2".to_string());
        // qBittorrent 5.3 (Web API 2.16) answers 400 "Missing required
        // parameters: shareLimitAction, shareLimitsMode" without the last
        // two. `Default` keeps the client's own choices (what to do at
        // the limit, and whether any or every limit must be reached) and
        // is what `torrents/info` reports for an untouched torrent. Older
        // builds ignore both.
        let form = [
            ("hashes", info_hash),
            ("ratioLimit", ratio.as_str()),
            ("seedingTimeLimit", seeding_time.as_str()),
            ("inactiveSeedingTimeLimit", "-2"),
            ("shareLimitAction", "Default"),
            ("shareLimitsMode", "Default"),
        ];
        let resp = self
            .do_post_form("/api/v2/torrents/setShareLimits", &form)
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "qbit setShareLimits failed: {} {}",
                status,
                body.trim()
            ));
        }
        // The cached list says whether the old limits were met.
        self.invalidate_torrents_cache().await;
        Ok(())
    }
}

fn to_download_item(raw: QbitRawTorrent) -> DownloadItem {
    let state_kind = map_qbit_state(&raw.state);
    let seeding_done = qbit_seeding_done(&raw, crate::services::datetime::now_unix());
    DownloadItem {
        hash: raw.hash,
        name: raw.name,
        size: raw.size,
        progress: raw.progress,
        dlspeed: raw.dlspeed,
        state: raw.state,
        category: raw.category,
        eta: raw.eta,
        save_path: raw.save_path,
        content_path: raw.content_path,
        state_kind,
        seeding_done,
    }
}

/// qBit stops a torrent itself at a share limit (its "remove" actions
/// make it vanish instead). A stopped, complete torrent at or past an
/// effective limit is done seeding; one below every limit was paused by
/// hand. Sonarr's `HasReachedSeedLimit`.
fn qbit_seeding_done(raw: &QbitRawTorrent, now_unix: i64) -> bool {
    if !matches!(raw.state.as_str(), "pausedUP" | "stoppedUP") {
        return false;
    }
    let ratio_met = raw.max_ratio >= 0.0 && raw.ratio >= raw.max_ratio;
    let time_met = raw.max_seeding_time >= 0 && raw.seeding_time >= raw.max_seeding_time * 60;
    // A torrent paused by hand that then sits idle past the inactivity
    // limit reads as done. qBit would usually have stopped it first, and
    // the library keeps its own copy either way.
    let inactive_met = raw.max_inactive_seeding_time >= 0
        && raw.last_activity > 0
        && now_unix - raw.last_activity >= raw.max_inactive_seeding_time * 60;
    ratio_met || time_met || inactive_met
}

/// qBit's state strings in the shared vocabulary.
fn map_qbit_state(state: &str) -> DownloadItemState {
    use DownloadItemState::*;
    match state {
        "downloading" | "forcedDL" => Downloading,
        "stalledDL" => DownloadingStalled,
        "queuedDL" => DownloadingQueued,
        "checkingDL" => CheckingDownload,
        "uploading" | "forcedUP" => Seeding,
        "stalledUP" => SeedingStalled,
        "queuedUP" => SeedingQueued,
        "checkingUP" => CheckingSeed,
        "pausedDL" | "stoppedDL" => Paused,
        "pausedUP" | "stoppedUP" => PausedComplete,
        // Not failures (Sonarr warns on both): a failed download is
        // blocklisted and deleted with its data. A full or read-only disk
        // puts every active torrent in `error` at once, an unmounted
        // download path in `missingFiles`, and both resume once fixed.
        "error" | "missingFiles" => Warning,
        // `metaDL`, `allocating`, `moving`, `unknown` and any future
        // state: in progress, never complete or failed.
        _ => Downloading,
    }
}

fn normalize_base_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return trimmed.to_string();
    }

    let lower = trimmed.to_ascii_lowercase();
    // A bare host gets HTTP on loopback or a private address, else
    // HTTPS. 172.16.0.0/12 is listed octet by octet: a `172.2` prefix
    // would also match public 172.2.x.x and 172.200 to 172.255.
    let is_local = lower.starts_with("localhost")
        || lower.starts_with("127.")
        || lower.starts_with("10.")
        || lower.starts_with("192.168.")
        || lower.starts_with("172.16.")
        || lower.starts_with("172.17.")
        || lower.starts_with("172.18.")
        || lower.starts_with("172.19.")
        || lower.starts_with("172.20.")
        || lower.starts_with("172.21.")
        || lower.starts_with("172.22.")
        || lower.starts_with("172.23.")
        || lower.starts_with("172.24.")
        || lower.starts_with("172.25.")
        || lower.starts_with("172.26.")
        || lower.starts_with("172.27.")
        || lower.starts_with("172.28.")
        || lower.starts_with("172.29.")
        || lower.starts_with("172.30.")
        || lower.starts_with("172.31.");

    if is_local {
        format!("http://{}", trimmed)
    } else {
        format!("https://{}", trimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_base_url_preserves_scheme() {
        assert_eq!(normalize_base_url("http://foo:8080"), "http://foo:8080");
        assert_eq!(normalize_base_url("https://foo"), "https://foo");
    }

    #[test]
    fn normalize_base_url_adds_http_for_local() {
        assert_eq!(
            normalize_base_url("localhost:8080"),
            "http://localhost:8080"
        );
        assert_eq!(
            normalize_base_url("127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_base_url("192.168.1.2:8080"),
            "http://192.168.1.2:8080"
        );
    }

    #[test]
    fn normalize_base_url_adds_https_for_remote() {
        assert_eq!(
            normalize_base_url("seedbox.example.com"),
            "https://seedbox.example.com"
        );
    }

    #[test]
    fn normalize_base_url_rfc1918_full_172_range() {
        // All of 172.16 to 172.31 is private.
        for octet in 16..=31 {
            let host = format!("172.{octet}.0.1:8080");
            assert_eq!(
                normalize_base_url(&host),
                format!("http://{host}"),
                "172.{octet}.x.x should be treated as local"
            );
        }
    }

    #[test]
    fn normalize_base_url_public_172_2_is_not_local() {
        assert_eq!(
            normalize_base_url("172.2.3.4:8080"),
            "https://172.2.3.4:8080"
        );
    }

    #[test]
    fn normalize_base_url_trims_trailing_slash() {
        assert_eq!(normalize_base_url("http://foo:8080/"), "http://foo:8080");
    }

    #[test]
    fn qbit_state_maps_all_seeding_variants_to_complete() {
        assert!(map_qbit_state("uploading").is_complete());
        assert!(map_qbit_state("stalledUP").is_complete());
        assert!(map_qbit_state("queuedUP").is_complete());
        assert!(map_qbit_state("forcedUP").is_complete());
        assert!(map_qbit_state("checkingUP").is_complete());
        assert!(map_qbit_state("pausedUP").is_complete());
        assert!(map_qbit_state("stoppedUP").is_complete());
    }

    #[test]
    fn qbit_state_maps_download_variants_to_incomplete() {
        assert!(!map_qbit_state("downloading").is_complete());
        assert!(!map_qbit_state("stalledDL").is_complete());
        assert!(!map_qbit_state("queuedDL").is_complete());
        assert!(!map_qbit_state("checkingDL").is_complete());
        assert!(!map_qbit_state("pausedDL").is_complete());
    }

    #[test]
    fn qbit_state_maps_error_states() {
        for state in ["error", "missingFiles"] {
            assert_eq!(map_qbit_state(state), DownloadItemState::Warning, "{state}");
        }
    }

    #[test]
    fn qbit_state_unknown_falls_back_to_downloading() {
        assert_eq!(
            map_qbit_state("someFutureState"),
            DownloadItemState::Downloading
        );
    }

    /// Live smoke against qBittorrent at `http://localhost:8080`, user
    /// `admin` (the linuxserver image prints a generated password on
    /// first start, hence `QBIT_PASS`):
    ///
    ///     RYOKAN_QBIT_E2E=1 QBIT_PASS=<pw> cargo test \
    ///       qbittorrent::tests::live_smoke -- --ignored --nocapture
    ///
    /// Covers test, add, the category round-trip, duplicate add,
    /// pause / resume, get_files and delete.
    #[tokio::test]
    #[ignore = "requires live qBittorrent at localhost:8080"]
    async fn live_smoke() {
        if std::env::var("RYOKAN_QBIT_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_QBIT_E2E=1 to run against localhost:8080)");
            return;
        }
        let pass = std::env::var("QBIT_PASS").unwrap_or_else(|_| "adminadmin".to_string());

        let client = QbitClient::new("http://localhost:8080", "admin", &pass, "ryokan-e2e");

        let version = client.test().await.expect("test() failed");
        eprintln!("qBittorrent version: {version}");

        let magnet = "magnet:?xt=urn:btih:7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d&dn=sintel&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce";
        let info_hash = "7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d";

        let _ = client.delete(info_hash, false).await;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let outcome = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("add_torrent() failed");
        eprintln!("add_torrent outcome: {outcome:?}");
        // Either, in case a prior run left the torrent behind.
        assert!(matches!(
            outcome,
            AddOutcome::Added | AddOutcome::AlreadyPresent
        ));

        tokio::time::sleep(Duration::from_millis(1500)).await;
        let list = client.list_scoped().await.expect("list_scoped() failed");
        eprintln!("scoped torrents: {}", list.len());
        let found = list
            .iter()
            .find(|t| t.hash.eq_ignore_ascii_case(info_hash))
            .expect("added torrent must appear in list_scoped");
        assert_eq!(
            found.category, "ryokan-e2e",
            "qBit category should round-trip as DownloadItem.category"
        );

        // A duplicate add must succeed, not fail on qBit 5.x's "Fails.".
        let dup_outcome = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("duplicate add_torrent() should succeed");
        assert!(matches!(
            dup_outcome,
            AddOutcome::Added | AddOutcome::AlreadyPresent
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        let still_there = client
            .list_scoped()
            .await
            .expect("list_scoped() after re-add failed")
            .iter()
            .any(|t| t.hash.eq_ignore_ascii_case(info_hash));
        assert!(
            still_there,
            "torrent must still be present after duplicate-add attempt"
        );

        client.pause(info_hash).await.expect("pause() failed");
        tokio::time::sleep(Duration::from_millis(500)).await;
        client.resume(info_hash).await.expect("resume() failed");

        let _files = client
            .get_files(info_hash)
            .await
            .expect("get_files() failed");

        client
            .delete(info_hash, false)
            .await
            .expect("delete() failed");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after = client
            .list_scoped()
            .await
            .expect("list_scoped() post-delete failed");
        assert!(
            !after.iter().any(|t| t.hash.eq_ignore_ascii_case(info_hash)),
            "torrent must not survive delete"
        );
        eprintln!("smoke passed");
    }

    /// Live smoke for `add_torrent_with_file_filter`, with a synthetic
    /// `.torrent` (from `transmission-create`) uploaded so metadata is
    /// there at once:
    /// * C1: narrowing returns `Filtered` and skips every other file.
    /// * C2: a re-narrow with a wider pick adds files and skips none.
    ///
    ///     RYOKAN_QBIT_E2E=1 QBIT_PASS=<pw> cargo test \
    ///       qbittorrent::tests::live_smoke_narrowed -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live qBittorrent at localhost:8080 + transmission-create"]
    async fn live_smoke_narrowed() {
        if std::env::var("RYOKAN_QBIT_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_QBIT_E2E=1 to run against localhost:8080)");
            return;
        }
        let Some((_tmp_guard, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let pass = std::env::var("QBIT_PASS").unwrap_or_else(|_| "adminadmin".to_string());
        let base_url = "http://localhost:8080";
        let category = "ryokan-e2e-narrow";

        let info_hash = super::super::test_helpers::upload_torrent_file_qbit(
            base_url,
            "admin",
            &pass,
            category,
            &torrent_path,
        )
        .await;
        eprintln!("uploaded testpack hash={info_hash}");

        let client = QbitClient::new(base_url, "admin", &pass, category);

        let files = client
            .get_files(&info_hash)
            .await
            .expect("get_files should return metadata immediately after file upload");
        assert_eq!(
            files.len(),
            7,
            "synthetic testpack should have 7 files (5 episodes + sample + readme), got {}",
            files.len()
        );
        assert!(
            files.iter().all(|f| f.wanted),
            "all files should start wanted=true before narrow"
        );

        // --- C1: narrow to episode files only ---
        let episode_indices: Vec<usize> = files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| f.name.contains("episode_").then_some(i))
            .collect();
        assert_eq!(episode_indices.len(), 5, "expected 5 episode files");

        let expected_episode_indices = episode_indices.clone();
        let magnet = format!("magnet:?xt=urn:btih:{info_hash}");
        let outcome = client
            .add_torrent_with_file_filter(&magnet, &info_hash, &mut |_names| {
                Some(expected_episode_indices.clone())
            })
            .await
            .expect("add_torrent_with_file_filter C1 failed");

        match outcome {
            SelectiveOutcome::Filtered(kept) => {
                let mut sorted_kept = kept.clone();
                sorted_kept.sort_unstable();
                let mut sorted_expected = episode_indices.clone();
                sorted_expected.sort_unstable();
                assert_eq!(
                    sorted_kept, sorted_expected,
                    "C1 Filtered(kept) should equal the pick indices"
                );
            }
            other => panic!("C1 expected Filtered narrow, got {other:?}"),
        }

        let files_after_c1 = client
            .get_files(&info_hash)
            .await
            .expect("get_files after C1 failed");
        for (i, f) in files_after_c1.iter().enumerate() {
            let should_be_wanted = episode_indices.contains(&i);
            assert_eq!(
                f.wanted, should_be_wanted,
                "C1 post-narrow: file [{i}] ({}) wanted={} expected={}",
                f.name, f.wanted, should_be_wanted
            );
        }
        eprintln!("C1 narrowing verified (5 episodes wanted, sample+readme skipped)");

        // --- C2: re-narrow with expanded pick (add sample.mkv) ---
        let expanded_indices: Vec<usize> = files_after_c1
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                (f.name.contains("episode_") || f.name.contains("sample")).then_some(i)
            })
            .collect();
        assert_eq!(
            expanded_indices.len(),
            6,
            "expected 6 files in expanded pick (5 episodes + sample)"
        );

        let expected_expanded = expanded_indices.clone();
        let outcome2 = client
            .add_torrent_with_file_filter(&magnet, &info_hash, &mut |_names| {
                Some(expected_expanded.clone())
            })
            .await
            .expect("add_torrent_with_file_filter C2 failed");

        match outcome2 {
            SelectiveOutcome::Filtered(_) => {}
            other => panic!("C2 expected Filtered re-narrow, got {other:?}"),
        }

        let files_after_c2 = client
            .get_files(&info_hash)
            .await
            .expect("get_files after C2 failed");
        for (i, f) in files_after_c2.iter().enumerate() {
            let should_be_wanted = expanded_indices.contains(&i);
            assert_eq!(
                f.wanted, should_be_wanted,
                "C2 post-renarrow: file [{i}] ({}) wanted={} expected={}",
                f.name, f.wanted, should_be_wanted
            );
        }
        eprintln!("C2 re-narrow verified (sample now wanted, readme still skipped)");

        // --- A7: delete with delete_files=true removes torrent + files ---
        client
            .delete(&info_hash, true)
            .await
            .expect("delete(hash, true) failed");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let after = client
            .list_scoped()
            .await
            .expect("list_scoped after delete(true) failed");
        assert!(
            !after
                .iter()
                .any(|t| t.hash.eq_ignore_ascii_case(&info_hash)),
            "A7: torrent must not survive delete(_, true)"
        );
        eprintln!("A7 delete(true) verified — torrent gone from list_scoped");
        eprintln!("narrowed-smoke passed");
    }

    /// Live smoke (B2): a torrent under another category stays out of
    /// `list_scoped`.
    ///
    ///     RYOKAN_QBIT_E2E=1 QBIT_PASS=<pw> cargo test \
    ///       qbittorrent::tests::live_smoke_scoped_exclusion -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live qBittorrent at localhost:8080 + transmission-create"]
    async fn live_smoke_scoped_exclusion() {
        if std::env::var("RYOKAN_QBIT_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_QBIT_E2E=1 to run against localhost:8080)");
            return;
        }
        let Some((_tmp1, torrent1)) =
            super::super::test_helpers::build_named_torrent("ryokan-scoped-test")
        else {
            return;
        };
        let Some((_tmp2, torrent2)) =
            super::super::test_helpers::build_named_torrent("other-tool-test")
        else {
            return;
        };
        let pass = std::env::var("QBIT_PASS").unwrap_or_else(|_| "adminadmin".to_string());
        let base_url = "http://localhost:8080";
        let ryokan_category = "ryokan-e2e-scope";
        let foreign_category = "other-tool-scope";

        let ryokan_hash = super::super::test_helpers::upload_torrent_file_qbit(
            base_url,
            "admin",
            &pass,
            ryokan_category,
            &torrent1,
        )
        .await;
        let foreign_hash = super::super::test_helpers::upload_torrent_file_qbit(
            base_url,
            "admin",
            &pass,
            foreign_category,
            &torrent2,
        )
        .await;
        eprintln!("ryokan={ryokan_hash} foreign={foreign_hash}");
        assert_ne!(
            ryokan_hash, foreign_hash,
            "test distinct torrents must have distinct hashes"
        );

        let client = QbitClient::new(base_url, "admin", &pass, ryokan_category);
        let list = client
            .list_scoped()
            .await
            .expect("list_scoped should succeed");

        assert!(
            list.iter()
                .any(|t| t.hash.eq_ignore_ascii_case(&ryokan_hash)),
            "B2: Ryokan-scoped torrent must appear in list_scoped"
        );
        assert!(
            !list
                .iter()
                .any(|t| t.hash.eq_ignore_ascii_case(&foreign_hash)),
            "B2: foreign-categorized torrent must NOT appear in list_scoped (found foreign {foreign_hash} in scoped list)"
        );
        eprintln!("B2 scoped exclusion verified (Ryokan present, foreign absent)");

        client
            .delete(&ryokan_hash, true)
            .await
            .expect("cleanup ryokan");
        let foreign_client = QbitClient::new(base_url, "admin", &pass, foreign_category);
        foreign_client
            .delete(&foreign_hash, true)
            .await
            .expect("cleanup foreign");
        eprintln!("scoped-exclusion smoke passed");
    }

    /// Live smoke: delete and get_files of an unknown hash don't panic
    /// (F1, F2), and a malformed add is an `Err` (F3).
    ///
    ///     RYOKAN_QBIT_E2E=1 QBIT_PASS=<pw> cargo test \
    ///       qbittorrent::tests::live_smoke_error_paths -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live qBittorrent at localhost:8080"]
    async fn live_smoke_error_paths() {
        if std::env::var("RYOKAN_QBIT_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let pass = std::env::var("QBIT_PASS").unwrap_or_else(|_| "adminadmin".to_string());
        let client = QbitClient::new("http://localhost:8080", "admin", &pass, "ryokan-e2e-errs");
        let fake_hash = "0000000000000000000000000000000000000000";

        // F1: qBit answers success for an unknown hash; either is fine.
        let result = client.delete(fake_hash, false).await;
        eprintln!("F1 qBit delete(non-existent) → {result:?}");

        // F2: qBit answers 404, which the impl reads as an empty list.
        let result = client.get_files(fake_hash).await;
        eprintln!("F2 qBit get_files(non-existent) → {result:?}");
        if let Ok(files) = result {
            assert!(
                files.is_empty(),
                "F2: Ok result must be empty Vec per trait contract"
            );
        }

        let result = client
            .add_torrent("this-is-not-a-valid-url-or-magnet", fake_hash)
            .await;
        eprintln!("F3 qBit add(malformed) → {result:?}");
        assert!(
            result.is_err(),
            "F3: add_torrent with malformed URL must return Err (got {result:?})"
        );

        eprintln!("error-paths smoke passed");
    }

    /// Live smoke: states through pause, resume, pause (E1), and progress
    /// within 0.0 to 1.0 (E2). The synthetic testpack has no peers, so it
    /// sits near 0 progress.
    ///
    ///     RYOKAN_QBIT_E2E=1 QBIT_PASS=<pw> cargo test \
    ///       qbittorrent::tests::live_smoke_state_progress -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live qBittorrent at localhost:8080 + transmission-create"]
    async fn live_smoke_state_progress() {
        if std::env::var("RYOKAN_QBIT_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let Some((_tmp, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let pass = std::env::var("QBIT_PASS").unwrap_or_else(|_| "adminadmin".to_string());
        let base_url = "http://localhost:8080";
        let category = "ryokan-e2e-state";

        let info_hash = super::super::test_helpers::upload_torrent_file_qbit(
            base_url,
            "admin",
            &pass,
            category,
            &torrent_path,
        )
        .await;
        let client = QbitClient::new(base_url, "admin", &pass, category);

        // qBit 5.x (5.1.4) ignores the multipart `paused` / `stopped`
        // flag on add, so pause explicitly.
        tokio::time::sleep(Duration::from_millis(500)).await;
        client.pause(&info_hash).await.expect("initial pause");

        /// Poll until the torrent is in one of `acceptable`: qBit passes
        /// through transient states (`checkingResumeData`) first.
        async fn poll_until_state(
            client: &QbitClient,
            hash: &str,
            acceptable: &[DownloadItemState],
        ) -> DownloadItem {
            for _ in 0..30 {
                let list = client.list_scoped().await.expect("list_scoped");
                if let Some(t) = list
                    .iter()
                    .find(|t| t.hash.eq_ignore_ascii_case(hash))
                    .cloned()
                    && acceptable.contains(&t.state_kind)
                {
                    return t;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            // The last state seen, for the assertion's message.
            let list = client.list_scoped().await.expect("list_scoped");
            list.iter()
                .find(|t| t.hash.eq_ignore_ascii_case(hash))
                .cloned()
                .unwrap_or_else(|| panic!("torrent never appeared in list_scoped"))
        }

        let t = poll_until_state(
            &client,
            &info_hash,
            &[DownloadItemState::Paused, DownloadItemState::PausedComplete],
        )
        .await;
        eprintln!(
            "E1 after paused-upload: state={:?} ({}) progress={}",
            t.state_kind, t.state, t.progress
        );
        assert!(
            matches!(
                t.state_kind,
                DownloadItemState::Paused | DownloadItemState::PausedComplete
            ),
            "E1: expected Paused after paused-upload, got {:?} ({})",
            t.state_kind,
            t.state
        );
        assert!(
            (0.0..=1.0).contains(&t.progress),
            "E2: progress must be in [0.0, 1.0], got {}",
            t.progress
        );

        client.resume(&info_hash).await.expect("resume");
        let t = poll_until_state(
            &client,
            &info_hash,
            &[
                DownloadItemState::Downloading,
                DownloadItemState::DownloadingStalled,
                DownloadItemState::DownloadingQueued,
                DownloadItemState::CheckingDownload,
            ],
        )
        .await;
        eprintln!(
            "E1 after resume: state={:?} ({}) progress={}",
            t.state_kind, t.state, t.progress
        );
        assert!(
            matches!(
                t.state_kind,
                DownloadItemState::Downloading
                    | DownloadItemState::DownloadingStalled
                    | DownloadItemState::DownloadingQueued
                    | DownloadItemState::CheckingDownload
            ),
            "E1: expected Downloading* after resume, got {:?} ({})",
            t.state_kind,
            t.state
        );
        assert!(
            (0.0..=1.0).contains(&t.progress),
            "E2 progress: {}",
            t.progress
        );

        client.pause(&info_hash).await.expect("pause");
        let t = poll_until_state(
            &client,
            &info_hash,
            &[DownloadItemState::Paused, DownloadItemState::PausedComplete],
        )
        .await;
        eprintln!(
            "E1 after re-pause: state={:?} ({}) progress={}",
            t.state_kind, t.state, t.progress
        );
        assert!(
            matches!(
                t.state_kind,
                DownloadItemState::Paused | DownloadItemState::PausedComplete
            ),
            "E1: expected Paused after re-pause, got {:?} ({})",
            t.state_kind,
            t.state
        );

        client.delete(&info_hash, true).await.expect("cleanup");
        eprintln!("state-progress smoke passed");
    }
}

/// Wire tests of the trait methods against a mock qBittorrent.
#[cfg(test)]
mod wiremock_tests;

#[cfg(test)]
mod login_failure_tests {
    //! A refused login is remembered for `LOGIN_FAILURE_HOLD`. Here, not
    //! in `wiremock_tests/auth.rs`, because these backdate the private
    //! `login_failed` slot.
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn mount_login(server: &MockServer, answer: ResponseTemplate, times: u64) {
        Mock::given(method("POST"))
            .and(path("/api/v2/auth/login"))
            .respond_with(answer)
            .expect(times)
            .mount(server)
            .await;
    }

    async fn mount_list(server: &MockServer, times: u64) {
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(times)
            .mount(server)
            .await;
    }

    fn client_for(server: &MockServer) -> QbitClient {
        QbitClient::new(&server.uri(), "admin", "wrong-pass", "ryokan-test")
    }

    /// Move the stored refusal's time back past the hold, as if the
    /// window had run out.
    async fn expire_refusal(client: &QbitClient) {
        let mut slot = client.login_failed.lock().await;
        let (at, _) = slot.as_mut().expect("a refusal is stored");
        *at = at
            .checked_sub(LOGIN_FAILURE_HOLD + Duration::from_secs(1))
            .expect("monotonic clock past the hold");
    }

    fn fails() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_string("Fails.")
    }

    fn ok() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_string("Ok.")
    }

    #[tokio::test]
    async fn a_refused_login_is_not_retried_by_the_next_call() {
        let server = MockServer::start().await;
        mount_login(&server, fails(), 1).await;
        mount_list(&server, 0).await;
        let client = client_for(&server);

        for _ in 0..2 {
            let err = client.list_scoped().await.expect_err("bad password");
            assert_eq!(err, "qbit auth failed: invalid credentials");
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn a_new_login_is_tried_once_the_hold_runs_out() {
        let server = MockServer::start().await;
        mount_login(&server, fails(), 2).await;
        let client = client_for(&server);

        client.list_scoped().await.expect_err("bad password");
        expire_refusal(&client).await;
        client
            .list_scoped()
            .await
            .expect_err("still a bad password");
        server.verify().await;
    }

    #[tokio::test]
    async fn a_successful_login_clears_the_stored_refusal() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/auth/login"))
            .respond_with(fails())
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_login(&server, ok(), 1).await;
        mount_list(&server, 1).await;
        let client = client_for(&server);

        client.list_scoped().await.expect_err("first login refused");
        expire_refusal(&client).await;
        client.list_scoped().await.expect("second login accepted");
        assert!(client.login_failed.lock().await.is_none());
        server.verify().await;
    }

    #[tokio::test]
    async fn a_401_or_403_login_is_stored() {
        for status in [401, 403] {
            let server = MockServer::start().await;
            mount_login(&server, ResponseTemplate::new(status), 1).await;
            mount_list(&server, 0).await;
            let client = client_for(&server);

            for _ in 0..2 {
                let err = client.list_scoped().await.expect_err("refused");
                assert!(err.contains(&format!("HTTP {status}")), "{status}: {err}");
            }
            server.verify().await;
        }
    }

    #[tokio::test]
    async fn a_server_error_on_login_is_not_stored() {
        let server = MockServer::start().await;
        mount_login(&server, ResponseTemplate::new(500), 2).await;
        let client = client_for(&server);

        for _ in 0..2 {
            client.list_scoped().await.expect_err("500");
        }
        assert!(client.login_failed.lock().await.is_none());
        server.verify().await;
    }

    #[tokio::test]
    async fn a_connection_error_is_not_stored() {
        // A port nothing listens on: the login never reaches a server.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let client = QbitClient::new(
            &format!("http://127.0.0.1:{port}"),
            "admin",
            "pw",
            "ryokan-test",
        );

        let err = client.list_scoped().await.expect_err("nothing listens");
        assert!(err.starts_with("qbit login failed: "), "{err}");
        assert!(client.login_failed.lock().await.is_none());
    }

    #[tokio::test]
    async fn test_logs_in_even_with_a_refusal_stored() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/auth/login"))
            .respond_with(fails())
            .up_to_n_times(2)
            .expect(2)
            .mount(&server)
            .await;
        mount_login(&server, ok(), 1).await;
        Mock::given(method("GET"))
            .and(path("/api/v2/app/version"))
            .respond_with(ResponseTemplate::new(200).set_body_string("v5.1.4"))
            .mount(&server)
            .await;
        let client = client_for(&server);

        client.list_scoped().await.expect_err("first login refused");
        // Still refused: the Test button reports it at once, from a
        // real login rather than the stored error.
        let err = client.test().await.expect_err("second login refused");
        assert_eq!(err, "qbit auth failed: invalid credentials");
        // Fixed on qBittorrent's side within the hold: a test sees it.
        assert_eq!(client.test().await.expect("third login accepted"), "v5.1.4");
        server.verify().await;
    }
}

#[cfg(test)]
mod seeding_done_tests {
    //! `qbit_seeding_done` against `torrents/info`'s share limits.
    //! `seeding_time` is seconds, the `max_*` times minutes,
    //! `last_activity` unix seconds, `-1` = no limit.
    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn raw(state: &str) -> QbitRawTorrent {
        QbitRawTorrent {
            hash: "h".into(),
            name: "n".into(),
            size: 1,
            progress: 1.0,
            dlspeed: 0,
            state: state.into(),
            category: String::new(),
            eta: 0,
            save_path: String::new(),
            content_path: String::new(),
            ratio: 0.0,
            max_ratio: -1.0,
            seeding_time: 0,
            max_seeding_time: -1,
            max_inactive_seeding_time: -1,
            last_activity: 0,
        }
    }

    #[test]
    fn paused_at_ratio_limit_is_done() {
        let mut t = raw("pausedUP");
        t.max_ratio = 2.0;
        t.ratio = 2.01;
        assert!(qbit_seeding_done(&t, NOW));
        t.state = "stoppedUP".into();
        assert!(
            qbit_seeding_done(&t, NOW),
            "5.x spells the stop state stoppedUP"
        );
    }

    #[test]
    fn stopped_at_seeding_time_limit_is_done() {
        let mut t = raw("stoppedUP");
        t.max_seeding_time = 60;
        t.seeding_time = 60 * 60;
        assert!(qbit_seeding_done(&t, NOW));
        t.seeding_time = 59 * 60;
        assert!(
            !qbit_seeding_done(&t, NOW),
            "minutes on the limit, seconds on the clock"
        );
    }

    #[test]
    fn stopped_at_inactivity_limit_is_done() {
        let mut t = raw("pausedUP");
        t.max_inactive_seeding_time = 30;
        t.last_activity = NOW - 31 * 60;
        assert!(qbit_seeding_done(&t, NOW));
        t.last_activity = NOW - 10 * 60;
        assert!(!qbit_seeding_done(&t, NOW));
        t.last_activity = 0;
        assert!(
            !qbit_seeding_done(&t, NOW),
            "no activity timestamp, no inactivity verdict"
        );
    }

    #[test]
    fn paused_below_every_limit_was_paused_by_hand() {
        let mut t = raw("pausedUP");
        t.max_ratio = 2.0;
        t.ratio = 1.5;
        t.max_seeding_time = 600;
        t.seeding_time = 60;
        assert!(!qbit_seeding_done(&t, NOW));
    }

    #[test]
    fn still_seeding_is_never_done_even_past_the_limit() {
        let mut t = raw("uploading");
        t.max_ratio = 1.0;
        t.ratio = 3.0;
        assert!(!qbit_seeding_done(&t, NOW));
        t.state = "stalledUP".into();
        assert!(!qbit_seeding_done(&t, NOW));
    }

    #[test]
    fn no_limits_means_never_done() {
        let mut t = raw("pausedUP");
        t.ratio = 99.0;
        t.seeding_time = 10_000_000;
        assert!(
            !qbit_seeding_done(&t, NOW),
            "-1 on every limit is qBit's 'unlimited'"
        );
    }

    #[test]
    fn old_builds_without_the_fields_read_as_no_limit() {
        let t: QbitRawTorrent = serde_json::from_value(serde_json::json!({
            "hash": "h", "name": "n", "size": 1, "progress": 1.0, "dlspeed": 0,
            "state": "pausedUP", "category": "", "eta": 0
        }))
        .unwrap();
        assert_eq!(t.max_ratio, -1.0);
        assert_eq!(t.max_seeding_time, -1);
        assert_eq!(t.max_inactive_seeding_time, -1);
        assert!(!qbit_seeding_done(&t, NOW));
    }
}
