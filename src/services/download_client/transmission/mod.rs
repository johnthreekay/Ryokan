//! Transmission implementation of [`DownloadClient`]: JSON-RPC at
//! `POST <base_url>/transmission/rpc`.
//!
//! Wire quirks (Transmission 4.1.1, rpc-version 19):
//! - CSRF handshake: the first request gets a 409 with
//!   `X-Transmission-Session-Id`, which every later request must echo. The
//!   id rotates on a daemon restart, so a 409 mid-stream means re-capture
//!   and retry once ([`send`](TransmissionClient::send) does both).
//! - Auth is HTTP Basic; bad credentials are a 401, not an RPC error.
//! - Labels came in two steps: 3.00 (rpc-version 16) reads and writes
//!   them on `torrent-get` / `torrent-set` but silently ignores them on
//!   `torrent-add`, which takes them from 4.0 (rpc-version 17). 2.94 has
//!   none. There is no server-side label filter: scoping filters `labels`
//!   here.
//! - File selection is wanted/unwanted through the parallel
//!   `files-wanted` / `files-unwanted` index arrays. Priority is a
//!   separate axis left alone.
//! - A duplicate add is a `torrent-duplicate` key in a success envelope.
//! - `torrent-add` with an http link answers only once Transmission has
//!   read the link, and adds the torrent even when the caller has given
//!   up by then. So Ryokan reads the link and sends the file.
//! - Moving a finished download to another disk holds up every call until
//!   the copy is done.
//! - Completion is `percentDone >= 1.0`. `isFinished` means a seed limit
//!   stopped it, not that the download is done.
//! - Status: 0 Stopped, 1 queued to verify, 2 Verifying, 3 queued to
//!   download, 4 Downloading, 5 queued to seed, 6 Seeding.
//! - Before metadata, `files` is empty, the trait's "not ready".
//! - Labels, file selection and seed limits are saved minutes after they
//!   are set (352 s measured on 4.1.5) or at a clean stop. A daemon
//!   killed before that comes back with the bare torrent; see
//!   `why_unlisted`. Stopping a torrent saves it at once, so one from the
//!   picker comes back labeled and with no file wanted; see
//!   `post_processing::lost_pick`.
//! - A paused magnet never fetches its file list: a stopped torrent
//!   opens no peer connections. Both adds that wait for the list (the
//!   picker's and the narrowing one) add running.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

use super::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
    Unlisted,
};
use crate::services::torrent_file::{self, FetchedRelease, LinkError};

const SESSION_HEADER: &str = "X-Transmission-Session-Id";

/// The first `rpc-version` with labels at all (Transmission 3.00).
const RPC_WITH_LABELS: i64 = 16;
/// The first `rpc-version` whose `torrent-add` takes them (4.0).
const RPC_WITH_LABELS_ON_ADD: i64 = 17;

/// How long one RPC call may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// How long Transmission gets to answer an add. It answers nothing while
/// it moves a finished download to another disk or reads a link itself, and
/// has taken the torrent all the same.
const ADD_TIMEOUT: Duration = Duration::from_secs(100);

/// What [`TransmissionClient::send`] puts before a transport error.
const REQUEST_FAILED: &str = "Transmission request failed";

/// Same 10s budget as qBit and Deluge.
const METADATA_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a stop gets to happen, and how often that is looked at.
const STOP_WAIT: Duration = Duration::from_secs(3);
const STOP_POLL: Duration = Duration::from_millis(100);

pub struct TransmissionClient {
    base_url: String,
    user: String,
    password: String,
    label: String,
    http: Client,
    /// [`REQUEST_TIMEOUT`], shorter in tests.
    request_timeout: Duration,
    /// [`torrent_file::LINK_TIMEOUT`], shorter in tests.
    link_timeout: Duration,
    /// [`ADD_TIMEOUT`], shorter in tests.
    add_timeout: Duration,
    /// CSRF session id from the last 409; `None` before the first one.
    session_id: Arc<RwLock<Option<String>>>,
}

/// A release as Transmission is handed it.
enum AddSource {
    Magnet(String),
    /// A `.torrent`: its info-hash and its base64.
    File {
        hash: String,
        dump: String,
    },
    /// The link, for Transmission to read: Ryokan couldn't, and `why`
    /// says why.
    Link {
        why: String,
    },
}

#[derive(Debug, Serialize)]
struct RpcRequest<'a> {
    method: &'a str,
    arguments: Value,
}

#[derive(Debug, Deserialize)]
struct RpcResponse {
    result: String,
    #[serde(default)]
    arguments: Value,
}

#[derive(Debug, Deserialize, Default)]
struct TxRawTorrent {
    #[serde(default, rename = "hashString")]
    hash_string: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "totalSize")]
    total_size: i64,
    #[serde(default, rename = "percentDone")]
    percent_done: f64,
    #[serde(default, rename = "rateDownload")]
    rate_download: i64,
    #[serde(default)]
    status: i32,
    #[serde(default)]
    eta: i64,
    #[serde(default, rename = "downloadDir")]
    download_dir: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default, rename = "isStalled")]
    is_stalled: bool,
    #[serde(default, rename = "errorString")]
    error_string: String,
    /// 0 none, 1 tracker warning, 2 tracker error, 3 local error (a
    /// missing file, a full disk). Only class 3 makes the item a
    /// `Warning`; no class makes it `Errored`.
    #[serde(default)]
    error: i32,
    /// "Stopped at a seed limit", not download completion. 4.x sets it for
    /// an idle or ratio stop, 3.x only for an idle stop, hence the ratio
    /// fields below.
    #[serde(default, rename = "isFinished")]
    is_finished: bool,
    #[serde(default, rename = "uploadRatio")]
    upload_ratio: f64,
    /// 0 = global ratio setting, 1 = this torrent's `seedRatioLimit`,
    /// 2 = unlimited.
    #[serde(default, rename = "seedRatioMode")]
    seed_ratio_mode: i32,
    #[serde(default, rename = "seedRatioLimit")]
    seed_ratio_limit: f64,
    #[serde(default)]
    files: Vec<TxRawFile>,
    #[serde(default, rename = "fileStats")]
    file_stats: Vec<TxRawFileStat>,
}

#[derive(Debug, Deserialize, Default)]
struct TxRawFile {
    #[serde(default)]
    name: String,
    #[serde(default)]
    length: i64,
    #[serde(default, rename = "bytesCompleted")]
    bytes_completed: i64,
}

#[derive(Debug, Deserialize, Default)]
struct TxRawFileStat {
    #[serde(default)]
    wanted: bool,
}

impl TransmissionClient {
    pub fn new(base_url: &str, user: &str, password: &str, label: &str) -> Self {
        let http = Client::builder()
            // The whole-call timeout is set on each request.
            .connect_timeout(REQUEST_TIMEOUT)
            .build()
            .expect("Failed to build HTTP client");

        Self {
            base_url: normalize_base_url(base_url),
            user: user.to_string(),
            password: password.to_string(),
            label: if label.is_empty() {
                "ryokan".to_string()
            } else {
                label.to_string()
            },
            http,
            request_timeout: REQUEST_TIMEOUT,
            link_timeout: torrent_file::LINK_TIMEOUT,
            add_timeout: ADD_TIMEOUT,
            session_id: Arc::new(RwLock::new(None)),
        }
    }

