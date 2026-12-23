//! The checks. Each answers with what is wrong now, in a few words, and
//! with where it is put right. `docs/system.md` says the rest.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use sqlx::SqlitePool;

use super::outcomes::{self, Service};
use super::{Issue, Level, ToldBy};
use crate::models::config::Config;
use crate::models::download_clients::{self, DownloadClientRow};
use crate::models::{direct_rss_feeds, external_accounts, indexers, scheduled_tasks};
use crate::services::download_client::{
    protocol_for_client_kind, protocol_for_indexer_kind, split_test_warnings,
};
use crate::services::post_processing::library_refuses;
use crate::services::{anibridge, library_root, recycle, rss, source_ffprobe};
use crate::{AppState, DcStatusEntry};

const CLIENTS: &str = "/settings?tab=downloads";
const INDEXERS: &str = "/settings?tab=indexers";
const MEDIA_ROOT: &str = "/settings?tab=general#media_root";
const RECYCLE_BIN: &str = "/settings?tab=general#recycle_bin_path";

fn client_card(id: i64) -> String {
    format!("{CLIENTS}#dc-card-{id}")
}

/// A client's own timeouts are shorter.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const NO_ANSWER: &str = "no answer";

/// Everything but [`disks`]. `starting`: Ryokan only just started, and what
/// starts with it may not answer yet.
pub(super) async fn all(state: &AppState, cfg: &Config, starting: bool) -> Vec<Issue> {
    let clients = download_clients::list_all(&state.db)
        .await
        .unwrap_or_default();
    let (mut issues, probed, sources, server, ids) = tokio::join!(
        importing(&state.db, cfg, &clients),
        probe_clients(state, &clients),
        sources(state, cfg, &clients),
        media_server(state, cfg),
        id_lists(cfg),
    );
    issues.extend(sources);
    if !starting {
        issues.extend(probed);
        issues.extend(server);
        issues.extend(ids);
    }
    issues.extend(list_account(&state.db).await);
    issues.extend(notification_providers(&state.db).await);
    issues.extend(background_tasks(state).await);
    issues.extend(backups(&state.db, cfg).await);
    issues
}

async fn importing(db: &SqlitePool, cfg: &Config, clients: &[DownloadClientRow]) -> Vec<Issue> {
    let mut issues = Vec::new();
    if !cfg.post_processing_enabled {
        issues.push(
            Issue::new("importing-off", Level::Notice, "Post-processing is off.").at(
                "Post-processing",
                "/settings?tab=general#post_processing_enabled",
            ),
        );
        return issues;
    }
    if cfg.media_root.is_empty() {
        issues.push(
            Issue::new("media-root", Level::Error, "No media root is set.")
                .at("Media root", MEDIA_ROOT),
        );
        return issues;
    }
    for client in clients.iter().filter(|c| c.enabled) {
        if is_in(&client.download_path, &cfg.media_root) {
            issues.push(
                Issue::new(
                    "downloads-in-media-root",
                    Level::Warning,
                    format!("{} downloads into the media root.", client.name),
                )
                .about(client.id)
                .at(&client.name, client_card(client.id)),
            );
        }
    }
    let unseen = outcomes::unseen_downloads();
    for of_one in unseen.chunk_by(|a, b| a.client == b.client) {
        let (first, id) = (&of_one[0].path, of_one[0].client);
        let client = clients.iter().find(|c| Some(c.id) == id);
        let from = client.map_or("the download client", |c| &c.name);
        let message = match of_one.len() {
            1 => format!("A finished download from {from} wasn't found at {first}."),
            n => {
                format!("{n} finished downloads from {from} weren't found, the first at {first}.")
            }
        };
        let issue = Issue::new("downloads-unseen", Level::Error, message);
        issues.push(match client {
            Some(client) => issue
                .about(client.id)
                .at(&client.name, client_card(client.id)),
            None => issue.at("Download Clients", CLIENTS),
        });
    }
    let waiting = library_refuses::waiting(db).await;
    if let Some(first) = waiting.first() {
        let message = match waiting.len() {
            1 => format!("An import is waiting: {}.", first.why),
            n => format!("{n} imports are waiting, the first because {}.", first.why),
        };
        issues.push(
            Issue::new("imports-waiting", Level::Error, message)
                .at("Queue", "/downloads?tab=queue")
                .told_by(ToldBy::OwnEvent),
        );
    }
    issues
}

