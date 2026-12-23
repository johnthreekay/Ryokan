//! Deluge implementation of [`DownloadClient`] over the Web UI JSON-RPC
//! API at `POST <base_url>/json`.
//!
//! Wire quirks:
//!   - Two-step connect: `auth.login(password)` gives a session cookie
//!     that isn't connected to any daemon. Every `core.*` call answers
//!     `"Unknown method"` (the methods aren't registered on the web
//!     process) until `web.connect(host_id)` runs.
//!   - A daemon that restarts alone leaves the web process unconnected,
//!     and nothing there reconnects it. The `core.*` methods stay
//!     registered and are never answered, so the only signs are the
//!     timeout and `web.connected`, which the web process answers itself.
//!   - A daemon that has just started lists torrents it is still loading
//!     as absent ([`DelugeClient::check_settled`]).
//!   - The daemon connection is the web process's own, one for everybody
//!     who uses that web UI, and a `web.connect` over a live one leaves
//!     the old one open for good. So `web.connected` is asked first.
//!   - Scoping needs the Label plugin, bundled but disabled by default.
//!     The connect enables it when it is off. The web process learns the
//!     plugin's methods from the daemon by itself, a moment later.
//!   - `core.add_torrent_url` answers only once Deluge has read the link,
//!     and adds the torrent even when the caller stopped waiting. Ryokan
//!     reads the link itself and sends the file.
//!   - A list filtered by a label is empty, with no error, when the Label
//!     plugin is off or the label is gone. The plugin's own methods still
//!     answer once it is off, so only `core.get_filter_tree` tells.
//!   - File priorities are 0 / 1 / 4 / 7 (Skip / Low / Normal / High),
//!     not qBit's 0 / 1 / 6 / 7. Ryokan writes 0 and 4; `1` would mean Low.
//!   - Deluge can break on removing an unfinished torrent
//!     ([`DelugeClient::make_removable`]).
//!   - Duplicate adds are detected by message text: the error code
//!     varies across versions (deluge-dev ticket 3507).
//!   - `core.get_torrent_status` has no `has_metadata` field (Deluge 2.x,
//!     Label 0.3). A non-empty `files` array means metadata is in.
//!   - `get_torrent_status` silently omits keys it doesn't have, so every
//!     deserializer here uses `#[serde(default)]`.

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};

use super::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use crate::models::{download_clients, grabbed_torrents};
use crate::services::torrent_file::{self, FetchedRelease, LinkError};

/// Deluge file priority: 0 = Skip, 1 = Low, 4 = Normal, 7 = High.
/// Ryokan writes only 0 and 4.
const DELUGE_PRIO_SKIP: i32 = 0;
const DELUGE_PRIO_NORMAL: i32 = 4;

/// Metadata wait for the selective and paused adds, the same as qBit's:
/// an interactive grab waits on it.
const METADATA_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`DelugeClient::make_removable`] waits to see the recheck. A
/// check with little to read can be over between two polls.
const RECHECK_WAIT: Duration = Duration::from_secs(1);
const RECHECK_POLL: Duration = Duration::from_millis(50);

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// How long Deluge gets for a link it has to read itself. It adds the
/// torrent however late the link answers, so giving up early loses it.
const ADD_URL_TIMEOUT: Duration = Duration::from_secs(100);

/// How long a daemon gets to say whether it is running. One that can't be
/// reached at all takes the web process much longer to give up on.
const HOST_STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the web process gets to learn the daemon's methods after a
/// connect or a plugin turned on.
const METHODS_WAIT: Duration = Duration::from_secs(2);

/// `web.connected` never waits on the daemon, so it needs far less than
/// [`REQUEST_TIMEOUT`].
const WEB_CONNECTED_TIMEOUT: Duration = Duration::from_secs(5);

/// How often a list asks which daemon it came from. One that can't be
/// reached would slow every list down.
const DAEMON_NOTED_EVERY: Duration = Duration::from_secs(60);

/// How long one answer vouches for the daemon connection. Past it, the
/// next call asks `web.connected` first.
const CONNECTION_FRESH_FOR: Duration = Duration::from_secs(5);

/// libtorrent's count of its own ticks, two a second from the moment the
/// daemon starts.
const TICK_COUNTER: &str = "net.on_tick_counter";

/// The [`TICK_COUNTER`] a list needs, about 30 seconds of daemon uptime. A
/// daemon held to a fifth of a core still listed short at 4.
const SETTLED_TICKS: i64 = 60;

/// Between a resume and the look at whether it took.
const RESUME_POLL: Duration = Duration::from_millis(250);

/// How often a torrent that stays paused is told to start.
const RESUME_TRIES: u32 = 3;

pub struct DelugeClient {
    base_url: String,
    password: String,
    label: String,
    http: Client,
    /// [`REQUEST_TIMEOUT`], shorter in tests.
    request_timeout: Duration,
    /// [`torrent_file::LINK_TIMEOUT`], shorter in tests.
    link_timeout: Duration,
    /// Set after the handshake succeeds. A lost session or daemon clears
    /// it so the next call runs the handshake again.
    connected: Arc<AtomicBool>,
    /// When the daemon last answered a call.
    last_answer: std::sync::Mutex<Option<Instant>>,
    /// The daemon last used, for a web UI that lists several and has lost
    /// its connection. `None` when it isn't known.
    last_daemon: std::sync::Mutex<Option<LastDaemon>>,
    /// The daemon each of Ryokan's torrents was last seen on, by its id.
    /// Not in it: that can't be told, or not since this client was built,
    /// at a start or a save under Settings, Downloads.
    daemon_of: std::sync::Mutex<HashMap<String, String>>,
    /// When a list last asked which daemon it came from.
    daemon_asked: std::sync::Mutex<Option<Instant>>,
    /// The client's row, which keeps the daemon across a restart. `None`
    /// for a client that isn't saved, such as the Test button's.
    row: Option<(SqlitePool, i64)>,
    /// The torrents last seen under our label, which get it back when it is
    /// removed in Deluge. Before the first list, the ones on record.
    labeled: std::sync::Mutex<HashSet<String>>,
    /// Our label was made again and not every torrent in `labeled` has it
    /// back yet, so a list by it is short. Outlives a call that was cut off.
    label_owed: AtomicBool,
    /// Held to read while listing and to write while the label is put back,
    /// so that no list is taken half way.
    label_lock: RwLock<()>,
    /// One handshake at a time, so a burst of first callers doesn't all
    /// log in and set up the Label plugin.
    connect_lock: Arc<Mutex<()>>,
}

#[derive(Debug, Deserialize)]
struct RpcResponse<T> {
    result: Option<T>,
    error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
struct RpcError {
    message: String,
}

/// Torrent status fields Ryokan reads. All `#[serde(default)]`: Deluge
/// omits keys it doesn't have (`label` only exists with the Label plugin
/// loaded).
#[derive(Debug, Deserialize, Default)]
struct DelugeRawTorrent {
    #[serde(default)]
    hash: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    save_path: String,
    #[serde(default)]
    progress: f64,
    #[serde(default)]
    download_payload_rate: i64,
    #[serde(default)]
    eta: i64,
    #[serde(default)]
    total_size: i64,
    #[serde(default)]
    is_finished: bool,
    /// Per-torrent ratio stop. Deluge copies the global
    /// `stop_seed_at_ratio` / `stop_seed_ratio` into each torrent's
    /// options at add time, so these are the effective values.
    #[serde(default)]
    stop_at_ratio: bool,
    #[serde(default)]
    stop_ratio: f64,
    #[serde(default)]
    ratio: f64,
    #[serde(default)]
    label: String,
    #[serde(default)]
    files: Vec<DelugeRawFile>,
    #[serde(default)]
    file_priorities: Vec<i32>,
    /// Per-file progress, parallel to `files`, as a 0.0 to 1.0 fraction
    /// (the torrent's own `progress` is 0 to 100). Post-processing wants
    /// `>= 1.0` per file, so without it a grab stays pending forever.
    #[serde(default)]
    file_progress: Vec<f64>,
}

/// [`DelugeRawTorrent`]'s fields by Deluge's names.
const STATUS_KEYS: [&str; 16] = [
    "hash",
    "name",
    "state",
    "save_path",
    "progress",
    "download_payload_rate",
    "eta",
    "total_size",
    "is_finished",
    "stop_at_ratio",
    "stop_ratio",
    "ratio",
    "label",
    "files",
    "file_priorities",
    "file_progress",
];

#[derive(Debug, Deserialize, Default)]
struct DelugeRawFile {
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: i64,
}

#[derive(Debug, Serialize)]
struct RpcRequest<'a> {
    method: &'a str,
    params: Value,
    id: u32,
}

impl DelugeClient {
    pub fn new(base_url: &str, password: &str, label: &str) -> Self {
        let http = Client::builder()
            .cookie_store(true)
            .build()
            .expect("Failed to build HTTP client");

        Self {
            base_url: normalize_base_url(base_url),
            password: password.to_string(),
            label: label_id(label),
            http,
            request_timeout: REQUEST_TIMEOUT,
            link_timeout: torrent_file::LINK_TIMEOUT,
            connected: Arc::new(AtomicBool::new(false)),
            last_answer: std::sync::Mutex::new(None),
            last_daemon: std::sync::Mutex::new(None),
            daemon_of: std::sync::Mutex::new(HashMap::new()),
            daemon_asked: std::sync::Mutex::new(None),
            row: None,
            labeled: std::sync::Mutex::new(HashSet::new()),
            label_owed: AtomicBool::new(false),
            label_lock: RwLock::new(()),
            connect_lock: Arc::new(Mutex::new(())),
        }
    }

    /// Starts from the daemon kept on the client's row, empty for none.
    pub fn with_last_daemon(self, id: &str) -> Self {
        let last = (!id.is_empty()).then(|| LastDaemon {
            id: id.to_string(),
            named: false,
        });
        *self.last_daemon.lock().unwrap() = last;
        self
    }

