//! rtorrent implementation of [`DownloadClient`]: XML-RPC over HTTP to
//! `/RPC2` (ruTorrent's web server or a mod_scgi bridge; raw SCGI is not
//! supported).
//!
//! Wire quirks (rtorrent 0.9.8, ruTorrent LSIO container):
//! - Hashes are uppercase on the wire. Callers pass lowercase; every helper
//!   uppercases.
//! - Every method takes a target: the hash for `d.*`, `"<HASH>:f<index>"`
//!   for `f.*`, an empty string for `d.multicall2`.
//! - `load.*` returns `0` whatever comes of the load, a duplicate and a
//!   refused file included, so the add checks the hash list before and after.
//! - A link given to `load.start_verbose` is fetched after the call answers.
//!   A redirect to a magnet, an error or a slow link then loses the release
//!   without a word, so the add reads the link itself and hands over the file.
//! - File priority is 0/1, and nothing takes effect until
//!   `d.update_priorities(<hash>)` runs.
//! - `d.erase` leaves the data on disk; the delete removes the item's own
//!   files itself. Another torrent can save into the same folder, so a
//!   folder goes only when it is left empty.
//! - `d.base_path` is empty on closed or stopped torrents and after a
//!   restart: fall back to `d.directory + "/" + d.name`.
//! - A pack's `d.directory` is its own folder, and `f.path` starts below
//!   it. Both are turned into the other clients' shape (`pack_save_path`).
//! - Before metadata arrives, `base_path` is `.../{HASH}.meta` with one
//!   1-byte file. Metadata is ready once it no longer ends in `.meta`.
//! - Sizes, rates and most counters come as `<i8>`; the decoder takes `<i4>`
//!   too.

use async_trait::async_trait;
use reqwest::Client;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use crate::services::post_processing::client_paths::ClientPathMap;
use crate::services::torrent_file::{self, FetchedRelease, LinkError, TorrentFile};

mod xmlrpc;

use xmlrpc::{XmlValue, decode_response, encode_request, xml_attr_escape};

/// Longer than the other clients' 10s: cold DHT on a fresh rtorrent takes
/// longer, and falling back to a full download is worse than waiting.
const METADATA_WAIT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a load has to show in the list. A file and a magnet are there
/// on the next turn of rtorrent's loop; the rest is for a busy one.
const LISTED_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(10)
};

/// The same for a link rtorrent fetches itself: it gives each one 60 s from
/// when it was queued.
const LINK_WAIT: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(65)
};

/// Base URL to XML-RPC endpoint: trims trailing slashes and appends `/RPC2`
/// unless it already ends in it (any case). Empty stays empty. Done here,
/// not at save time, so the stored URL stays as typed.
fn canonicalize_endpoint(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.to_ascii_lowercase().ends_with("/rpc2") {
        return trimmed.to_string();
    }
    format!("{}/RPC2", trimmed)
}

pub struct RtorrentClient {
    /// Full XML-RPC URL (e.g. `http://host:8081/RPC2`).
    endpoint: String,
    user: String,
    password: String,
    label: String,
    /// The client row's Download path: where Ryokan sees rtorrent's download
    /// folder. Blank when both see the same paths.
    download_path: String,
    http: Client,
}

