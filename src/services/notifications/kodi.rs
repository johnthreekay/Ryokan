//! Kodi provider: tells one Kodi box about library changes over JSON-RPC
//! ("Allow remote control via HTTP" in Kodi), as Sonarr's Kodi connection
//! does.
//!
//! A popup goes out with its event. A library update waits until the
//! import pass is over, so a pack is one update, and runs in a worker.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::collections::BTreeSet;
use std::net::Ipv6Addr;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use super::webhook::WEBHOOK_HTTP_CLIENT;
use super::{
    LibraryChange, NotificationEvent, NotificationProvider, SendError, TestSendResult, lane, store,
    truncate,
};
use crate::models::log::LogCategory;
use crate::services::http_body::CappedBody;
use crate::services::logger;
use crate::services::post_processing::POST_PROC_LOCK;

pub const KIND: &str = "kodi";

/// The events a Kodi box can do something with, as the form's kind option
/// lists them.
pub const EVENTS: &str = "Grabbed Imported Deleted";

const DEFAULT_URL_BASE: &str = "/jsonrpc";
/// Kodi shows nothing for less than 1.5 seconds.
pub const MIN_DISPLAY_SECS: u32 = 2;
pub const MAX_DISPLAY_SECS: u32 = 60;

/// Under the dispatcher's own limit, so the log names the reason.
const POPUP_TIMEOUT: Duration = Duration::from_secs(4);
/// A library with thousands of shows takes a small box a while to list.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long no further change must come in before Kodi is told.
const QUIET: Duration = Duration::from_millis(if cfg!(test) { 150 } else { 10_000 });
/// How often a Kodi that is scanning is asked whether it is done.
const SCAN_POLL: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 5_000 });
const LONGEST_SCAN: Duration = Duration::from_secs(60 * 60);

/// `notification_providers.config_json` for `kind = 'kodi'`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KodiConfig {
    pub host: String,
    pub port: u16,
    pub ssl: bool,
    pub url_base: String,
    pub username: String,
    pub password: String,
    /// Popup on a grab and an import.
    pub notify: bool,
    pub display_secs: u32,
    pub update_library: bool,
    pub clean_library: bool,
    /// Update and clean even while a video plays.
    pub always_update: bool,
}

impl Default for KodiConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 8080,
            ssl: false,
            url_base: DEFAULT_URL_BASE.into(),
            username: String::new(),
            password: String::new(),
            notify: false,
            display_secs: 5,
            update_library: true,
            clean_library: false,
            always_update: false,
        }
    }
}

impl KodiConfig {
    /// The JSON-RPC address the fields make.
    pub fn url(&self) -> Result<reqwest::Url, String> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err("Host is required".into());
        }
        let wrong = || "Enter the host alone, such as kodi.lan or 192.168.1.20".to_string();
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let host = if bare.parse::<Ipv6Addr>().is_ok() {
            format!("[{bare}]")
        } else if host.contains([':', '/', '\\', '?', '#', '@']) {
            return Err(wrong());
        } else {
            host.to_string()
        };
        let scheme = if self.ssl { "https" } else { "http" };
        let mut url = reqwest::Url::parse(&format!("{scheme}://{host}:{}", self.port))
            .map_err(|_| wrong())?;
        url.set_path(match self.url_base.trim().trim_end_matches('/') {
            "" => DEFAULT_URL_BASE,
            base => base,
        });
        Ok(url)
    }

    /// Whether `change` is one this box is told of.
    fn takes(&self, change: &LibraryChange) -> bool {
        self.update_library || (self.clean_library && change.file_gone)
    }
}

/// One Kodi box.
#[derive(Clone)]
struct Kodi {
    url: reqwest::Url,
    config: KodiConfig,
}

/// How a library update ended.
#[derive(Debug, PartialEq, Eq)]
enum Update {
    Started,
    /// A video is playing.
    Skipped,
}

impl Kodi {
    fn new(config: KodiConfig) -> Result<Self, String> {
        let url = config.url()?;
        Ok(Self { url, config })
    }

    fn from_json(config_json: &str) -> Result<Self, String> {
        let config = serde_json::from_str(config_json)
            .map_err(|e| format!("invalid kodi config_json: {e}"))?;
        Self::new(config)
    }