    /// A shorter wait for a release's link, for a test of one that never
    /// answers.
    #[cfg(test)]
    pub(crate) fn with_link_timeout(mut self, limit: Duration) -> Self {
        self.link_timeout = limit;
        self
    }

    fn rpc_url(&self) -> String {
        format!("{}/transmission/rpc", self.base_url)
    }

    /// One RPC call, handling the CSRF 409 (capture the id, retry once).
    /// Returns `arguments`.
    async fn send(&self, method: &str, arguments: Value) -> Result<Value, String> {
        self.send_within(self.request_timeout, method, arguments)
            .await
    }

    async fn send_within(
        &self,
        timeout: Duration,
        method: &str,
        arguments: Value,
    ) -> Result<Value, String> {
        let body = RpcRequest { method, arguments };
        let mut attempt = 0;
        loop {
            attempt += 1;

            let mut req = self.http.post(self.rpc_url()).timeout(timeout).json(&body);
            if !self.user.is_empty() || !self.password.is_empty() {
                req = req.basic_auth(&self.user, Some(&self.password));
            }
            if let Some(sid) = self.session_id.read().await.clone() {
                req = req.header(SESSION_HEADER, sid);
            }

            let resp = req
                .send()
                .await
                .map_err(|e| format!("{REQUEST_FAILED}: {e}"))?;

            if resp.status() == StatusCode::CONFLICT {
                let new_sid = resp
                    .headers()
                    .get(SESSION_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                let Some(new_sid) = new_sid else {
                    return Err(
                        "Transmission returned 409 without X-Transmission-Session-Id header".into(),
                    );
                };
                *self.session_id.write().await = Some(new_sid);
                if attempt >= 2 {
                    return Err("Transmission returned 409 after session-id retry".into());
                }
                continue;
            }

            if resp.status() == StatusCode::UNAUTHORIZED {
                return Err("Transmission auth failed: check username/password".into());
            }

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(format!("Transmission HTTP {status}: {}", body.trim()));
            }

            let parsed: RpcResponse = resp
                .json()
                .await
                .map_err(|e| format!("Transmission response parse failed: {e}"))?;

            if parsed.result != "success" {
                return Err(parsed.result);
            }
            return Ok(parsed.arguments);
        }
    }

    /// The torrents that carry `label`, or every torrent for `None`. With
    /// `hash`, only that one is asked for.
    async fn fetch_torrents(
        &self,
        label: Option<&str>,
        hash: Option<&str>,
    ) -> Result<Vec<DownloadItem>, String> {
        // No server-side label filter: fetch all, filter here.
        let fields = [
            "id",
            "hashString",
            "name",
            "totalSize",
            "percentDone",
            "rateDownload",
            "status",
            "eta",
            "downloadDir",
            "labels",
            "isStalled",
            "errorString",
            "error",
            "isFinished",
            "uploadRatio",
            "seedRatioMode",
            "seedRatioLimit",
            "files",
            "fileStats",
        ];
        let mut query = json!({"fields": fields});
        if let Some(hash) = hash {
            query["ids"] = json!([hash.to_ascii_lowercase()]);
        }
        let args = self.send("torrent-get", query).await?;
        // The daemon's ratio limit, for torrents in mode 0. Best effort:
        // without it a 3.x global ratio stop reads as still seeding, the
        // safe direction.
        let global_ratio = match self
            .send(
                "session-get",
                json!({"fields": ["seedRatioLimited", "seedRatioLimit"]}),
            )
            .await
        {
            Ok(session) => {
                let limited = session
                    .get("seedRatioLimited")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                limited
                    .then(|| session.get("seedRatioLimit").and_then(|v| v.as_f64()))
                    .flatten()
            }
            Err(_) => None,
        };
        let list: Vec<TxRawTorrent> = serde_json::from_value(
            args.get("torrents")
                .cloned()
                .unwrap_or(Value::Array(vec![])),
        )
        .map_err(|e| format!("Transmission torrent list parse failed: {e}"))?;

        Ok(list
            .into_iter()
            .filter(|t| label.is_none_or(|label| t.labels.iter().any(|l| l == label)))
            .map(|t| to_download_item(t, global_ratio))
            .collect())
    }

    async fn get_torrent(&self, info_hash: &str, fields: &[&str]) -> Result<TxRawTorrent, String> {
        let hash_lc = info_hash.to_ascii_lowercase();
        let raw = self
            .send("torrent-get", json!({"ids": [hash_lc], "fields": fields}))
            .await?;
        let list: Vec<TxRawTorrent> =
            serde_json::from_value(raw.get("torrents").cloned().unwrap_or(Value::Array(vec![])))
                .map_err(|e| format!("Transmission torrent-get parse failed: {e}"))?;
        list.into_iter()
            .next()
            .ok_or_else(|| format!("Transmission: torrent {} not found", info_hash))
    }

    /// Stops a torrent and waits until it is. Transmission answers first and
    /// stops up to half a second later, and does nothing with a start sent in
    /// between (4.1.5): the torrent then stays stopped. A look that fails, or
    /// one still running at the end of the wait, is no failed stop.
    async fn stop(&self, info_hash: &str) -> Result<(), String> {
        let hash_lc = info_hash.to_ascii_lowercase();
        self.send("torrent-stop", json!({"ids": [hash_lc]})).await?;
        let asked = Instant::now();
        while asked.elapsed() < STOP_WAIT {
            match self.get_torrent(&hash_lc, &["status"]).await {
                Ok(torrent) if torrent.status != 0 => tokio::time::sleep(STOP_POLL).await,
                _ => break,
            }
        }
        Ok(())
    }

    /// The daemon's version string and `rpc-version`. An `Err` for one
    /// with no labels: `list_scoped` would never show a torrent added
    /// there, so its grab would read as removed from the client.
    async fn session_version(&self) -> Result<(String, Option<i64>), String> {
        let args = self
            .send("session-get", json!({"fields": ["version", "rpc-version"]}))
            .await?;
        let version = args
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let rpc_version = args.get("rpc-version").and_then(|v| v.as_i64());
        if rpc_version.is_some_and(|v| v < RPC_WITH_LABELS) {
            return Err(format!(
                "Transmission {version} has no labels, so Ryokan can't tell its downloads from your others. Update Transmission to 3.00 or later."
            ));
        }
        Ok((version, rpc_version))
    }