impl RtorrentClient {
    pub fn new(base_url: &str, user: &str, password: &str, label: &str) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(15))
            .build()
            .expect("Failed to build HTTP client");

        Self {
            endpoint: canonicalize_endpoint(base_url),
            user: user.to_string(),
            password: password.to_string(),
            label: if label.is_empty() {
                "ryokan".to_string()
            } else {
                label.to_string()
            },
            download_path: String::new(),
            http,
        }
    }

    pub fn with_download_path(mut self, download_path: &str) -> Self {
        self.download_path = download_path.to_string();
        self
    }

    /// One XML-RPC round trip: the single `<param>` value, or the fault.
    async fn call(&self, method: &str, params: &[XmlValue]) -> Result<XmlValue, String> {
        let body = encode_request(method, params);
        let mut req = self
            .http
            .post(&self.endpoint)
            .header("Content-Type", "text/xml")
            .body(body);
        if !self.user.is_empty() || !self.password.is_empty() {
            req = req.basic_auth(&self.user, Some(&self.password));
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("rtorrent request failed: {}", e.without_url()))?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err("rtorrent auth failed: check username/password".into());
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("rtorrent HTTP {status}: {}", body.trim()));
        }
        let text = resp
            .text()
            .await
            .map_err(|e| format!("rtorrent response read failed: {}", e.without_url()))?;
        decode_response(&text)
    }

    /// Call a method whose target is the torrent hash (uppercased).
    async fn call_on_torrent(
        &self,
        method: &str,
        info_hash: &str,
        extra: &[XmlValue],
    ) -> Result<XmlValue, String> {
        let hash_uc = info_hash.to_ascii_uppercase();
        let mut params = vec![XmlValue::String(hash_uc)];
        params.extend_from_slice(extra);
        self.call(method, &params).await
    }

    /// `d.multicall2` over the `main` view; columns in getter order.
    async fn main_view(&self, getters: &[&str]) -> Result<Vec<Vec<XmlValue>>, String> {
        let mut params = vec![
            XmlValue::String(String::new()),
            XmlValue::String("main".into()),
        ];
        for g in getters {
            params.push(XmlValue::String((*g).into()));
        }
        let resp = self.call("d.multicall2", &params).await?;
        let rows = resp
            .into_array()
            .ok_or("d.multicall2 did not return an array")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let cols = row
                .into_array()
                .ok_or("d.multicall2 row was not an array")?;
            out.push(cols);
        }
        Ok(out)
    }

    async fn file_list(&self, info_hash: &str) -> Result<Vec<FileRow>, String> {
        let hash_uc = info_hash.to_ascii_uppercase();
        let params = vec![
            XmlValue::String(hash_uc),
            XmlValue::String(String::new()),
            XmlValue::String("f.path=".into()),
            XmlValue::String("f.size_bytes=".into()),
            XmlValue::String("f.priority=".into()),
            XmlValue::String("f.completed_chunks=".into()),
            XmlValue::String("f.size_chunks=".into()),
        ];
        let resp = self.call("f.multicall", &params).await?;
        let rows = resp
            .into_array()
            .ok_or("f.multicall did not return an array")?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let cols = row.into_array().ok_or("f.multicall row was not an array")?;
            if cols.len() < 5 {
                return Err("f.multicall row had < 5 columns".into());
            }
            out.push(FileRow {
                path: cols[0].as_string().unwrap_or_default().to_string(),
                size: cols[1].as_int().unwrap_or(0),
                priority: cols[2].as_int().unwrap_or(1) as i32,
                completed_chunks: cols[3].as_int().unwrap_or(0),
                size_chunks: cols[4].as_int().unwrap_or(0),
            });
        }
        Ok(out)
    }

    /// What a delete with files may remove for this item: its own files,
    /// by its file list, less any that another item in the client holds.
    /// `None` when the item is not listed or `safe_delete_target` refuses.
    async fn data_to_delete(&self, info_hash: &str) -> Result<Option<ItemData>, String> {
        // `d.is_multi_file=` tells a pack's own folder from a save root.
        // If the call faults, retry without it: every item then reads as
        // single-file, which only ever removes less.
        let rows = match self
            .main_view(&[
                "d.hash=",
                "d.base_path=",
                "d.directory=",
                "d.name=",
                "d.complete=",
                "d.is_multi_file=",
                "d.timestamp.started=",
            ])
            .await
        {
            Ok(rows) => rows,
            Err(_) => {
                self.main_view(&[
                    "d.hash=",
                    "d.base_path=",
                    "d.directory=",
                    "d.name=",
                    "d.complete=",
                ])
                .await?
            }
        };
        let (own, others): (Vec<ItemPaths>, Vec<ItemPaths>) = rows
            .iter()
            .filter_map(|cols| ItemPaths::from_row(cols))
            .partition(|item| item.hash.eq_ignore_ascii_case(info_hash));
        let Some(item) = own.into_iter().next() else {
            return Ok(None);
        };
        let Some(target) = safe_delete_target(
            &item.base_path,
            &item.directory,
            &item.name,
            item.multi_file == Some(true),
        ) else {
            return Ok(None);
        };
        let target = clean_path(&target);
        let files = if item.multi_file == Some(false) {
            vec![target.clone()]
        } else {
            let listed = self.file_list(info_hash).await?;
            item.files_under(&target, &listed)
        };

        // A folder is named after the torrent, not its hash, so another
        // torrent can live in it and even hold the same files. Only one
        // whose own folder is above one of these files can.
        let mut theirs: HashSet<PathBuf> = HashSet::new();
        for other in &others {
            let folder = clean_path(&other.directory);
            theirs.extend(other.whole_paths());
            if other.multi_file != Some(false) && files.iter().any(|f| f.starts_with(&folder)) {
                let listed = self.file_list(&other.hash).await?;
                theirs.extend(listed.iter().filter_map(|f| file_under(&folder, &f.path)));
            }
        }
        Ok(Some(ItemData::new(
            target,
            files,
            item.complete,
            item.started,
            &theirs,
        )))
    }

    /// Whether the client holds this hash (duplicate adds are silent).
    async fn hash_exists(&self, info_hash: &str) -> Result<bool, String> {
        let rows = self.main_view(&["d.hash="]).await?;
        let hash_uc = info_hash.to_ascii_uppercase();
        Ok(rows
            .into_iter()
            .filter_map(|row| row.into_iter().next())
            .any(|v| {
                v.as_string()
                    .map(|s| s.eq_ignore_ascii_case(&hash_uc))
                    .unwrap_or(false)
            }))
    }

    /// The folder a pack's file names get in front ([`pack_save_path`]);
    /// `None` for an item without its own. Ask once metadata is in.
    async fn pack_folder(&self, info_hash: &str) -> Result<Option<String>, String> {
        let multi_file = self
            .call_on_torrent("d.is_multi_file", info_hash, &[])
            .await?;
        if multi_file.as_int().unwrap_or(0) == 0 {
            return Ok(None);
        }
        let directory = self.call_on_torrent("d.directory", info_hash, &[]).await?;
        let name = self.call_on_torrent("d.name", info_hash, &[]).await?;
        let (directory, name) = (
            directory.as_string().unwrap_or_default(),
            name.as_string().unwrap_or_default(),
        );
        Ok(pack_save_path(directory, name, true).map(|_| name.to_string()))
    }

    /// The torrent rtorrent holds under this hash, if any.
    async fn find(&self, info_hash: &str) -> Result<Option<Held>, String> {
        let rows = self
            .main_view(&[
                "d.hash=",
                "d.complete=",
                "d.is_active=",
                "d.is_partially_done=",
                "d.wanted_chunks=",
                "d.completed_chunks=",
                "d.custom1=",
            ])
            .await?;
        Ok(rows
            .iter()
            .find(|cols| {
                cols.first()
                    .and_then(|v| v.as_string())
                    .is_some_and(|h| h.eq_ignore_ascii_case(info_hash))
            })
            .map(|cols| Held::from_row(cols)))
    }

    /// `add_torrent`, with the hash the torrent has in rtorrent.
    async fn add(&self, url: &str, info_hash: &str, purpose: Purpose) -> Result<Added, String> {
        super::check_release_url(url)?;

        // rtorrent accepts duplicate adds silently, so check first. This
        // lists every torrent in the daemon; a seedbox with thousands pays
        // that per add.
        if info_hash.is_empty() {
            return self.load(url, info_hash, purpose).await;
        }
        match self.find(info_hash).await {
            Ok(Some(held)) => {
                self.adopt(info_hash, &held, purpose).await?;
                Ok(Added::already_present(info_hash.to_string()))
            }
            Ok(None) => self.load(url, info_hash, purpose).await,
            // The picker skips the files of a torrent it added and deletes
            // it on Cancel, and a narrowing skips files too, so both have to
            // know whose it is.
            Err(e) if purpose != Purpose::Grab => Err(e),
            Err(e) => {
                // Fall through: rtorrent ignores a duplicate, and a lasting
                // network or auth problem fails the load below with a
                // clearer error.
                tracing::debug!(
                    target: "ryokan::download_client::rtorrent",
                    error = %e,
                    "duplicate pre-check failed; falling through to the load"
                );
                let added = self.load(url, info_hash, purpose).await?;
                // What the load added has our label from its first
                // appearance. Without it, the torrent was there before.
                match self.find(&added.hash).await {
                    Ok(Some(held)) if held.label.as_deref() != Some(&self.label) => {
                        self.adopt(&added.hash, &held, purpose).await?;
                        Ok(Added::already_present(added.hash))
                    }
                    _ => Ok(added),
                }
            }
        }
    }

    /// Whether a torrent that was in rtorrent before the add still has to
    /// get our label: not when it has it, and it does when it has none. One
    /// under another label is another app's or the user's, and what Ryokan
    /// follows it also removes, so that is an error, as is a label rtorrent
    /// did not say.
    fn needs_label(&self, held: &Held) -> Result<bool, String> {
        let Some(label) = held.label.as_deref() else {
            return Err(
                "rTorrent has this release already and does not say under which label.".to_string(),
            );
        };
        if label == self.label {
            return Ok(false);
        }
        // ruTorrent keeps a label percent-encoded, and `list_scoped` does
        // not find ours written that way.
        let shown = urlencoding::decode(label).unwrap_or(label.into());
        if shown.trim().is_empty() || shown == self.label {
            return Ok(true);
        }
        Err(super::held_under_another_label(
            "rTorrent",
            &shown,
            &self.label,
        ))
    }

    /// Adopt an existing torrent: one with no label gets ours, so
    /// `list_scoped` sees it. One that stopped short of its files is started,
    /// or the grab would wait on it for good. One that is another app's is
    /// refused and left as it is.
    ///
    /// The picker only looks. Cancel puts nothing back, so the label waits
    /// for the commit (`take_over`).
    async fn adopt(&self, info_hash: &str, held: &Held, purpose: Purpose) -> Result<(), String> {
        let needs_label = self.needs_label(held)?;
        let start = match purpose {
            Purpose::Grab => held.halted && !held.wanted_done,
            Purpose::Narrow => held.halted,
            Purpose::Preview => return Ok(()),
        };
        if start {
            self.resume(info_hash).await?;
        }
        if needs_label {
            self.set_label(info_hash).await?;
        }
        Ok(())
    }

    async fn set_label(&self, info_hash: &str) -> Result<(), String> {
        self.call_on_torrent(
            "d.custom1.set",
            info_hash,
            &[XmlValue::String(self.label.clone())],
        )
        .await
        .map(|_| ())
    }

    /// Load a release the pre-check did not find, and see it listed.
    async fn load(&self, url: &str, info_hash: &str, purpose: Purpose) -> Result<Added, String> {
        let url = url.trim();
        let release = read_release(url).await?;
        let hash = match &release {
            Release::File(file) => file.hash.clone(),
            Release::Magnet(uri) => torrent_file::magnet_info_hash(uri)
                .unwrap_or_else(|| info_hash.to_ascii_lowercase()),
        };
        // An indexer can list a release under no hash or a wrong one.
        if !hash.eq_ignore_ascii_case(info_hash)
            && let Some(held) = self.find(&hash).await?
        {
            self.adopt(&hash, &held, purpose).await?;
            return Ok(Added::already_present(hash));
        }
        // A magnet has to run to get its file list.
        let start = purpose != Purpose::Preview;
        let running = start || matches!(release, Release::Magnet(_));
        let (by_file, by_link) = if start {
            ("load.raw_start", "load.start_verbose")
        } else {
            ("load.raw", "load.verbose")
        };
        match release {
            Release::Magnet(uri) => {
                self.call_load("load.start_verbose", XmlValue::String(uri))
                    .await?;
                self.expect_listed(&hash, LISTED_WAIT).await?;
            }
            Release::File(file) => {
                match self.call_load(by_file, XmlValue::Base64(file.bytes)).await {
                    Ok(()) => self.expect_listed(&hash, LISTED_WAIT).await?,
                    // rtorrent and the web server before it cap a request's
                    // size (512 KB by default on 0.9), which a big pack's
                    // file goes over. The link is small, so rtorrent gets
                    // that and fetches the file itself.
                    Err(refused) => {
                        tracing::debug!(
                            target: "ryokan::download_client::rtorrent",
                            error = %refused,
                            "the .torrent was refused; handing over its link"
                        );
                        self.call_load(by_link, XmlValue::String(url.to_string()))
                            .await?;
                        self.expect_listed(&hash, LINK_WAIT).await.map_err(|e| {
                            // The list was just read, so rtorrent is up. A
                            // 502 its web server gave the file must not end
                            // a sync as an unreachable client does.
                            if crate::services::upgrade::client_unreachable(&refused) {
                                return e;
                            }
                            format!("{e} It did not take the .torrent file either: {refused}")
                        })?;
                    }
                }
            }
        }
        Ok(Added {
            outcome: AddOutcome::Added,
            hash,
            running,
        })
    }

    /// `load.*` takes (target, source, commands...). The commands run before
    /// the torrent starts, so the label is there from its first appearance
    /// in `main`.
    async fn call_load(&self, method: &str, source: XmlValue) -> Result<(), String> {
        let label_cmd = format!("d.custom1.set=\"{}\"", xml_attr_escape(&self.label));
        self.call(
            method,
            &[
                XmlValue::String(String::new()),
                source,
                XmlValue::String(label_cmd),
            ],
        )
        .await?;
        Ok(())
    }

    /// Wait for rtorrent to list what was just loaded, and fail when it does
    /// not. A list that can't be read says nothing about the load, so then
    /// the add counts as done.
    async fn expect_listed(&self, info_hash: &str, budget: Duration) -> Result<(), String> {
        if info_hash.is_empty() {
            return Ok(());
        }
        let start = Instant::now();
        let mut delay = Duration::from_millis(100);
        loop {
            let last_look = start.elapsed() >= budget;
            match self.hash_exists(info_hash).await {
                Ok(true) => return Ok(()),
                Ok(false) if last_look => {
                    return Err(
                        "rTorrent did not add the release. rTorrent's own log may say why."
                            .to_string(),
                    );
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::debug!(
                        target: "ryokan::download_client::rtorrent",
                        error = %e,
                        "could not list torrents after a load"
                    );
                    if last_look {
                        return Ok(());
                    }
                }
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(1));
        }
    }
}