/// Whether `folder` is `root` or lies in it, by the names alone.
fn is_in(folder: &str, root: &str) -> bool {
    !folder.is_empty() && Path::new(folder).starts_with(root)
}

/// Ask every client that is on for its version, and about settings of its
/// own that get in the way. The answers go to the status pills too.
async fn probe_clients(state: &AppState, rows: &[DownloadClientRow]) -> Vec<Issue> {
    let pool = state.download_clients.read().await.clone();
    let asked = rows.iter().filter_map(|row| {
        let client = pool.clients.get(&row.id)?.clone();
        Some(async move {
            let probe = async {
                let version = client.test().await?;
                let warning = match split_test_warnings(&version).1 {
                    Some(warning) => Some(warning.to_string()),
                    None => client.settings_warning().await,
                };
                Ok((version, warning))
            };
            let answer = tokio::time::timeout(PROBE_TIMEOUT, probe)
                .await
                .unwrap_or_else(|_| Err(NO_ANSWER.to_string()));
            (row, answer)
        })
    });
    let answers = futures_util::future::join_all(asked).await;
    let mut issues = Vec::new();
    let mut pills = state.dc_status_cache.lock().unwrap();
    for (row, answer) in answers {
        let pill = match answer {
            Ok((version, warning)) => {
                issues.extend(warning.map(|warning| {
                    Issue::new(
                        "download-client-settings",
                        Level::Warning,
                        says(&row.name, &warning),
                    )
                    .about(row.id)
                    .at(&row.name, client_card(row.id))
                }));
                DcStatusEntry {
                    version: Some(version),
                    error: String::new(),
                }
            }
            Err(error) => {
                issues.push(
                    Issue::new(
                        "download-client-down",
                        Level::Error,
                        doesnt_work(&row.name, &row.url, &error),
                    )
                    .about(row.id)
                    .at(&row.name, client_card(row.id))
                    .told_by(ToldBy::ClientEvent {
                        id: row.id,
                        kind: row.kind.clone(),
                        reason: error.clone(),
                    }),
                );
                DcStatusEntry {
                    version: None,
                    error,
                }
            }
        };
        pills.insert(row.id, (std::time::Instant::now(), pill));
    }
    issues
}

/// Something releases come from, and the client they are sent to.
struct Source {
    service: Service,
    name: String,
    /// Empty when not known yet (a feed that was never read).
    protocol: Option<&'static str>,
    /// The client it is set to use, if not the default.
    client: Option<i64>,
    searched: bool,
    rss: bool,
}

impl Source {
    /// Its row on Settings, Indexers.
    fn href(&self) -> String {
        match self.service {
            Service::Indexer(id) => format!("{INDEXERS}#indexer-card-{id}"),
            Service::Feed(id) => format!("{INDEXERS}#feed-{id}"),
            _ => format!("{INDEXERS}#indexer-card-nyaa"),
        }
    }
}