    /// Label a torrent this client just added, for a daemon that ignored
    /// the label on the add. One that can't be labeled is taken back out,
    /// so a failed grab leaves no download nobody follows. Its files stay:
    /// they may have been in the folder before the add.
    async fn label_added(&self, hash: &str) -> Result<(), String> {
        let Err(e) = self
            .send(
                "torrent-set",
                json!({"ids": [hash], "labels": [self.label]}),
            )
            .await
        else {
            return Ok(());
        };
        let _ = self.delete(hash, false).await;
        Err(format!(
            "Transmission did not take the label \"{}\": {e}",
            self.label
        ))
    }

    /// Takes a torrent that was in Transmission before the add, or may have
    /// been, as this client's own: one under our label is, one with no
    /// label gets ours. One under another label only is another app's or
    /// the user's, and what Ryokan follows it also removes, so it is
    /// refused and left as it is. So is one whose labels can't be read.
    async fn adopt(&self, hash: &str) -> Result<(), String> {
        let held = self.get_torrent(hash, &["labels"]).await?.labels;
        if held.contains(&self.label) {
            return Ok(());
        }
        if held.iter().any(|l| !l.trim().is_empty()) {
            return Err(super::held_under_another_label(
                "Transmission",
                &held.join(", "),
                &self.label,
            ));
        }
        self.send(
            "torrent-set",
            json!({"ids": [hash], "labels": [self.label]}),
        )
        .await
        .map(|_| ())
        .map_err(|e| {
            format!(
                "Transmission has this release already and did not take the label \"{}\": {e}",
                self.label
            )
        })
    }

    /// Turns a release's URL into what Transmission is sent. An http(s)
    /// link is read here: Transmission reading it itself keeps the call
    /// waiting, and adds a torrent the grab has given up on.
    async fn read_release(&self, url: &str) -> Result<AddSource, String> {
        if torrent_file::is_magnet(url) {
            return Ok(AddSource::Magnet(url.to_string()));
        }
        let file = match torrent_file::fetch_release(url, self.link_timeout).await {
            Ok(FetchedRelease::Torrent(file)) => file,
            // Transmission can't follow a redirect to a magnet.
            Ok(FetchedRelease::Magnet(uri)) => return Ok(AddSource::Magnet(uri)),
            Ok(FetchedRelease::Nzb) => {
                return Err(super::link_error(
                    "it is an NZB, and Transmission takes torrents",
                ));
            }
            Ok(FetchedRelease::NoRelease) => {
                return Err(super::link_error("it is a web page"));
            }
            Err(LinkError::TooSlow) => return Err(super::link_too_slow(self.link_timeout)),
            Err(e @ LinkError::Refused(_)) => return Err(super::link_error(&e.to_string())),
            // Transmission may be on a network that reaches it.
            Err(e) => return Ok(AddSource::Link { why: e.to_string() }),
        };
        let hash = file.hash;
        // Base64 of up to 10 MB: off the runtime.
        tokio::task::spawn_blocking(move || BASE64.encode(&file.bytes))
            .await
            .map(|dump| AddSource::File { hash, dump })
            .map_err(|e| format!("Reading the release's link failed: {e}"))
    }

    /// `torrent-add`, natively paused or not, and the torrent's own hash:
    /// Transmission's answer, else what Ryokan handed it, else the caller's.
    /// Empty when none of them has one.
    async fn add_torrent_inner(
        &self,
        url: &str,
        info_hash: &str,
        paused: bool,
    ) -> Result<(AddOutcome, String), String> {
        // Before the link is read: an indexer can count every read.
        let (_, rpc_version) = self.session_version().await?;
        let caller_hash = Some(info_hash.to_ascii_lowercase()).filter(|h| !h.is_empty());
        let (key, release, known_hash, unread) = match self.read_release(url).await? {
            AddSource::Magnet(uri) => {
                let hash = torrent_file::magnet_info_hash(&uri).or(caller_hash);
                ("filename", uri, hash, None)
            }
            AddSource::File { hash, dump } => ("metainfo", dump, Some(hash), None),
            AddSource::Link { why } => ("filename", url.to_string(), caller_hash, Some(why)),
        };
        let answer = self
            .send_within(
                self.add_timeout,
                "torrent-add",
                json!({
                    key: release,
                    "labels": [self.label],
                    "paused": paused,
                }),
            )
            .await;
        let args = match (answer, unread) {
            (Ok(args), _) => args,
            // The answer was lost, not the add: a daemon that is only slow
            // has the torrent by now. Whether it had it before the add is
            // not known, so it is not called new.
            (Err(e), unread) if e.starts_with(REQUEST_FAILED) => {
                if let Some(hash) = known_hash
                    && self.get_torrent(&hash, &["labels"]).await.is_ok()
                {
                    self.adopt(&hash).await?;
                    return Ok((AddOutcome::AlreadyPresent, hash));
                }
                return Err(super::link_unread(unread, "Transmission", e));
            }
            (Err(e), unread) => return Err(super::link_unread(unread, "Transmission", e)),
        };

        // `arguments` holds `torrent-added` or `torrent-duplicate`, with
        // the torrent's own hash: the caller's may be empty.
        let answered_hash = |entry: &str| {
            args.pointer(&format!("/{entry}/hashString"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| known_hash.clone())
                .unwrap_or_default()
        };
        if args.get("torrent-duplicate").is_some() {
            let hash = answered_hash("torrent-duplicate");
            // A duplicate keeps its old labels, which say whose it is.
            if !hash.is_empty() {
                self.adopt(&hash).await?;
            }
            return Ok((AddOutcome::AlreadyPresent, hash));
        }
        let hash = answered_hash("torrent-added");
        if rpc_version.is_some_and(|v| v < RPC_WITH_LABELS_ON_ADD) {
            self.label_added(&hash).await?;
        }
        Ok((AddOutcome::Added, hash))
    }
}

#[async_trait]
impl DownloadClient for TransmissionClient {
    async fn test(&self) -> Result<String, String> {
        Ok(self.session_version().await?.0)
    }

    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        Ok(self.add_torrent_returning_id(url, info_hash).await?.0)
    }

