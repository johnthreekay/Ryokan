//! Library crate root. `main.rs` stays thin and the router and handlers
//! live here, so integration tests under `tests/` can call them without
//! spawning the binary. Test helpers are in [`test_support`], behind the
//! `test-support` feature.

// Several enums (`Source`, `Resolution`, `LogLevel`, ...) have an
// infallible `fn from_str(&str) -> Self` that falls back to a default
// variant. `FromStr` would force a `Result` that can't fail. A `from_str`
// that can fail should be named something else (e.g. `parse`).
#![allow(clippy::should_implement_trait)]

pub mod handlers;
pub mod models;
mod process_wide;
pub mod services;

/// Test scaffolding (pool builder, `AppState` assembler, seeders). Visible
/// outside the crate only with the `test-support` feature.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

use std::sync::Arc;

use axum::extract::FromRef;
use sqlx::SqlitePool;
use tokio::sync::RwLock;

use services::{
    custom_formats::CompiledCfCache,
    download_client::{DownloadClient, LeftThere, Unlisted},
    indexers::Indexer,
    interactive_search_cache::InteractiveSearchCache,
    jellyfin::JellyfinClient,
    manual_import::ImportSessionStore,
    notifications::NotificationProviders,
    oauth_state::OAuthStateStore,
    progress::ProgressRegistry,
    task_registry::TaskRegistry,
};

/// Indexer clients, swapped whole on Settings → Indexers edits. The inner
/// `Arc` is cloned out so the read lock is released before a search fans
/// out, and no `reqwest::Client` is built per search.
pub type IndexerCache = Arc<RwLock<Arc<Vec<Arc<dyn Indexer>>>>>;

/// Live download clients by `download_clients.id`, plus the default of each
/// protocol. Rebuilt whole by
/// [`services::download_client::rebuild_clients_cache`].
///
/// `default_torrent_id` / `default_usenet_id` are the `is_default = 1` rows
/// of each protocol, `None` when that protocol has no enabled client.
#[derive(Default)]
pub struct DownloadClientPool {
    pub clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>>,
    pub default_torrent_id: Option<i64>,
    pub default_usenet_id: Option<i64>,
}

impl DownloadClientPool {
    /// The default-client id for the given wire protocol
    /// (`"torrent"` / `"usenet"`). Anything else returns None.
    pub fn default_for_protocol(&self, protocol: &str) -> Option<i64> {
        match protocol {
            "torrent" => self.default_torrent_id,
            "usenet" => self.default_usenet_id,
            _ => None,
        }
    }

    /// The clients a download known only by its id can be in, the defaults
    /// first: those of the id's protocol, or with no id, or one that tells
    /// nothing, all of them.
    pub fn could_hold(&self, id: &str) -> Vec<i64> {
        self.ids_of(services::download_client::protocol_of_id(id))
    }

    /// The clients of a protocol, or all of them, the defaults first.
    fn ids_of(&self, protocol: Option<&str>) -> Vec<i64> {
        let mut ids: Vec<i64> = self
            .clients
            .iter()
            .filter(|(_, client)| protocol.is_none_or(|p| client.protocol() == p))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable_by_key(|id| {
            let is_default = [self.default_torrent_id, self.default_usenet_id].contains(&Some(*id));
            (!is_default, *id)
        });
        ids
    }
}

/// Where a new download goes, with the client's id, or why it can't be sent:
/// text for the person who asked, or for the log.
pub type ClientRoute = Result<(Arc<dyn DownloadClient>, i64), String>;

/// The reason in a [`ClientRoute`] when no client of the protocol is set up.
pub const NO_DOWNLOAD_CLIENT: &str = "Download client not configured";

/// Same swap-on-write shape as [`IndexerCache`]: the read lock is released
/// before any HTTP call.
pub type DownloadClientsCache = Arc<RwLock<Arc<DownloadClientPool>>>;

/// Cache-busting `?v=` stamp for every `/static/` script and stylesheet
/// URL. Static files are cached for an hour, so without it a browser runs
/// the old JS and CSS after an upgrade. Random per process: any restart
/// refreshes, and the unauthenticated login page discloses no version.
pub fn asset_version() -> &'static str {
    static STAMP: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| hex::encode(rand::random::<[u8; 6]>()));
    STAMP.as_str()
}