/// A release as rtorrent is handed it.
enum Release {
    Magnet(String),
    File(TorrentFile),
}

/// rtorrent is only handed the release itself: it says nothing of a link
/// it could not use.
async fn read_release(url: &str) -> Result<Release, String> {
    if torrent_file::is_magnet(url) {
        return Ok(Release::Magnet(url.to_string()));
    }
    match torrent_file::fetch_release(url, torrent_file::LINK_TIMEOUT).await {
        Ok(FetchedRelease::Torrent(file)) => Ok(Release::File(file)),
        Ok(FetchedRelease::Magnet(uri)) => Ok(Release::Magnet(uri)),
        Ok(FetchedRelease::Nzb) => Err(super::link_error(
            "it is an NZB, and rTorrent takes torrents",
        )),
        Ok(FetchedRelease::NoRelease) => Err(super::link_error("it is a web page")),
        Err(LinkError::TooSlow) => Err(super::link_too_slow(torrent_file::LINK_TIMEOUT)),
        Err(e) => Err(super::link_error(&e.to_string())),
    }
}

/// What an add is for, which decides what it does with a torrent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// Download it.
    Grab,
    /// The caller turns files on and off right after.
    Narrow,
    /// The file picker: nothing starts before Confirm.
    Preview,
}

/// A torrent that was in rtorrent before the add.
struct Held {
    /// Neither running nor complete. Also false when rtorrent did not say:
    /// nothing is started on a guess.
    halted: bool,
    /// Every file it was left with is there; others are skipped.
    wanted_done: bool,
    /// Empty for none, `None` when rtorrent did not say.
    label: Option<String>,
}

impl Held {
    /// From the columns [`RtorrentClient::find`] asks for.
    fn from_row(cols: &[XmlValue]) -> Self {
        let int_at = |i: usize| cols.get(i).and_then(|v| v.as_int());
        Self {
            halted: int_at(1) == Some(0) && int_at(2) == Some(0),
            wanted_done: wanted_done(int_at(3), int_at(4), int_at(5)),
            label: cols.get(6).and_then(|v| v.as_string()).map(str::to_string),
        }
    }
}

/// Whether every wanted chunk is there, from `d.is_partially_done`,
/// `d.wanted_chunks` and `d.completed_chunks`. Completed chunks rule out the
/// picker's preview, where every file is skipped and nothing is downloaded.
/// Measured on 0.16.29, the three hold when stopped, closed and reloaded.
fn wanted_done(partially: Option<i64>, wanted: Option<i64>, completed: Option<i64>) -> bool {
    partially.is_some_and(|v| v != 0) && wanted == Some(0) && completed.is_some_and(|v| v > 0)
}

/// What came of an add.
struct Added {
    outcome: AddOutcome,
    /// The torrent's own hash, which an indexer can have wrong or not have.
    hash: String,
    /// Whether the add started it.
    running: bool,
}

impl Added {
    fn already_present(hash: String) -> Self {
        Self {
            outcome: AddOutcome::AlreadyPresent,
            hash,
            running: false,
        }
    }
}

struct FileRow {
    /// Below the pack's own folder, which is not in it.
    path: String,
    size: i64,
    priority: i32,
    completed_chunks: i64,
    size_chunks: i64,
}

/// Where one item's data is, as `d.multicall2` reports it.
struct ItemPaths {
    hash: String,
    base_path: String,
    directory: String,
    name: String,
    /// Every chunk is there. Never for an item with a file skipped, which
    /// rTorrent does not finish either: it runs no finish event for it.
    complete: bool,
    /// `None` when rTorrent did not say.
    multi_file: Option<bool>,
    /// When rTorrent first started it, in unix seconds. Kept through a stop
    /// and a restart. 0 for never, `None` when rTorrent did not say.
    started: Option<i64>,
}

impl ItemPaths {
    fn from_row(cols: &[XmlValue]) -> Option<Self> {
        if cols.len() < 4 {
            return None;
        }
        let text = |i: usize| cols[i].as_string().unwrap_or_default().to_string();
        Some(Self {
            hash: text(0),
            base_path: text(1),
            directory: text(2),
            name: text(3),
            complete: cols.get(4).and_then(|v| v.as_int()).unwrap_or(0) != 0,
            multi_file: cols.get(5).and_then(|v| v.as_int()).map(|v| v != 0),
            started: cols.get(6).and_then(|v| v.as_int()),
        })
    }

    /// The item's files on disk, by its file list. One file named like
    /// `target` is `target` itself unless the item is a pack.
    fn files_under(&self, target: &Path, listed: &[FileRow]) -> Vec<PathBuf> {
        if self.multi_file != Some(true)
            && matches!(listed, [one] if target.file_name().is_some_and(|n| n == one.path.as_str()))
        {
            return vec![target.to_path_buf()];
        }
        listed
            .iter()
            .filter_map(|f| file_under(target, &f.path))
            .collect()
    }

    /// The item's own path, whichever way rTorrent gives it: the file of
    /// a single-file item, the folder of a pack.
    fn whole_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if !self.base_path.is_empty() && !self.base_path.ends_with(".meta") {
            paths.push(clean_path(&self.base_path));
        }
        if self.multi_file == Some(true) {
            paths.push(clean_path(&self.directory));
        } else if !self.directory.is_empty() && !self.name.is_empty() {
            paths.push(clean_path(&self.directory).join(&self.name));
        }
        paths
    }
}

/// A path without trailing or doubled slashes.
fn clean_path(path: &str) -> PathBuf {
    Path::new(path).components().collect()
}

/// `name` below `folder`, or `None` when it would not be: an absolute
/// name or one with `..` in it.
fn file_under(folder: &Path, name: &str) -> Option<PathBuf> {
    let name = Path::new(name);
    let stays = name
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    (stays && name.components().next().is_some()).then(|| folder.join(name).components().collect())
}

/// The files a delete removes and the folders it may leave empty.
#[derive(Debug, PartialEq, Eq)]
struct ItemData {
    /// The item's own path in rtorrent, above or equal to every other here.
    target: PathBuf,
    files: Vec<PathBuf>,
    /// The folders those files are in, up to the item's own, deepest
    /// first. Each goes only when it is empty.
    folders: Vec<PathBuf>,
    /// How many of the item's files another item holds too.
    shared: usize,
    /// rTorrent has all of it ([`ItemPaths::complete`]).
    complete: bool,
    /// [`ItemPaths::started`].
    started: Option<i64>,
    /// The paths of the client's other items.
    others: Vec<PathBuf>,
}

impl ItemData {
    /// `theirs` are the paths of the client's other items.
    fn new(
        target: PathBuf,
        files: Vec<PathBuf>,
        complete: bool,
        started: Option<i64>,
        theirs: &HashSet<PathBuf>,
    ) -> Self {
        let (shared, own): (Vec<PathBuf>, Vec<PathBuf>) =
            files.into_iter().partition(|f| theirs.contains(f));
        // A path sorts after every folder above it, so reversed order is
        // deepest first.
        let folders: BTreeSet<PathBuf> = own
            .iter()
            .flat_map(|f| f.ancestors().skip(1))
            .filter(|dir| dir.starts_with(&target))
            // Empty or not, a folder another item saves into is not left over.
            .filter(|dir| !theirs.iter().any(|t| t.starts_with(dir)))
            .map(Path::to_path_buf)
            .collect();
        Self {
            files: own,
            folders: folders.into_iter().rev().collect(),
            shared: shared.len(),
            complete,
            started,
            others: theirs.iter().cloned().collect(),
            target,
        }
    }

    /// Blocking. A file that is gone already (a move-mode import took it)
    /// is no error, and a folder holding anything else stays. The paths are
    /// rtorrent's, and removed where Ryokan sees them.
    fn remove(&self, download_path: &str) -> Option<DataLeft> {
        let local = match find_data(&self.target, self.complete, &self.others, download_path) {
            Ok(local) => local,
            Err(left) => return Some(left),
        };
        let seen_at = |path: &Path| match path.strip_prefix(&self.target) {
            Ok(rest) if !rest.as_os_str().is_empty() => local.join(rest),
            _ => local.clone(),
        };
        let mut older = false;
        for file in &self.files {
            let at = seen_at(file);
            if self.was_there_before(&at) {
                older = true;
            } else {
                let _ = std::fs::remove_file(at);
            }
        }
        for folder in &self.folders {
            let _ = std::fs::remove_dir(seen_at(folder));
        }
        older.then_some(DataLeft::Older(local))
    }

    /// Blocking. Whether the file at `at` was last written before rTorrent
    /// first started the item. rTorrent makes an item's files at that start
    /// and the move to its finished folder keeps their times, so an older
    /// file is another download's: a copy kept after its torrent went, say.
    /// Seeing rTorrent's own paths doesn't rule that out: when that move
    /// fails on a folder that is there, rTorrent still gives it as the item's.
    fn was_there_before(&self, at: &Path) -> bool {
        let Some(started) = self.started.and_then(|s| u64::try_from(s).ok()) else {
            return false;
        };
        std::fs::metadata(at)
            .and_then(|m| m.modified())
            .is_ok_and(|written| {
                started == 0 || written < UNIX_EPOCH + Duration::from_secs(started)
            })
    }
}