async fn sources(state: &AppState, cfg: &Config, clients: &[DownloadClientRow]) -> Vec<Issue> {
    let mut sources = Vec::new();
    if cfg.nyaa_enabled {
        sources.push(Source {
            service: Service::Nyaa,
            name: "Nyaa".to_string(),
            protocol: Some("torrent"),
            client: cfg.nyaa_download_client_id,
            searched: true,
            rss: rss::nyaa_rss_enabled(cfg),
        });
    }
    let mut issues = Vec::new();
    let rows = indexers::list_all(&state.db).await.unwrap_or_default();
    for row in rows.into_iter().filter(|row| row.enabled) {
        // Jackett answers this one with every tracker's releases in one
        // list, cut at a limit, and without their own categories.
        let jackett_all = row.url.contains("/api/v2.0/indexers/all/");
        let source = Source {
            service: Service::Indexer(row.id),
            protocol: protocol_for_indexer_kind(&row.kind),
            name: row.name,
            client: row.download_client_id,
            searched: true,
            rss: row.rss_enabled,
        };
        if jackett_all {
            issues.push(
                Issue::new(
                    "indexer-jackett-all",
                    Level::Warning,
                    format!(
                        "{} uses Jackett's \"all\" indexer, which leaves out some releases.",
                        source.name
                    ),
                )
                .about(row.id)
                .at(&source.name, source.href()),
            );
        }
        sources.push(source);
    }
    let feeds = direct_rss_feeds::list_enabled(&state.db)
        .await
        .unwrap_or_default();
    sources.extend(feeds.into_iter().map(|feed| {
        Source {
            service: Service::Feed(feed.id),
            name: feed.name,
            protocol: ["torrent", "usenet"]
                .into_iter()
                .find(|p| *p == feed.detected_protocol),
            client: feed.download_client_id,
            searched: false,
            rss: true,
        }
    }));

    if !sources.iter().any(|s| s.searched) {
        issues.push(
            Issue::new("no-indexer", Level::Warning, "No indexer is turned on.")
                .at("Indexers", INDEXERS),
        );
    }
    if !rss::scheduled_sync_enabled(cfg) {
        issues.push(
            Issue::new("rss-off", Level::Notice, "RSS sync is off.")
                .at("RSS sync", "/settings?tab=general#rss_master_enabled"),
        );
    } else if !sources.iter().any(|s| s.rss) && cfg.autobrr_api_key.is_empty() {
        issues.push(
            Issue::new(
                "no-rss",
                Level::Warning,
                "RSS sync is on, but no indexer or feed uses it.",
            )
            .at("Indexers", INDEXERS),
        );
    }
    issues.extend(no_client(&sources, clients));
    issues.extend(failing(&sources));
    issues
}

/// Sources whose releases no client takes.
fn no_client(sources: &[Source], clients: &[DownloadClientRow]) -> Vec<Issue> {
    let serves = |c: &DownloadClientRow, protocol| {
        c.enabled && protocol_for_client_kind(&c.kind) == protocol
    };
    if !clients.iter().any(|c| c.enabled) {
        let message = if clients.is_empty() {
            "No download client is set up."
        } else {
            "No download client is turned on."
        };
        return vec![
            Issue::new("no-download-client", Level::Error, message).at("Download Clients", CLIENTS),
        ];
    }
    let mut issues = Vec::new();
    for (protocol, what) in [("torrent", "torrent client"), ("usenet", "usenet client")] {
        let left_out: Vec<&str> = sources
            .iter()
            .filter(|s| s.client.is_none() && s.protocol == Some(protocol))
            .map(|s| s.name.as_str())
            .collect();
        if !left_out.is_empty() && !clients.iter().any(|c| serves(c, Some(protocol))) {
            issues.push(
                Issue::new(
                    "no-download-client",
                    Level::Error,
                    format!("No {what} is turned on for {}.", listed(&left_out)),
                )
                .about(protocol)
                .at("Download Clients", CLIENTS),
            );
        }
    }
    for source in sources {
        let Some(id) = source.client else { continue };
        let client = match clients.iter().find(|c| c.id == id) {
            Some(c) if c.enabled => continue,
            Some(c) => format!("{}, which is turned off", c.name),
            None => "a download client that was deleted".to_string(),
        };
        issues.push(
            Issue::new(
                "indexer-client",
                Level::Warning,
                format!("{} uses {client}.", source.name),
            )
            .about(format!("{:?}", source.service))
            .at(&source.name, source.href()),
        );
    }
    issues
}

fn failing(sources: &[Source]) -> Vec<Issue> {
    let down: Vec<_> = sources
        .iter()
        .filter_map(|source| {
            let failing = outcomes::failing(source.service).filter(|f| f.keeps_failing())?;
            Some((source, failing))
        })
        .collect();
    let all = down.len() == sources.len();
    down.into_iter()
        .map(|(source, failing)| {
            let hours = failing.for_hours();
            let since = if hours { " for over 6 hours" } else { "" };
            let level = if all || hours {
                Level::Error
            } else {
                Level::Warning
            };
            let message = if never_connected(&failing.error) {
                format!("No connection to {}{since}.", source.name)
            } else {
                format!(
                    "Errors from {}{since}: {}",
                    source.name,
                    ended(&failing.error)
                )
            };
            let issue = Issue::new("indexer-failing", level, message)
                .about(format!("{:?}", source.service))
                .at(&source.name, source.href());
            match source.service {
                Service::Indexer(_) if source.rss => issue.told_by(ToldBy::OwnEvent),
                _ => issue,
            }
        })
        .collect()
}