    /// Keeps the daemon in use on the client's row.
    pub fn saved_as(mut self, db: &SqlitePool, id: i64) -> Self {
        self.row = Some((db.clone(), id));
        self
    }

    /// One JSON-RPC round-trip, returning the raw `result`.
    async fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        self.rpc_within(self.request_timeout, method, params).await
    }

    async fn rpc_within(
        &self,
        timeout: Duration,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let req = RpcRequest {
            method,
            params,
            id: 1,
        };
        let resp = self
            .http
            .post(format!("{}/json", self.base_url))
            .timeout(timeout)
            .json(&req)
            .send()
            .await
            .map_err(|e| format!("{REQUEST_FAILED}: {e}"))?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Deluge HTTP {status}: {}", body.trim()));
        }

        let parsed: RpcResponse<Value> = resp
            .json()
            .await
            .map_err(|e| format!("Deluge response parse failed: {e}"))?;

        if let Some(err) = parsed.error {
            return Err(error_text(&err.message));
        }
        Ok(parsed.result.unwrap_or(Value::Null))
    }

    /// Whether the web process holds a daemon connection.
    async fn web_connected(&self) -> Result<bool, String> {
        let raw = self
            .rpc_within(WEB_CONNECTED_TIMEOUT, "web.connected", json!([]))
            .await?;
        serde_json::from_value(raw)
            .map_err(|e| format!("Deluge web.connected unexpected response: {e}"))
    }

    /// Whether the handshake has to run again. Only a clear answer counts:
    /// a web process that doesn't answer at all has nothing to reconnect.
    async fn connection_lost(&self) -> bool {
        match self.web_connected().await {
            Ok(connected) => !connected,
            Err(msg) => is_disconnect_error(&msg),
        }
    }

    fn connection_is_fresh(&self) -> bool {
        self.last_answer
            .lock()
            .unwrap()
            .is_some_and(|at| at.elapsed() < CONNECTION_FRESH_FOR)
    }

    /// The daemons in the web UI's Connection Manager.
    async fn hosts(&self) -> Result<Vec<DelugeHost>, String> {
        let raw: Vec<Value> = serde_json::from_value(self.rpc("web.get_hosts", json!([])).await?)
            .map_err(|e| format!("Deluge web.get_hosts parse failed: {e}"))?;
        // `[id, address, port, user]`
        Ok(raw
            .iter()
            .filter_map(|h| {
                Some(DelugeHost {
                    id: h.get(0)?.as_str()?.to_string(),
                    address: format!("{}:{}", h.get(1)?.as_str()?, h.get(2)?),
                })
            })
            .collect())
    }

    /// What the web UI says of a daemon in its list: "Connected", "Online"
    /// or "Offline". `None` without an answer in time.
    async fn host_status(&self, id: &str) -> Option<String> {
        let status = self
            .rpc_within(HOST_STATUS_TIMEOUT, "web.get_host_status", json!([id]))
            .await
            .ok()?;
        Some(status.get(1)?.as_str()?.to_string())
    }

    /// The daemon the web UI is on, `None` when it can't be told.
    ///
    /// Deluge says "Connected" when the first address it finds for the
    /// host is the one it is connected to. A name with several addresses
    /// (`localhost`) can stay "Online", as any other that runs, so that one
    /// is known only when no other can be it.
    async fn current_daemon(&self) -> Option<LastDaemon> {
        let hosts = self.hosts().await.ok()?;
        if let [only] = hosts.as_slice() {
            return Some(LastDaemon {
                id: only.id.clone(),
                named: false,
            });
        }
        // All at once: one that can't be reached is slow to say so.
        let mut checks: FuturesUnordered<_> = hosts
            .into_iter()
            .map(|host| async move {
                let status = self.host_status(&host.id).await;
                (host.id, status)
            })
            .collect();
        let mut candidates = Vec::new();
        while let Some((id, status)) = checks.next().await {
            match status.as_deref() {
                Some("Connected") => return Some(LastDaemon { id, named: true }),
                Some("Offline") => {}
                // No answer in time counts too: a busy daemon is slow.
                _ => candidates.push(id),
            }
        }
        match candidates.as_slice() {
            [only] => Some(LastDaemon {
                id: only.clone(),
                named: false,
            }),
            _ => None,
        }
    }

    async fn remember_daemon(&self, daemon: Option<LastDaemon>) {
        let id = daemon.as_ref().map_or("", |d| &d.id).to_string();
        *self.last_daemon.lock().unwrap() = daemon;
        if let Some((db, row)) = &self.row
            && let Err(e) = download_clients::set_deluge_daemon(db, *row, &id).await
        {
            tracing::warn!(
                target: "ryokan::download_client::deluge",
                client = row,
                error = %e,
                "The daemon in use could not be saved"
            );
        }
    }

    /// Looks which daemon a download has just gone to. The web UI can have
    /// been switched in the browser since the login, and giving it the
    /// earlier one back would read as that download removed.
    async fn note_daemon_of_add(&self, hash: &str) {
        let last = self.last_daemon.lock().unwrap().clone();
        let mut switched = false;
        if let Some(last) = last.filter(|d| d.named) {
            match self.host_status(&last.id).await.as_deref() {
                Some("Connected") => {
                    self.seen_on(std::iter::once(hash), Some(&last.id));
                    return;
                }
                Some(_) => switched = true,
                // Off or only slow. Another that is named now settles it.
                None => {}
            }
        }
        // One the web UI never named can still be it when none is named now.
        let now = self.current_daemon().await;
        self.seen_on(std::iter::once(hash), now.as_ref().map(|d| d.id.as_str()));
        if switched || now.is_some() {
            self.remember_daemon(now).await;
        }
    }

    /// Notes which daemon a list came from, once a minute. The web UI can
    /// be moved to another one in the browser, with no word to Ryokan.
    async fn note_daemon_of_list(&self, listed: &HashSet<String>) {
        {
            let mut asked = self.daemon_asked.lock().unwrap();
            if listed.is_empty() || asked.is_some_and(|at| at.elapsed() < DAEMON_NOTED_EVERY) {
                return;
            }
            *asked = Some(Instant::now());
        }
        let daemon = self.current_daemon().await.map(|d| d.id);
        self.seen_on(listed.iter().map(String::as_str), daemon.as_deref());
    }

    fn seen_on<'a>(&self, hashes: impl Iterator<Item = &'a str>, daemon: Option<&str>) {
        let mut daemon_of = self.daemon_of.lock().unwrap();
        for hash in hashes {
            match daemon {
                Some(id) => daemon_of.insert(hash.to_ascii_lowercase(), id.to_string()),
                None => daemon_of.remove(&hash.to_ascii_lowercase()),
            };
        }
    }

    /// An error unless the web UI is on the daemon this torrent was last
    /// seen on. Another one has none of Ryokan's earlier downloads and says
    /// so of each, also when newer ones have gone to it since.
    async fn check_same_daemon(&self, info_hash: &str) -> Result<(), String> {
        if self.hosts().await?.len() == 1 {
            return Ok(());
        }
        let hash = info_hash.to_ascii_lowercase();
        let seen_on = self.daemon_of.lock().unwrap().get(&hash).cloned();
        if let Some(seen_on) = seen_on
            && let Some(now) = self.current_daemon().await
            && now.id == seen_on
        {
            return Ok(());
        }
        Err(
            "Deluge's web UI lists more than one daemon, and Ryokan can't tell that it is on the \
             one with this download. Connect the web UI to that one, and remove those that \
             aren't used"
                .into(),
        )
    }

    /// The daemon the web UI is set to start with.
    async fn default_daemon(&self) -> Option<String> {
        let config = self.rpc("web.get_config", json!([])).await.ok()?;
        Some(config.get("default_daemon")?.as_str()?.to_string())
    }

    /// Connects a web UI that has no daemon to one.
    ///
    /// With several listed, the one Ryokan last used, else the one the web
    /// UI is set to start with. When that one isn't running, or neither is
    /// known, no other is taken in its place: the downloads would go to a
    /// daemon nobody picked, and its list would read as every download in
    /// flight removed.
    async fn connect_web_ui(&self) -> Result<(), String> {
        let hosts = self.hosts().await?;
        let host = match hosts.as_slice() {
            [] => return Err("Deluge web.get_hosts returned no hosts".into()),
            [only] => only,
            _ => {
                let listed = |id: &str| hosts.iter().find(|h| h.id == id);
                let last = self.last_daemon.lock().unwrap().clone();
                let mut pick = last.and_then(|last| listed(&last.id));
                if pick.is_none()
                    && let Some(id) = self.default_daemon().await
                {
                    pick = listed(&id);
                }
                pick.ok_or_else(|| {
                    format!(
                        "{DAEMON_NOT_CONNECTED}. Deluge's web UI lists more than one, and Ryokan \
                         can't tell which one to use. Connect the web UI to the right one, and \
                         remove those that aren't used."
                    )
                })?
            }
        };
        self.rpc("web.connect", json!([host.id])).await?;
        // A daemon that is down is no error to `web.connect`.
        if self.web_connected().await == Ok(false) {
            let several = if hosts.len() > 1 {
                " Deluge's web UI lists more than one: connect it to the one Ryokan should use, \
                 and remove those that aren't used."
            } else {
                ""
            };
            return Err(format!(
                "{DAEMON_NOT_CONNECTED}. The one at {} isn't running, or its login in the \
                 Connection Manager is wrong.{several}",
                host.address
            ));
        }
        let named =
            hosts.len() > 1 && self.host_status(&host.id).await.as_deref() == Some("Connected");
        self.remember_daemon(Some(LastDaemon {
            id: host.id.clone(),
            named,
        }))
        .await;
        Ok(())
    }

    /// Handshake: `auth.login`, `web.connect` when the web process has no
    /// daemon, then the Label plugin and our label. Concurrent callers
    /// collapse to one run under `connect_lock`.
    async fn connect(&self) -> Result<(), String> {
        let _guard = self.connect_lock.lock().await;
        // Another task may have connected while we waited for the lock.
        if self.connected.load(Ordering::SeqCst) {
            return Ok(());
        }
        // A label Deluge refuses would leave every download unlabeled,
        // so invisible to `list_scoped`: fail here, where Test shows it.
        if let Some(e) = label_error(&self.label) {
            return Err(e);
        }

        let ok: bool =
            serde_json::from_value(self.rpc("auth.login", json!([self.password])).await?)
                .map_err(|e| format!("Deluge auth.login unexpected response: {e}"))?;
        if !ok {
            return Err("Deluge auth failed: invalid password".into());
        }

        // Every login gets the connection the web process already has, and
        // whoever uses that web UI is on the same daemon.
        if self.web_connected().await != Ok(true) {
            self.connect_web_ui().await?;
        } else {
            // Not kept from before when it can't be told: it may have been
            // switched in the browser since.
            let daemon = self.current_daemon().await;
            self.remember_daemon(daemon).await;
        }

        // `list_scoped`'s label filter and the add's labeling need it.
        self.ensure_label_plugin().await?;
        // Without the label no download would ever be listed.
        self.ensure_label_exists().await?;

        *self.last_answer.lock().unwrap() = Some(Instant::now());
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// A handshake call to the daemon. The web process answers "Unknown
    /// method" until it has the daemon's method list, which it asks for by
    /// itself after a connect and when a plugin is turned on.
    async fn rpc_once_known(&self, method: &str, params: Value) -> Result<Value, String> {
        let start = Instant::now();
        loop {
            match self.rpc(method, params.clone()).await {
                Err(msg) if msg.contains("Unknown method") => {
                    if start.elapsed() >= METHODS_WAIT {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                answer => return answer,
            }
        }
        // It has missed the list. A connect makes it ask again, to the
        // daemon it is on.
        let daemon = self
            .current_daemon()
            .await
            .ok_or("Deluge's web UI doesn't say which daemon it is on")?;
        self.rpc("web.connect", json!([daemon.id])).await?;
        self.rpc(method, params).await
    }

    /// Turns the daemon's Label plugin on when it is off.
    async fn ensure_label_plugin(&self) -> Result<(), String> {
        // Not `web.get_plugins`: that is the web process's own copy, which
        // still names the last daemon's plugins after a move to another.
        let enabled: Vec<String> = serde_json::from_value(
            self.rpc_once_known("core.get_enabled_plugins", json!([]))
                .await?,
        )
        .map_err(|e| format!("Deluge core.get_enabled_plugins parse failed: {e}"))?;
        if enabled.iter().any(|p| p == "Label") {
            return Ok(());
        }
        // Answers false for a plugin it doesn't have or can't load.
        if self.rpc("core.enable_plugin", json!(["Label"])).await? == json!(false) {
            return Err(
                "Deluge could not turn on its Label plugin. If Label is missing in Deluge under \
                 Preferences > Plugins, install it there, then test the connection again."
                    .into(),
            );
        }
        Ok(())
    }

    async fn ensure_label_exists(&self) -> Result<(), String> {
        let err = match self.rpc_once_known("label.add", json!([self.label])).await {
            Ok(_) => {
                // It was gone, and with it the label of every torrent that
                // had it.
                let on_record = match &self.row {
                    Some((db, id)) => grabbed_torrents::hashes_labeled_in(db, *id)
                        .await
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                let mut labeled = self.labeled.lock().unwrap();
                if labeled.is_empty() {
                    labeled.extend(on_record);
                }
                if !labeled.is_empty() {
                    self.label_owed.store(true, Ordering::SeqCst);
                }
                return Ok(());
            }
            Err(msg) if msg.contains("Label already exists") => return Ok(()),
            Err(msg) => msg,
        };
        // A Deluge that runs inside its desktop app says so in the app's
        // language.
        let labels = self.rpc("label.get_labels", json!([])).await;
        match labels.as_ref().ok().and_then(Value::as_array) {
            Some(labels) if labels.iter().any(|l| l.as_str() == Some(&self.label)) => Ok(()),
            _ => Err(err),
        }
    }

    /// An RPC call that needs the daemon. Connects first if needed, and
    /// runs the handshake again when the session or the daemon was lost.
    /// Deluge checks the session before dispatching, so a refused call has
    /// not run and is safe to send again.
    ///
    /// The check comes before a call as well as after a timeout: several
    /// callers stop waiting before [`REQUEST_TIMEOUT`] does, and would
    /// never get as far as reconnecting.
    async fn connected_rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        self.connected_rpc_within(self.request_timeout, method, params)
            .await
    }

    async fn connected_rpc_within(
        &self,
        timeout: Duration,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        if self.connected.load(Ordering::SeqCst)
            && !self.connection_is_fresh()
            && self.connection_lost().await
        {
            self.connected.store(false, Ordering::SeqCst);
        }
        if !self.connected.load(Ordering::SeqCst) {
            self.connect().await?;
        }
        let mut result = self.rpc_within(timeout, method, params.clone()).await;
        let lost = match &result {
            Ok(_) => false,
            Err(msg) if is_disconnect_error(msg) => true,
            Err(msg) => msg.starts_with(REQUEST_FAILED) && self.connection_lost().await,
        };
        if lost {
            self.connected.store(false, Ordering::SeqCst);
            self.connect().await?;
            result = self.rpc_within(timeout, method, params).await;
        }
        if result.is_ok() {
            *self.last_answer.lock().unwrap() = Some(Instant::now());
        }
        result
    }

    /// An error while the daemon has started too recently for its list to
    /// be believed.
    ///
    /// Deluge takes calls before it has loaded its torrents, and a list is
    /// then short or empty without an error, which reads as every missing
    /// torrent removed. No call says the loading is over. The daemon's age
    /// does, whoever connected the web UI to it. It is safe on a slow
    /// load too: Deluge learns the tick count from the same queue of
    /// libtorrent alerts as the loaded torrents, so a count from after the
    /// load comes behind all of them.
    async fn check_settled(&self) -> Result<(), String> {
        let status = self
            .connected_rpc("core.get_session_status", json!([[TICK_COUNTER]]))
            .await?;
        match status.get(TICK_COUNTER).and_then(Value::as_i64) {
            Some(ticks) if ticks < SETTLED_TICKS => Err(format!(
                "{DAEMON_STARTING}. Its list may still be missing torrents."
            )),
            // Deluge leaves out a counter its libtorrent doesn't have.
            _ => Ok(()),
        }
    }

    /// Get an unfinished torrent into a state Deluge can remove it from.
    ///
    /// Deluge keeps unfinished torrents in an internal set, and a torrent
    /// with nothing left to download (its wanted files done, or every file
    /// skipped) leaves it. A file wanted again while the torrent is paused
    /// or queued makes it unfinished without putting it back. Removing it
    /// then raises after libtorrent has dropped it, and the entry left
    /// behind hangs every list and stops Deluge saving its torrent list
    /// until it restarts, which loses the torrents added since.
    ///
    /// The API doesn't show that set, so every unfinished torrent is
    /// rechecked first: Deluge puts back a torrent it sees checking.
    /// Pausing comes before that because it takes the torrent out of
    /// Deluge's queue, whose limits could otherwise hold the check.
    async fn make_removable(&self, info_hash: &str) -> Result<(), String> {
        let status = |keys: Value| async move {
            serde_json::from_value::<DelugeRawTorrent>(
                self.connected_rpc("core.get_torrent_status", json!([info_hash, keys]))
                    .await?,
            )
            .map_err(|e| format!("Deluge remove status parse failed: {e}"))
        };
        let torrent = status(json!(["is_finished", "files"])).await?;
        // Without metadata it never finished, and there is nothing to check.
        if torrent.is_finished || torrent.files.is_empty() {
            return Ok(());
        }
        self.connected_rpc("core.pause_torrent", json!([[info_hash]]))
            .await?;
        self.connected_rpc("core.force_recheck", json!([[info_hash]]))
            .await?;
        let start = Instant::now();
        loop {
            let checking = status(json!(["state"])).await?.state == "Checking";
            // After the read, not before: the state can show a moment
            // ahead of the set.
            tokio::time::sleep(RECHECK_POLL).await;
            if checking || start.elapsed() >= RECHECK_WAIT {
                return Ok(());
            }
        }
    }

    /// The label of a torrent Deluge holds, empty for none. `None` when it
    /// doesn't hold the torrent, or hasn't loaded it yet.
    async fn held_label(&self, hash: &str) -> Result<Option<String>, String> {
        let params = json!([hash, ["hash", "label"]]);
        let mut status = self
            .connected_rpc("core.get_torrent_status", params.clone())
            .await?;
        if status.get("hash").is_some() && status.get("label").is_none() {
            // The Label plugin is off. The handshake turns it on.
            self.connected.store(false, Ordering::SeqCst);
            status = self
                .connected_rpc("core.get_torrent_status", params)
                .await?;
        }
        if status.get("hash").is_none() {
            return Ok(None);
        }
        match status.get("label").and_then(Value::as_str) {
            Some(label) => Ok(Some(label.to_string())),
            None => Err(format!(
                "Deluge has this release already and does not say under which label ({hash})"
            )),
        }
    }

    /// Takes a torrent Deluge already has as this client's own: one under
    /// our label is, one with no label gets ours. One under another label is
    /// another app's or the user's, and what Ryokan follows it also
    /// removes, so it is refused and left as it is.
    async fn adopt(&self, hash: &str) -> Result<(), String> {
        match self.held_label(hash).await?.as_deref() {
            Some(label) if label == self.label => Ok(()),
            Some("") => self.set_label(hash).await,
            Some(label) => Err(super::held_under_another_label(
                "Deluge",
                label,
                &self.label,
            )),
            None => {
                tracing::warn!(
                    target: "ryokan::download_client::deluge",
                    hash = %hash,
                    "Deluge has the torrent but hasn't loaded it yet, so its label is left as it is"
                );
                Ok(())
            }
        }
    }

    async fn set_label(&self, hash: &str) -> Result<(), String> {
        self.labeled.lock().unwrap().insert(hash.to_string());
        match self
            .connected_rpc("label.set_torrent", json!([hash, self.label]))
            .await
        {
            Err(msg) if msg.contains("Unknown Label") => {
                let _no_list = self.label_lock.write().await;
                self.restore_label().await
            }
            answer => answer.map(|_| ()),
        }
    }

    /// Makes our label again after it was removed in Deluge, which took it
    /// off every torrent, and puts it back on those last seen under it. One
    /// that has another label by now is left alone. The caller holds
    /// `label_lock` to write.
    async fn restore_label(&self) -> Result<(), String> {
        // Before the label is there: from then on a list is short until the
        // last torrent has it, whenever this is cut off.
        self.label_owed.store(true, Ordering::SeqCst);
        self.ensure_label_exists().await?;
        let labeled: Vec<String> = self.labeled.lock().unwrap().iter().cloned().collect();
        for hash in labeled {
            if self.held_label(&hash).await?.as_deref() == Some("") {
                self.connected_rpc("label.set_torrent", json!([hash, self.label]))
                    .await?;
            }
        }
        self.label_owed.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Waits for the torrent's file list and wants only what `pick` picks
    /// of it.
    async fn narrow(
        &self,
        hash_lc: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        // No `has_metadata` field: a non-empty `files` is the signal.
        let start = Instant::now();
        let mut delay = Duration::from_millis(500);
        let files: Vec<DelugeRawFile> = loop {
            let status: DelugeRawTorrent = serde_json::from_value(
                self.connected_rpc(
                    "core.get_torrent_status",
                    json!([hash_lc, ["files", "file_priorities", "file_progress"]]),
                )
                .await?,
            )
            .map_err(|e| format!("Deluge metadata-poll parse failed: {e}"))?;
            if !status.files.is_empty() {
                break status.files;
            }
            if start.elapsed() >= METADATA_WAIT_TIMEOUT {
                return Ok(SelectiveOutcome::AwaitingFiles);
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        };

        let names: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        let keep_indices = match pick(&names) {
            Some(ids) if !ids.is_empty() && ids.len() < files.len() => ids,
            _ => return Ok(SelectiveOutcome::FullDownload),
        };

        // A skipped file means an earlier grab narrowed this torrent:
        // only add the new picks (skip to normal) and leave the rest.
        let current: Vec<i32> = serde_json::from_value(
            self.connected_rpc(
                "core.get_torrent_status",
                json!([hash_lc, ["file_priorities"]]),
            )
            .await?,
        )
        .ok()
        .and_then(|v: Value| {
            v.get("file_priorities")
                .cloned()
                .and_then(|p| serde_json::from_value(p).ok())
        })
        .unwrap_or_else(|| vec![DELUGE_PRIO_NORMAL; files.len()]);

        let already_narrowed = current.contains(&DELUGE_PRIO_SKIP);

        let mut new_priorities: Vec<i32> = current.clone();
        if new_priorities.len() != files.len() {
            new_priorities = vec![DELUGE_PRIO_NORMAL; files.len()];
        }

        if already_narrowed {
            for &i in &keep_indices {
                if let Some(slot) = new_priorities.get_mut(i)
                    && *slot == DELUGE_PRIO_SKIP
                {
                    *slot = DELUGE_PRIO_NORMAL;
                }
            }
        } else {
            for (i, slot) in new_priorities.iter_mut().enumerate() {
                *slot = if keep_indices.contains(&i) {
                    DELUGE_PRIO_NORMAL
                } else {
                    DELUGE_PRIO_SKIP
                };
            }
        }

        self.connected_rpc(
            "core.set_torrent_options",
            json!([[hash_lc], {"file_priorities": new_priorities}]),
        )
        .await?;

        Ok(SelectiveOutcome::Filtered(keep_indices))
    }

    /// Tells a torrent to start, once.
    async fn send_resume(&self, hash: &str) -> Result<(), String> {
        self.connected_rpc("core.resume_torrent", json!([[hash]]))
            .await
            .map(|_| ())
    }

    /// Whether a torrent runs. Asking also renews the copy of its state
    /// that Deluge goes by.
    async fn run_state(&self, hash: &str) -> Result<DelugeRawTorrent, String> {
        let raw = self
            .connected_rpc(
                "core.get_torrent_status",
                json!([hash, ["state", "is_finished"]]),
            )
            .await?;
        serde_json::from_value(raw).map_err(|e| format!("Deluge resume status parse failed: {e}"))
    }

    /// The torrents under our label, `None` when the list can't be believed:
    /// an empty one reads as every download in flight removed, so it has to
    /// be one, and with the plugin off or the label gone it isn't.
    async fn trusted_list(&self) -> Result<Option<HashMap<String, DelugeRawTorrent>>, String> {
        let map = self.torrents_under_label().await?;
        let trusted = !self.label_owed.load(Ordering::SeqCst)
            && (!map.is_empty() || self.label_state().await? == LabelState::Known);
        Ok(trusted.then_some(map))
    }

    /// Turns the Label plugin on again or puts our label back, whichever it
    /// takes for a list that can be believed.
    async fn list_after_repair(&self) -> Result<HashMap<String, DelugeRawTorrent>, String> {
        let _no_list = self.label_lock.write().await;
        // Another call may have done it while this one waited.
        let mut state = self.label_state().await?;
        if state == LabelState::PluginOff {
            // The handshake turns it on, and its labels are back.
            self.connected.store(false, Ordering::SeqCst);
            self.connect().await?;
            state = self.label_state().await?;
        }
        if state == LabelState::Gone || self.label_owed.load(Ordering::SeqCst) {
            self.restore_label().await?;
        }
        self.trusted_list().await?.ok_or_else(|| {
            format!(
                "Deluge can't list the downloads under the label \"{}\". Its Label plugin is off \
                 or the label is gone.",
                self.label
            )
        })
    }

    async fn torrents_under_label(&self) -> Result<HashMap<String, DelugeRawTorrent>, String> {
        self.check_settled().await?;
        // The empty key list asks for every field (`seeding_done` reads the
        // ratio ones).
        //
        // Not `connected_rpc`: should the daemon restart right here, that
        // would connect to the new one and list it unchecked.
        let raw = self
            .rpc(
                "core.get_torrents_status",
                json!([{"label": self.label}, []]),
            )
            .await?;
        serde_json::from_value(raw).map_err(|e| format!("Deluge list_scoped parse failed: {e}"))
    }

    /// Whether Deluge knows our label, so whether an empty list under it
    /// means no torrents.
    async fn label_state(&self) -> Result<LabelState, String> {
        // The sidebar's counts: every label, those with no torrent too, and
        // no `label` at all while the plugin is off.
        let tree = self
            .connected_rpc(
                "core.get_filter_tree",
                json!([true, ["state", "tracker_host", "owner"]]),
            )
            .await?;
        let Some(labels) = tree.get("label").and_then(Value::as_array) else {
            return Ok(LabelState::PluginOff);
        };
        let ours = |entry: &Value| entry.get(0).and_then(Value::as_str) == Some(&self.label);
        Ok(if labels.iter().any(ours) {
            LabelState::Known
        } else {
            LabelState::Gone
        })
    }

    /// Turns a release's URL into what Deluge is sent. An http(s) link is
    /// read here: Deluge reading it itself keeps the call waiting, and a
    /// torrent it adds after the wait was given up stays unlabeled.
    async fn read_release(&self, url: &str) -> Result<AddSource, String> {
        if torrent_file::is_magnet(url) {
            return Ok(AddSource::Magnet(url.to_string()));
        }
        let file = match torrent_file::fetch_release(url, self.link_timeout).await {
            Ok(FetchedRelease::Torrent(file)) => file,
            // Deluge can't follow a redirect to a magnet.
            Ok(FetchedRelease::Magnet(uri)) => return Ok(AddSource::Magnet(uri)),
            Ok(FetchedRelease::Nzb) => {
                return Err(super::link_error("it is an NZB, and Deluge takes torrents"));
            }
            Ok(FetchedRelease::NoRelease) => {
                return Err(super::link_error("it is a web page"));
            }
            Err(LinkError::TooSlow) => return Err(super::link_too_slow(self.link_timeout)),
            Err(e @ LinkError::Refused(_)) => return Err(super::link_error(&e.to_string())),
            // Deluge may be on a network that reaches it.
            Err(e) => return Ok(AddSource::Link { why: e.to_string() }),
        };
        let hash = file.hash;
        // Base64 of up to 10 MB: off the runtime.
        tokio::task::spawn_blocking(move || BASE64.encode(&file.bytes))
            .await
            .map(|dump| AddSource::File { hash, dump })
            .map_err(|e| format!("Reading the release's link failed: {e}"))
    }

    /// The add behind `add_torrent` and `add_torrent_paused`, and the
    /// torrent's own hash: Deluge's answer, else what Ryokan handed it, else
    /// the caller's. Empty when none of them has one.
    async fn add(
        &self,
        url: &str,
        info_hash: &str,
        add_paused: bool,
    ) -> Result<(AddOutcome, String), String> {
        let added = self.add_labeled(url, info_hash, add_paused).await?;
        self.note_daemon_of_add(&added.1).await;
        Ok(added)
    }

    /// Sends the release, with duplicate detection and labeling.
    async fn add_labeled(
        &self,
        url: &str,
        info_hash: &str,
        add_paused: bool,
    ) -> Result<(AddOutcome, String), String> {
        // Before the link is read: an indexer can count every read.
        if !self.connected.load(Ordering::SeqCst) {
            self.connect().await?;
        }
        let options = json!({"add_paused": add_paused});
        // The hash to label by when Deluge hands none back. None for an
        // empty one: labeling "" only errors.
        let caller_hash = Some(info_hash.to_ascii_lowercase()).filter(|h| !h.is_empty());

        let (answer, known_hash, unread) = match self.read_release(url).await? {
            AddSource::Magnet(uri) => (
                self.connected_rpc("core.add_torrent_magnet", json!([uri, options]))
                    .await,
                torrent_file::magnet_info_hash(&uri).or(caller_hash),
                None,
            ),
            // With no file name, a copy Deluge is set to keep is named
            // after the torrent.
            AddSource::File { hash, dump } => (
                self.connected_rpc("core.add_torrent_file", json!(["", dump, options]))
                    .await,
                Some(hash),
                None,
            ),
            AddSource::Link { why } => (
                self.connected_rpc_within(
                    ADD_URL_TIMEOUT,
                    "core.add_torrent_url",
                    json!([url, options, Value::Null]),
                )
                .await,
                caller_hash,
                Some(why),
            ),
        };

        let hash = match answer {
            Ok(Value::String(hash)) if !hash.is_empty() => Some(hash),
            Ok(_) => known_hash,
            Err(msg) if is_duplicate_add_error(&msg) => {
                let hash = duplicate_hash(&msg).or(known_hash);
                if let Some(hash) = &hash {
                    self.adopt(hash).await?;
                }
                return Ok((AddOutcome::AlreadyPresent, hash.unwrap_or_default()));
            }
            // The answer was lost, not the add: a daemon that is only slow
            // has the torrent by now.
            Err(msg) if msg.starts_with(REQUEST_FAILED) => {
                if let Some(hash) = known_hash
                    && let Ok(Some(_)) = self.held_label(&hash).await
                {
                    self.adopt(&hash).await?;
                    return Ok((AddOutcome::AlreadyPresent, hash));
                }
                return Err(super::link_unread(unread, "Deluge", msg));
            }
            Err(msg) => return Err(super::link_unread(unread, "Deluge", msg)),
        };

        // A labeling failure doesn't fail the grab (the torrent is in the
        // client), but an unlabeled torrent never shows in `list_scoped`,
        // so it is logged.
        if let Some(hash) = &hash
            && let Err(e) = self.set_label(hash).await
        {
            tracing::warn!(
                target: "ryokan::download_client::deluge",
                hash = %hash,
                label = %self.label,
                error = %e,
                "label.set_torrent failed — torrent will be invisible to list_scoped until the Label plugin is working and the label is set"
            );
        }

        Ok((AddOutcome::Added, hash.unwrap_or_default()))
    }
}

/// What an RPC error says. Deluge sends a daemon's exception as a Python
/// traceback, `... <class 'deluge.error.X'>: the message` on its first
/// line.
fn error_text(message: &str) -> String {
    let text = message
        .split_once("'>: ")
        .map_or(message, |(_, text)| text)
        .lines()
        .next()
        .unwrap_or_default()
        .trim();
    if text.is_empty() { message } else { text }.to_string()
}

/// A release as Deluge is handed it.
enum AddSource {
    Magnet(String),
    /// A `.torrent`: its info-hash and its base64.
    File {
        hash: String,
        dump: String,
    },
    /// The link, for Deluge to read: Ryokan couldn't, and `why` says why.
    Link {
        why: String,
    },
}

/// What [`DelugeClient::rpc`] puts before a transport error.
const REQUEST_FAILED: &str = "Deluge request failed";

/// What Deluge says of our label.
#[derive(Debug, PartialEq, Eq)]
enum LabelState {
    Known,
    /// Removed in Deluge. No torrent has it.
    Gone,
    /// The torrents keep their labels, unseen, until it is on again.
    PluginOff,
}

/// The daemon of the web UI's list that Ryokan last used.
#[derive(Debug, Clone)]
struct LastDaemon {
    id: String,
    /// The web UI said "Connected" of it. When it says "Online" of it later
    /// on, it has been switched to another.
    named: bool,
}

/// A daemon in the web UI's Connection Manager.
struct DelugeHost {
    id: String,
    address: String,
}

/// Read by `upgrade::client_unreachable`: no search can grab anything.
const DAEMON_NOT_CONNECTED: &str = "Deluge daemon not connected";

/// Read by `download_client::still_starting`.
pub(super) const DAEMON_STARTING: &str = "Deluge daemon still starting";

/// The label as Deluge's Label plugin stores it: lower case
/// (`label.add("Anime")` creates `anime`, and `label.set_torrent` and the
/// list filter then know only `anime`), `ryokan` when blank.
pub fn label_id(label: &str) -> String {
    let label = label.trim();
    if label.is_empty() {
        "ryokan".to_string()
    } else {
        label.to_lowercase()
    }
}

/// Why Deluge would refuse `label`, `None` when it takes it. The Label
/// plugin checks for `[a-z0-9_-.]` after lower-casing; its own error text
/// leaves out the dot.
pub fn label_error(label: &str) -> Option<String> {
    let id = label_id(label);
    let valid = id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'));
    (!valid).then(|| {
        format!(
            "Deluge label '{}' is not valid. Deluge labels can only use letters, digits, dots, - and _.",
            label.trim()
        )
    })
}

fn is_disconnect_error(msg: &str) -> bool {
    // A web process that has had no daemon since it started has no
    // `core.*` methods, so a call answers "Unknown method". One whose last
    // connect failed has the methods and no daemon to send them to. A
    // session it no longer knows (`session_timeout`, an hour with no call
    // by default) answers "Not authenticated" while the daemon connection,
    // which is the web process's own, is still up.
    msg.contains("Unknown method")
        || msg.contains("has no attribute 'send_request'")
        || msg.contains("Not connected to a daemon")
        || msg.contains("Not authenticated")
}

#[async_trait]
impl DownloadClient for DelugeClient {
    async fn test(&self) -> Result<String, String> {
        self.connect().await?;
        // Not `daemon.info`: the web proxy's `/json` doesn't expose it
        // (only the daemon's own RPC on port 58846 does), so it answers
        // "Unknown method" after a good handshake.
        let version: String =
            serde_json::from_value(self.connected_rpc("daemon.get_version", json!([])).await?)
                .map_err(|e| format!("Deluge daemon.get_version parse failed: {e}"))?;
        Ok(version)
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
        let (outcome, hash) = self.add(url, info_hash, false).await?;
        if hash.eq_ignore_ascii_case(info_hash) {
            return Ok((outcome, info_hash.to_string()));
        }
        Ok((outcome, hash))
    }

    async fn add_torrent_paused(&self, url: &str, info_hash: &str) -> Result<AddOutcome, String> {
        super::check_release_url(url)?;
        // As with qBit 5.x, a magnet added paused never fetches its
        // metadata (no peer handshake), so `get_files` stays empty and the
        // picker hangs. Instead: add running, wait for metadata, then
        // pause. The torrent is active only during the metadata fetch.
        //
        // The files stay wanted, unlike qBit's: Deluge counts a torrent
        // with every file skipped as finished, and wanting them again on
        // Confirm leaves one it can't remove (`make_removable`).
        if info_hash.is_empty() {
            // No hash to poll by: a plain paused add.
            return Ok(self.add(url, info_hash, true).await?.0);
        }

        let (outcome, _) = self.add(url, info_hash, false).await?;
        // Leave an existing torrent running: a pause would stop an earlier
        // grab's download for good.
        if outcome == AddOutcome::AlreadyPresent {
            return Ok(outcome);
        }
        let hash_lc = info_hash.to_ascii_lowercase();

        // `files` is empty until metadata arrives.
        let start = Instant::now();
        let mut delay = Duration::from_millis(500);
        loop {
            let status: DelugeRawTorrent = serde_json::from_value(
                self.connected_rpc("core.get_torrent_status", json!([hash_lc, ["files"]]))
                    .await?,
            )
            .map_err(|e| format!("Deluge metadata-poll parse failed: {e}"))?;
            if !status.files.is_empty() {
                break;
            }
            if start.elapsed() >= METADATA_WAIT_TIMEOUT {
                // Left running with every file wanted: the picker shows a
                // timeout and the sweep commits the whole torrent, so no
                // way out of the modal deletes the grab.
                return Ok(outcome);
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        }

        // Metadata is in, so pausing now is safe.
        let _: Value = self
            .connected_rpc("core.pause_torrent", json!([[hash_lc]]))
            .await?;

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
            return Err("Deluge selective download requires a known info hash".into());
        }
        let hash_lc = info_hash.to_ascii_lowercase();

        let outcome = self.add_torrent(url, &hash_lc).await?;
        // A duplicate add leaves a paused torrent paused. A magnet has no
        // file list to narrow until it runs, and one with nothing left to
        // download at its stop ratio only starts once it is narrowed.
        let existing = outcome == AddOutcome::AlreadyPresent;
        if existing {
            self.send_resume(&hash_lc).await?;
        }
        let selected = self.narrow(&hash_lc, pick).await?;
        if existing {
            self.resume(&hash_lc).await?;
        }
        Ok(selected)
    }

    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        let listed = {
            let _no_repair = self.label_lock.read().await;
            self.trusted_list().await?
        };
        let map = match listed {
            Some(map) => map,
            None => self.list_after_repair().await?,
        };
        let listed: HashSet<String> = map.keys().map(|h| h.to_ascii_lowercase()).collect();
        // Before the wait below, in which an add can put its hash in.
        *self.labeled.lock().unwrap() = listed.clone();
        self.note_daemon_of_list(&listed).await;

        // The dict is keyed by infohash. Fill `hash` from the key when the
        // status omits it, or post-processing can't match any grab.
        Ok(map
            .into_iter()
            .map(|(key, mut raw)| {
                if raw.hash.is_empty() {
                    raw.hash = key;
                }
                to_download_item(raw)
            })
            .collect())
    }

    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        self.check_settled().await?;
        // An empty filter is every torrent. As in `list_scoped`, not
        // `connected_rpc`.
        let raw = self
            .rpc("core.get_torrents_status", json!([{}, []]))
            .await?;
        let map: std::collections::HashMap<String, DelugeRawTorrent> = serde_json::from_value(raw)
            .map_err(|e| format!("Deluge list_all parse failed: {e}"))?;
        Ok(map
            .into_iter()
            .map(|(hash, raw)| DownloadItem {
                hash,
                ..to_download_item(raw)
            })
            .collect())
    }

    async fn held(&self, info_hash: &str) -> Result<Option<DownloadItem>, String> {
        self.check_settled().await?;
        // An unknown hash is an empty answer. As in `list_scoped`, not
        // `connected_rpc`.
        let raw = self
            .rpc(
                "core.get_torrent_status",
                json!([info_hash.to_ascii_lowercase(), STATUS_KEYS]),
            )
            .await?;
        if raw.get("hash").is_none() {
            self.check_same_daemon(info_hash).await?;
            return Ok(None);
        }
        let raw: DelugeRawTorrent = serde_json::from_value(raw)
            .map_err(|e| format!("Deluge torrent status parse failed: {e}"))?;
        Ok(Some(to_download_item(raw)))
    }

    async fn get_files(&self, info_hash: &str) -> Result<Vec<DownloadFile>, String> {
        let status: DelugeRawTorrent = serde_json::from_value(
            self.connected_rpc(
                "core.get_torrent_status",
                json!([info_hash, ["files", "file_priorities", "file_progress"]]),
            )
            .await?,
        )
        .map_err(|e| format!("Deluge get_files parse failed: {e}"))?;
        Ok(to_download_files(&status))
    }

    async fn pause(&self, info_hash: &str) -> Result<(), String> {
        self.connected_rpc("core.pause_torrent", json!([[info_hash]]))
            .await?;
        Ok(())
    }

    /// Deluge skips a resume, without an error, for a torrent that has
    /// finished and is at its stop ratio. It goes by a copy of the state up
    /// to five seconds old, so right after a file is wanted again (the file
    /// picker's Confirm, a pack narrowed for another series) the torrent
    /// still reads as finished. So its state is read first, and again after
    /// to see whether it took.
    async fn resume(&self, info_hash: &str) -> Result<(), String> {
        let paused = |t: &DelugeRawTorrent| t.state == "Paused";
        let mut before = self.run_state(info_hash).await?;
        for _ in 0..RESUME_TRIES {
            self.send_resume(info_hash).await?;
            if !paused(&before) {
                return Ok(());
            }
            tokio::time::sleep(RESUME_POLL).await;
            // Told to start by now: a look that fails is no failed resume.
            match self.run_state(info_hash).await {
                Ok(after) if paused(&after) => before = after,
                _ => return Ok(()),
            }
        }
        // One with nothing left to download stays paused at its stop ratio.
        if !before.is_finished {
            tracing::warn!(
                target: "ryokan::download_client::deluge",
                hash = %info_hash,
                "Deluge was told to start a torrent and still has it paused"
            );
        }
        Ok(())
    }

    async fn delete(&self, info_hash: &str, delete_files: bool) -> Result<(), String> {
        self.make_removable(info_hash).await?;
        // One hash, not a list (`core.remove_torrents` takes a list).
        self.connected_rpc("core.remove_torrent", json!([info_hash, delete_files]))
            .await?;
        Ok(())
    }

    async fn set_file_wanted(
        &self,
        info_hash: &str,
        files: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        // Deluge takes only a full-length priority array: read, patch,
        // write back.
        let status: DelugeRawTorrent = serde_json::from_value(
            self.connected_rpc(
                "core.get_torrent_status",
                json!([info_hash, ["file_priorities", "files"]]),
            )
            .await?,
        )
        .map_err(|e| format!("Deluge set_file_wanted read failed: {e}"))?;

        let len = status.files.len().max(status.file_priorities.len());
        let mut new_prio: Vec<i32> = if status.file_priorities.len() == len {
            status.file_priorities
        } else {
            vec![DELUGE_PRIO_NORMAL; len]
        };

        let target = if wanted {
            DELUGE_PRIO_NORMAL
        } else {
            DELUGE_PRIO_SKIP
        };
        for &i in files {
            if let Some(slot) = new_prio.get_mut(i) {
                *slot = target;
            }
        }

        self.connected_rpc(
            "core.set_torrent_options",
            json!([[info_hash], {"file_priorities": new_prio}]),
        )
        .await?;
        Ok(())
    }

    fn sonarr_impl_name(&self) -> &'static str {
        "Deluge"
    }

    /// `core.set_torrent_options([hash], {stop_at_ratio: true,
    /// stop_ratio})` (Deluge 2.x): the torrent stops at its own ratio
    /// instead of the global one.
    ///
    /// Deluge core has no time-based stop, so `time_minutes` is only
    /// logged (the autoremoveplus plugin that adds one isn't bundled).
    async fn set_seed_rules(&self, info_hash: &str, rules: super::SeedRules) -> Result<(), String> {
        let hash_lower = info_hash.to_ascii_lowercase();
        let mut options = serde_json::Map::new();
        if let Some(ratio) = rules.ratio {
            // NaN or infinity would go out as null and unset the stop
            // ratio, so the torrent would seed forever. Refuse instead.
            let ratio_num = serde_json::Number::from_f64(ratio).ok_or_else(|| {
                format!("deluge set_seed_rules: ratio {ratio} is not a finite number")
            })?;
            options.insert("stop_at_ratio".to_string(), serde_json::Value::Bool(true));
            options.insert(
                "stop_ratio".to_string(),
                serde_json::Value::Number(ratio_num),
            );
        }
        if rules.time_minutes.is_some() {
            tracing::debug!(
                "deluge: time_minutes seed-rule ignored — Deluge core has no idle-time stop"
            );
        }
        if options.is_empty() {
            return Ok(());
        }
        self.connected_rpc("core.set_torrent_options", json!([[hash_lower], options]))
            .await?;
        Ok(())
    }
}

fn is_duplicate_add_error(msg: &str) -> bool {
    // The error code isn't stable across versions (deluge-dev ticket
    // 3507); the message text is.
    msg.contains("Torrent already in session") || msg.contains("Torrent already being added")
}

/// The info-hash a duplicate-add error names in parentheses.
fn duplicate_hash(msg: &str) -> Option<String> {
    let (_, rest) = msg.split_once('(')?;
    super::normalize_info_hash(rest.split_once(')')?.0)
}

fn to_download_item(raw: DelugeRawTorrent) -> DownloadItem {
    let state_kind = map_deluge_state(&raw);
    let seeding_done = deluge_seeding_done(&raw);
    // Deluge has no content path; derive it from the files.
    let files_view: Vec<DownloadFile> = to_download_files(&raw);
    let content_path = super::compute_content_path(&raw.save_path, &files_view);
    DownloadItem {
        hash: raw.hash,
        name: raw.name,
        size: raw.total_size,
        // Deluge reports a percentage; `DownloadItem` wants a fraction.
        progress: raw.progress / 100.0,
        dlspeed: raw.download_payload_rate,
        state: raw.state,
        category: raw.label,
        eta: raw.eta,
        save_path: raw.save_path,
        content_path,
        state_kind,
        seeding_done,
    }
}

/// Deluge pauses a torrent when `stop_at_ratio` is on and the ratio
/// reaches `stop_ratio` (`remove_at_ratio` would make it vanish
/// instead). A finished, paused torrent at or past that ratio is done
/// seeding; a paused one below it was paused by hand.
fn deluge_seeding_done(raw: &DelugeRawTorrent) -> bool {
    raw.state == "Paused" && raw.is_finished && raw.stop_at_ratio && raw.ratio >= raw.stop_ratio
}

fn to_download_files(raw: &DelugeRawTorrent) -> Vec<DownloadFile> {
    raw.files
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let wanted = raw
                .file_priorities
                .get(i)
                .copied()
                .map(|p| p != DELUGE_PRIO_SKIP)
                .unwrap_or(true);
            // A missing entry reads as not ready yet.
            let progress = raw.file_progress.get(i).copied().unwrap_or(0.0);
            DownloadFile {
                name: f.path.clone(),
                size: f.size,
                progress,
                wanted,
            }
        })
        .collect()
}