#[cfg(test)]
mod asset_version_tests {
    #[test]
    fn the_stamp_names_neither_the_version_nor_the_boot_time() {
        let stamp = super::asset_version();
        assert_eq!(stamp.len(), 12);
        assert!(stamp.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!stamp.contains(env!("CARGO_PKG_VERSION")));
        assert_eq!(stamp, super::asset_version(), "one stamp per process");
    }
}

/// Shared application state available to all handlers.
#[derive(Clone)]
pub struct AppState {
    pub db: SqlitePool,
    /// See [`DownloadClientPool`]. Resolve a client through the
    /// `client_for_*` helpers below.
    pub download_clients: DownloadClientsCache,
    pub jellyfin: Arc<RwLock<Option<JellyfinClient>>>,
    /// Compiled Custom Formats, rebuilt by `custom_formats::rebuild_cf_cache`.
    /// Same swap-on-write shape as [`IndexerCache`].
    pub custom_formats: CompiledCfCache,
    /// See [`IndexerCache`].
    pub indexers: IndexerCache,
    /// Long-running user-triggered jobs. The frontend mints a
    /// `progress_id`, the trigger handler `register`s it, and
    /// `/api/progress/{id}` drains its events. See `services::progress`.
    pub progress: ProgressRegistry,
    /// Flip-to-true-once cache of `user::has_users`, so the auth middleware
    /// skips a `COUNT(*)` per request. Safe because the admin account is
    /// never deleted. While false the middleware still asks the database,
    /// so a fresh `/setup` takes effect on the next request.
    pub users_exist: Arc<std::sync::atomic::AtomicBool>,
    /// Interactive-search results, so reopening the modal reuses the last
    /// Nyaa hit. Automatic paths never read it. See
    /// [`services::interactive_search_cache`].
    pub interactive_search_cache: InteractiveSearchCache,
    /// PKCE verifiers of pending MAL OAuth attempts, between `/start` and
    /// `/submit` (10-minute TTL). See [`services::oauth_state`].
    pub oauth_state: OAuthStateStore,
    /// Wall-clock time at boot: the shims' `system_status` start time and
    /// the base of uptime-based grace periods.
    pub start_time: time::UtcDateTime,
    /// Live status of every supervised background task, served at
    /// `/api/system/tasks`. See [`services::task_registry`].
    pub tasks: TaskRegistry,
    /// Probe results behind the download clients' status pills. Without it
    /// every visit to the tab re-probes each client (up to 5 s when one is
    /// down) and the "Probing…" pills flash. Fresh entries are rendered
    /// server-side. An id's entry is wiped when its row is edited.
    pub dc_status_cache: DcStatusCache,
    /// Outbound notification providers, same swap-on-write shape as
    /// [`IndexerCache`]. `services::notifications::dispatch` returns early
    /// when it is empty.
    pub notification_providers: NotificationProviders,
    /// Manual-import preview sessions, keyed by the id in
    /// `/library/import?session=<id>` (2h idle TTL, 8 sessions). Holds the
    /// walk and the user's choices between wizard steps. Not persisted.
    pub import_sessions: ImportSessionStore,
}

/// `(probed_at, status)` keyed by `download_clients.id`. `Instant` keeps
/// the TTL check immune to clock changes.
pub type DcStatusCache =
    Arc<std::sync::Mutex<std::collections::HashMap<i64, (std::time::Instant, DcStatusEntry)>>>;

#[derive(Clone, Debug)]
pub struct DcStatusEntry {
    pub version: Option<String>,
    pub error: String,
}

/// Long enough to cover a trip through the other Settings tabs and back.
/// A row edit wipes its entry, so a credential change re-probes at once.
pub const DC_STATUS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(600);