    async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, SendError> {
        let mut request = WEBHOOK_HTTP_CLIENT
            .post(self.url.clone())
            .timeout(timeout)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}));
        if !self.config.username.is_empty() {
            request = request.basic_auth(&self.config.username, Some(&self.config.password));
        }
        let response = request.send().await.map_err(|e| {
            SendError::Unreachable(if e.is_timeout() {
                format!("Kodi didn't answer within {} seconds", timeout.as_secs())
            } else {
                format!("Kodi can't be reached: {}", e.without_url())
            })
        })?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(SendError::Failed(
                "Kodi didn't accept the username and password".into(),
            ));
        }
        let answer: Value = response.json_capped().await.unwrap_or_default();
        if let Some(error) = answer.get("error") {
            return Err(SendError::Failed(format!(
                "Kodi refused {method}: {}",
                truncate(&error.to_string(), 300)
            )));
        }
        match answer.get("result") {
            Some(result) => Ok(result.clone()),
            None => Err(SendError::Failed(format!(
                "This address doesn't answer as Kodi does (HTTP {}). Check the host, port and URL base",
                status.as_u16()
            ))),
        }
    }

    /// Kodi's JSON-RPC version, such as `13.5.0`.
    async fn version(&self) -> Result<String, SendError> {
        let answer = self
            .call("JSONRPC.Version", json!({}), POPUP_TIMEOUT)
            .await?;
        let part = |name: &str| answer["version"][name].as_u64().unwrap_or(0);
        Ok(format!(
            "{}.{}.{}",
            part("major"),
            part("minor"),
            part("patch")
        ))
    }

    async fn show(&self, title: &str, message: &str) -> Result<(), SendError> {
        let secs = self
            .config
            .display_secs
            .clamp(MIN_DISPLAY_SECS, MAX_DISPLAY_SECS);
        let params = json!({"title": title, "message": message, "displaytime": secs * 1000});
        self.call("GUI.ShowNotification", params, POPUP_TIMEOUT)
            .await?;
        Ok(())
    }

    async fn update(&self, changes: &[LibraryChange]) -> Result<Update, SendError> {
        if self.config.update_library {
            let scans = match self.folders(changes).await? {
                Some(folders) => folders
                    .into_iter()
                    .map(|folder| json!({"directory": folder}))
                    .collect(),
                None => vec![json!({})],
            };
            for scan in scans {
                if !self.may_start().await? {
                    return Ok(Update::Skipped);
                }
                self.call("VideoLibrary.Scan", scan, CALL_TIMEOUT).await?;
            }
        }
        if self.config.clean_library && changes.iter().any(|change| change.file_gone) {
            if !self.may_start().await? {
                return Ok(Update::Skipped);
            }
            // With dialogs, Kodi blocks its screen on a progress bar and
            // asks whether a source that is offline should be emptied.
            // Without, it keeps what is on such a source.
            self.call(
                "VideoLibrary.Clean",
                json!({"showdialogs": false}),
                CALL_TIMEOUT,
            )
            .await?;
        }
        Ok(Update::Started)
    }

    /// Kodi's own folders for the changed series, or `None` when it
    /// doesn't have one of them and has to look everywhere.
    async fn folders(
        &self,
        changes: &[LibraryChange],
    ) -> Result<Option<BTreeSet<String>>, SendError> {
        let params = json!({"properties": ["file", "uniqueid"]});
        let answer = self
            .call("VideoLibrary.GetTVShows", params, CALL_TIMEOUT)
            .await?;
        // An empty library's answer has no `tvshows`.
        let shows = answer["tvshows"].as_array().cloned().unwrap_or_default();
        let mut folders = BTreeSet::new();
        for change in changes {
            let by_id: Vec<&Value> = shows.iter().filter(|show| same_id(show, change)).collect();
            let found = if by_id.is_empty() {
                shows
                    .iter()
                    .filter(|show| same_title(show, change))
                    .collect()
            } else {
                by_id
            };
            let paths: Vec<String> = found
                .iter()
                .filter_map(|show| show["file"].as_str())
                .filter(|path| !path.is_empty())
                .map(str::to_string)
                .collect();
            if paths.is_empty() {
                return Ok(None);
            }
            folders.extend(paths);
        }
        Ok(Some(folders))
    }

    /// Waits out a running scan or clean, then says whether the next step
    /// may start: not while a video plays.
    ///
    /// Kodi takes one at a time: a scan asked for during another stops
    /// that one and starts none, and a clean is dropped.
    async fn may_start(&self) -> Result<bool, SendError> {
        const SCANNING: &str = "Library.IsScanningVideo";
        let since = Instant::now();
        loop {
            if !self.config.always_update && self.plays_a_video().await? {
                return Ok(false);
            }
            let params = json!({"booleans": [SCANNING]});
            let answer = self
                .call("XBMC.GetInfoBooleans", params, CALL_TIMEOUT)
                .await?;
            if answer[SCANNING] != json!(true) {
                return Ok(true);
            }
            if since.elapsed() >= LONGEST_SCAN {
                return Err(SendError::Failed(
                    "Kodi was still busy with another library scan after an hour".into(),
                ));
            }
            tokio::time::sleep(SCAN_POLL).await;
        }
    }

    async fn plays_a_video(&self) -> Result<bool, SendError> {
        let players = self
            .call("Player.GetActivePlayers", json!({}), CALL_TIMEOUT)
            .await?;
        Ok(players
            .as_array()
            .is_some_and(|all| all.iter().any(|player| player["type"] == "video")))
    }
}