async fn media_server(state: &AppState, cfg: &Config) -> Option<Issue> {
    let client = state.jellyfin.read().await.clone()?;
    let error = tokio::time::timeout(PROBE_TIMEOUT, client.test_connection())
        .await
        .unwrap_or_else(|_| Err(NO_ANSWER.to_string()))
        .err()?;
    let message = doesnt_work(client.label(), &cfg.jellyfin_url, &error);
    Some(
        Issue::new("media-server-down", Level::Warning, message)
            .at(client.label(), "/settings?tab=integrations#jellyfin_url"),
    )
}

/// The TVDB and TMDB ids a request from Seerr is read with.
async fn id_lists(cfg: &Config) -> Option<Issue> {
    if !cfg.sonarr_enabled && !cfg.radarr_enabled {
        return None;
    }
    (!anibridge::ensure_loaded().await).then(|| {
        Issue::new(
            "id-lists",
            Level::Error,
            "The ID lists for Seerr requests couldn't be downloaded.",
        )
        .at(
            "Scheduled Tasks",
            "/system?tab=tasks#task-anibridge_refresh",
        )
    })
}

async fn list_account(db: &SqlitePool) -> Option<Issue> {
    let (provider, failed) = external_accounts::sign_in_failed(db).await.ok()??;
    failed.then(|| {
        let site = if provider == external_accounts::PROVIDER_MAL {
            "MyAnimeList"
        } else {
            "AniList"
        };
        Issue::new(
            "list-account",
            Level::Warning,
            format!("{site} needs to be linked again."),
        )
        .at(
            "External Accounts",
            "/settings?tab=integrations#external-accounts",
        )
        .told_by(ToldBy::OwnEvent)
    })
}

async fn notification_providers(db: &SqlitePool) -> Vec<Issue> {
    let rows = crate::services::notifications::list_enabled(db)
        .await
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|row| {
            let failing = outcomes::failing(Service::Provider(row.id))?;
            let message = if never_connected(&failing.error) {
                format!("No connection to {}.", row.name)
            } else {
                format!(
                    "The last notification to {} wasn't sent: {}",
                    row.name,
                    ended(&failing.error)
                )
            };
            let href = format!("/system?tab=notifications#notif-card-{}", row.id);
            Some(
                Issue::new("notification-failing", Level::Warning, message)
                    .about(row.id)
                    .at(row.name, href),
            )
        })
        .collect()
}

/// Background tasks that stop soon after every start. One that stopped
/// once is running again seconds later.
async fn background_tasks(state: &AppState) -> Vec<Issue> {
    const THIRD_TIME: u64 = 40_000;
    let names: std::collections::HashMap<String, String> = scheduled_tasks::list(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|task| (task.task_key, task.display_name))
        .collect();
    state
        .tasks
        .snapshot()
        .await
        .into_iter()
        .filter(|task| task.current_backoff_ms >= THIRD_TIME)
        .map(|task| {
            let name = names.get(task.name);
            let issue = Issue::new(
                "background-task",
                Level::Error,
                format!(
                    "The {} task keeps restarting.",
                    name.map_or(task.name, String::as_str)
                ),
            )
            .about(task.name);
            // Some have no row under Scheduled Tasks.
            match name {
                Some(_) => issue.at(
                    "Scheduled Tasks",
                    format!("/system?tab=tasks#task-{}", task.name),
                ),
                None => issue.at("Logs", "/system?tab=logs"),
            }
        })
        .collect()
}

async fn backups(db: &SqlitePool, cfg: &Config) -> Option<Issue> {
    if cfg.backup_schedule == "disabled" {
        return None;
    }
    let tasks = scheduled_tasks::list(db).await.ok()?;
    let last = tasks.into_iter().find(|task| task.task_key == "backup")?;
    (last.last_status == "error").then(|| {
        Issue::new(
            "backup-failed",
            Level::Warning,
            format!("The last backup failed: {}", ended(&last.last_detail)),
        )
        .at("Backups", "/settings?tab=general#backup_directory")
    })
}