/// Why a delete with files left some.
#[derive(Debug, PartialEq, Eq)]
enum DataLeft {
    /// Another torrent's data is where Ryokan sees this one's.
    Shared,
    /// Another torrent shows that the Download path is not the folder this
    /// one's data is in.
    OtherFolder,
    /// Something of its name is here, in a folder that is only taken for the
    /// right one, and the torrent was not complete.
    Unproven(PathBuf),
    /// Files of these names were here before the torrent was started.
    Older(PathBuf),
    /// Ryokan looked here, and there is not even a folder.
    NoFolder(PathBuf),
    /// Nothing was here, in a folder that is only taken for the right one.
    NotFound(PathBuf),
}

impl DataLeft {
    /// Where Ryokan sees files it left, for the person who removed them.
    fn seen_at(self) -> Option<PathBuf> {
        match self {
            Self::Unproven(at) | Self::Older(at) => Some(at),
            Self::Shared | Self::OtherFolder | Self::NoFolder(_) | Self::NotFound(_) => None,
        }
    }

    fn log(&self, target: &Path) {
        let path = target.display();
        let why = match self {
            Self::Shared => {
                "another torrent in rTorrent has its files in the same place".to_string()
            }
            Self::OtherFolder => "Ryokan does not see the folder they are in. The client's \
                 Download path is another of rTorrent's folders"
                .to_string(),
            Self::Unproven(at) => format!(
                "rTorrent did not have all of it, and what Ryokan sees at {} may be another \
                 download's. Check that the client's Download path is the folder that holds \
                 rTorrent's unfinished downloads too",
                at.display()
            ),
            Self::Older(at) => format!(
                "some or all of what Ryokan sees at {} was there before rTorrent started it, and \
                 may be another download's",
                at.display()
            ),
            Self::NoFolder(at) => format!(
                "there is no folder at {}, where Ryokan looks for them. Check the client's \
                 Download path",
                at.parent().unwrap_or(at).display()
            ),
            // Also how it ends when an import moved the files, so no warning.
            Self::NotFound(at) => {
                tracing::info!(
                    target: "ryokan::download_client::rtorrent",
                    %path,
                    "removed a torrent from rTorrent and found none of its files at {}. If no \
                     import moved them, check the client's Download path",
                    at.display()
                );
                return;
            }
        };
        tracing::warn!(
            target: "ryokan::download_client::rtorrent",
            %path,
            "removed a torrent from rTorrent and left its files on disk: {why}"
        );
    }
}

/// Blocking. Where Ryokan sees the data of a torrent rtorrent just let go
/// of, or why it stays. `target` is rtorrent's path for it, `complete` says
/// that rtorrent had all of it, `others` are the paths of the torrents it
/// still has.
fn find_data(
    target: &Path,
    complete: bool,
    others: &[PathBuf],
    download_path: &str,
) -> Result<PathBuf, DataLeft> {
    let map_of = |folder: &Path| ClientPathMap::of_folder(&folder.to_string_lossy(), download_path);
    let seen_at =
        |map: &ClientPathMap, path: &Path| PathBuf::from(map.apply(&path.to_string_lossy()));

    let own = map_of(target.parent().unwrap_or(target));
    let local = seen_at(&own, target);
    let mut maps: HashMap<&Path, ClientPathMap> = HashMap::new();
    for other in others {
        let Some(folder) = other.parent() else {
            continue;
        };
        let map = maps.entry(folder).or_insert_with(|| map_of(folder));
        let theirs = seen_at(map, other);
        // One in the item's own folder was compared with it file by file.
        if theirs.starts_with(&local) && !other.starts_with(target) {
            return Err(DataLeft::Shared);
        }
        // A folder Ryokan does not see is taken for the Download path itself,
        // which is right for one that is. Not when another torrent is found
        // there from another folder: what has this one's name there (a v1
        // kept without its torrent) is not this one's. An item in `/` has no
        // folder to tell by.
        if own.guessed() && folder.parent().is_some() && !map.same_root(&own) && theirs.exists() {
            return Err(DataLeft::OtherFolder);
        }
    }

    if local.exists() {
        // A finished torrent is trusted to be here, as its import trusts it.
        // An unfinished one can be in a folder of its own that Ryokan does
        // not see, and this is then another download's, or a finished copy
        // whose torrent is gone. The files' times don't always tell: the two
        // can have downloaded side by side.
        if own.guessed() && !complete {
            Err(DataLeft::Unproven(local))
        } else {
            Ok(local)
        }
    } else if !local.parent().is_some_and(|folder| folder.is_dir()) {
        Err(DataLeft::NoFolder(local))
    } else if own.guessed() {
        Err(DataLeft::NotFound(local))
    } else {
        Ok(local)
    }
}

#[async_trait]
impl DownloadClient for RtorrentClient {
    async fn test(&self) -> Result<String, String> {
        let v = self.call("system.client_version", &[]).await?;
        v.as_string()
            .ok_or_else(|| "rtorrent system.client_version returned non-string".into())
            .map(|s| s.to_string())
    }

    async fn add_torrent(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        Ok(self.add(url, info_hash, Purpose::Grab).await?.outcome)
    }