    /// The torrent's own hash when the caller knew none, or another.
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        super::check_release_url(url)?;
        let (outcome, hash) = self.add_torrent_inner(url, info_hash, false).await?;
        if hash.eq_ignore_ascii_case(info_hash) {
            return Ok((outcome, info_hash.to_string()));
        }
        Ok((outcome, hash))
    }

    async fn add_torrent_paused(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        super::check_release_url(url)?;
        // A torrent added paused talks to no peers, so a magnet never gets
        // its metadata and the picker waits forever. As in qBit and Deluge:
        // add running, wait for metadata, mark every file unwanted, stop.
        if info_hash.is_empty() {
            // Nothing to address it by: fall back to a native paused add.
            return Ok(self.add_torrent_inner(url, info_hash, true).await?.0);
        }

        let (outcome, _) = self.add_torrent_inner(url, info_hash, false).await?;
        // Leave an existing torrent's wanted files and state alone: marking
        // every file unwanted and stopping would wipe an earlier grab's
        // selection and stop its download for good.
        if outcome == AddOutcome::AlreadyPresent {
            return Ok(outcome);
        }
        let hash_lc = info_hash.to_ascii_lowercase();

        // Metadata is there once `files` is non-empty.
        let start = Instant::now();
        let mut delay = Duration::from_millis(500);
        let file_count = loop {
            let torrent = self.get_torrent(&hash_lc, &["files"]).await?;
            if !torrent.files.is_empty() {
                break torrent.files.len();
            }
            if start.elapsed() >= METADATA_WAIT_TIMEOUT {
                // Left running, as in qBit and Deluge: the picker shows a
                // timeout and the sweep handles the row. Never deleted.
                return Ok(outcome);
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        };

        // `files-unwanted` takes indices, not booleans.
        let all_indices: Vec<usize> = (0..file_count).collect();
        let _ = self
            .send(
                "torrent-set",
                json!({
                    "ids": [hash_lc.clone()],
                    "files-unwanted": all_indices,
                }),
            )
            .await?;
        self.stop(&hash_lc).await?;

        Ok(outcome)
    }

    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        info_hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        super::check_release_url(url)?;
        if info_hash.is_empty() {
            return Err("Transmission selective download requires a known info hash".into());
        }
        let hash_lc = info_hash.to_ascii_lowercase();

        // Added running, as the other clients do: a paused magnet opens no
        // peer connections, so its file list never arrives (Transmission
        // 4.1.5). No file data flows before the list is in, and the poll
        // narrows the files within half a second of it.
        self.add_torrent_inner(url, &hash_lc, false).await?;
        // A duplicate that sat stopped stays stopped through the add.
        let _ = self.send("torrent-start", json!({"ids": [hash_lc]})).await;

        let start = Instant::now();
        let files: Vec<TxRawFile> = loop {
            let torrent = self.get_torrent(&hash_lc, &["files"]).await?;
            if !torrent.files.is_empty() {
                break torrent.files;
            }
            if start.elapsed() >= METADATA_WAIT_TIMEOUT {
                return Ok(SelectiveOutcome::AwaitingFiles);
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        };

        let names: Vec<String> = files.iter().map(|f| f.name.clone()).collect();
        let keep_indices = match pick(&names) {
            Some(ids) if !ids.is_empty() && ids.len() < files.len() => ids,
            _ => return Ok(SelectiveOutcome::FullDownload),
        };

        // Idempotent re-narrow: once any file is unwanted, only turn the
        // new keeps on and leave everything else as it is.
        let existing = self.get_torrent(&hash_lc, &["fileStats"]).await.ok();
        let already_narrowed = existing
            .as_ref()
            .map(|t| t.file_stats.iter().any(|f| !f.wanted))
            .unwrap_or(false);

        let unwanted: Vec<usize> = if already_narrowed {
            Vec::new()
        } else {
            (0..files.len())
                .filter(|i| !keep_indices.contains(i))
                .collect()
        };

        let wanted_patch: Vec<usize> = if already_narrowed {
            keep_indices.clone()
        } else {
            Vec::new()
        };

        let mut patch = json!({"ids": [hash_lc]});
        if let Some(obj) = patch.as_object_mut() {
            if !unwanted.is_empty() {
                obj.insert("files-unwanted".into(), json!(unwanted));
            }
            if !wanted_patch.is_empty() {
                obj.insert("files-wanted".into(), json!(wanted_patch));
            }
        }
        if patch.as_object().map(|o| o.len()).unwrap_or(0) > 1 {
            self.send("torrent-set", patch).await?;
        }

        Ok(SelectiveOutcome::Filtered(keep_indices))
    }

    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        self.fetch_torrents(Some(&self.label), None).await
    }

    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        self.fetch_torrents(None, None).await
    }

    async fn held(&self, info_hash: &str) -> Result<Option<DownloadItem>, String> {
        super::check_info_hash(info_hash)?;
        let found = self.fetch_torrents(None, Some(info_hash)).await?;
        Ok(found
            .into_iter()
            .find(|item| item.hash.eq_ignore_ascii_case(info_hash)))
    }

    /// A label counts as lost only on a torrent with none at all, in a
    /// daemon that started after the label was last seen. A label set by
    /// another app or by hand stands, and so does one cleared by hand on a
    /// daemon that has been up since: that torrent is elsewhere.
    async fn why_unlisted(&self, info_hash: &str, label_age_secs: i64) -> Result<Unlisted, String> {
        super::check_info_hash(info_hash)?;
        let hash_lc = info_hash.to_ascii_lowercase();
        let args = self
            .send(
                "torrent-get",
                json!({"ids": [hash_lc], "fields": ["hashString", "labels"]}),
            )
            .await?;
        let held: Vec<TxRawTorrent> =
            serde_json::from_value(args.get("torrents").cloned().unwrap_or_else(|| json!([])))
                .map_err(|e| format!("Transmission torrent-get parse failed: {e}"))?;
        let Some(torrent) = held
            .iter()
            .find(|t| t.hash_string.eq_ignore_ascii_case(&hash_lc))
        else {
            return Ok(Unlisted::Gone);
        };
        if torrent.labels.contains(&self.label) {
            return Ok(Unlisted::Listed);
        }
        if torrent.labels.is_empty() && self.started_within(label_age_secs).await? {
            return Ok(Unlisted::LostLabel);
        }
        let item = self.held(info_hash).await?;
        Ok(item.map_or(Unlisted::Gone, |item| Unlisted::Elsewhere(Box::new(item))))
    }

    async fn started_within(&self, secs: i64) -> Result<bool, String> {
        let stats = self.send("session-stats", json!({})).await?;
        Ok(stats
            .pointer("/current-stats/secondsActive")
            .and_then(|v| v.as_i64())
            .is_some_and(|up_for| up_for < secs))
    }

    async fn label_again(&self, info_hash: &str) -> Result<(), String> {
        super::check_info_hash(info_hash)?;
        let hash_lc = info_hash.to_ascii_lowercase();
        self.send(
            "torrent-set",
            json!({"ids": [hash_lc], "labels": [self.label]}),
        )
        .await?;
        Ok(())
    }

    async fn get_files(&self, info_hash: &str) -> Result<Vec<DownloadFile>, String> {
        let torrent = self.get_torrent(info_hash, &["files", "fileStats"]).await?;
        Ok(to_download_files(&torrent))
    }

    async fn pause(&self, info_hash: &str) -> Result<(), String> {
        self.stop(info_hash).await
    }

    async fn resume(&self, info_hash: &str) -> Result<(), String> {
        self.send(
            "torrent-start",
            json!({"ids": [info_hash.to_ascii_lowercase()]}),
        )
        .await?;
        Ok(())
    }

    async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), String> {
        self.send(
            "torrent-remove",
            json!({
                "ids": [info_hash.to_ascii_lowercase()],
                "delete-local-data": delete_files,
            }),
        )
        .await?;
        Ok(())
    }

    async fn set_file_wanted(
        &self,
        info_hash: &str,
        files: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        let hash_lc = info_hash.to_ascii_lowercase();
        let key = if wanted {
            "files-wanted"
        } else {
            "files-unwanted"
        };
        self.send(
            "torrent-set",
            json!({
                "ids": [hash_lc],
                key: files,
            }),
        )
        .await?;
        Ok(())
    }

    fn sonarr_impl_name(&self) -> &'static str {
        "Transmission"
    }

    /// `torrent-set` with a mode (0 global, 1 this torrent's limit, 2
    /// unlimited) and a limit for each of ratio and idle.
    ///
    /// Transmission has no total seed time, so `time_minutes` becomes the
    /// idle limit (minutes of inactivity): never a stop before N minutes,
    /// possibly well after while peers keep pulling. It keeps the limit in
    /// 16 bits and drops the rest without an error (a year comes out as 22
    /// hours), so a longer one is sent as no idle limit.
    ///
    /// A `None` is left out, not sent as mode 0, so an existing
    /// per-torrent rule stays.
    async fn set_seed_rules(&self, info_hash: &str, rules: super::SeedRules) -> Result<(), String> {
        let mut args = serde_json::Map::new();
        args.insert("ids".to_string(), json!([info_hash.to_ascii_lowercase()]));
        if let Some(ratio) = rules.ratio {
            // NaN / Inf would go out as null, which unsets the limit.
            let ratio_num = serde_json::Number::from_f64(ratio).ok_or_else(|| {
                format!("transmission set_seed_rules: ratio {ratio} is not a finite number")
            })?;
            args.insert(
                "seedRatioLimit".to_string(),
                serde_json::Value::Number(ratio_num),
            );
            args.insert("seedRatioMode".to_string(), json!(1));
        }
        if let Some(minutes) = rules.time_minutes {
            match u16::try_from(minutes) {
                Ok(minutes) => {
                    args.insert("seedIdleLimit".to_string(), json!(minutes));
                    args.insert("seedIdleMode".to_string(), json!(1));
                }
                Err(_) => {
                    tracing::info!(
                        target: "ryokan::download_client::transmission",
                        hash = %info_hash,
                        "a seed time of {minutes} minutes is past Transmission's longest idle limit ({}): the torrent gets none",
                        u16::MAX
                    );
                    args.insert("seedIdleMode".to_string(), json!(2));
                }
            }
        }
        if args.len() == 1 {
            return Ok(());
        }
        self.send("torrent-set", serde_json::Value::Object(args))
            .await?;
        Ok(())
    }
}