/// Deluge has no stalled state, so those never appear for it.
fn map_deluge_state(raw: &DelugeRawTorrent) -> DownloadItemState {
    use DownloadItemState::*;
    match raw.state.as_str() {
        // `Error` also covers a missing download path and disk errors.
        // Sonarr only warns on it, and failing it would blocklist the
        // release and delete its data.
        "Error" => Warning,
        "Checking" | "Allocating" if raw.is_finished => CheckingSeed,
        "Checking" | "Allocating" => CheckingDownload,
        "Moving" => {
            // Files are mid-move: never complete, whatever `is_finished`
            // says, so post-processing doesn't import yet.
            Downloading
        }
        "Paused" if raw.is_finished => PausedComplete,
        "Paused" => Paused,
        "Queued" if raw.is_finished => SeedingQueued,
        "Queued" => DownloadingQueued,
        "Seeding" => Seeding,
        "Downloading" => Downloading,
        _ => Downloading, // unknown states default to a safe non-complete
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
    // A bare host gets HTTP on a local or private address, else HTTPS.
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
    fn deluge_client_is_object_safe() {
        fn _assert_dyn_compatible(_c: Arc<dyn DownloadClient>) {}
        let client = Arc::new(DelugeClient::new("http://localhost:8112", "", "ryokan"))
            as Arc<dyn DownloadClient>;
        _assert_dyn_compatible(client);
    }

    #[test]
    fn sonarr_impl_name_is_deluge() {
        let c = DelugeClient::new("http://localhost:8112", "", "ryokan");
        assert_eq!(c.sonarr_impl_name(), "Deluge");
    }

    #[test]
    fn duplicate_add_error_matcher() {
        assert!(is_duplicate_add_error(
            "Torrent already in session (abc123)."
        ));
        assert!(is_duplicate_add_error(
            "Failure: Torrent already being added..."
        ));
        assert!(!is_duplicate_add_error("Tracker returned error 429"));
        assert!(!is_duplicate_add_error(""));
    }

    #[test]
    fn a_label_is_what_deluge_stores() {
        assert_eq!(label_id(""), "ryokan");
        assert_eq!(label_id(" Anime "), "anime");
        assert_eq!(label_id("anime-batch_2"), "anime-batch_2");
        assert!(label_error("Anime").is_none());
        assert!(label_error("anime.hd").is_none());
        assert!(label_error("").is_none());
        assert!(label_error("My Anime").is_some());
        assert!(label_error("anime/tv").is_some());
        assert!(label_error("アニメ").is_some());
    }

    #[test]
    fn an_error_is_its_message_without_the_traceback() {
        // As a real 2.2.0 sends them.
        assert_eq!(
            error_text(
                "Failure: [Failure instance: Traceback (failure with no frames): <class \
                 'deluge.error.WrappedException'>: Unknown Label\nTraceback (most recent call \
                 last):\n  File \"/usr/lib/python3/dist-packages/deluge/core/rpcserver.py\", line \
                 342, in dispatch\n]"
            ),
            "Unknown Label"
        );
        let duplicate = error_text(
            "Failure: [Failure instance: Traceback (failure with no frames): <class \
             'deluge.error.AddTorrentError'>: Torrent already in session \
             (c12fe1c06bba254a9dc9f519b335aa7c1367a88a).\n]",
        );
        assert!(is_duplicate_add_error(&duplicate), "{duplicate}");
        assert_eq!(error_text("Unknown method"), "Unknown method");
        let no_daemon = "AttributeError: 'NoneType' object has no attribute 'send_request'";
        assert_eq!(error_text(no_daemon), no_daemon);
        assert!(is_disconnect_error(no_daemon));
        assert_eq!(error_text("\n"), "\n");
    }

    #[test]
    fn disconnect_error_matcher() {
        assert!(is_disconnect_error("Unknown method"));
        assert!(is_disconnect_error("Not connected to a daemon"));
        assert!(is_disconnect_error("Not authenticated"));
        assert!(!is_disconnect_error("Tracker unreachable"));
    }

    #[test]
    fn list_scoped_hash_injection_fills_empty_inner_hash() {
        // A status without `hash` takes the dict key, as `list_scoped`
        // does.
        let key = "abcdef0123456789abcdef0123456789abcdef01".to_string();
        let mut raw = DelugeRawTorrent {
            hash: String::new(),
            name: "silent-hash-drop test".into(),
            state: "Downloading".into(),
            ..Default::default()
        };
        if raw.hash.is_empty() {
            raw.hash = key.clone();
        }
        let item = to_download_item(raw);
        assert_eq!(item.hash, key);
    }

    #[test]
    fn list_scoped_hash_injection_preserves_non_empty_inner_hash() {
        // A status that has `hash` keeps it over the key.
        let inner_hash = "0123456789abcdef0123456789abcdef01234567";
        let key = "wrongkey".to_string();
        let mut raw = DelugeRawTorrent {
            hash: inner_hash.to_string(),
            ..Default::default()
        };
        if raw.hash.is_empty() {
            raw.hash = key;
        }
        let item = to_download_item(raw);
        assert_eq!(item.hash, inner_hash);
    }

    #[test]
    fn state_mapping_completion_semantics() {
        let seeding = DelugeRawTorrent {
            state: "Seeding".into(),
            ..Default::default()
        };
        assert!(map_deluge_state(&seeding).is_complete());

        let paused_complete = DelugeRawTorrent {
            state: "Paused".into(),
            is_finished: true,
            ..Default::default()
        };
        assert!(map_deluge_state(&paused_complete).is_complete());

        let paused_incomplete = DelugeRawTorrent {
            state: "Paused".into(),
            is_finished: false,
            ..Default::default()
        };
        assert!(!map_deluge_state(&paused_incomplete).is_complete());

        // `Moving` is never complete: the files are mid-move.
        let moving = DelugeRawTorrent {
            state: "Moving".into(),
            is_finished: true,
            ..Default::default()
        };
        assert!(!map_deluge_state(&moving).is_complete());

        let errored = DelugeRawTorrent {
            state: "Error".into(),
            ..Default::default()
        };
        assert_eq!(map_deluge_state(&errored), DownloadItemState::Warning);
        assert!(!map_deluge_state(&errored).is_errored());
        assert!(!map_deluge_state(&errored).is_complete());

        let downloading = DelugeRawTorrent {
            state: "Downloading".into(),
            is_finished: false,
            ..Default::default()
        };
        assert!(!map_deluge_state(&downloading).is_complete());
    }

    #[test]
    fn empty_label_defaults_to_ryokan() {
        let c = DelugeClient::new("http://localhost:8112", "", "");
        assert_eq!(c.label, "ryokan");
    }

    #[test]
    fn custom_label_preserved() {
        let c = DelugeClient::new("http://localhost:8112", "", "anime-batch");
        assert_eq!(c.label, "anime-batch");
    }

    /// Live smoke against a Deluge Web UI at `http://localhost:8112`
    /// (linuxserver/deluge defaults, password `deluge`):
    ///
    ///     RYOKAN_DELUGE_E2E=1 cargo test deluge::tests::live_smoke \
    ///       -- --ignored --nocapture
    ///
    /// Covers test, add, the label round-trip, duplicate add,
    /// pause / resume, get_files and delete.
    #[tokio::test]
    #[ignore = "requires live Deluge at localhost:8112"]
    async fn live_smoke() {
        if std::env::var("RYOKAN_DELUGE_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_DELUGE_E2E=1 to run against localhost:8112)");
            return;
        }

        let client = DelugeClient::new("http://localhost:8112", "deluge", "ryokan-e2e");

        let version = client.test().await.expect("test() failed");
        eprintln!("Deluge version: {version}");

        let magnet = "magnet:?xt=urn:btih:7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d&dn=sintel&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce";
        let info_hash = "7a14d93f4c13e9c1ae255e0aa3b85a9aaf0cf52d";

        // Clear anything a prior run left.
        let _ = client.delete(info_hash, false).await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        let outcome = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("add_torrent() failed");
        eprintln!("add_torrent outcome: {outcome:?}");
        assert!(matches!(
            outcome,
            AddOutcome::Added | AddOutcome::AlreadyPresent
        ));

        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let list = client.list_scoped().await.expect("list_scoped() failed");
        eprintln!("scoped torrents: {}", list.len());
        let found = list
            .iter()
            .find(|t| t.hash.eq_ignore_ascii_case(info_hash))
            .expect("added torrent must appear in list_scoped");
        assert_eq!(
            found.category, "ryokan-e2e",
            "Deluge label should round-trip as DownloadItem.category"
        );

        let dup = client
            .add_torrent(magnet, info_hash)
            .await
            .expect("duplicate add_torrent() failed");
        assert_eq!(dup, AddOutcome::AlreadyPresent);

        client.pause(info_hash).await.expect("pause() failed");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        client.resume(info_hash).await.expect("resume() failed");

        let _files = client
            .get_files(info_hash)
            .await
            .expect("get_files() failed");

        client
            .delete(info_hash, false)
            .await
            .expect("delete() failed");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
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

    /// Uploads a local `.torrent` paused through `core.add_torrent_file`
    /// (base64), labels it, and returns its infohash. Uses its own
    /// `reqwest::Client` and session rather than `DelugeClient`'s.
    async fn upload_torrent_file_deluge(
        base_url: &str,
        password: &str,
        label: &str,
        torrent_path: &std::path::Path,
    ) -> String {
        use serde_json::{Value, json};
        let client = reqwest::Client::builder()
            .cookie_store(true)
            .build()
            .expect("reqwest client");

        async fn rpc(
            client: &reqwest::Client,
            base_url: &str,
            method: &str,
            params: Value,
        ) -> Value {
            let resp = client
                .post(format!("{base_url}/json"))
                .json(&json!({
                    "method": method,
                    "params": params,
                    "id": 0,
                }))
                .send()
                .await
                .unwrap_or_else(|e| panic!("Deluge {method} transport: {e}"));
            assert_eq!(
                resp.status(),
                200,
                "Deluge {method} returned HTTP {}",
                resp.status()
            );
            resp.json::<Value>()
                .await
                .unwrap_or_else(|e| panic!("Deluge {method} json parse: {e}"))
        }

        let login = rpc(
            &client,
            base_url,
            "auth.login",
            json!([password.to_string()]),
        )
        .await;
        assert_eq!(
            login.get("result").and_then(|v| v.as_bool()),
            Some(true),
            "Deluge auth.login returned: {login}"
        );

        let hosts = rpc(&client, base_url, "web.get_hosts", json!([])).await;
        let host_id = hosts
            .get("result")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|h| h.as_array())
            .and_then(|h| h.first())
            .and_then(|v| v.as_str())
            .expect("Deluge web.get_hosts returned no usable host id")
            .to_string();

        rpc(&client, base_url, "web.connect", json!([host_id])).await;

        use base64::{Engine, engine::general_purpose};
        let bytes = std::fs::read(torrent_path).expect("read .torrent");
        let b64 = general_purpose::STANDARD.encode(&bytes);
        let add_resp = rpc(
            &client,
            base_url,
            "core.add_torrent_file",
            json!(["testpack.torrent", b64, {"add_paused": true}]),
        )
        .await;
        let hash = add_resp
            .get("result")
            .and_then(|v| v.as_str())
            .expect("Deluge core.add_torrent_file missing hash result")
            .to_string();

        // `core.enable_plugin` is idempotent. A `label.add` for an existing
        // label errors, which is ignored.
        rpc(&client, base_url, "core.enable_plugin", json!(["Label"])).await;
        rpc(&client, base_url, "label.add", json!([label.to_string()])).await;
        rpc(
            &client,
            base_url,
            "label.set_torrent",
            json!([hash.clone(), label.to_string()]),
        )
        .await;

        hash
    }

    /// Live smoke for `add_torrent_with_file_filter`: the first narrowing
    /// (C1), a re-narrow that only adds (C2), and delete with files (A7).
    ///
    ///     RYOKAN_DELUGE_E2E=1 cargo test \
    ///       deluge::tests::live_smoke_narrowed -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live Deluge at localhost:8112 + transmission-create"]
    async fn live_smoke_narrowed() {
        if std::env::var("RYOKAN_DELUGE_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_DELUGE_E2E=1 to run against localhost:8112)");
            return;
        }
        let Some((_tmp_guard, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let base_url = "http://localhost:8112";
        let password = "deluge";
        let label = "ryokan-e2e-narrow";

        let info_hash = upload_torrent_file_deluge(base_url, password, label, &torrent_path).await;
        eprintln!("uploaded testpack hash={info_hash}");

        let client = DelugeClient::new(base_url, password, label);

        let files = client
            .get_files(&info_hash)
            .await
            .expect("get_files should return metadata immediately");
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

        // C1: narrow to episode files only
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
        eprintln!("C1 narrowing verified");

        // C2: re-narrow with expanded pick (add sample.mkv)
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
        eprintln!("C2 re-narrow verified");

        // A7: delete with delete_files=true removes torrent + files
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

    /// Live smoke for removing an unfinished torrent: one straight from
    /// the picker, and one paused with every file skipped and then wanted
    /// again, which Deluge 2.2.0 can't remove by itself. A failure leaves
    /// that Deluge broken until it restarts.
    ///
    ///     RYOKAN_DELUGE_E2E=1 cargo test \
    ///       deluge::tests::live_smoke_remove_unfinished -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live Deluge at localhost:8112 + transmission-create"]
    async fn live_smoke_remove_unfinished() {
        if std::env::var("RYOKAN_DELUGE_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_DELUGE_E2E=1 to run against localhost:8112)");
            return;
        }
        let Some((_tmp_guard, torrent_path)) =
            super::super::test_helpers::build_named_torrent("remove_unfinished")
        else {
            return;
        };
        let base_url = "http://localhost:8112";
        let label = "ryokan-e2e-remove";
        let client = DelugeClient::new(base_url, "deluge", label);

        for skipped_first in [false, true] {
            let hash = upload_torrent_file_deluge(base_url, "deluge", label, &torrent_path).await;
            let all: Vec<usize> = (0..client.get_files(&hash).await.unwrap().len()).collect();
            client
                .add_torrent_paused(&format!("magnet:?xt=urn:btih:{hash}"), &hash)
                .await
                .expect("the preview");
            if skipped_first {
                client.set_file_wanted(&hash, &all, false).await.unwrap();
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            client.set_file_wanted(&hash, &all, true).await.unwrap();
            client.resume(&hash).await.unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;

            client.delete(&hash, true).await.expect("the Remove");
            let after = client.list_scoped().await.expect("the list after it");
            assert!(!after.iter().any(|t| t.hash.eq_ignore_ascii_case(&hash)));
        }
    }

    /// Live smoke (B2): a torrent under another label stays out of
    /// `list_scoped`.
    ///
    ///     RYOKAN_DELUGE_E2E=1 cargo test \
    ///       deluge::tests::live_smoke_scoped_exclusion -- --ignored --nocapture
    #[tokio::test]
    #[ignore = "requires live Deluge at localhost:8112 + transmission-create"]
    async fn live_smoke_scoped_exclusion() {
        if std::env::var("RYOKAN_DELUGE_E2E").is_err() {
            eprintln!("skipping (set RYOKAN_DELUGE_E2E=1 to run against localhost:8112)");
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
        let base_url = "http://localhost:8112";
        let password = "deluge";
        let ryokan_label = "ryokan-e2e-scope";
        let foreign_label = "other-tool-scope";

        let ryokan_hash =
            upload_torrent_file_deluge(base_url, password, ryokan_label, &torrent1).await;
        let foreign_hash =
            upload_torrent_file_deluge(base_url, password, foreign_label, &torrent2).await;
        eprintln!("ryokan={ryokan_hash} foreign={foreign_hash}");
        assert_ne!(ryokan_hash, foreign_hash);

        let client = DelugeClient::new(base_url, password, ryokan_label);
        let list = client
            .list_scoped()
            .await
            .expect("list_scoped should succeed");

        assert!(
            list.iter()
                .any(|t| t.hash.eq_ignore_ascii_case(&ryokan_hash)),
            "B2: Ryokan-labeled torrent must appear in list_scoped"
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
        let foreign_client = DelugeClient::new(base_url, password, foreign_label);
        foreign_client
            .delete(&foreign_hash, true)
            .await
            .expect("cleanup foreign");
        eprintln!("scoped-exclusion smoke passed");
    }

    /// Live smoke: delete and get_files of an unknown hash, and a
    /// malformed add (F1 / F2 / F3).
    #[tokio::test]
    #[ignore = "requires live Deluge at localhost:8112"]
    async fn live_smoke_error_paths() {
        if std::env::var("RYOKAN_DELUGE_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let client = DelugeClient::new("http://localhost:8112", "deluge", "ryokan-e2e-errs");
        let fake_hash = "0000000000000000000000000000000000000000";

        let result = client.delete(fake_hash, false).await;
        eprintln!("F1 Deluge delete(non-existent) → {result:?}");

        let result = client.get_files(fake_hash).await;
        eprintln!("F2 Deluge get_files(non-existent) → {result:?}");
        if let Ok(files) = result {
            assert!(files.is_empty(), "F2: Ok result must be empty");
        }

        let result = client
            .add_torrent("this-is-not-a-valid-url-or-magnet", fake_hash)
            .await;
        eprintln!("F3 Deluge add(malformed) → {result:?}");
        assert!(
            result.is_err(),
            "F3: add_torrent with malformed URL must return Err (got {result:?})"
        );

        eprintln!("error-paths smoke passed");
    }

    /// Live smoke: states through pause, resume, pause (E1), and progress
    /// within 0.0 to 1.0 (E2).
    #[tokio::test]
    #[ignore = "requires live Deluge at localhost:8112 + transmission-create"]
    async fn live_smoke_state_progress() {
        if std::env::var("RYOKAN_DELUGE_E2E").is_err() {
            eprintln!("skipping");
            return;
        }
        let Some((_tmp, torrent_path)) = super::super::test_helpers::build_testpack_torrent()
        else {
            return;
        };
        let base_url = "http://localhost:8112";
        let password = "deluge";
        let label = "ryokan-e2e-state";

        let info_hash = upload_torrent_file_deluge(base_url, password, label, &torrent_path).await;
        let client = DelugeClient::new(base_url, password, label);

        async fn poll_until_state(
            client: &DelugeClient,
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

        // Uploaded paused.
        let t = poll_until_state(
            &client,
            &info_hash,
            &[DownloadItemState::Paused, DownloadItemState::PausedComplete],
        )
        .await;
        eprintln!(
            "E1 Deluge paused: state={:?} ({}) progress={}",
            t.state_kind, t.state, t.progress
        );
        assert!(
            matches!(
                t.state_kind,
                DownloadItemState::Paused | DownloadItemState::PausedComplete
            ),
            "E1: Paused expected, got {:?} ({})",
            t.state_kind,
            t.state
        );
        assert!(
            (0.0..=1.0).contains(&t.progress),
            "E2 progress: {}",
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
            "E1 Deluge resumed: state={:?} ({}) progress={}",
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
            "E1: Downloading* expected after resume, got {:?} ({})",
            t.state_kind,
            t.state
        );

        client.pause(&info_hash).await.expect("pause");
        let t = poll_until_state(
            &client,
            &info_hash,
            &[DownloadItemState::Paused, DownloadItemState::PausedComplete],
        )
        .await;
        eprintln!(
            "E1 Deluge re-paused: state={:?} ({}) progress={}",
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

/// JSON-RPC wire tests against a mock `/json` endpoint.
#[cfg(test)]
mod wiremock_tests;

#[cfg(test)]
mod seeding_done_tests {
    use super::*;

    fn raw(
        state: &str,
        is_finished: bool,
        stop_at_ratio: bool,
        ratio: f64,
        stop_ratio: f64,
    ) -> DelugeRawTorrent {
        DelugeRawTorrent {
            state: state.into(),
            is_finished,
            stop_at_ratio,
            ratio,
            stop_ratio,
            ..Default::default()
        }
    }

    #[test]
    fn paused_finished_at_ratio_is_done() {
        assert!(deluge_seeding_done(&raw("Paused", true, true, 2.0, 2.0)));
        assert!(deluge_seeding_done(&raw("Paused", true, true, 2.4, 2.0)));
    }

    #[test]
    fn paused_without_a_ratio_stop_was_paused_by_hand() {
        assert!(!deluge_seeding_done(&raw("Paused", true, false, 5.0, 2.0)));
    }

    #[test]
    fn paused_below_the_ratio_is_not_done() {
        assert!(!deluge_seeding_done(&raw("Paused", true, true, 1.9, 2.0)));
    }

    #[test]
    fn seeding_or_unfinished_is_never_done() {
        assert!(!deluge_seeding_done(&raw("Seeding", true, true, 3.0, 2.0)));
        assert!(!deluge_seeding_done(&raw("Paused", false, true, 3.0, 2.0)));
    }

    #[test]
    fn a_status_without_the_keys_reads_as_not_done() {
        let t: DelugeRawTorrent = serde_json::from_value(serde_json::json!({
            "hash": "h", "name": "n", "state": "Paused", "is_finished": true
        }))
        .unwrap();
        assert!(!deluge_seeding_done(&t));
    }
}