impl AppState {
    /// The client for a new download from `source` (an indexer's or a feed's
    /// name, or "Nyaa"): its pin, else the default of its protocol, which is
    /// torrent where it can't be told.
    ///
    /// A pin is a choice, so one that can't be followed is an error and
    /// never the default. A client that is turned off is still the one the
    /// user picked, and one of the other protocol can't take the release at
    /// all. Only a pin whose client was deleted falls through. The refusal
    /// goes to the log too, once every six hours: automatic grabs repeat it
    /// on every pass and show it to nobody.
    pub async fn client_for_source(
        &self,
        source: &str,
        pin: Option<i64>,
        protocol: Option<&str>,
    ) -> ClientRoute {
        let pool = self.download_clients.read().await.clone();
        if let Some(pin) = pin {
            let refusal = match pool.clients.get(&pin) {
                Some(client) if protocol.is_none_or(|p| p == client.protocol()) => {
                    return Ok((client.clone(), pin));
                }
                Some(client) => Some(format!(
                    "Download client does not fit: {} takes {} downloads, and {source} has {} \
                     ones. Choose another client for {source} in Settings.",
                    self.client_name(pin).await.unwrap_or_default(),
                    client.protocol(),
                    protocol.unwrap_or("other"),
                )),
                None => self.client_name(pin).await.map(|name| {
                    format!(
                        "Download client turned off: releases from {source} go only to {name}. \
                         Turn it on, or choose another client for {source} in Settings."
                    )
                }),
            };
            if let Some(refusal) = refusal {
                if services::logger::first_in_window(
                    &format!("pin-refused:{source}:{pin}"),
                    std::time::Duration::from_secs(6 * 60 * 60),
                ) {
                    services::logger::warn(
                        &self.db,
                        models::log::LogCategory::DownloadClient,
                        &refusal,
                        "",
                    )
                    .await;
                }
                return Err(refusal);
            }
        }
        pool.default_for_protocol(protocol.unwrap_or("torrent"))
            .and_then(|id| Some((pool.clients.get(&id)?.clone(), id)))
            .ok_or_else(|| NO_DOWNLOAD_CLIENT.to_string())
    }

    /// [`Self::client_for_source`] for a grab from `indexer_id`, with the id
    /// to stamp on `grabbed_torrents.download_client_id`. Reads the
    /// [`IndexerCache`] snapshot, not the database.
    ///
    /// No indexer, or one that is not in the cache, is the torrent default.
    pub async fn client_for_indexer_with_id(&self, indexer_id: Option<i64>) -> ClientRoute {
        let indexers = self.indexers.read().await.clone();
        match indexers.iter().find(|i| Some(i.id()) == indexer_id) {
            Some(indexer) => {
                self.client_for_source(
                    indexer.name(),
                    indexer.download_client_id(),
                    services::download_client::protocol_for_indexer_kind(indexer.kind()),
                )
                .await
            }
            None => self.client_for_source("", None, None).await,
        }
    }

    /// [`Self::client_for_source`] for a built-in Nyaa grab. `nyaa_pin` is
    /// `config.nyaa_download_client_id`. Never the usenet default: Nyaa
    /// items are magnets or `.torrent` URLs.
    pub async fn client_for_nyaa_with_id(&self, nyaa_pin: Option<i64>) -> ClientRoute {
        self.client_for_source("Nyaa", nyaa_pin, Some("torrent"))
            .await
    }

    /// The client a search result is sent to: its indexer's, or for a
    /// built-in Nyaa result (no indexer) the Nyaa card's. Use this rather
    /// than passing `None` to the indexer resolver, which ignores the
    /// Nyaa card's pin.
    pub async fn client_for_release_with_id(
        &self,
        indexer_id: Option<i64>,
        nyaa_pin: Option<i64>,
    ) -> ClientRoute {
        match indexer_id {
            Some(_) => self.client_for_indexer_with_id(indexer_id).await,
            None => self.client_for_nyaa_with_id(nyaa_pin).await,
        }
    }

    /// The client that is already downloading `info_hash`, by its pending
    /// grab. A second grab of a release joins that download, so it has to be
    /// asked there: the same release found through another source can be
    /// routed to another client, which would download it again with no row
    /// of its own.
    ///
    /// `None` when nothing is downloading it, or when the grab names no
    /// client that still exists: it is then routed like a new one.
    pub(crate) async fn client_downloading(&self, info_hash: &str) -> Option<ClientRoute> {
        let grab = models::grabbed_torrents::get_pending_by_hash(&self.db, info_hash)
            .await
            .ok()
            .flatten()?;
        let id = grab.download_client_id?;
        if let Some(client) = self.client_by_id(id).await {
            return Some(Ok((client, id)));
        }
        let name = self.client_name(id).await?;
        Some(Err(format!(
            "Download client turned off: this release is already downloading in {name}. Turn it \
             on, or cancel that download and grab the release again."
        )))
    }