fn to_download_item(raw: TxRawTorrent, global_ratio: Option<f64>) -> DownloadItem {
    let state_kind = map_tx_state(&raw);
    let seeding_done = tx_seeding_done(&raw, global_ratio);
    let files_view = to_download_files(&raw);
    let content_path = super::compute_content_path(&raw.download_dir, &files_view);
    let state_str = match raw.status {
        0 if raw.percent_done >= 1.0 => "Stopped (complete)".to_string(),
        0 => "Stopped".to_string(),
        1 => "Queued (verify)".to_string(),
        2 => "Verifying".to_string(),
        3 => "Queued (download)".to_string(),
        4 if raw.is_stalled => "Stalled (DL)".to_string(),
        4 => "Downloading".to_string(),
        5 => "Queued (seed)".to_string(),
        6 if raw.is_stalled => "Stalled (UL)".to_string(),
        6 => "Seeding".to_string(),
        _ => format!("status {}", raw.status),
    };
    // A local error leads, since its text ("No data found! Ensure your
    // drives are connected") says what to do. Tracker messages follow
    // the status.
    let state_str = match raw.error {
        0 => state_str,
        3 => format!("Error: {}", raw.error_string),
        _ if raw.error_string.is_empty() => state_str,
        _ => format!("{} ({})", state_str, raw.error_string),
    };
    DownloadItem {
        hash: raw.hash_string,
        name: raw.name,
        size: raw.total_size,
        progress: raw.percent_done,
        dlspeed: raw.rate_download,
        state: state_str,
        category: raw.labels.first().cloned().unwrap_or_default(),
        eta: raw.eta,
        save_path: raw.download_dir,
        content_path,
        state_kind,
        seeding_done,
    }
}

/// Transmission stops a torrent itself at its ratio or idle limit.
/// `isFinished` covers both on 4.x but only the idle stop on 3.x, so a
/// stopped complete torrent at or past its effective ratio limit (its
/// own in mode 1, the daemon's in mode 0 when one is set) counts too.
/// Mode 2 is unlimited. A stopped torrent below its limit was stopped
/// by hand. Same shape as Sonarr's `HasReachedSeedLimit`.
fn tx_seeding_done(raw: &TxRawTorrent, global_ratio: Option<f64>) -> bool {
    if raw.is_finished {
        return true;
    }
    // A local error holds the sweep back. A tracker message (1, 2) does
    // not: the torrent seeds on through it, and the sweep would never
    // fire.
    if raw.status != 0 || raw.percent_done < 1.0 || raw.error == 3 {
        return false;
    }
    let limit = match raw.seed_ratio_mode {
        1 => Some(raw.seed_ratio_limit),
        0 => global_ratio,
        _ => None,
    };
    limit.is_some_and(|l| raw.upload_ratio >= l)
}

fn to_download_files(raw: &TxRawTorrent) -> Vec<DownloadFile> {
    raw.files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let wanted = raw.file_stats.get(i).map(|s| s.wanted).unwrap_or(true);
            let progress = if f.length > 0 {
                (f.bytes_completed as f64 / f.length as f64).min(1.0)
            } else {
                0.0
            };
            DownloadFile {
                name: f.name.clone(),
                size: f.length,
                progress,
                wanted,
            }
        })
        .collect()
}