/// By the id `tvshow.nfo` names as the default.
fn same_id(show: &Value, change: &LibraryChange) -> bool {
    let (kind, id) = match change.anilist_id {
        0 => return false,
        id if id > 0 => ("anilist", id),
        id => ("myanimelist", -id),
    };
    show["uniqueid"][kind].as_str() == Some(id.to_string().as_str())
}

/// A show with an AniList id of its own is another series, whatever its
/// title.
fn same_title(show: &Value, change: &LibraryChange) -> bool {
    show["uniqueid"].get("anilist").is_none()
        && show["label"]
            .as_str()
            .is_some_and(|label| change.titles.iter().any(|title| title == label))
}

/// The popup's heading and text. `None`: no popup for this event.
fn popup(event: &NotificationEvent) -> Option<(&'static str, String)> {
    match event {
        NotificationEvent::Grabbed {
            series_title,
            episode_number,
            ..
        } => Some((
            "Ryokan: Grabbed",
            format!("{series_title} E{episode_number:02}"),
        )),
        NotificationEvent::Imported {
            series_title,
            episode_number,
            special,
            ..
        } => Some((
            "Ryokan: Imported",
            if *special {
                format!("{series_title} Special {episode_number}")
            } else {
                format!("{series_title} E{episode_number:02}")
            },
        )),
        _ => None,
    }
}

/// One configured Kodi.
#[derive(Clone)]
pub struct KodiProvider {
    id: i64,
    name: String,
    kodi: Kodi,
    db: SqlitePool,
    /// Changes Kodi has not been told of. The worker that will is running
    /// whenever this is not empty.
    waiting: Arc<StdMutex<Vec<LibraryChange>>>,
}

impl KodiProvider {
    pub fn from_row(
        id: i64,
        name: String,
        config_json: &str,
        db: SqlitePool,
    ) -> Result<Self, String> {
        Ok(Self {
            id,
            name,
            kodi: Kodi::from_json(config_json)?,
            db,
            waiting: Arc::default(),
        })
    }

    fn change<'a>(&self, event: &'a NotificationEvent) -> Option<&'a LibraryChange> {
        event
            .library_change()
            .filter(|change| self.kodi.config.takes(change))
    }

    fn popup(&self, event: &NotificationEvent) -> Option<(&'static str, String)> {
        popup(event).filter(|_| self.kodi.config.notify)
    }

    fn queue(&self, change: LibraryChange) {
        let mut waiting = self.waiting.lock().unwrap();
        waiting.push(change);
        if waiting.len() == 1 {
            tokio::spawn(self.clone().update_once_quiet());
        }
    }

    async fn update_once_quiet(self) {
        // Two updates of one box at once would stop each other's scans.
        let turn = lane::join(&format!("{} library", self.kodi.url)).unwrap_or_default();
        let _turn = turn.lock().await;
        let changes = loop {
            let seen = self.waiting.lock().unwrap().len();
            tokio::time::sleep(QUIET).await;
            // An import pass writes a series' NFOs after its files, and
            // Kodi never reads a known show's again.
            drop(POST_PROC_LOCK.lock().await);
            let mut waiting = self.waiting.lock().unwrap();
            if waiting.len() == seen {
                break std::mem::take(&mut *waiting);
            }
        };
        let Some(kodi) = self.as_saved_now().await else {
            return;
        };
        let who = format!("provider={} kind={KIND}", self.name);
        let result = kodi.update(&changes).await;
        super::tell_health(self.id, result.as_ref());
        match result {
            Ok(Update::Started) => {
                logger::info(
                    &self.db,
                    LogCategory::Notifications,
                    "library update started",
                    &who,
                )
                .await;
            }
            Ok(Update::Skipped) => {
                logger::info(
                    &self.db,
                    LogCategory::Notifications,
                    "library update skipped",
                    &format!("{who} a video is playing"),
                )
                .await;
            }
            Err(e) => {
                logger::warn(
                    &self.db,
                    LogCategory::Notifications,
                    "library update failed",
                    &format!("{who} err={}", truncate(&e.to_string(), 500)),
                )
                .await;
            }
        }
    }

    /// The box as saved now. `None` once the provider is deleted, disabled
    /// or of another kind.
    async fn as_saved_now(&self) -> Option<Kodi> {
        match store::get_provider(&self.db, self.id).await {
            Ok(row) => row
                .filter(|row| row.enabled && row.kind == KIND)
                .and_then(|row| Kodi::from_json(&row.config_json).ok()),
            Err(_) => Some(self.kodi.clone()),
        }
    }
}