    /// The torrent's own hash when the caller knew none, or another.
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        info_hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        let added = self.add(url, info_hash, Purpose::Grab).await?;
        if added.hash.eq_ignore_ascii_case(info_hash) {
            return Ok((added.outcome, info_hash.to_string()));
        }
        Ok((added.outcome, added.hash))
    }

    /// Add for the interactive file picker: every file is set to priority 0,
    /// so nothing downloads until the picker's Confirm.
    ///
    /// A `.torrent` is loaded stopped, and Confirm starts it. A magnet has to
    /// run to get its file list, and `d.pause` is soft (peers keep talking and
    /// chunks can still arrive), so it is added running, skipped once the list
    /// is there and only then paused.
    async fn add_torrent_paused(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        let Added {
            outcome,
            hash,
            running,
        } = self.add(url, info_hash, Purpose::Preview).await?;

        if hash.is_empty() {
            // Nothing to address the torrent by; it may be left running.
            return Ok(outcome);
        }

        // Never skip the files of a torrent that was already there: the
        // handler shows its existing state instead.
        if outcome == AddOutcome::AlreadyPresent {
            return Ok(outcome);
        }

        // Wait for metadata. The raw `f.multicall` lists the `<HASH>.meta`
        // placeholder until then, so an empty check is not enough: wait for
        // one non-`.meta` entry, which means the whole list is real.
        let metadata_start = Instant::now();
        let mut metadata_delay = Duration::from_millis(500);
        let file_count = loop {
            match self.file_list(&hash).await {
                Ok(files) if files.iter().any(|f| !f.path.ends_with(".meta")) => {
                    break files.len();
                }
                Ok(_) => {}
                Err(e) => {
                    tracing::debug!(
                        target: "ryokan::download_client::rtorrent",
                        error = %e,
                        "file_list poll failed during paused-add metadata wait"
                    );
                }
            }
            if metadata_start.elapsed() >= METADATA_WAIT_TIMEOUT {
                // As in the other clients: pause and return. The picker
                // shows an error, and the sweep handles the row on its TTL.
                let _ = self.pause(&hash).await;
                return Ok(outcome);
            }
            tokio::time::sleep(metadata_delay).await;
            metadata_delay = (metadata_delay * 2).min(Duration::from_secs(2));
        };

        // Skip every file, then flush with `d.update_priorities` or the
        // writes don't take effect.
        let hash_uc = hash.to_ascii_uppercase();
        for i in 0..file_count {
            self.call(
                "f.priority.set",
                &[
                    XmlValue::String(format!("{hash_uc}:f{i}")),
                    XmlValue::Int(0),
                ],
            )
            .await?;
        }
        self.call("d.update_priorities", &[XmlValue::String(hash_uc)])
            .await?;

        if running {
            self.pause(&hash).await?;
        }
        Ok(outcome)
    }

    /// The label is read again: the picker can have been open for a while.
    async fn take_over(&self, info_hash: &str) -> Result<(), String> {
        let held = self
            .find(info_hash)
            .await?
            .ok_or("rTorrent does not have the torrent any more.")?;
        if self.needs_label(&held)? {
            self.set_label(info_hash).await?;
        }
        Ok(())
    }

    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        info_hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        super::check_release_url(url)?;
        if info_hash.is_empty() {
            return Err("rtorrent selective download requires a known info hash".into());
        }

        self.add(url, info_hash, Purpose::Narrow).await?;

        // Metadata is ready once base_path stops ending in `.meta`.
        // size_bytes / size_files are at least 1 before that (the
        // placeholder), so they can't tell.
        let hash_uc = info_hash.to_ascii_uppercase();
        let poll_params = vec![
            XmlValue::String(String::new()),
            XmlValue::String("main".into()),
            XmlValue::String("d.hash=".into()),
            XmlValue::String("d.base_path=".into()),
        ];
        let start = Instant::now();
        let mut delay = Duration::from_millis(500);
        let files: Vec<FileRow> = loop {
            let rows_resp = self.call("d.multicall2", &poll_params).await?;
            let rows = rows_resp
                .into_array()
                .ok_or("d.multicall2 did not return an array")?;
            let ready = rows.into_iter().any(|row| {
                let cols = row.into_array().unwrap_or_default();
                if cols.len() < 2 {
                    return false;
                }
                let hash_match = cols[0]
                    .as_string()
                    .map(|s| s.eq_ignore_ascii_case(&hash_uc))
                    .unwrap_or(false);
                let base_ready = cols[1]
                    .as_string()
                    .map(|s| !s.is_empty() && !s.ends_with(".meta"))
                    .unwrap_or(false);
                hash_match && base_ready
            });
            if ready {
                break self.file_list(info_hash).await?;
            }
            if start.elapsed() >= METADATA_WAIT_TIMEOUT {
                return Ok(SelectiveOutcome::AwaitingFiles);
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        };

        let folder = self.pack_folder(info_hash).await?;
        let names: Vec<String> = files
            .iter()
            .map(|f| file_name(folder.as_deref(), &f.path))
            .collect();
        let keep_indices = match pick(&names) {
            Some(ids) if !ids.is_empty() && ids.len() < files.len() => ids,
            _ => return Ok(SelectiveOutcome::FullDownload),
        };

        // Idempotent re-narrow: once any file is skipped, only turn new
        // keeps on and leave the existing skips alone.
        let already_narrowed = files.iter().any(|f| f.priority == 0);

        for (i, f) in files.iter().enumerate() {
            let target_prio = if already_narrowed {
                if keep_indices.contains(&i) && f.priority == 0 {
                    Some(1)
                } else {
                    None
                }
            } else if keep_indices.contains(&i) {
                Some(1)
            } else {
                Some(0)
            };
            if let Some(p) = target_prio {
                self.call(
                    "f.priority.set",
                    &[
                        XmlValue::String(format!("{hash_uc}:f{i}")),
                        XmlValue::Int(p as i64),
                    ],
                )
                .await?;
            }
        }

        // Without this the priority writes don't take effect.
        self.call("d.update_priorities", &[XmlValue::String(hash_uc.clone())])
            .await?;

        Ok(SelectiveOutcome::Filtered(keep_indices))
    }

    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        // d.multicall2 has no label filter.
        let mut items = self.list_all().await?;
        items.retain(|item| item.category == self.label);
        Ok(items)
    }

    async fn is_listed(&self, item: &DownloadItem) -> Result<bool, String> {
        Ok(item.category == self.label)
    }

    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        let getters = &[
            "d.hash=",
            "d.name=",
            "d.size_bytes=",
            "d.bytes_done=",
            "d.down.rate=",
            "d.custom1=",
            "d.complete=",
            "d.is_active=",
            "d.hashing=",
            "d.is_open=",
            "d.message=",
            "d.base_path=",
            "d.directory=",
            // Set by the default ratio-group action (`d.try_close= ;
            // d.ignore_commands.set=1`): the one sign of "closed at ratio"
            // as opposed to a manual stop or a restart. A 13-column row
            // reads as not set.
            "d.ignore_commands=",
            // A torrent with a file skipped (the picker, a narrowed pack)
            // never gets `d.complete`: every chunk of the torrent is not
            // there. Its wanted chunks all being done is its finish. A
            // row without them reads as not done.
            "d.is_partially_done=",
            "d.wanted_chunks=",
            "d.completed_chunks=",
            "d.is_multi_file=",
        ];
        let rows = self.main_view(getters).await?;

        let mut out = Vec::with_capacity(rows.len());
        for cols in rows {
            if cols.len() < 13 {
                continue;
            }
            let hash = cols[0].as_string().unwrap_or_default().to_ascii_lowercase();
            let name = cols[1].as_string().unwrap_or_default().to_string();
            let size = cols[2].as_int().unwrap_or(0);
            let bytes_done = cols[3].as_int().unwrap_or(0);
            let dlspeed = cols[4].as_int().unwrap_or(0);
            let custom1 = cols[5].as_string().unwrap_or_default().to_string();
            let complete = cols[6].as_int().unwrap_or(0) != 0;
            let is_active = cols[7].as_int().unwrap_or(0) != 0;
            let hashing = cols[8].as_int().unwrap_or(0) != 0;
            let is_open = cols[9].as_int().unwrap_or(0) != 0;
            let message = cols[10].as_string().unwrap_or_default().to_string();
            let base_path = cols[11].as_string().unwrap_or_default().to_string();
            let directory = cols[12].as_string().unwrap_or_default().to_string();
            let ignore_commands = cols.get(13).and_then(|v| v.as_int()).unwrap_or(0) != 0;
            let int_at = |i: usize| cols.get(i).and_then(|v| v.as_int());
            let done = complete || wanted_done(int_at(14), int_at(15), int_at(16));

            let state_kind = map_state(done, is_active, hashing, is_open, &message);
            let state_str = state_label(state_kind);
            let progress = if done {
                1.0
            } else if size > 0 {
                (bytes_done as f64 / size as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let multi_file = int_at(17).is_some_and(|v| v != 0);
            let (save_path, content_path) = match pack_save_path(&directory, &name, multi_file) {
                Some(save) => (
                    save.to_string(),
                    directory.trim_end_matches('/').to_string(),
                ),
                None => (
                    directory.clone(),
                    content_path(&base_path, &directory, &name),
                ),
            };
            // Only the ratio-group close (closed + ignore flag) is done
            // seeding. A manual stop leaves the item open, a restart reloads
            // it closed without the flag, an error carries a message. A
            // custom group action without the flag never reads as done,
            // which is the safe way to be wrong: the sweep deletes data.
            let seeding_done =
                complete && !is_open && !is_active && ignore_commands && message.is_empty();
            out.push(DownloadItem {
                hash,
                name,
                size,
                progress,
                dlspeed,
                state: state_str.to_string(),
                category: custom1,
                eta: 0,
                save_path,
                content_path,
                state_kind,
                seeding_done,
            });
        }
        Ok(out)
    }

    async fn get_files(&self, info_hash: &str) -> Result<Vec<DownloadFile>, String> {
        let mut files = self.file_list(info_hash).await?;
        // Drop the `<HASH>.meta` placeholder listed before metadata
        // arrives: an empty list is the trait's "not ready", and the
        // picker would otherwise offer the stub as a file.
        files.retain(|f| !f.path.ends_with(".meta"));
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let folder = self.pack_folder(info_hash).await?;
        Ok(files
            .into_iter()
            .map(|f| {
                let progress = if f.size_chunks > 0 {
                    (f.completed_chunks as f64 / f.size_chunks as f64).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                DownloadFile {
                    name: file_name(folder.as_deref(), &f.path),
                    size: f.size,
                    progress,
                    wanted: f.priority != 0,
                }
            })
            .collect())
    }

    async fn pause(&self, info_hash: &str) -> Result<(), String> {
        self.call_on_torrent("d.pause", info_hash, &[]).await?;
        Ok(())
    }

    async fn resume(&self, info_hash: &str) -> Result<(), String> {
        // `d.resume` undoes only a pause. A stopped item (ruTorrent's Stop
        // and its Pause) takes `d.start`, and one rtorrent closed for low
        // disk space takes all three. Each does nothing to an item that is
        // already past it.
        for method in ["d.open", "d.start", "d.resume"] {
            self.call_on_torrent(method, info_hash, &[]).await?;
        }
        Ok(())
    }

    async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), String> {
        if delete_files {
            return self.delete_with_files(info_hash).await.map(|_| ());
        }
        self.call_on_torrent("d.erase", info_hash, &[]).await?;
        Ok(())
    }

    async fn delete_with_files(&self, info_hash: &str) -> Result<Option<PathBuf>, String> {
        // d.erase leaves the data on disk: read what the item holds first,
        // erase, then remove that. A failed read is an error before the
        // erase, so nothing has changed and the delete can be tried again.
        let data = self.data_to_delete(info_hash).await?;

        self.call_on_torrent("d.erase", info_hash, &[]).await?;

        let Some(data) = data else {
            return Ok(None);
        };
        if data.shared > 0 {
            tracing::info!(
                target: "ryokan::download_client::rtorrent",
                hash = info_hash,
                kept = data.shared,
                "another torrent in rTorrent holds some of the same files; they stay on disk"
            );
        }
        let download_path = self.download_path.clone();
        tokio::task::spawn_blocking(move || {
            let left = data.remove(&download_path)?;
            left.log(&data.target);
            left.seen_at()
        })
        .await
        .map_err(|e| format!("rtorrent delete: spawn_blocking failed: {e}"))
    }

    async fn set_file_wanted(
        &self,
        info_hash: &str,
        files: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        let hash_uc = info_hash.to_ascii_uppercase();
        let target = if wanted { 1 } else { 0 };
        for &i in files {
            self.call(
                "f.priority.set",
                &[
                    XmlValue::String(format!("{hash_uc}:f{i}")),
                    XmlValue::Int(target),
                ],
            )
            .await?;
        }
        self.call("d.update_priorities", &[XmlValue::String(hash_uc)])
            .await?;
        Ok(())
    }

    fn sonarr_impl_name(&self) -> &'static str {
        "RTorrent"
    }

    /// rTorrent has no per-torrent seed limits: the only per-item ratio
    /// command is the read-only `d.ratio`, and ratio handling is per group
    /// in `.rtorrent.rc` (`group.seeding.ratio.enable`,
    /// `group2.seeding.ratio.min/max/upload.set`,
    /// `group.seeding.ratio.command`). Don't call a `d.ratio.*.set`: none
    /// exists. The `Err` gets logged per grab; `respect_seed_rules` is
    /// still set, so Ryokan leaves the item to rTorrent's ratio group.
    async fn set_seed_rules(&self, info_hash: &str, rules: super::SeedRules) -> Result<(), String> {
        let ratio = rules
            .ratio
            .map(|r| r.to_string())
            .unwrap_or_else(|| "none".to_string());
        let time = rules
            .time_minutes
            .map(|m| format!("{m}m"))
            .unwrap_or_else(|| "none".to_string());
        Err(format!(
            "rTorrent has no per-torrent seed limits (ratio={ratio} time={time} not applied to {info_hash}); configure a ratio group in .rtorrent.rc"
        ))
    }

    fn takes_seed_rules(&self) -> bool {
        false
    }
}