/// Complete means downloaded, not seed goal reached.
fn map_tx_state(raw: &TxRawTorrent) -> DownloadItemState {
    use DownloadItemState::*;
    // A local error (missing data, disk full, permissions) stops the
    // torrent; tracker messages (1, 2) don't. Like Sonarr, never a failed
    // download: `Errored` would delete data that a remount brings back.
    if raw.error == 3 {
        return Warning;
    }
    let is_complete = raw.percent_done >= 1.0;
    match raw.status {
        0 if is_complete => PausedComplete,
        0 => Paused,
        1 if is_complete => CheckingSeed,
        1 => CheckingDownload,
        2 if is_complete => CheckingSeed,
        2 => CheckingDownload,
        3 => DownloadingQueued,
        4 if raw.is_stalled => DownloadingStalled,
        4 => Downloading,
        5 => SeedingQueued,
        6 if raw.is_stalled => SeedingStalled,
        6 => Seeding,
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
    // Same local-vs-public heuristic as the qBit/Deluge impls.
    let lower = trimmed.to_ascii_lowercase();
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
    fn transmission_client_is_object_safe() {
        fn _assert_dyn_compatible(_c: Arc<dyn DownloadClient>) {}
        let c = Arc::new(TransmissionClient::new(
            "http://localhost:9091",
            "transmission",
            "transmission",
            "ryokan",
        )) as Arc<dyn DownloadClient>;
        _assert_dyn_compatible(c);
    }

    #[test]
    fn sonarr_impl_name_is_transmission() {
        let c = TransmissionClient::new("http://localhost:9091", "", "", "ryokan");
        assert_eq!(c.sonarr_impl_name(), "Transmission");
    }

    #[test]
    fn empty_label_defaults_to_ryokan() {
        let c = TransmissionClient::new("http://localhost:9091", "", "", "");
        assert_eq!(c.label, "ryokan");
    }

    #[test]
    fn custom_label_preserved() {
        let c = TransmissionClient::new("http://localhost:9091", "", "", "anime-batch");
        assert_eq!(c.label, "anime-batch");
    }

    #[test]
    fn normalize_base_url_adds_scheme_for_local() {
        assert_eq!(
            normalize_base_url("localhost:9091"),
            "http://localhost:9091"
        );
        assert_eq!(
            normalize_base_url("192.168.1.5:9091"),
            "http://192.168.1.5:9091"
        );
    }

    #[test]
    fn normalize_base_url_preserves_explicit_scheme() {
        assert_eq!(
            normalize_base_url("https://seedbox.example.com/transmission"),
            "https://seedbox.example.com/transmission"
        );
    }

    #[test]
    fn normalize_base_url_trims_trailing_slash() {
        assert_eq!(
            normalize_base_url("http://localhost:9091/"),
            "http://localhost:9091"
        );
    }

    #[test]
    fn seeding_done_reads_finished_or_the_effective_ratio() {
        let stopped = |mode: i32, limit: f64, ratio: f64| TxRawTorrent {
            status: 0,
            percent_done: 1.0,
            seed_ratio_mode: mode,
            seed_ratio_limit: limit,
            upload_ratio: ratio,
            ..Default::default()
        };
        // isFinished wins on its own (4.x, or a 3.x idle stop).
        let finished = TxRawTorrent {
            is_finished: true,
            status: 0,
            ..Default::default()
        };
        assert!(tx_seeding_done(&finished, None));
        // Per-torrent limit reached (3.x ratio stop leaves isFinished false).
        assert!(tx_seeding_done(&stopped(1, 2.0, 2.0), None));
        assert!(!tx_seeding_done(&stopped(1, 2.0, 1.9), None));
        // Global mode needs the daemon's limit.
        assert!(tx_seeding_done(&stopped(0, 0.0, 1.5), Some(1.5)));
        assert!(!tx_seeding_done(&stopped(0, 0.0, 1.5), None));
        // Unlimited never finishes; still seeding never finishes.
        assert!(!tx_seeding_done(&stopped(2, 0.0, 9.0), Some(1.0)));
        let seeding = TxRawTorrent {
            status: 6,
            percent_done: 1.0,
            seed_ratio_mode: 1,
            seed_ratio_limit: 1.0,
            upload_ratio: 3.0,
            ..Default::default()
        };
        assert!(!tx_seeding_done(&seeding, None));
        let errored = TxRawTorrent {
            error: 3,
            error_string: "disk".into(),
            ..stopped(1, 1.0, 3.0)
        };
        assert!(!tx_seeding_done(&errored, None));
        // A stale tracker message must not keep a torrent past its ratio
        // from being removed.
        let tracker_warning = TxRawTorrent {
            error: 1,
            error_string: "Tracker gave HTTP response code 404".into(),
            ..stopped(1, 1.0, 3.0)
        };
        assert!(tx_seeding_done(&tracker_warning, None));
    }

    #[test]
    fn state_mapping_completion_semantics() {
        let stopped_complete = TxRawTorrent {
            status: 0,
            percent_done: 1.0,
            ..Default::default()
        };
        assert!(map_tx_state(&stopped_complete).is_complete());

        let stopped_incomplete = TxRawTorrent {
            status: 0,
            percent_done: 0.5,
            ..Default::default()
        };
        assert!(!map_tx_state(&stopped_incomplete).is_complete());

        let seeding = TxRawTorrent {
            status: 6,
            percent_done: 1.0,
            ..Default::default()
        };
        assert!(map_tx_state(&seeding).is_complete());

        // Status 4 at 100% is mid-transition: the status decides.
        let downloading = TxRawTorrent {
            status: 4,
            percent_done: 0.5,
            ..Default::default()
        };
        assert!(!map_tx_state(&downloading).is_complete());

        // A local error is Warning whatever the status.
        let errored = TxRawTorrent {
            status: 6,
            percent_done: 1.0,
            error: 3,
            error_string: "No data found! Ensure your drives are connected".into(),
            ..Default::default()
        };
        assert_eq!(map_tx_state(&errored), DownloadItemState::Warning);
        assert!(!map_tx_state(&errored).is_errored());
        assert!(!map_tx_state(&errored).is_complete());
        let tracker_warning = TxRawTorrent {
            status: 6,
            percent_done: 1.0,
            error: 1,
            error_string: "Tracker gave HTTP response code 404".into(),
            ..Default::default()
        };
        assert!(!map_tx_state(&tracker_warning).is_errored());
        assert!(map_tx_state(&tracker_warning).is_complete());

        let seeding_stalled = TxRawTorrent {
            status: 6,
            percent_done: 1.0,
            is_stalled: true,
            ..Default::default()
        };
        assert_eq!(
            map_tx_state(&seeding_stalled),
            DownloadItemState::SeedingStalled
        );
        assert!(map_tx_state(&seeding_stalled).is_complete());
    }

    #[test]
    fn to_download_files_computes_progress_from_bytes() {
        let raw = TxRawTorrent {
            files: vec![
                TxRawFile {
                    name: "ep1.mkv".into(),
                    length: 1000,
                    bytes_completed: 500,
                },
                TxRawFile {
                    name: "ep2.mkv".into(),
                    length: 1000,
                    bytes_completed: 1000,
                },
            ],
            file_stats: vec![
                TxRawFileStat { wanted: true },
                TxRawFileStat { wanted: false },
            ],
            ..Default::default()
        };
        let files = to_download_files(&raw);
        assert_eq!(files.len(), 2);
        assert!((files[0].progress - 0.5).abs() < 1e-9);
        assert!((files[1].progress - 1.0).abs() < 1e-9);
        assert!(files[0].wanted);
        assert!(!files[1].wanted);
    }

    #[test]
    fn to_download_files_missing_file_stats_defaults_wanted_true() {
        // A short fileStats reads as wanted, never as skipped.
        let raw = TxRawTorrent {
            files: vec![TxRawFile {
                name: "ep1.mkv".into(),
                length: 100,
                bytes_completed: 0,
            }],
            file_stats: vec![],
            ..Default::default()
        };
        let files = to_download_files(&raw);
        assert_eq!(files.len(), 1);
        assert!(files[0].wanted);
    }

    #[test]
    fn label_filter_applied_on_listing() {
        let label = "ryokan".to_string();
        let torrents = vec![
            TxRawTorrent {
                name: "scoped".into(),
                labels: vec!["ryokan".into()],
                ..Default::default()
            },
            TxRawTorrent {
                name: "other".into(),
                labels: vec!["other-tool".into()],
                ..Default::default()
            },
            TxRawTorrent {
                name: "nolabels".into(),
                labels: vec![],
                ..Default::default()
            },
        ];
        let kept: Vec<_> = torrents
            .into_iter()
            .filter(|t| t.labels.iter().any(|l| l == &label))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "scoped");
    }

    /// Live smoke against Transmission at `http://localhost:9091`
    /// (linuxserver defaults, `transmission` / `transmission`):
    ///
    ///     RYOKAN_TRANSMISSION_E2E=1 cargo test --release \
    ///       transmission::tests::live_smoke -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live Transmission at localhost:9091"]
    async fn live_smoke() {
        if std::env::var("RYOKAN_TRANSMISSION_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_TRANSMISSION_E2E=1 to run against localhost:9091)");
            return;
        }

        let client = TransmissionClient::new(
            "http://localhost:9091",
            "transmission",
            "transmission",
            "ryokan-e2e",
        );

        let version = client.test().await.expect("test() failed");
        eprintln!("Transmission version: {version}");

        let magnet = "magnet:?xt=urn:btih:7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d&dn=sintel&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce";
        let info_hash = "7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d";

        let outcome = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("add_torrent() failed");
        eprintln!("add_torrent outcome: {outcome:?}");

        let list = client.list_scoped().await.expect("list_scoped() failed");
        eprintln!("scoped torrents: {}", list.len());
        let found = list
            .iter()
            .find(|t| t.hash.eq_ignore_ascii_case(info_hash))
            .expect("added torrent must appear in list_scoped");
        assert_eq!(
            found.category, "ryokan-e2e",
            "scoping label should round-trip as DownloadItem.category"
        );

        let dup = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("duplicate add_torrent() failed");
        assert_eq!(dup, AddOutcome::AlreadyPresent);

        // A start sent before the daemon has stopped is lost.
        for _ in 0..3 {
            client.pause(info_hash).await.expect("pause() failed");
            client.resume(info_hash).await.expect("resume() failed");
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let torrent = client.get_torrent(info_hash, &["status"]).await;
            assert_ne!(torrent.expect("get_torrent() failed").status, 0);
        }

        let _files = client
            .get_files(info_hash)
            .await
            .expect("get_files() failed");

        client
            .delete(info_hash, true)
            .await
            .expect("delete() failed");

        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let after = client
            .list_scoped()
            .await
            .expect("list_scoped() post-delete failed");
        assert!(
            !after.iter().any(|t| t.hash.eq_ignore_ascii_case(info_hash)),
            "torrent must not survive delete(_, delete_files=true)"
        );
        eprintln!("smoke passed");
    }

    /// Upload a local `.torrent` as base64 `metainfo`, paused and labeled,
    /// doing the CSRF handshake itself. Returns the infohash.
    async fn upload_torrent_file_transmission(
        base_url: &str,
        user: &str,
        pass: &str,
        label: &str,
        torrent_path: &std::path::Path,
    ) -> String {
        use base64::{Engine, engine::general_purpose};
        use serde_json::{Value, json};
        let client = reqwest::Client::builder().build().expect("reqwest client");
        let bytes = std::fs::read(torrent_path).expect("read .torrent");
        let b64 = general_purpose::STANDARD.encode(&bytes);

        let body = json!({
            "method": "torrent-add",
            "arguments": {
                "metainfo": b64,
                "paused": true,
                "labels": [label.to_string()],
            },
        });

        let first = client
            .post(format!("{base_url}/transmission/rpc"))
            .basic_auth(user, Some(pass))
            .json(&body)
            .send()
            .await
            .expect("transmission first POST");
        let session_id = first
            .headers()
            .get("X-Transmission-Session-Id")
            .map(|v| v.to_str().expect("session id utf8").to_string());
        // A 200 here needs no handshake.
        let resp: Value = if first.status() == 200 {
            first.json().await.expect("transmission first json")
        } else {
            assert_eq!(
                first.status(),
                409,
                "Transmission expected 409 for CSRF handshake, got {}",
                first.status()
            );
            let sid =
                session_id.expect("Transmission 409 without X-Transmission-Session-Id header");
            let retry = client
                .post(format!("{base_url}/transmission/rpc"))
                .basic_auth(user, Some(pass))
                .header("X-Transmission-Session-Id", sid)
                .json(&body)
                .send()
                .await
                .expect("transmission retry POST");
            assert_eq!(
                retry.status(),
                200,
                "Transmission retry returned HTTP {}",
                retry.status()
            );
            retry.json().await.expect("transmission retry json")
        };

        // `arguments` holds `torrent-added` or `torrent-duplicate`.
        assert_eq!(
            resp.get("result").and_then(|v| v.as_str()),
            Some("success"),
            "Transmission torrent-add result: {resp}"
        );
        let args = resp.get("arguments").expect("missing arguments");
        let added = args
            .get("torrent-added")
            .or_else(|| args.get("torrent-duplicate"))
            .expect("neither torrent-added nor torrent-duplicate in response");
        added
            .get("hashString")
            .and_then(|v| v.as_str())
            .expect("missing hashString")
            .to_string()
    }

    /// Live smoke for `add_torrent_with_file_filter` narrowing and the
    /// re-narrow keeping earlier choices.
    ///
    ///     RYOKAN_TRANSMISSION_E2E=1 cargo test \
    ///       transmission::tests::live_smoke_narrowed -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live Transmission at localhost:9091 + transmission-create"]
    async fn live_smoke_narrowed() {
        if std::env::var("RYOKAN_TRANSMISSION_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_TRANSMISSION_E2E=1 to run against localhost:9091)");
            return;
        }
        let Some((_tmp_guard, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let base_url = "http://localhost:9091";
        let user = "transmission";
        let pass = "transmission";
        let label = "ryokan-e2e-narrow";

        let info_hash =
            upload_torrent_file_transmission(base_url, user, pass, label, &torrent_path).await;
        eprintln!("uploaded testpack hash={info_hash}");

        let client = TransmissionClient::new(base_url, user, pass, label);

        let files = client
            .get_files(&info_hash)
            .await
            .expect("get_files should return metadata immediately");
        assert_eq!(
            files.len(),
            7,
            "synthetic testpack should have 7 files, got {}",
            files.len()
        );
        assert!(
            files.iter().all(|f| f.wanted),
            "all files should start wanted=true before narrow"
        );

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
                assert_eq!(sorted_kept, sorted_expected);
            }
            other => panic!("C1 expected Filtered, got {other:?}"),
        }

        let files_after_c1 = client.get_files(&info_hash).await.expect("get_files C1");
        for (i, f) in files_after_c1.iter().enumerate() {
            let should_be_wanted = episode_indices.contains(&i);
            assert_eq!(
                f.wanted, should_be_wanted,
                "C1 post-narrow: [{i}] ({}) wanted={} expected={}",
                f.name, f.wanted, should_be_wanted
            );
        }
        eprintln!("C1 narrowing verified");

        let expanded_indices: Vec<usize> = files_after_c1
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                (f.name.contains("episode_") || f.name.contains("sample")).then_some(i)
            })
            .collect();
        assert_eq!(expanded_indices.len(), 6);

        let expected_expanded = expanded_indices.clone();
        let outcome2 = client
            .add_torrent_with_file_filter(&magnet, &info_hash, &mut |_names| {
                Some(expected_expanded.clone())
            })
            .await
            .expect("add_torrent_with_file_filter C2 failed");
        assert!(matches!(outcome2, SelectiveOutcome::Filtered(_)));

        let files_after_c2 = client.get_files(&info_hash).await.expect("get_files C2");
        for (i, f) in files_after_c2.iter().enumerate() {
            let should_be_wanted = expanded_indices.contains(&i);
            assert_eq!(
                f.wanted, should_be_wanted,
                "C2 post-renarrow: [{i}] ({}) wanted={} expected={}",
                f.name, f.wanted, should_be_wanted
            );
        }
        eprintln!("C2 re-narrow verified");

        client
            .delete(&info_hash, true)
            .await
            .expect("delete(hash, true) failed");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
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
        eprintln!("A7 delete(true) verified");
        eprintln!("narrowed-smoke passed");
    }

    /// Live smoke: `list_scoped` leaves out a torrent with another label.
    ///
    ///     RYOKAN_TRANSMISSION_E2E=1 cargo test \
    ///       transmission::tests::live_smoke_scoped_exclusion -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live Transmission at localhost:9091 + transmission-create"]
    async fn live_smoke_scoped_exclusion() {
        if std::env::var("RYOKAN_TRANSMISSION_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_TRANSMISSION_E2E=1 to run against localhost:9091)");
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
        let base_url = "http://localhost:9091";
        let user = "transmission";
        let pass = "transmission";
        let ryokan_label = "ryokan-e2e-scope";
        let foreign_label = "other-tool-scope";

        let ryokan_hash =
            upload_torrent_file_transmission(base_url, user, pass, ryokan_label, &torrent1).await;
        let foreign_hash =
            upload_torrent_file_transmission(base_url, user, pass, foreign_label, &torrent2).await;
        eprintln!("ryokan={ryokan_hash} foreign={foreign_hash}");
        assert_ne!(ryokan_hash, foreign_hash);

        let client = TransmissionClient::new(base_url, user, pass, ryokan_label);
        let list = client.list_scoped().await.expect("list_scoped");

        assert!(
            list.iter()
                .any(|t| t.hash.eq_ignore_ascii_case(&ryokan_hash)),
            "B2: Ryokan-labeled torrent must appear"
        );
        assert!(
            !list
                .iter()
                .any(|t| t.hash.eq_ignore_ascii_case(&foreign_hash)),
            "B2: foreign-labeled torrent must NOT appear (found {foreign_hash})"
        );
        eprintln!("B2 scoped exclusion verified");

        client
            .delete(&ryokan_hash, true)
            .await
            .expect("cleanup ryokan");
        let foreign_client = TransmissionClient::new(base_url, user, pass, foreign_label);
        foreign_client
            .delete(&foreign_hash, true)
            .await
            .expect("cleanup foreign");
        eprintln!("scoped-exclusion smoke passed");
    }

    /// Live smoke for the error paths.
    #[tokio::test]
    #[ignore = "requires live Transmission at localhost:9091"]
    async fn live_smoke_error_paths() {
        if std::env::var("RYOKAN_TRANSMISSION_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let client = TransmissionClient::new(
            "http://localhost:9091",
            "transmission",
            "transmission",
            "ryokan-e2e-errs",
        );
        let fake_hash = "0000000000000000000000000000000000000000";

        let result = client.delete(fake_hash, false).await;
        eprintln!("F1 Transmission delete(non-existent) → {result:?}");

        let result = client.get_files(fake_hash).await;
        eprintln!("F2 Transmission get_files(non-existent) → {result:?}");
        if let Ok(files) = result {
            assert!(files.is_empty(), "F2: Ok result must be empty");
        }

        let result = client
            .add_torrent("this-is-not-a-valid-url-or-magnet", fake_hash)
            .await;
        eprintln!("F3 Transmission add(malformed) → {result:?}");
        assert!(
            result.is_err(),
            "F3: add_torrent with malformed URL must return Err (got {result:?})"
        );

        eprintln!("error-paths smoke passed");
    }

    /// Live smoke for state and progress mapping.
    #[tokio::test]
    #[ignore = "requires live Transmission at localhost:9091 + transmission-create"]
    async fn live_smoke_state_progress() {
        if std::env::var("RYOKAN_TRANSMISSION_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let Some((_tmp, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let base_url = "http://localhost:9091";
        let user = "transmission";
        let pass = "transmission";
        let label = "ryokan-e2e-state";

        let info_hash =
            upload_torrent_file_transmission(base_url, user, pass, label, &torrent_path).await;
        let client = TransmissionClient::new(base_url, user, pass, label);

        async fn poll_until_state(
            client: &TransmissionClient,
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
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            let list = client.list_scoped().await.expect("list_scoped");
            list.iter()
                .find(|t| t.hash.eq_ignore_ascii_case(hash))
                .cloned()
                .unwrap_or_else(|| panic!("torrent never appeared"))
        }

        let t = poll_until_state(
            &client,
            &info_hash,
            &[DownloadItemState::Paused, DownloadItemState::PausedComplete],
        )
        .await;
        eprintln!(
            "E1 Transmission paused: state={:?} ({}) progress={}",
            t.state_kind, t.state, t.progress
        );
        assert!(matches!(
            t.state_kind,
            DownloadItemState::Paused | DownloadItemState::PausedComplete
        ));
        assert!((0.0..=1.0).contains(&t.progress));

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
            "E1 Transmission resumed: state={:?} ({}) progress={}",
            t.state_kind, t.state, t.progress
        );
        assert!(matches!(
            t.state_kind,
            DownloadItemState::Downloading
                | DownloadItemState::DownloadingStalled
                | DownloadItemState::DownloadingQueued
                | DownloadItemState::CheckingDownload
        ));

        client.pause(&info_hash).await.expect("pause");
        let t = poll_until_state(
            &client,
            &info_hash,
            &[DownloadItemState::Paused, DownloadItemState::PausedComplete],
        )
        .await;
        eprintln!(
            "E1 Transmission re-paused: state={:?} ({}) progress={}",
            t.state_kind, t.state, t.progress
        );
        assert!(matches!(
            t.state_kind,
            DownloadItemState::Paused | DownloadItemState::PausedComplete
        ));

        client.delete(&info_hash, true).await.expect("cleanup");
        eprintln!("state-progress smoke passed");
    }
}

/// Trait methods over a mocked `/transmission/rpc`.
#[cfg(test)]
mod wiremock_tests;