#[async_trait]
impl NotificationProvider for KodiProvider {
    fn id(&self) -> i64 {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn kind(&self) -> &'static str {
        KIND
    }

    fn handles(&self, event: &NotificationEvent) -> bool {
        self.change(event).is_some() || self.popup(event).is_some()
    }

    fn queues(&self, event: &NotificationEvent) -> bool {
        self.change(event).is_some()
    }

    async fn send(&self, event: &NotificationEvent) -> Result<(), SendError> {
        // Queued first: a popup that fails takes no update with it.
        if let Some(change) = self.change(event) {
            self.queue(change.clone());
        }
        if let Some((title, message)) = self.popup(event) {
            self.kodi.show(title, &message).await?;
        }
        Ok(())
    }
}

/// The "Send test" button: asks for the version and changes nothing.
pub async fn send_test(config_json: &str) -> Result<TestSendResult, String> {
    let version = Kodi::from_json(config_json)?
        .version()
        .await
        .map_err(|e| e.to_string())?;
    Ok(TestSendResult {
        status: 200,
        body: format!("JSON-RPC {version}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(host: &str) -> KodiConfig {
        KodiConfig {
            host: host.into(),
            ..Default::default()
        }
    }

    #[test]
    fn the_fields_make_the_address() {
        let url = |config: KodiConfig| config.url().map(|url| url.to_string());
        assert_eq!(
            url(config(" kodi.lan ")).unwrap(),
            "http://kodi.lan:8080/jsonrpc"
        );
        for host in ["fd00::20", "[fd00::20]"] {
            assert_eq!(url(config(host)).unwrap(), "http://[fd00::20]:8080/jsonrpc");
        }
        let proxied = |url_base: &str| KodiConfig {
            ssl: true,
            port: 443,
            url_base: url_base.into(),
            ..config("tv.example.com")
        };
        for base in ["/kodi/jsonrpc", "kodi/jsonrpc/"] {
            assert_eq!(
                url(proxied(base)).unwrap(),
                "https://tv.example.com/kodi/jsonrpc"
            );
        }
        assert_eq!(url(proxied(" ")).unwrap(), "https://tv.example.com/jsonrpc");
        for wrong in [
            "",
            "http://kodi.lan",
            "kodi.lan:8080",
            "kodi.lan/jsonrpc",
            "me@kodi.lan",
            "ko di",
        ] {
            assert!(url(config(wrong)).is_err(), "{wrong:?}");
        }
    }

    /// Against a real Kodi whose TV show source uses "Local information
    /// only". `RYOKAN_KODI_MEDIA` is that source's folder as this machine
    /// sees it.
    ///
    ///     RYOKAN_KODI_E2E='{"host":"localhost","username":"kodi","password":"..."}' \
    ///     RYOKAN_KODI_MEDIA=/path/to/source cargo t kodi::tests::live_smoke \
    ///       --run-ignored all --no-capture
    #[tokio::test]
    #[ignore = "requires a live Kodi"]
    async fn live_smoke() {
        use crate::services::nfo;
        let (Ok(config), Ok(media)) = (
            std::env::var("RYOKAN_KODI_E2E"),
            std::env::var("RYOKAN_KODI_MEDIA"),
        ) else {
            eprintln!("skipping (set RYOKAN_KODI_E2E and RYOKAN_KODI_MEDIA)");
            return;
        };
        let mut kodi = Kodi::from_json(&config).unwrap();
        kodi.config.clean_library = true;
        eprintln!("JSON-RPC {}", kodi.version().await.unwrap());
        kodi.show("Ryokan: Imported", "Live Smoke Show E01")
            .await
            .unwrap();

        let db = crate::test_support::in_memory_pool().await;
        let id = crate::test_support::seed_series(&db, 98_765_431, "Live Smoke Show").await;
        let series = crate::models::series::get_by_id(&db, id)
            .await
            .unwrap()
            .unwrap();
        let mut detail = crate::test_support::finished_detail(98_765_431, "Live Smoke Show", "", 2);
        detail.description = "A plot from the NFO.".into();
        let show = std::path::Path::new(&media).join("Live Smoke Show");
        let season = show.join("Season 01");
        std::fs::create_dir_all(&season).unwrap();
        nfo::write_series_nfo(
            &show.join("tvshow.nfo"),
            &series,
            Some(&detail),
            "romaji",
            nfo::SeriesLookup::Locked,
            nfo::SeriesArt::default(),
        )
        .await
        .unwrap();
        let episode = async |number: i32| {
            let file = season.join(format!("Live Smoke Show - S01E{number:02}.mkv"));
            std::fs::write(&file, b"no video").unwrap();
            let title = format!("Title {number}");
            nfo::write_episode_nfo(
                &file.with_extension("nfo"),
                "Live Smoke Show",
                1,
                number,
                &title,
                "2026-01-01",
                None,
            )
            .await
            .unwrap();
            file
        };
        let mut change = crate::services::notifications::library_change(&db, id, false).await;
        // Kodi's episode titles once the update is through.
        let after = async |change: &LibraryChange| -> Vec<String> {
            let updated = kodi.update(std::slice::from_ref(change)).await;
            assert_eq!(updated.unwrap(), Update::Started);
            assert!(kodi.may_start().await.unwrap());
            let params = json!({"properties": ["file", "uniqueid", "plot", "genre", "year"]});
            let shows = kodi.call("VideoLibrary.GetTVShows", params, CALL_TIMEOUT);
            let shows = shows.await.unwrap();
            let ours = shows["tvshows"].as_array().unwrap().iter();
            let ours: Vec<_> = ours.filter(|show| same_id(show, change)).collect();
            assert_eq!(ours.len(), 1, "{shows:#}");
            eprintln!("{:#}", ours[0]);
            assert_eq!(ours[0]["plot"], "A plot from the NFO.");
            assert_eq!(ours[0]["genre"], json!(["Animation"]));
            assert_eq!(ours[0]["year"], 2007);
            let params = json!({"tvshowid": ours[0]["tvshowid"]});
            let episodes = kodi.call("VideoLibrary.GetEpisodes", params, CALL_TIMEOUT);
            let episodes = episodes.await.unwrap();
            let labels = episodes["episodes"].as_array().unwrap().iter();
            labels
                .map(|episode| episode["label"].as_str().unwrap().to_string())
                .collect()
        };

        episode(1).await;
        assert_eq!(kodi.folders(&[change.clone()]).await.unwrap(), None);
        assert_eq!(after(&change).await, ["1x01. Title 1"], "a new show");
        let second = episode(2).await;
        let folders = kodi.folders(&[change.clone()]).await.unwrap();
        eprintln!("Kodi's folder: {folders:?}");
        assert_eq!(folders.unwrap().len(), 1);
        assert_eq!(
            after(&change).await,
            ["1x01. Title 1", "1x02. Title 2"],
            "a new episode"
        );
        std::fs::remove_file(second).unwrap();
        change.file_gone = true;
        assert_eq!(after(&change).await, ["1x01. Title 1"], "cleaned");

        // Kodi keeps listing a show whose files are gone.
        std::fs::remove_dir_all(&show).unwrap();
        kodi.update(&[change.clone()]).await.unwrap();
        assert!(kodi.may_start().await.unwrap());
        let params = json!({"properties": ["uniqueid", "episode"]});
        let shows = kodi.call("VideoLibrary.GetTVShows", params, CALL_TIMEOUT);
        let shows = shows.await.unwrap();
        let mut shows = shows["tvshows"].as_array().unwrap().iter();
        let ours = shows.find(|show| same_id(show, &change)).unwrap();
        assert_eq!(ours["episode"], 0);
        let params = json!({"tvshowid": ours["tvshowid"]});
        kodi.call("VideoLibrary.RemoveTVShow", params, CALL_TIMEOUT)
            .await
            .unwrap();
    }
}