    /// The client for a grab of `info_hash`: the one that is downloading it
    /// already ([`Self::client_downloading`]), else its source's
    /// ([`Self::client_for_release_with_id`]).
    pub async fn client_for_grab(
        &self,
        info_hash: &str,
        indexer_id: Option<i64>,
        nyaa_pin: Option<i64>,
    ) -> ClientRoute {
        match self.client_downloading(info_hash).await {
            Some(route) => route,
            None => self.client_for_release_with_id(indexer_id, nyaa_pin).await,
        }
    }

    /// [`Self::client_for_grab`] for a release a person picked, with the
    /// Nyaa card's pin read here.
    pub async fn client_for_pick(&self, info_hash: &str, indexer_id: Option<i64>) -> ClientRoute {
        let nyaa_pin = match indexer_id {
            Some(_) => None,
            None => models::config::get_config(&self.db)
                .await
                .ok()
                .flatten()
                .and_then(|cfg| cfg.nyaa_download_client_id),
        };
        self.client_for_grab(info_hash, indexer_id, nyaa_pin).await
    }

    /// The torrent default, for paths with no indexer or Nyaa pin.
    pub async fn default_download_client(&self) -> Option<Arc<dyn DownloadClient>> {
        self.default_download_client_with_id().await.map(|(c, _)| c)
    }

    /// [`Self::default_download_client`] plus its id. Always the torrent
    /// default: usenet grabs route through their indexer
    /// ([`Self::client_for_indexer_with_id`]).
    pub async fn default_download_client_with_id(&self) -> Option<(Arc<dyn DownloadClient>, i64)> {
        let pool = self.download_clients.read().await.clone();
        let default_id = pool.default_torrent_id?;
        let client = pool.clients.get(&default_id)?.clone();
        Some((client, default_id))
    }

    /// The live client with this `download_clients.id`, or None when it
    /// was deleted or is turned off.
    pub async fn client_by_id(&self, id: i64) -> Option<Arc<dyn DownloadClient>> {
        let pool = self.download_clients.read().await.clone();
        pool.clients.get(&id).cloned()
    }

    /// The name a client has in Settings, or `None` once it was deleted. For
    /// one that is not in the pool, a name means it is only turned off. A
    /// row that can't be read keeps a name, since no other client may be
    /// asked in its place on a guess.
    pub async fn client_name(&self, id: i64) -> Option<String> {
        match models::download_clients::get_by_id(&self.db, id).await {
            Ok(row) => row.map(|row| row.name),
            Err(_) => Some(format!("client #{id}")),
        }
    }

    /// The client that handles a grab:
    ///
    /// 1. The stamped `download_client_id`, if it is in the pool. One that
    ///    is only turned off still holds the download, so the answer is
    ///    then `None` ([`Self::why_no_grab_client`]) and never another
    ///    client: that one would be asked to delete a hash it never had,
    ///    and says it did.
    /// 2. With no stamp, or one whose client was deleted: a usenet client
    ///    for a usenet job's id
    ///    ([`services::download_client::is_usenet_job_id`]). A torrent client
    ///    answers a delete of an unknown id with success and the job
    ///    stays.
    /// 3. The torrent default.
    pub async fn resolve_grab_client(
        &self,
        download_client_id: Option<i64>,
        hash: &str,
    ) -> Option<Arc<dyn DownloadClient>> {
        self.resolve_grab_client_with_id(download_client_id, hash)
            .await
            .map(|(_, c)| c)
    }

    /// [`Self::resolve_grab_client`] plus the pool id, for callers that key
    /// per-client state on it.
    pub async fn resolve_grab_client_with_id(
        &self,
        download_client_id: Option<i64>,
        hash: &str,
    ) -> Option<(i64, Arc<dyn DownloadClient>)> {
        let pool = self.download_clients.read().await.clone();
        if let Some(id) = download_client_id {
            if let Some(client) = pool.clients.get(&id) {
                return Some((id, client.clone()));
            }
            if self.client_name(id).await.is_some() {
                return None;
            }
        }
        let usenet = services::download_client::is_usenet_job_id(hash)
            .then(|| pool.ids_of(Some("usenet")).first().copied())
            .flatten();
        let id = usenet.or(pool.default_torrent_id)?;
        let client = pool.clients.get(&id)?.clone();
        Some((id, client))
    }