/// The path `delete(delete_files=true)` may remove, or `None` to leave the
/// disk alone. Never the save root or an ancestor of it (trailing slashes
/// normalized, so `/` and `/downloads/` vs `/downloads` are caught), except
/// a multi-file item's own folder. A `.meta` placeholder path is ignored.
///
/// The path is rtorrent's own; `find_data` turns it into Ryokan's.
///
/// Trusts the daemon: a `base_path` that is a symlink is not resolved.
fn safe_delete_target(
    base_path: &str,
    directory: &str,
    name: &str,
    multi_file: bool,
) -> Option<String> {
    let norm = |p: &str| p.trim_end_matches('/').to_string();
    let d = norm(directory);
    // `d.directory.set` appends the item's name for a multi-file item, so
    // a pack's `d.directory` is its own folder (equal to `d.base_path`).
    // Files put straight into a save root (`d.directory_base.set`) report
    // a directory not named after the item and are still refused.
    let own_folder = multi_file
        && !name.is_empty()
        && std::path::Path::new(&d)
            .file_name()
            .and_then(|n| n.to_str())
            == Some(name);

    let effective = if !base_path.is_empty() && !base_path.ends_with(".meta") {
        base_path.to_string()
    } else if own_folder {
        d.clone()
    } else if !directory.is_empty() && !name.is_empty() {
        format!("{}/{}", directory.trim_end_matches('/'), name)
    } else {
        return None;
    };

    let e = norm(&effective);
    // Also catches `effective = "/"`, which normalizes to "".
    if e.is_empty() || d.is_empty() {
        return None;
    }
    // Dumped at the save root: refuse, unless it is a pack's own folder.
    if e == d {
        return own_folder.then_some(e);
    }
    // Effective is an ancestor of directory.
    let e_prefix = format!("{e}/");
    if d.starts_with(&e_prefix) {
        return None;
    }
    Some(effective)
}

/// The save folder of a pack that lies in its own folder: the other
/// clients' save path, below which they name the files
/// `<pack folder>/<file>`. The folder is often all that names the series,
/// so without it the misgrab verdict condemns a right pack.
///
/// `None` for a single file, and for a pack whose files were put straight
/// into a save folder (`d.directory_base.set`): that folder is no part of
/// the release.
fn pack_save_path<'a>(directory: &'a str, name: &str, multi_file: bool) -> Option<&'a str> {
    if !multi_file || name.is_empty() {
        return None;
    }
    directory
        .trim_end_matches('/')
        .strip_suffix(name)?
        .strip_suffix('/')
        .filter(|save| !save.is_empty())
}

/// `f.path` with the pack's own folder, when it has one, in front.
fn file_name(folder: Option<&str>, path: &str) -> String {
    match folder {
        Some(folder) => format!("{folder}/{path}"),
        None => path.to_string(),
    }
}

fn content_path(base_path: &str, directory: &str, name: &str) -> String {
    // base_path is empty when closed, stopped or after a restart, and a
    // `.meta` placeholder before metadata: then use directory/name.
    if !base_path.is_empty() && !base_path.ends_with(".meta") {
        base_path.to_string()
    } else if !directory.is_empty() && !name.is_empty() {
        format!("{}/{}", directory.trim_end_matches('/'), name)
    } else {
        String::new()
    }
}

/// rtorrent has no stalled state, so stalled reads as Downloading/Seeding.
///
/// rtorrent never reports a failed download. An unfinished torrent stopped
/// in every sense with a non-empty `d.message` is `Warning`, never `Errored`
/// (which blocklists and deletes the data): the message is a tracker or disk
/// fault the user may fix, and Sonarr's rtorrent client has no failed state
/// either. A message on a running torrent is normal tracker noise.
///
/// A finished torrent has its data whatever the message says, and a stopped
/// one keeps the last tracker error until it is started again, so waiting for
/// it to clear would hold the import back for good.
fn map_state(
    complete: bool,
    is_active: bool,
    hashing: bool,
    is_open: bool,
    message: &str,
) -> DownloadItemState {
    use DownloadItemState::*;
    if !complete && !message.is_empty() && !is_active && !hashing && !is_open {
        return Warning;
    }
    if hashing {
        return if complete {
            CheckingSeed
        } else {
            CheckingDownload
        };
    }
    if !is_open || !is_active {
        return if complete { PausedComplete } else { Paused };
    }
    if complete { Seeding } else { Downloading }
}