/// What touches the disks, and can hang with them. Whatever `found` holds
/// when it does is what is wrong.
pub(super) async fn disks(db: &SqlitePool, cfg: &Config, found: &Mutex<Vec<Issue>>) {
    if !source_ffprobe::is_installed().await {
        found.lock().unwrap().push(Issue::new(
            "ffprobe-missing",
            Level::Warning,
            "ffprobe isn't installed.",
        ));
    }
    let root = cfg.media_root.as_str();
    let mut root_is_there = true;
    if !root.is_empty() {
        let media_root = |state: &str| {
            let message = format!("The media root at {root} {state}");
            Issue::new("media-root", Level::Error, message).at("Media root", MEDIA_ROOT)
        };
        unless_it_hangs(found, media_root(HANGS), async {
            root_is_there = library_root::media_root_is_there(db, cfg).await;
            if !root_is_there {
                return Some(media_root("looks empty or unmounted."));
            }
            if !cfg.post_processing_enabled {
                return None;
            }
            let error = library_root::try_writing(Path::new(root)).await.err()?;
            let error = error.to_string();
            let why = error.split(" (os error").next().unwrap_or_default();
            Some(media_root(&format!("isn't writable: {}", ended(why))))
        })
        .await;
    }
    // A bin inside a media root that is gone is gone with it.
    if root_is_there && !cfg.recycle_bin_path.is_empty() {
        let bin = |state: &str| {
            let message = format!("The recycle bin at {} {state}", cfg.recycle_bin_path);
            Issue::new("recycle-bin", Level::Error, message).at("Recycle bin", RECYCLE_BIN)
        };
        unless_it_hangs(found, bin(HANGS), async {
            recycle::invalidate_probe_cache();
            recycle::check_unwritable(&cfg.recycle_bin_path, root)
                .await
                .then(|| bin("isn't writable."))
        })
        .await;
    }
    let clients = download_clients::list_all(db).await.unwrap_or_default();
    for client in clients
        .iter()
        .filter(|c| c.enabled && !c.download_path.is_empty() && cfg.post_processing_enabled)
    {
        let folder = |state: &str| {
            let message = format!(
                "The Download path of {}, {}, {state}",
                client.name, client.download_path
            );
            Issue::new("download-path", Level::Error, message)
                .about(client.id)
                .at(&client.name, client_card(client.id))
        };
        unless_it_hangs(found, folder(HANGS), async {
            let is_folder = tokio::fs::metadata(&client.download_path)
                .await
                .is_ok_and(|m| m.is_dir());
            (!is_folder).then(|| folder("wasn't found."))
        })
        .await;
    }
}

const HANGS: &str = "isn't responding.";

/// `found` holds `hangs` while `look` runs, and what it answers after.
async fn unless_it_hangs(
    found: &Mutex<Vec<Issue>>,
    hangs: Issue,
    look: impl Future<Output = Option<Issue>>,
) {
    found.lock().unwrap().push(hangs);
    let answer = look.await;
    let mut found = found.lock().unwrap();
    found.pop();
    found.extend(answer);
}

/// Whether `error` is reqwest's for a server it got no connection to.
fn never_connected(error: &str) -> bool {
    error.contains("error sending request")
}

/// Where a server is, without the path or a login written into the address.
fn address(url: &str) -> String {
    reqwest::Url::parse(url).map_or_else(
        |_| "its address".to_string(),
        |url| url.origin().ascii_serialization(),
    )
}

/// What is said of a server that couldn't be asked.
fn doesnt_work(name: &str, url: &str, error: &str) -> String {
    if error == NO_ANSWER {
        format!("No answer from {name} at {}.", address(url))
    } else if never_connected(error) {
        format!("No connection to {name} at {}.", address(url))
    } else {
        says(name, error)
    }
}

/// `text`, which is about `name`, with the name in front unless it starts
/// with it.
fn says(name: &str, text: &str) -> String {
    if text.starts_with(name) {
        ended(text)
    } else {
        format!("{name}: {}", ended(text))
    }
}

/// Another program's words with a full stop.
fn ended(text: &str) -> String {
    let text = text.trim_end();
    if text.ends_with(['.', '!', '?']) {
        text.to_string()
    } else {
        format!("{text}.")
    }
}

/// "A", "A and B", "A, B and C".
fn listed(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => one.to_string(),
        [most @ .., last] => format!("{} and {last}", most.join(", ")),
    }
}