    /// The client to delete a pending grab's download from, or why it is left
    /// there.
    ///
    /// For a grab that names no client it is the one that has the download,
    /// looked for as the import does: the default would answer the delete of
    /// a hash it never had with success. A torrent under another category or
    /// label may be somebody else's by now, but not one that only lost its
    /// label in a crash. A usenet job is always Ryokan's, by its id.
    pub(crate) async fn client_to_delete_from(
        &self,
        grab: &models::grabbed_torrents::GrabbedTorrent,
    ) -> Result<(i64, Arc<dyn DownloadClient>), LeftThere> {
        let pool = self.download_clients.read().await.clone();
        let ids = match grab.download_client_id {
            Some(id) if pool.clients.contains_key(&id) => vec![id],
            // Only turned off: it still has the download.
            Some(id) if self.client_name(id).await.is_some() => Vec::new(),
            _ => pool.could_hold(&grab.hash),
        };
        let one = ids.len() == 1;
        let label_age = models::grabbed_torrents::label_age_secs(&self.db, grab).await;
        let mut left = None;
        for id in ids {
            let client = pool.clients[&id].clone();
            let usenet = client.protocol() == "usenet";
            if one && usenet {
                return Ok((id, client));
            }
            match client.why_unlisted(&grab.hash, label_age).await {
                Ok(Unlisted::Gone) => {}
                Ok(Unlisted::Listed) => return Ok((id, client)),
                Ok(Unlisted::LostLabel) if grab.download_client_id == Some(id) => {
                    return Ok((id, client));
                }
                Ok(_) if usenet => return Ok((id, client)),
                Ok(_) => left = Some(LeftThere::FiledElsewhere),
                Err(e) => {
                    left.get_or_insert(LeftThere::NoAnswer(e));
                }
            }
        }
        if let Some(left) = left {
            return Err(left);
        }
        // Nobody has it, so there is nothing to delete.
        match self
            .resolve_grab_client_with_id(grab.download_client_id, &grab.hash)
            .await
        {
            Some(client) => Ok(client),
            None => {
                let why = self.why_no_grab_client(grab.download_client_id).await;
                Err(LeftThere::NoClient(why))
            }
        }
    }

    /// Why [`Self::resolve_grab_client`] found no client for a grab, to
    /// follow the download's name.
    pub async fn why_no_grab_client(&self, download_client_id: Option<i64>) -> String {
        if let Some(id) = download_client_id
            && let Some(name) = self.client_name(id).await
        {
            return format!("its download client ({name}) is turned off");
        }
        "no download client is set up".to_string()
    }
}

impl FromRef<AppState> for SqlitePool {
    fn from_ref(state: &AppState) -> SqlitePool {
        state.db.clone()
    }
}

#[cfg(test)]
mod resolve_grab_client_tests {
    use super::*;
    use crate::services::download_client::{
        AddOutcome, DownloadClient, DownloadFile, DownloadItem, SelectiveOutcome,
    };
    use async_trait::async_trait;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::RwLock;

    /// Mock whose only behavior is its `protocol()`.
    struct ProtoClient(&'static str);

    #[async_trait]
    impl DownloadClient for ProtoClient {
        async fn test(&self) -> Result<String, String> {
            Ok("ok".into())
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
            self.0
        }
        fn protocol(&self) -> &'static str {
            self.0
        }
    }

    fn build_state(default_torrent_id: Option<i64>) -> AppState {
        let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
            std::collections::HashMap::new();
        clients.insert(1, Arc::new(ProtoClient("torrent")));
        clients.insert(2, Arc::new(ProtoClient("usenet")));
        let pool = DownloadClientPool {
            clients,
            default_torrent_id,
            default_usenet_id: Some(2),
        };
        AppState {
            db: sqlx::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy pool"),
            download_clients: Arc::new(RwLock::new(Arc::new(pool))),
            jellyfin: Arc::new(RwLock::new(None)),
            custom_formats: Arc::new(RwLock::new(Arc::new(Vec::new()))),
            indexers: Arc::new(RwLock::new(Arc::new(Vec::new()))),
            progress: crate::services::progress::ProgressRegistry::new(),
            users_exist: Arc::new(AtomicBool::new(true)),
            interactive_search_cache: crate::services::interactive_search_cache::new(),
            oauth_state: crate::services::oauth_state::new(),
            start_time: crate::services::datetime::now(),
            tasks: crate::services::task_registry::TaskRegistry::new(),
            dc_status_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            notification_providers: crate::services::notifications::empty_cache(),
            import_sessions: crate::services::manual_import::session::new_store(),
        }
    }