fn state_label(s: DownloadItemState) -> &'static str {
    use DownloadItemState::*;
    match s {
        Downloading => "Downloading",
        DownloadingStalled => "Stalled (DL)",
        DownloadingQueued => "Queued (DL)",
        CheckingDownload => "Checking",
        Seeding => "Seeding",
        SeedingStalled => "Stalled (UL)",
        SeedingQueued => "Queued (UL)",
        CheckingSeed => "Checking (seed)",
        Paused => "Paused",
        PausedComplete => "Paused (complete)",
        Warning => "Warning",
        NotFetched => "Not fetched",
        Errored => "Errored",
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn rtorrent_client_is_object_safe() {
        fn _assert_dyn_compatible(_c: Arc<dyn DownloadClient>) {}
        let c = Arc::new(RtorrentClient::new(
            "http://localhost:8081/RPC2",
            "",
            "",
            "ryokan",
        )) as Arc<dyn DownloadClient>;
        _assert_dyn_compatible(c);
    }

    #[test]
    fn sonarr_impl_name_is_rtorrent() {
        let c = RtorrentClient::new("http://localhost:8081/RPC2", "", "", "ryokan");
        assert_eq!(c.sonarr_impl_name(), "RTorrent");
    }

    #[test]
    fn empty_label_defaults_to_ryokan() {
        let c = RtorrentClient::new("http://localhost:8081/RPC2", "", "", "");
        assert_eq!(c.label, "ryokan");
    }

    #[test]
    fn endpoint_appends_rpc2_when_missing() {
        let c = RtorrentClient::new("http://host:8081", "", "", "ryokan");
        assert_eq!(c.endpoint, "http://host:8081/RPC2");
    }

    #[test]
    fn endpoint_strips_trailing_slash_then_appends() {
        let c = RtorrentClient::new("http://host:8081/", "", "", "ryokan");
        assert_eq!(c.endpoint, "http://host:8081/RPC2");
    }

    #[test]
    fn endpoint_preserves_existing_rpc2_suffix() {
        let c = RtorrentClient::new("http://host:8081/RPC2", "", "", "ryokan");
        assert_eq!(c.endpoint, "http://host:8081/RPC2");
    }

    #[test]
    fn endpoint_tolerates_lowercase_rpc2() {
        let c = RtorrentClient::new("http://host:8081/rpc2", "", "", "ryokan");
        assert_eq!(c.endpoint, "http://host:8081/rpc2");
    }

    #[test]
    fn endpoint_empty_in_empty_out() {
        let c = RtorrentClient::new("", "", "", "ryokan");
        assert_eq!(c.endpoint, "");
        let c = RtorrentClient::new("   ", "", "", "ryokan");
        assert_eq!(c.endpoint, "");
    }

    #[test]
    fn endpoint_handles_seedbox_path_prefix() {
        let c = RtorrentClient::new("https://seedbox.example.com/rutorrent", "", "", "ryokan");
        assert_eq!(c.endpoint, "https://seedbox.example.com/rutorrent/RPC2");
    }

    #[test]
    fn content_path_prefers_base_path_when_populated() {
        assert_eq!(
            content_path("/downloads/sintel", "/downloads", "sintel"),
            "/downloads/sintel"
        );
    }

    #[test]
    fn content_path_falls_back_when_base_path_empty() {
        assert_eq!(content_path("", "/downloads", "Show"), "/downloads/Show");
        assert_eq!(content_path("", "/downloads/", "Show"), "/downloads/Show");
    }

    #[test]
    fn content_path_falls_back_when_base_path_is_meta_sentinel() {
        assert_eq!(
            content_path("/downloads/incoming/ABC.meta", "/downloads", "Show"),
            "/downloads/Show"
        );
    }

    #[test]
    fn only_a_pack_in_its_own_folder_has_a_save_folder_above_it() {
        let save = |directory, name| pack_save_path(directory, name, true);
        assert_eq!(save("/dl/ryokan/Pack", "Pack"), Some("/dl/ryokan"));
        assert_eq!(save("/dl/ryokan/Pack/", "Pack"), Some("/dl/ryokan"));
        assert_eq!(pack_save_path("/dl/x.mkv", "x.mkv", false), None);
        // The files lie in a save folder, or in one renamed since.
        assert_eq!(save("/dl/ryokan", "Pack"), None);
        assert_eq!(save("/dl/Other Pack", "Pack"), None);
        // Nothing above it to map a Download path from.
        assert_eq!(save("/Pack", "Pack"), None);
        assert_eq!(save("", ""), None);
    }

    #[test]
    fn content_path_empty_when_no_inputs() {
        assert_eq!(content_path("", "", ""), "");
    }

    #[test]
    fn state_mapping_completion_semantics() {
        let s = map_state(true, true, false, true, "");
        assert_eq!(s, DownloadItemState::Seeding);
        assert!(s.is_complete());

        let s = map_state(false, true, false, true, "");
        assert_eq!(s, DownloadItemState::Downloading);
        assert!(!s.is_complete());

        let s = map_state(true, false, false, false, "");
        assert_eq!(s, DownloadItemState::PausedComplete);
        assert!(s.is_complete());

        let s = map_state(false, false, false, false, "");
        assert_eq!(s, DownloadItemState::Paused);
        assert!(!s.is_complete());

        let s_checking_dl = map_state(false, false, true, false, "");
        assert_eq!(s_checking_dl, DownloadItemState::CheckingDownload);
        let s_checking_seed = map_state(true, false, true, false, "");
        assert_eq!(s_checking_seed, DownloadItemState::CheckingSeed);

        // A message on a fully stopped torrent: Warning, never Errored.
        let s = map_state(false, false, false, false, "Tracker returned 410");
        assert_eq!(s, DownloadItemState::Warning);
        assert!(!s.is_errored());
        assert!(!s.is_complete());
    }

    /// Finished, then stopped in ruTorrent while the tracker was down: the
    /// message stays for as long as the item is stopped.
    #[test]
    fn a_finished_stopped_torrent_is_complete_whatever_its_tracker_said() {
        let s = map_state(
            true,
            false,
            false,
            false,
            "Tracker: [v4 : Could not connect to server]",
        );
        assert_eq!(s, DownloadItemState::PausedComplete);
        assert!(s.is_complete());
    }

    #[test]
    fn encode_request_method_only() {
        let s = encode_request("system.client_version", &[]);
        assert!(s.contains("<methodName>system.client_version</methodName>"));
        assert!(s.contains("<params></params>"));
    }

    #[test]
    fn encode_request_with_string_and_int() {
        let s = encode_request(
            "d.multicall2",
            &[
                XmlValue::String("".into()),
                XmlValue::String("main".into()),
                XmlValue::Int(42),
            ],
        );
        assert!(s.contains("<value><string></string></value>"));
        assert!(s.contains("<value><string>main</string></value>"));
        assert!(s.contains("<value><i8>42</i8></value>"));
    }

    #[test]
    fn encode_escapes_xml_specials_in_strings() {
        let s = encode_request("m", &[XmlValue::String("a & b < c > d".into())]);
        assert!(s.contains("a &amp; b &lt; c &gt; d"));
    }

    #[test]
    fn xml_attr_escape_handles_backslash_and_quote() {
        // rtorrent's command parser uses backslash escapes, not XML ones.
        assert_eq!(xml_attr_escape(r#"a"b\c"#), r#"a\"b\\c"#);
    }

    #[test]
    fn decode_string_response() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<methodResponse>
<params><param><value><string>0.9.8</string></value></param></params>
</methodResponse>"#;
        let v = decode_response(xml).unwrap();
        assert_eq!(v.as_string(), Some("0.9.8"));
    }

    #[test]
    fn decode_i4_and_i8_responses() {
        let xml4 = r#"<?xml version="1.0"?>
<methodResponse>
<params><param><value><i4>0</i4></value></param></params>
</methodResponse>"#;
        let v = decode_response(xml4).unwrap();
        assert_eq!(v.as_int(), Some(0));

        let xml8 = r#"<?xml version="1.0"?>
<methodResponse>
<params><param><value><i8>123456789012</i8></value></param></params>
</methodResponse>"#;
        let v = decode_response(xml8).unwrap();
        assert_eq!(v.as_int(), Some(123456789012));
    }

    #[test]
    fn decode_nested_array_response() {
        let xml = r#"<?xml version="1.0"?>
<methodResponse>
<params><param><value><array><data>
<value><array><data>
<value><string>ABCD</string></value>
<value><i8>100</i8></value>
</data></array></value>
<value><array><data>
<value><string>EFGH</string></value>
<value><i8>200</i8></value>
</data></array></value>
</data></array></value></param></params>
</methodResponse>"#;
        let v = decode_response(xml).unwrap();
        let outer = v.into_array().unwrap();
        assert_eq!(outer.len(), 2);
        let row0 = outer[0].clone().into_array().unwrap();
        assert_eq!(row0[0].as_string(), Some("ABCD"));
        assert_eq!(row0[1].as_int(), Some(100));
    }

    #[test]
    fn decode_fault_surfaces_message() {
        let xml = r#"<?xml version="1.0"?>
<methodResponse>
<fault>
<value><struct>
<member><name>faultCode</name><value><i4>-503</i4></value></member>
<member><name>faultString</name><value><string>Command "foo" does not exist.</string></value></member>
</struct></value>
</fault>
</methodResponse>"#;
        let err = decode_response(xml).unwrap_err();
        assert!(err.contains("Command \"foo\" does not exist."));
    }

    #[test]
    fn decode_empty_string_implicit_and_explicit() {
        let xml1 = r#"<?xml version="1.0"?>
<methodResponse>
<params><param><value><string></string></value></param></params>
</methodResponse>"#;
        let v = decode_response(xml1).unwrap();
        assert_eq!(v.as_string(), Some(""));
    }

    #[test]
    fn decode_implicit_string_value_without_inner_tag() {
        // XML-RPC allows bare `<value>text</value>` for a string.
        let xml = r#"<?xml version="1.0"?>
<methodResponse>
<params><param><value>plain</value></param></params>
</methodResponse>"#;
        let v = decode_response(xml).unwrap();
        assert_eq!(v.as_string(), Some("plain"));
    }

    #[test]
    fn decode_fault_with_escaped_chars() {
        let xml = r#"<?xml version="1.0"?>
<methodResponse>
<fault>
<value><struct>
<member><name>faultCode</name><value><i4>-503</i4></value></member>
<member><name>faultString</name><value><string>Method &quot;foo&lt;bar&gt;&amp;baz&quot; missing.</string></value></member>
</struct></value>
</fault>
</methodResponse>"#;
        let err = decode_response(xml).unwrap_err();
        assert!(
            err.contains(r#"Method "foo<bar>&baz" missing."#),
            "got: {err}"
        );
    }

    #[test]
    fn safe_delete_target_populated_base_path() {
        assert_eq!(
            safe_delete_target("/downloads/sintel", "/downloads", "sintel", false),
            Some("/downloads/sintel".into())
        );
    }

    #[test]
    fn safe_delete_target_refuses_save_root() {
        assert_eq!(
            safe_delete_target("/downloads", "/downloads", "sintel", false),
            None
        );
    }

    #[test]
    fn safe_delete_target_refuses_trailing_slash_divergence() {
        assert_eq!(
            safe_delete_target("/downloads/", "/downloads", "sintel", false),
            None
        );
        assert_eq!(
            safe_delete_target("/downloads", "/downloads/", "sintel", false),
            None
        );
    }

    #[test]
    fn safe_delete_target_refuses_ancestor() {
        assert_eq!(
            safe_delete_target("/downloads", "/downloads/anime/airing", "sintel", false),
            None
        );
    }

    #[test]
    fn safe_delete_target_refuses_root() {
        assert_eq!(safe_delete_target("/", "/downloads", "sintel", false), None);
    }

    #[test]
    fn safe_delete_target_refuses_meta_sentinel() {
        assert_eq!(
            safe_delete_target(
                "/downloads/incoming/ABC.meta",
                "/downloads",
                "sintel",
                false
            ),
            Some("/downloads/sintel".into())
        );
    }

    #[test]
    fn safe_delete_target_falls_back_to_directory_plus_name() {
        assert_eq!(
            safe_delete_target("", "/downloads", "sintel", false),
            Some("/downloads/sintel".into())
        );
    }

    #[test]
    fn safe_delete_target_none_when_no_inputs() {
        assert_eq!(safe_delete_target("", "", "", false), None);
        assert_eq!(safe_delete_target("", "/downloads", "", false), None);
        assert_eq!(safe_delete_target("", "", "sintel", false), None);
    }

    /// A pack's `d.directory` is its own folder, equal to `d.base_path`:
    /// that is not "dumped at the save root".
    #[test]
    fn safe_delete_target_takes_a_multi_file_items_own_folder() {
        assert_eq!(
            safe_delete_target(
                "/downloads/Show Batch",
                "/downloads/Show Batch",
                "Show Batch",
                true
            ),
            Some("/downloads/Show Batch".into())
        );
        // Closed: no base path, and the folder is not `directory/name`.
        assert_eq!(
            safe_delete_target("", "/downloads/Show Batch/", "Show Batch", true),
            Some("/downloads/Show Batch".into())
        );
    }

    /// A multi-file item placed straight in the save root
    /// (`d.directory_base.set`) is still refused.
    #[test]
    fn safe_delete_target_still_refuses_a_multi_file_item_at_the_save_root() {
        assert_eq!(
            safe_delete_target("/downloads", "/downloads", "Show Batch", true),
            None
        );
        assert_eq!(
            safe_delete_target("", "/downloads", "Show Batch", true),
            Some("/downloads/Show Batch".into()),
            "a directory that is the parent keeps the old reading"
        );
        // A single-file item never takes the own-folder exception.
        assert_eq!(
            safe_delete_target("/downloads/sintel", "/downloads/sintel", "sintel", false),
            None
        );
    }

    /// Live smoke against rtorrent at `http://localhost:8081/RPC2`
    /// (ruTorrent LSIO default):
    ///
    ///     RYOKAN_RTORRENT_E2E=1 cargo test rtorrent::tests::live_smoke \
    ///       -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live rtorrent at localhost:8081/RPC2"]
    async fn live_smoke() {
        if std::env::var("RYOKAN_RTORRENT_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_RTORRENT_E2E=1 to run against localhost:8081)");
            return;
        }

        let client = RtorrentClient::new("http://localhost:8081/RPC2", "", "", "ryokan-e2e");

        let version = client.test().await.expect("test() failed");
        eprintln!("rtorrent version: {version}");

        let magnet = "magnet:?xt=urn:btih:7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d&dn=sintel&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce";
        let info_hash = "7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d";

        // Ensure a clean slate in case a prior run left state.
        let _ = client.delete(info_hash, false).await;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let outcome = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("add_torrent() failed");
        eprintln!("add_torrent outcome: {outcome:?}");
        assert_eq!(outcome, AddOutcome::Added);

        tokio::time::sleep(Duration::from_millis(1500)).await;
        let list = client.list_scoped().await.expect("list_scoped() failed");
        eprintln!("scoped torrents: {}", list.len());
        let found = list
            .iter()
            .find(|t| t.hash.eq_ignore_ascii_case(info_hash))
            .expect("added torrent must appear in list_scoped");
        assert_eq!(
            found.category, "ryokan-e2e",
            "custom1 label should round-trip as DownloadItem.category"
        );

        let dup = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("duplicate add_torrent() failed");
        assert_eq!(dup, AddOutcome::AlreadyPresent);

        client.pause(info_hash).await.expect("pause() failed");
        tokio::time::sleep(Duration::from_millis(500)).await;
        client.resume(info_hash).await.expect("resume() failed");

        let _files = client
            .get_files(info_hash)
            .await
            .expect("get_files() failed");

        // delete(_, false): from the client only, files stay.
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

    /// Load a local `.torrent` as a `<base64>` blob through
    /// `load.raw_start_verbose`, labeled, then pause it so it doesn't chase
    /// the fake tracker. Returns the infohash computed from the bencode,
    /// since the load returns 0, not the hash.
    async fn upload_torrent_file_rtorrent(
        rpc_url: &str,
        label: &str,
        torrent_path: &std::path::Path,
    ) -> String {
        let bytes = std::fs::read(torrent_path).expect("read .torrent");
        let client = RtorrentClient::new(rpc_url, "", "", label);

        let info_hash = super::super::test_helpers::bencode_info_hash(&bytes)
            .expect("extract infohash from .torrent");
        let hash_uc = info_hash.to_ascii_uppercase();

        // Start it so rtorrent fills `d.base_path` (the narrowing smoke
        // waits on it), then pause from outside: a `d.pause` post-load
        // command runs before the auto-start and sometimes doesn't stick.
        // Paused leaves it open, which `d.resume` undoes cleanly.
        client
            .call(
                "load.raw_start_verbose",
                &[
                    XmlValue::String(String::new()),
                    XmlValue::Base64(bytes),
                    XmlValue::String(format!("d.custom1.set={label}")),
                ],
            )
            .await
            .expect("load.raw_start_verbose failed");

        // Registration is async: retry `d.pause` until the hash exists.
        let hash_uc_clone = hash_uc.clone();
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if client
                .call("d.pause", &[XmlValue::String(hash_uc_clone.clone())])
                .await
                .is_ok()
            {
                break;
            }
        }

        info_hash.to_ascii_lowercase()
    }

    /// Live smoke for `add_torrent_with_file_filter` narrowing and the
    /// re-narrow keeping earlier choices.
    ///
    ///     RYOKAN_RTORRENT_E2E=1 cargo test \
    ///       rtorrent::tests::live_smoke_narrowed -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live rtorrent via ruTorrent at localhost:8081 + transmission-create"]
    async fn live_smoke_narrowed() {
        if std::env::var("RYOKAN_RTORRENT_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_RTORRENT_E2E=1 to run against localhost:8081)");
            return;
        }
        let Some((_tmp_guard, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let rpc_url = "http://localhost:8081/RPC2";
        let label = "ryokan-e2e-narrow";

        let info_hash = upload_torrent_file_rtorrent(rpc_url, label, &torrent_path).await;
        eprintln!("uploaded testpack hash={info_hash}");

        let client = RtorrentClient::new(rpc_url, "", "", label);

        let mut files = Vec::new();
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            match client.get_files(&info_hash).await {
                Ok(f) if !f.is_empty() => {
                    files = f;
                    break;
                }
                _ => continue,
            }
        }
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
        eprintln!("A7 delete(true) verified");
        eprintln!("narrowed-smoke passed");
    }

    /// Live smoke: `list_scoped` leaves out a torrent with another
    /// `custom1` label.
    ///
    ///     RYOKAN_RTORRENT_E2E=1 cargo test \
    ///       rtorrent::tests::live_smoke_scoped_exclusion -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live rtorrent via ruTorrent at localhost:8081 + transmission-create"]
    async fn live_smoke_scoped_exclusion() {
        if std::env::var("RYOKAN_RTORRENT_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_RTORRENT_E2E=1 to run against localhost:8081)");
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
        let rpc_url = "http://localhost:8081/RPC2";
        let ryokan_label = "ryokan-e2e-scope";
        let foreign_label = "other-tool-scope";

        let ryokan_hash = upload_torrent_file_rtorrent(rpc_url, ryokan_label, &torrent1).await;
        let foreign_hash = upload_torrent_file_rtorrent(rpc_url, foreign_label, &torrent2).await;
        eprintln!("ryokan={ryokan_hash} foreign={foreign_hash}");
        assert_ne!(ryokan_hash, foreign_hash);

        // The label lands a moment after the load.
        tokio::time::sleep(Duration::from_millis(500)).await;

        let client = RtorrentClient::new(rpc_url, "", "", ryokan_label);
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
        let foreign_client = RtorrentClient::new(rpc_url, "", "", foreign_label);
        foreign_client
            .delete(&foreign_hash, true)
            .await
            .expect("cleanup foreign");
        eprintln!("scoped-exclusion smoke passed");
    }

    /// Live smoke for the error paths.
    #[tokio::test]
    #[ignore = "requires live rtorrent via ruTorrent at localhost:8081"]
    async fn live_smoke_error_paths() {
        if std::env::var("RYOKAN_RTORRENT_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let client = RtorrentClient::new("http://localhost:8081/RPC2", "", "", "ryokan-e2e-errs");
        let fake_hash = "0000000000000000000000000000000000000000";

        let result = client.delete(fake_hash, false).await;
        eprintln!("F1 rtorrent delete(non-existent) → {result:?}");

        let result = client.get_files(fake_hash).await;
        eprintln!("F2 rtorrent get_files(non-existent) → {result:?}");
        if let Ok(files) = result {
            assert!(files.is_empty(), "F2: Ok result must be empty");
        }

        let result = client
            .add_torrent("this-is-not-a-valid-url-or-magnet", fake_hash)
            .await;
        eprintln!("F3 rtorrent add(malformed) → {result:?}");
        // `load.start_verbose` returns 0 for a garbage string, so only
        // `check_release_url` turns this into an error.
        assert!(
            result.is_err(),
            "F3: add_torrent with malformed URL must return Err (got {result:?})"
        );

        eprintln!("error-paths smoke passed");
    }

    /// Live smoke for state and progress mapping.
    #[tokio::test]
    #[ignore = "requires live rtorrent via ruTorrent at localhost:8081 + transmission-create"]
    async fn live_smoke_state_progress() {
        if std::env::var("RYOKAN_RTORRENT_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let Some((_tmp, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let rpc_url = "http://localhost:8081/RPC2";
        let label = "ryokan-e2e-state";

        let info_hash = upload_torrent_file_rtorrent(rpc_url, label, &torrent_path).await;
        let client = RtorrentClient::new(rpc_url, "", "", label);

        async fn poll_until_state(
            client: &RtorrentClient,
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
            let list = client.list_scoped().await.expect("list_scoped");
            list.iter()
                .find(|t| t.hash.eq_ignore_ascii_case(hash))
                .cloned()
                .unwrap_or_else(|| panic!("torrent never appeared"))
        }

        // The upload helper paused it.
        let t = poll_until_state(
            &client,
            &info_hash,
            &[DownloadItemState::Paused, DownloadItemState::PausedComplete],
        )
        .await;
        eprintln!(
            "E1 rtorrent paused: state={:?} ({}) progress={}",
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
            "E1 rtorrent resumed: state={:?} ({}) progress={}",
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
            "E1 rtorrent re-paused: state={:?} ({}) progress={}",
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

/// Trait methods over a mocked XML-RPC endpoint.
#[cfg(test)]
mod wiremock_tests;
