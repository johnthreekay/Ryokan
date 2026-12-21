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
    custom_formats::CompiledCfCache, download_client::DownloadClient, indexers::Indexer,
    interactive_search_cache::InteractiveSearchCache, jellyfin::JellyfinClient,
    manual_import::ImportSessionStore, notifications::NotificationProviders,
    oauth_state::OAuthStateStore, progress::ProgressRegistry, task_registry::TaskRegistry,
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
}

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
    /// The client for a grab from `indexer_id`: the indexer's pin, else the
    /// default of its protocol. A pin naming a deleted client falls through
    /// to the default. Reads the [`IndexerCache`] snapshot, not the database.
    pub async fn client_for_indexer(
        &self,
        indexer_id: Option<i64>,
    ) -> Option<Arc<dyn DownloadClient>> {
        self.client_for_indexer_with_id(indexer_id)
            .await
            .map(|(c, _)| c)
    }

    /// [`Self::client_for_indexer`] plus the resolved id, for stamping
    /// `grabbed_torrents.download_client_id`.
    ///
    /// With no indexer, or one whose protocol can't be told (unknown kind,
    /// not in the cache), this falls back to the torrent default.
    pub async fn client_for_indexer_with_id(
        &self,
        indexer_id: Option<i64>,
    ) -> Option<(Arc<dyn DownloadClient>, i64)> {
        let pool = self.download_clients.read().await.clone();
        let mut protocol: &str = "torrent";
        if let Some(id) = indexer_id {
            let indexers = self.indexers.read().await.clone();
            if let Some(idx) = indexers.iter().find(|i| i.id() == id) {
                if let Some(pinned) = idx.download_client_id()
                    && let Some(client) = pool.clients.get(&pinned)
                {
                    return Some((client.clone(), pinned));
                }
                if let Some(p) =
                    crate::services::download_client::protocol_for_indexer_kind(idx.kind())
                {
                    protocol = p;
                }
            }
        }
        let default_id = pool.default_for_protocol(protocol)?;
        let client = pool.clients.get(&default_id)?.clone();
        Some((client, default_id))
    }

    /// The client for a built-in Nyaa grab: `nyaa_pin`
    /// (`config.nyaa_download_client_id`), else the torrent default.
    pub async fn client_for_nyaa(&self, nyaa_pin: Option<i64>) -> Option<Arc<dyn DownloadClient>> {
        self.client_for_nyaa_with_id(nyaa_pin).await.map(|(c, _)| c)
    }

    /// [`Self::client_for_nyaa`] plus the resolved id. Never the usenet
    /// default: Nyaa items are magnets or `.torrent` URLs.
    pub async fn client_for_nyaa_with_id(
        &self,
        nyaa_pin: Option<i64>,
    ) -> Option<(Arc<dyn DownloadClient>, i64)> {
        let pool = self.download_clients.read().await.clone();
        if let Some(pinned) = nyaa_pin
            && let Some(client) = pool.clients.get(&pinned)
        {
            return Some((client.clone(), pinned));
        }
        let default_id = pool.default_torrent_id?;
        let client = pool.clients.get(&default_id)?.clone();
        Some((client, default_id))
    }

    /// The client a search result is sent to: its indexer's, or for a
    /// built-in Nyaa result (no indexer) the Nyaa card's. Use this rather
    /// than passing `None` to the indexer resolver, which ignores the
    /// Nyaa card's pin.
    pub async fn client_for_release_with_id(
        &self,
        indexer_id: Option<i64>,
        nyaa_pin: Option<i64>,
    ) -> Option<(Arc<dyn DownloadClient>, i64)> {
        match indexer_id {
            Some(_) => self.client_for_indexer_with_id(indexer_id).await,
            None => self.client_for_nyaa_with_id(nyaa_pin).await,
        }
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
    /// was deleted.
    pub async fn client_by_id(&self, id: i64) -> Option<Arc<dyn DownloadClient>> {
        let pool = self.download_clients.read().await.clone();
        pool.clients.get(&id).cloned()
    }

    /// The client that handles a grab:
    ///
    /// 1. The stamped `download_client_id`, if it still exists.
    /// 2. Any usenet client, for a SAB-shaped hash (`SABnzbd_nzo_…`). Old
    ///    rows have no stamp, and sending an nzo_id to qBit's `delete`
    ///    returns 200 and leaves the SAB job alive.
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
        if let Some(id) = download_client_id
            && let Some(client) = pool.clients.get(&id)
        {
            return Some((id, client.clone()));
        }
        if hash.starts_with("SABnzbd_nzo_") {
            for (id, c) in &pool.clients {
                if c.protocol() == "usenet" {
                    return Some((*id, c.clone()));
                }
            }
        }
        let id = pool.default_torrent_id?;
        let client = pool.clients.get(&id)?.clone();
        Some((id, client))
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

    /// A stamp naming a deleted client falls back to the hash heuristic.
    #[tokio::test]
    async fn stamped_id_missing_from_pool_still_routes_via_heuristic() {
        let state = build_state(Some(1));
        let client = state
            .resolve_grab_client(Some(999), "SABnzbd_nzo_abcdef12")
            .await
            .expect("resolved");
        assert_eq!(client.protocol(), "usenet");
    }
}