    /// A stamp wins even over a SAB-shaped hash.
    #[tokio::test]
    async fn stamped_id_wins_over_hash_heuristic() {
        let state = build_state(Some(1));
        let client = state
            .resolve_grab_client(Some(1), "SABnzbd_nzo_abcdef12")
            .await
            .expect("resolved");
        assert_eq!(client.protocol(), "torrent");
    }

    /// No stamp and a SAB-shaped hash: a usenet client, not qBit.
    #[tokio::test]
    async fn null_stamp_with_sab_hash_routes_to_usenet_client() {
        let state = build_state(Some(1));
        let client = state
            .resolve_grab_client(None, "SABnzbd_nzo_4rxsukkq")
            .await
            .expect("resolved");
        assert_eq!(client.protocol(), "usenet");
    }

    /// SABnzbd 5.x names its jobs with UUIDs. The usenet default takes
    /// the job, not whichever usenet client the pool lists first.
    #[tokio::test]
    async fn null_stamp_with_a_sabnzbd_5_job_id_routes_to_the_usenet_default() {
        let state = build_state(Some(1));
        let mut clients = state.download_clients.read().await.clients.clone();
        for id in 3..20 {
            clients.insert(id, Arc::new(ProtoClient("usenet")));
        }
        *state.download_clients.write().await = Arc::new(DownloadClientPool {
            clients,
            default_torrent_id: Some(1),
            default_usenet_id: Some(11),
        });
        let (id, client) = state
            .resolve_grab_client_with_id(None, "ccfffbbf-02dd-4f22-a44d-f42d3fdc0df6")
            .await
            .expect("resolved");
        assert_eq!((id, client.protocol()), (11, "usenet"));
    }

    /// No stamp and a BT infohash: the torrent default.
    #[tokio::test]
    async fn null_stamp_with_bt_hash_falls_through_to_torrent_default() {
        let state = build_state(Some(1));
        let client = state
            .resolve_grab_client(None, "abc123def456abc123def456abc123def4567890")
            .await
            .expect("resolved");
        assert_eq!(client.protocol(), "torrent");
    }

    /// [`build_state`] over a real database, with client 3 (a torrent
    /// client) and client 4 (SABnzbd) turned off: rows, but not in the pool.
    async fn state_with_clients_turned_off() -> AppState {
        let mut state = build_state(Some(1));
        state.db = test_support::in_memory_pool().await;
        for (id, name, kind, enabled) in [
            (1, "Main", "qbittorrent", 1),
            (2, "SABnzbd", "sabnzbd", 1),
            (3, "Seedbox", "qbittorrent", 0),
            (4, "Old SABnzbd", "sabnzbd", 0),
        ] {
            sqlx::query(
                "INSERT INTO download_clients (id, name, kind, url, enabled) \
                 VALUES (?, ?, ?, 'http://client', ?)",
            )
            .bind(id)
            .bind(name)
            .bind(kind)
            .bind(enabled)
            .execute(&state.db)
            .await
            .unwrap();
        }
        state
    }

    const HASH: &str = "abc123def456abc123def456abc123def4567890";

    /// A grab whose client is only turned off is nobody else's: the default
    /// would be asked to delete a download it never had, and say it did.
    #[tokio::test]
    async fn a_grab_of_a_turned_off_client_resolves_to_no_other() {
        let state = state_with_clients_turned_off().await;
        for (stamp, hash) in [(3, HASH), (4, "SABnzbd_nzo_abcdef12")] {
            assert!(
                state
                    .resolve_grab_client_with_id(Some(stamp), hash)
                    .await
                    .is_none()
            );
        }
        assert_eq!(
            state.why_no_grab_client(Some(3)).await,
            "its download client (Seedbox) is turned off"
        );
    }

    #[tokio::test]
    async fn a_download_can_only_be_in_a_client_of_its_kind() {
        let state = build_state(Some(1));
        let pool = state.download_clients.read().await.clone();
        assert_eq!(pool.could_hold(HASH), [1]);
        assert_eq!(pool.could_hold("SABnzbd_nzo_abcdef12"), [2]);
        assert_eq!(pool.could_hold(""), [1, 2]);

        let torrent = |id: i64| {
            (
                id,
                Arc::new(ProtoClient("torrent")) as Arc<dyn DownloadClient>,
            )
        };
        let several = DownloadClientPool {
            clients: [torrent(1), torrent(6), torrent(9)].into(),
            default_torrent_id: Some(6),
            default_usenet_id: None,
        };
        assert_eq!(several.could_hold(HASH), [6, 1, 9], "the default first");
        assert!(several.could_hold("SABnzbd_nzo_abcdef12").is_empty());
        // SABnzbd 5 names a job with a UUID.
        assert_eq!(pool.could_hold("ccfffbbf-02dd-4f22-a44d-f42d3fdc0df6"), [2]);
        assert_eq!(pool.could_hold("some other id"), [1, 2]);
    }

    /// A source's client is a choice. Turned off, it is not swapped for the
    /// default. Deleted, it is.
    #[tokio::test]
    async fn a_pin_to_a_turned_off_client_is_refused_and_a_deleted_one_falls_through() {
        let state = state_with_clients_turned_off().await;

        let why = state.client_for_nyaa_with_id(Some(3)).await.err().unwrap();
        assert_eq!(
            why,
            "Download client turned off: releases from Nyaa go only to Seedbox. Turn it on, or \
             choose another client for Nyaa in Settings."
        );
        let logged: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message = ?")
                .bind(&why)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(logged, 1, "an automatic path shows it to nobody else");

        let (_, id) = state.client_for_nyaa_with_id(Some(999)).await.unwrap();
        assert_eq!(id, 1, "a deleted client's pin is no choice any more");
        let (_, id) = state.client_for_nyaa_with_id(None).await.unwrap();
        assert_eq!(id, 1);
    }

    /// A row's Type can have changed under its pins: a magnet sent to
    /// SABnzbd is answered OK and never downloads.
    #[tokio::test]
    async fn a_pin_to_a_client_of_the_other_protocol_is_refused() {
        let state = state_with_clients_turned_off().await;
        for (pin, protocol) in [(2, "torrent"), (1, "usenet")] {
            let why = state
                .client_for_source("Tracker", Some(pin), Some(protocol))
                .await
                .err()
                .unwrap();
            assert!(why.starts_with("Download client does not fit: "), "{why}");
        }
        // A feed that does not say what its items are keeps its pin.
        let (_, id) = state
            .client_for_source("Feed", Some(2), None)
            .await
            .unwrap();
        assert_eq!(id, 2);
    }

    /// The release is downloading in client 2 already, so a second grab of
    /// it is asked for there, whatever its own source's client is.
    #[tokio::test]
    async fn a_release_that_is_downloading_goes_to_the_client_that_has_it() {
        let state = state_with_clients_turned_off().await;
        let series = test_support::seed_series(&state.db, 1, "Show").await;
        let grab =
            test_support::seed_grabbed_torrent(&state.db, series, HASH, "Show - 01", &[1]).await;
        let stamp = async |id: Option<i64>| {
            models::grabbed_torrents::set_download_client(&state.db, grab, id)
                .await
                .unwrap();
        };

        stamp(Some(2)).await;
        let (_, id) = state.client_for_pick(HASH, None).await.unwrap();
        assert_eq!(id, 2);

        stamp(Some(3)).await;
        let why = state.client_for_pick(HASH, None).await.err().unwrap();
        assert!(
            why.starts_with(
                "Download client turned off: this release is already downloading in Seedbox."
            ),
            "{why}"
        );

        // Nothing says where it is, or its client is gone: a new grab.
        for id in [None, Some(999)] {
            stamp(id).await;
            let (_, id) = state.client_for_pick(HASH, None).await.unwrap();
            assert_eq!(id, 1);
        }
        // Over: a new grab too.
        stamp(Some(2)).await;
        models::grabbed_torrents::mark_removed(&state.db, grab)
            .await
            .unwrap();
        let (_, id) = state.client_for_pick(HASH, None).await.unwrap();
        assert_eq!(id, 1);
    }

    /// A stamp naming a deleted client falls back to the hash heuristic.
    #[tokio::test]
    async fn stamped_id_missing_from_pool_still_routes_via_heuristic() {
        let state = state_with_clients_turned_off().await;
        let client = state
            .resolve_grab_client(Some(999), "SABnzbd_nzo_abcdef12")
            .await
            .expect("resolved");
        assert_eq!(client.protocol(), "usenet");
    }
}
