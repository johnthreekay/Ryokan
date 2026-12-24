//! Test-only scaffolding, shared by the crate's own unit tests
//! (`#[cfg(test)]`) and the integration tests under `tests/` (the
//! `test-support` feature).
//!
//! No helper touches the network or spawns a daemon.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use axum::Router;
use axum::routing::get;
use sqlx::SqlitePool;
use tokio::sync::RwLock;

use crate::AppState;
use crate::handlers;
use crate::services::custom_formats::CompiledCfCache;
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, SeedRules, SelectiveOutcome,
};
use crate::services::notifications::{NotificationEvent, NotificationProvider, SendError};
use crate::services::progress::ProgressRegistry;

/// Folders nothing can be removed from, as a media server that runs as
/// root leaves in a library. Writable again on drop, so a temp dir can go.
pub struct LockedFolders(Vec<std::path::PathBuf>);

impl LockedFolders {
    /// `None` when they refuse nothing (root ignores the mode): the caller
    /// passes without running.
    pub fn new(folders: &[&std::path::Path]) -> Option<Self> {
        let locked = Self(folders.iter().map(|f| f.to_path_buf()).collect());
        locked.set_mode(0o555);
        let refused = std::fs::write(locked.0.first()?.join("probe"), b"").is_err();
        refused.then_some(locked)
    }

    fn set_mode(&self, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        for folder in &self.0 {
            let _ = std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode));
        }
    }
}

impl Drop for LockedFolders {
    fn drop(&mut self) {
        self.set_mode(0o755);
    }
}

/// Set once a test has a database: a server built with `test-support` keeps
/// its state where any other does.
static IN_A_TEST: AtomicBool = AtomicBool::new(cfg!(test));

/// The data directory of this test process, gone when it ends. The default
/// one is the checkout's `data/`, where a developer's own instance lives.
pub(crate) fn data_dir() -> Option<String> {
    static DIR: LazyLock<String> = LazyLock::new(|| {
        extern "C" fn remove() {
            let _ = std::fs::remove_dir_all(&*DIR);
        }
        // SAFETY: `remove` takes nothing and cannot unwind.
        unsafe { nix::libc::atexit(remove) };
        let dir = std::env::temp_dir().join(format!("ryokan-test-data-{}", std::process::id()));
        // A killed process with this id may have left one.
        let _ = std::fs::remove_dir_all(&dir);
        dir.to_string_lossy().into_owned()
    });
    IN_A_TEST.load(Ordering::Relaxed).then(|| DIR.clone())
}

/// A fresh, isolated in-memory database, as a new install has it.
pub async fn in_memory_pool() -> SqlitePool {
    let pool = SqlitePool::connect(":memory:")
        .await
        .expect("open :memory: SQLite");
    load_schema(&pool).await;
    pool
}

/// Make an empty database what the migrations would, in one call: running
/// them takes a test 130 ms, and thousands of tests want a database. A test
/// in `models::migrations` holds the file to what they make.
pub async fn load_schema(db: &SqlitePool) {
    IN_A_TEST.store(true, Ordering::Relaxed);
    sqlx::raw_sql(include_str!("models/migrations/schema.sql"))
        .execute(db)
        .await
        .expect("load the schema");
}

/// A migrated database in a file in `dir`, which one connection can lock for
/// the others (`BEGIN IMMEDIATE`). A write waits only a moment for the lock.
pub async fn lockable_pool(dir: &std::path::Path) -> SqlitePool {
    let options = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(dir.join("ryokan.db"))
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .synchronous(sqlx::sqlite::SqliteSynchronous::Off)
        .busy_timeout(std::time::Duration::from_millis(50));
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .expect("open a SQLite file");
    load_schema(&db).await;
    db
}

/// A [`DownloadClient`] with only what a test is about written out. The rest
/// is a client that takes every add, lists nothing and agrees to everything,
/// but can't say what else it holds, as [`DownloadClient::list_all`]'s
/// default can't.
///
/// A fake that needs one of the methods not here implements
/// [`DownloadClient`] itself.
#[async_trait]
pub trait FakeClient: Send + Sync {
    async fn test(&self) -> Result<String, String> {
        Ok("fake".to_string())
    }
    async fn add_torrent(&self, _url: &str, _hash: &str) -> Result<AddOutcome, String> {
        Ok(AddOutcome::Added)
    }
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        let outcome = self.add_torrent(url, hash).await?;
        Ok((outcome, hash.to_string()))
    }
    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        hash: &str,
        _pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        self.add_torrent(url, hash).await?;
        Ok(SelectiveOutcome::FullDownload)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(Vec::new())
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        Err("this client lists only Ryokan's downloads".to_string())
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(Vec::new())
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
    async fn set_seed_rules(&self, _hash: &str, _rules: SeedRules) -> Result<(), String> {
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
    fn protocol(&self) -> &'static str {
        "torrent"
    }
}

#[async_trait]
impl<T: FakeClient> DownloadClient for T {
    async fn test(&self) -> Result<String, String> {
        FakeClient::test(self).await
    }
    async fn add_torrent(&self, url: &str, hash: &str) -> Result<AddOutcome, String> {
        FakeClient::add_torrent(self, url, hash).await
    }
    async fn add_torrent_returning_id(
        &self,
        url: &str,
        hash: &str,
    ) -> Result<(AddOutcome, String), String> {
        FakeClient::add_torrent_returning_id(self, url, hash).await
    }
    async fn add_torrent_with_file_filter(
        &self,
        url: &str,
        hash: &str,
        pick: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        FakeClient::add_torrent_with_file_filter(self, url, hash, pick).await
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        FakeClient::list_scoped(self).await
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        FakeClient::list_all(self).await
    }
    async fn get_files(&self, hash: &str) -> Result<Vec<DownloadFile>, String> {
        FakeClient::get_files(self, hash).await
    }
    async fn pause(&self, hash: &str) -> Result<(), String> {
        FakeClient::pause(self, hash).await
    }
    async fn resume(&self, hash: &str) -> Result<(), String> {
        FakeClient::resume(self, hash).await
    }
    async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
        FakeClient::delete(self, hash, delete_files).await
    }
    async fn set_file_wanted(
        &self,
        hash: &str,
        files: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        FakeClient::set_file_wanted(self, hash, files, wanted).await
    }
    async fn set_seed_rules(&self, hash: &str, rules: SeedRules) -> Result<(), String> {
        FakeClient::set_seed_rules(self, hash, rules).await
    }
    fn sonarr_impl_name(&self) -> &'static str {
        FakeClient::sonarr_impl_name(self)
    }
    fn protocol(&self) -> &'static str {
        FakeClient::protocol(self)
    }
}

/// A client that takes every add and lists nothing.
pub struct IdleClient;
impl FakeClient for IdleClient {}

/// An `AppState` for handler tests over `db`. `download_client`, when
/// given, is client 1 and the torrent default. No media server, Custom
/// Formats or indexers, and `users_exist` is `true` so nothing redirects to
/// `/setup`.
pub fn build_test_app_state(
    db: SqlitePool,
    download_client: Option<Arc<dyn DownloadClient>>,
) -> AppState {
    let cf_cache: CompiledCfCache = Arc::new(RwLock::new(Arc::new(Vec::new())));
    let indexers: crate::IndexerCache = Arc::new(RwLock::new(Arc::new(Vec::new())));
    // Tests of routing by client id build their own pool.
    let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
        std::collections::HashMap::new();
    let mut default_torrent_id = None;
    if let Some(c) = download_client {
        clients.insert(1, c);
        // Torrent: the mocks don't distinguish protocols. A usenet test
        // swaps in its own pool.
        default_torrent_id = Some(1);
    }
    let pool = crate::DownloadClientPool {
        clients,
        default_torrent_id,
        default_usenet_id: None,
    };
    let download_clients: crate::DownloadClientsCache = Arc::new(RwLock::new(Arc::new(pool)));
    AppState {
        db,
        download_clients,
        jellyfin: Arc::new(RwLock::new(None)),
        custom_formats: cf_cache,
        indexers,
        progress: ProgressRegistry::new(),
        users_exist: Arc::new(AtomicBool::new(true)),
        interactive_search_cache: crate::services::interactive_search_cache::new(),
        oauth_state: crate::services::oauth_state::new(),
        // Fixed, so `system_status` snapshots are stable.
        start_time: crate::services::datetime::from_unix(1_704_067_200).expect("epoch is valid"),
        tasks: crate::services::task_registry::TaskRegistry::new(),
        dc_status_cache: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        notification_providers: crate::services::notifications::empty_cache(),
        import_sessions: crate::services::manual_import::session::new_store(),
    }
}

/// The events [`record_notifications`]' provider was sent.
pub struct RecordedEvents(Arc<std::sync::Mutex<Vec<NotificationEvent>>>);

impl RecordedEvents {
    /// Every event so far, once there are at least `count` and time for
    /// one too many has passed. After ten seconds, whatever there is, so
    /// the caller's assertion names what came. A dispatch is a spawned
    /// task, so an event arrives after the call that raised it.
    pub async fn wait_for(&self, count: usize) -> Vec<NotificationEvent> {
        for _ in 0..500 {
            if self.0.lock().unwrap().len() >= count {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        self.0.lock().unwrap().clone()
    }
}

/// Gives `state` one notification provider with every event ticked, and
/// returns what it is sent.
pub async fn record_notifications(state: &AppState) -> RecordedEvents {
    struct Recorder {
        id: i64,
        seen: Arc<std::sync::Mutex<Vec<NotificationEvent>>>,
    }
    #[async_trait::async_trait]
    impl NotificationProvider for Recorder {
        fn id(&self) -> i64 {
            self.id
        }
        fn name(&self) -> &str {
            "recorder"
        }
        fn kind(&self) -> &'static str {
            "test"
        }
        async fn send(&self, event: &NotificationEvent) -> Result<(), SendError> {
            self.seen.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    let id: i64 = sqlx::query_scalar(
        "INSERT INTO notification_providers (name, kind, enabled, config_json)
         VALUES ('recorder', 'test', 1, '{}') RETURNING id",
    )
    .fetch_one(&state.db)
    .await
    .expect("seed notification provider");
    for kind in crate::services::notifications::ALL_EVENT_KINDS {
        sqlx::query(
            "INSERT INTO notification_settings (provider_id, event_kind, enabled)
             VALUES (?, ?, 1)",
        )
        .bind(id)
        .bind(*kind)
        .execute(&state.db)
        .await
        .expect("tick notification event");
    }
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    *state.notification_providers.write().await = Arc::new(vec![Arc::new(Recorder {
        id,
        seen: seen.clone(),
    })]);
    RecordedEvents(seen)
}

/// A torznab indexer, with or without its torrents always whole.
pub async fn seed_indexer(db: &SqlitePool, whole_torrents: bool) -> i64 {
    sqlx::query("INSERT INTO indexers (name, kind, url, whole_torrents) VALUES (?, ?, ?, ?)")
        .bind("Tracker")
        .bind(crate::models::indexers::KIND_TORZNAB)
        .bind("http://prowlarr.test/1/api")
        .bind(whole_torrents)
        .execute(db)
        .await
        .expect("seed indexer")
        .last_insert_rowid()
}

/// Seed one `series` row with the minimum columns and return its id.
pub async fn seed_series(db: &SqlitePool, anilist_id: i64, title: &str) -> i64 {
    sqlx::query(
        "INSERT INTO series (anilist_id, title, title_romaji, folder_name) \
         VALUES (?, ?, ?, ?)",
    )
    .bind(anilist_id)
    .bind(title)
    .bind(title)
    .bind(title)
    .execute(db)
    .await
    .expect("seed series");
    sqlx::query_scalar::<_, i64>("SELECT id FROM series WHERE anilist_id = ?")
        .bind(anilist_id)
        .fetch_one(db)
        .await
        .expect("fetch seeded series id")
}

/// A TV sequel for [`seed_sequel`], with the TV entry before it.
pub struct Sequel {
    pub anilist_id: i64,
    pub romaji: &'static str,
    pub english: &'static str,
    pub episodes: i32,
    pub prequel_id: i64,
    pub prequel_romaji: &'static str,
    pub prequel_english: &'static str,
    pub prequel_episodes: i32,
}

/// More episodes of its own than the entry before it has: most of its
/// numbers can be read both ways.
pub const NARUTO_SHIPPUDEN: Sequel = Sequel {
    anilist_id: 1735,
    romaji: "NARUTO: Shippuuden",
    english: "Naruto: Shippuden",
    episodes: 500,
    prequel_id: 20,
    prequel_romaji: "NARUTO",
    prequel_english: "Naruto",
    prequel_episodes: 220,
};

/// Its titles give the season as a bare number, and it is longer than the
/// season before it: `S2 - 14` is its own episode 14 or, counted on, its 2.
pub const THE_OUTCAST_2: Sequel = Sequel {
    anilist_id: 98574,
    romaji: "Yi Ren Zhi Xia 2",
    english: "Hitori no Shita - The Outcast 2",
    episodes: 24,
    prequel_id: 21840,
    prequel_romaji: "Yi Ren Zhi Xia",
    prequel_english: "Hitori no Shita - The Outcast",
    prequel_episodes: 12,
};

/// Named apart from the entry before it by a part marker alone, and longer
/// than it. Releases number the show through, so `13` to `24` are its first
/// twelve episodes and fit its own count of 26 too.
pub const STONE_OCEAN_2: Sequel = Sequel {
    anilist_id: 146722,
    romaji: "JoJo no Kimyou na Bouken: Stone Ocean Part 2",
    english: "JoJo's Bizarre Adventure: STONE OCEAN Part 2",
    episodes: 26,
    prequel_id: 131942,
    prequel_romaji: "JoJo no Kimyou na Bouken: Stone Ocean",
    prequel_english: "JoJo's Bizarre Adventure: STONE OCEAN",
    prequel_episodes: 12,
};

/// Ten episodes after the show's 49. TVDB keeps them in one season with the
/// entry before, so a group's `S3` is `38` to `59`, both parts. The entry
/// before stands in for the whole show here.
pub const TITAN_3_PART_2: Sequel = Sequel {
    anilist_id: 104578,
    romaji: "Shingeki no Kyojin Season 3 Part 2",
    english: "Attack on Titan Season 3 Part 2",
    episodes: 10,
    prequel_id: 99147,
    prequel_romaji: "Shingeki no Kyojin Season 3",
    prequel_english: "Attack on Titan Season 3",
    prequel_episodes: 49,
};

/// A finished TV entry's AniList detail, with its names and count.
pub fn finished_detail(
    id: i64,
    romaji: &str,
    english: &str,
    episodes: i32,
) -> crate::services::anilist::AnimeDetail {
    crate::services::anilist::AnimeDetail {
        is_adult: false,
        id,
        id_mal: None,
        title_romaji: romaji.to_string(),
        title_english: english.to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(episodes),
        duration: Some(23),
        season: String::new(),
        season_year: Some(2007),
        end_year: Some(2017),
        description: String::new(),
        genres: Vec::new(),
        average_score: None,
        average_score_display: None,
        score_is_ten_point: false,
        score_class: String::new(),
        next_airing_episode: None,
        next_airing_at: None,
        synonyms: Vec::new(),
        streaming_episodes: Vec::new(),
        relations: Vec::new(),
    }
}

/// Every word of the first season's name is in the second's.
pub const YOUJO_SENKI_2: Sequel = Sequel {
    anilist_id: 135865,
    romaji: "Youjo Senki II",
    english: "Saga of Tanya the Evil Season 2",
    episodes: 12,
    prequel_id: 21613,
    prequel_romaji: "Youjo Senki",
    prequel_english: "Saga of Tanya the Evil",
    prequel_episodes: 12,
};

/// Cache the AniList detail of the library row `series_id` as the metadata
/// sync leaves it, with `(id, romaji, english, episodes)` as its TV sequel,
/// which is cached too and not in the library.
pub async fn cache_sequel(db: &SqlitePool, series_id: i64, next: (i64, &str, &str, i32)) {
    let row = crate::models::series::get_by_id(db, series_id)
        .await
        .expect("read the series row")
        .expect("the series row");
    let sequel = finished_detail(next.0, next.1, next.2, next.3);
    let mut own = finished_detail(
        row.anilist_id,
        &row.title_romaji,
        &row.title_english,
        row.episodes.unwrap_or(12),
    );
    own.relations = vec![crate::services::anilist::RelatedEntry {
        id: sequel.id,
        id_mal: None,
        title_romaji: sequel.title_romaji.clone(),
        title_english: sequel.title_english.clone(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: sequel.episodes,
        relation_type: "SEQUEL".to_string(),
        season_year: None,
        media_type: "ANIME".to_string(),
    }];
    crate::models::local_metadata::replace_relations_for_provider(db, own.id, &own)
        .await
        .expect("cache the relations");
    crate::models::metadata_cache::upsert_provider(db, sequel.id, None, &sequel)
        .await
        .expect("cache the sequel's detail");
    crate::models::metadata_cache::upsert(db, series_id, own.id, None, &own)
        .await
        .expect("cache the series' detail");
}

/// Seed `sequel` as the metadata sync leaves it: its detail cached, the
/// offset from the PREQUEL walk and the prequel in the provider caches.
/// Returns its id.
pub async fn seed_sequel(db: &SqlitePool, sequel: &Sequel) -> i64 {
    let id = seed_series(db, sequel.anilist_id, sequel.english).await;
    make_sequel(db, id, sequel).await;
    id
}

/// Make the library row `id` the series [`seed_sequel`] seeds, in the
/// folder it has.
pub async fn make_sequel(db: &SqlitePool, id: i64, sequel: &Sequel) {
    sqlx::query(
        "UPDATE series SET anilist_id = ?, title = ?, title_romaji = ?, title_english = ?, \
         format = 'TV', episodes = ?, cumulative_prior_episodes = ?, \
         cumulative_offset_source = 'walk' WHERE id = ?",
    )
    .bind(sequel.anilist_id)
    .bind(sequel.english)
    .bind(sequel.romaji)
    .bind(sequel.english)
    .bind(sequel.episodes)
    .bind(sequel.prequel_episodes)
    .bind(id)
    .execute(db)
    .await
    .expect("seed the sequel's row");
    sqlx::query(
        "INSERT INTO provider_relations_cache \
         (provider_id, related_provider_id, episodes, format, relation_type, media_type) \
         VALUES (?, ?, ?, 'TV', 'PREQUEL', 'ANIME')",
    )
    .bind(sequel.anilist_id)
    .bind(sequel.prequel_id)
    .bind(sequel.prequel_episodes)
    .execute(db)
    .await
    .expect("seed the prequel relation");
    let prequel = finished_detail(
        sequel.prequel_id,
        sequel.prequel_romaji,
        sequel.prequel_english,
        sequel.prequel_episodes,
    );
    crate::models::metadata_cache::upsert_provider(db, sequel.prequel_id, None, &prequel)
        .await
        .expect("cache the prequel's detail");
    let detail = finished_detail(
        sequel.anilist_id,
        sequel.romaji,
        sequel.english,
        sequel.episodes,
    );
    crate::models::metadata_cache::upsert(db, id, sequel.anilist_id, None, &detail)
        .await
        .expect("cache the sequel's detail");
}

/// A finished torrent as a client lists it, for a mock's `list_scoped`:
/// Ryokan deletes a torrent only while its client lists it.
pub fn seeding_item(hash: &str) -> crate::services::download_client::DownloadItem {
    crate::services::download_client::DownloadItem {
        hash: hash.to_string(),
        name: format!("torrent-{hash}"),
        size: 1_000,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".to_string(),
        category: "anime".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind: crate::services::download_client::DownloadItemState::Seeding,
        seeding_done: false,
    }
}

/// Make the library row `series_id` K-ON! as the metadata sync leaves it,
/// in the folder `K-ON!`, with its second season K-ON!! in the provider
/// caches and not in the library. Only a mark tells the two names apart.
pub async fn make_k_on(db: &SqlitePool, series_id: i64) {
    sqlx::query(
        "UPDATE series SET anilist_id = 5680, title = 'K-ON!', title_romaji = 'K-ON!', \
         title_english = 'K-ON!', folder_name = 'K-ON!', format = 'TV', episodes = 13, \
         cumulative_offset_known = 1 WHERE id = ?",
    )
    .bind(series_id)
    .execute(db)
    .await
    .expect("make the row K-ON!");
    let second = finished_detail(7791, "K-ON!!", "K-ON! Season 2", 26);
    let mut first = finished_detail(5680, "K-ON!", "K-ON!", 13);
    first.relations = vec![crate::services::anilist::RelatedEntry {
        id: second.id,
        id_mal: None,
        title_romaji: second.title_romaji.clone(),
        title_english: second.title_english.clone(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: second.episodes,
        relation_type: "SEQUEL".to_string(),
        season_year: Some(2010),
        media_type: "ANIME".to_string(),
    }];
    crate::models::local_metadata::replace_relations_for_provider(db, first.id, &first)
        .await
        .expect("cache K-ON!'s relations");
    crate::models::metadata_cache::upsert_provider(db, second.id, None, &second)
        .await
        .expect("cache K-ON!!'s detail");
    crate::models::metadata_cache::upsert(db, series_id, first.id, None, &first)
        .await
        .expect("cache K-ON!'s detail");
}

/// Seed one `pending` `grabbed_torrents` row and return its id. An empty
/// `episode_numbers` means `[1]`. Other states are an `UPDATE` after.
pub async fn seed_grabbed_torrent(
    db: &SqlitePool,
    series_id: i64,
    hash: &str,
    torrent_name: &str,
    episode_numbers: &[i32],
) -> i64 {
    // `episode_numbers` is a JSON array.
    let eps_default: Vec<i32> = vec![1];
    let eps = if episode_numbers.is_empty() {
        &eps_default[..]
    } else {
        episode_numbers
    };
    let eps_json = serde_json::to_string(eps).expect("serialize episode_numbers");
    // The id comes off the insert's own connection: a separate
    // `SELECT last_insert_rowid()` can land on another pool connection
    // and answer 0, making every follow-up UPDATE by id a silent no-op.
    sqlx::query(
        "INSERT INTO grabbed_torrents (series_id, hash, torrent_name, episode_numbers, state) \
         VALUES (?, ?, ?, ?, 'pending')",
    )
    .bind(series_id)
    .bind(hash)
    .bind(torrent_name)
    .bind(eps_json)
    .execute(db)
    .await
    .expect("seed grabbed_torrent")
    .last_insert_rowid()
}

/// Set a grab to imported with no import mode, as a row from before that
/// column has it. The import itself writes `mark_imported_as`.
pub async fn mark_imported(db: &SqlitePool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported', imported_at = CURRENT_TIMESTAMP \
          WHERE id = ? AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn stamp_import_mode(db: &SqlitePool, id: i64, mode: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET import_mode = ? WHERE id = ?")
        .bind(mode)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Put a grab on the blocklist whatever state it is in. An empty `reason`
/// is an import failure.
pub async fn mark_failed(db: &SqlitePool, id: i64, reason: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE grabbed_torrents SET state = 'failed', failure_reason = ? WHERE id = ?")
        .bind(reason)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Count `grabbed_torrents` rows for a series.
pub async fn count_grabs_for_series(db: &SqlitePool, series_id: i64) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM grabbed_torrents WHERE series_id = ?")
        .bind(series_id)
        .fetch_one(db)
        .await
        .expect("count grabs")
}

/// Count rows in the `series` table.
pub async fn count_series(db: &SqlitePool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM series")
        .fetch_one(db)
        .await
        .expect("count series")
}

/// Create a user and session and return the state plus a `Cookie:` header
/// value (`session=<hex>`). The session is written directly, bypassing
/// `/login`'s throttle and CSRF check; tests of those drive `/login`.
pub async fn logged_in_session(db: &SqlitePool) -> (AppState, String) {
    let user_id = crate::models::user::create_user(db, "test-user", "hunter2-test-password")
        .await
        .expect("create test user");
    let token = crate::models::session::create_session(db, user_id)
        .await
        .expect("create session");
    let state = build_test_app_state(db.clone(), None);
    (state, format!("session={}", token))
}

/// A minimal router with the auth tests' handlers: the sign-in and setup
/// pages behind `csrf_public`, and a few protected routes behind
/// `require_auth`. A new route goes in the matching group.
pub fn handler_router(state: AppState) -> Router {
    use axum::middleware;

    let public_routes = Router::new()
        .route(
            "/login",
            get(handlers::auth::login_page).post(handlers::auth::login_submit),
        )
        .route(
            "/setup",
            get(handlers::auth::setup_page).post(handlers::auth::setup_submit),
        )
        .layer(middleware::from_fn(handlers::auth::csrf_public));

    let protected_routes = Router::new()
        .route("/api/health", get(handlers::settings::api_health))
        .route(
            "/setup/library",
            get(handlers::settings::setup_library::setup_library_page)
                .post(handlers::settings::setup_library::setup_library_submit),
        )
        .route("/logout", axum::routing::post(handlers::auth::logout))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            handlers::auth::require_auth,
        ));

    Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .with_state(state)
}

// ─── Browser test fixtures ──────────────────────────────────────────
//
// The fixture pages and router the Playwright tests drive
// (`tests/browser/*.spec.js`), served by the fixture host
// (`tests/browser/host.rs`) through `e2e_browser_app`. Behind the
// `browser-e2e` feature, since no Rust test calls them.

#[cfg(feature = "browser-e2e")]
mod e2e {
    use super::*;
    use askama::Template;
    use axum::extract::Query;
    use axum::middleware;
    use axum::response::Html;
    use axum::routing::post;
    use serde::Deserialize;

    /// Which series and episode to render the monitor button for.
    #[derive(Deserialize)]
    pub(crate) struct FixtureQuery {
        pub series_id: i64,
        pub episode_number: i32,
    }

    /// A one-row episode table with a monitor bookmark and the scripts
    /// whose click listener posts it. `monitored` is read from the DB.
    #[derive(Template)]
    #[template(
        source = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Browser-e2e fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
</head>
<body>
<div id="series-data" hidden data-db-id="{{ series_id }}"></div>
<table class="episode-table"><tbody><tr>
<td class="ep-col-monitor"><button class="ep-mon-btn {% if monitored %}ep-mon-yes{% else %}ep-mon-no{% endif %}"
    aria-pressed="{% if monitored %}true{% else %}false{% endif %}"
    aria-label="Monitor episode {{ episode_number }}">bookmark</button></td>
<td class="ep-col-num">{{ episode_number }}</td>
</tr></tbody></table>
<script src="/static/js/series_helpers.js" defer></script>
<script src="/static/js/series_episode_actions.js" defer></script>
</body>
</html>
"#,
        ext = "html"
    )]
    struct FixturePage {
        series_id: i64,
        episode_number: i32,
        monitored: bool,
    }

    /// Connection-test buttons, one form per endpoint with a result span,
    /// shaped like the Settings buttons so a change in `hx-include`
    /// behavior shows here.
    // r##: `hx-target="#foo"` contains `"#`, which would end an r# string.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Connection-test fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
</head>
<body>
<form id="jellyfin-form">
    <input type="text" name="jellyfin_url" id="jellyfin_url" value="http://127.0.0.1:1">
    <input type="text" name="jellyfin_api_key" id="jellyfin_api_key" value="bogus">
    <button type="button" id="btn-jellyfin-test"
            hx-post="/api/jellyfin/test"
            hx-include="closest form"
            hx-target="#jellyfin-test-result"
            hx-swap="innerHTML"
            hx-disable="this">Test</button>
    <button type="button" id="btn-jellyfin-refresh"
            hx-post="/api/jellyfin/refresh"
            hx-target="#jellyfin-test-result"
            hx-swap="innerHTML"
            hx-disable="this">Refresh Library</button>
    <span id="jellyfin-test-result"></span>
</form>
<form id="dc-form">
    <input type="text" name="kind" value="qbittorrent">
    <input type="text" name="url" value="">
    <input type="text" name="username" value="">
    <input type="password" name="password" value="">
    <input type="text" name="label" value="">
    <button type="button" id="btn-dc-test"
            hx-post="/api/download-clients/test"
            hx-include="closest form"
            hx-target="next .dc-test-result"
            hx-swap="innerHTML"
            hx-disable="this">Test connection</button>
    <span class="dc-test-result"></span>
</form>
<!-- The handler answers with an empty body and an `HX-Trigger:
     {"ryokan-dc-test-result": {ok, message}}` header; settings.js turns
     that into a toast. The fixture writes the message into the slot
     instead so the test can assert on the event having been dispatched
     through htmx. -->
<script>
document.body.addEventListener('ryokan-dc-test-result', function (ev) {
    document.querySelector('.dc-test-result').textContent =
        (ev.detail && ev.detail.message) || '';
});
</script>
</body>
</html>
"##,
        ext = "html"
    )]
    struct ConnectionTestFixturePage;

    pub(crate) async fn connection_test_fixture()
    -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let html = ConnectionTestFixturePage
            .render()
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(html))
    }

    /// The progress toast: `base.js`'s `ryokanProgressToast` against the
    /// query's `progress_id`, over the real SSE handler. Events come from
    /// `/__test/progress-emit`.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Progress-toast fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
</head>
<body hx-boost:inherited="true">
<div id="fixture-page" data-fixture-progress="{{ progress_id }}"></div>
<a id="fixture-nav" href="/__test/progress-toast-fixture?progress_id={{ progress_id }}-hop">Boosted hop</a>
{# As in base.html: htmx carries the stack itself across the swap. #}
<div id="ryokan-toast-stack" hx-preserve="true"></div>
{# Same shape as base.html: the scripts sit at the end of the body,
   so a boosted swap re-executes them with the new body. #}
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
<script src="/static/js/page_lifecycle.js" defer></script>
<script src="/static/js/base.js" defer></script>
<script>
// DOMContentLoaded fires once per document, so a boosted swap that
// lands this body again does not open a second toast: the toast the
// first visit opened is what the swap must carry over.
window.addEventListener('DOMContentLoaded', function () {
    window.__ryokanTestToast = window.ryokanProgressToast({
        progressId: "{{ progress_id }}",
        title: 'Initializing',
        category: 'auto_search',
    });
});
</script>
</body>
</html>
"##,
        ext = "html"
    )]
    struct ProgressToastFixturePage {
        progress_id: String,
    }

    #[derive(Deserialize)]
    pub(crate) struct ProgressFixtureQuery {
        pub progress_id: String,
    }

    pub(crate) async fn progress_toast_fixture(
        Query(q): Query<ProgressFixtureQuery>,
    ) -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let html = ProgressToastFixturePage {
            progress_id: q.progress_id,
        }
        .render()
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(html))
    }

    /// Buffer three events (info, info, success) for a progress id. Called
    /// before the page opens, so the stream drains them and closes with no
    /// timing to coordinate.
    pub(crate) async fn progress_seed_events(
        axum::extract::State(state): axum::extract::State<AppState>,
        Query(q): Query<ProgressFixtureQuery>,
    ) -> axum::http::StatusCode {
        let handle = state.progress.register(q.progress_id.clone()).await;
        crate::services::progress::scope(handle, async {
            crate::services::progress::emit("search", "info", "Searching", None, false).await;
            crate::services::progress::emit("score", "info", "Scoring", None, false).await;
            crate::services::progress::emit(
                "done",
                "success",
                "All done",
                Some("3 episodes grabbed".into()),
                true,
            )
            .await;
        })
        .await;
        axum::http::StatusCode::OK
    }

    /// Fixture for the `hx-on::` attributes (htmx 4 event names). One
    /// checkbox whose POST is always rejected, so the
    /// `hx-on::response:error` handler must revert it, and one button
    /// whose POST succeeds, so the `hx-on::after:request` handler
    /// must read the status off `event.detail.ctx.response`. Mirrors
    /// the series-page toggles in `templates/series.html`.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>hx-on fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
</head>
<body>
<label>
    <input type="checkbox" id="hx-on-toggle" checked
           hx-post="/__test/hx-on-reject"
           hx-trigger="change"
           hx-vals='js:{allow: this.checked}'
           hx-swap="none"
           hx-on::response:error="this.checked = !this.checked; window.__hxOnErrorStatus = event.detail.ctx.response.status">
    Toggle (server always rejects)
</label>
<button type="button" id="hx-on-accept"
        hx-post="/__test/hx-on-accept"
        hx-swap="none"
        hx-on::after:request="window.__hxOnAfterRequestOk = event.detail.ctx.response.status < 400">Accept</button>
</body>
</html>
"##,
        ext = "html"
    )]
    struct HxOnFixturePage;

    pub(crate) async fn hx_on_fixture() -> Html<String> {
        Html(HxOnFixturePage.render().unwrap_or_default())
    }

    pub(crate) async fn hx_on_reject() -> (axum::http::StatusCode, &'static str) {
        (axum::http::StatusCode::BAD_REQUEST, "rejected on purpose")
    }

    pub(crate) async fn hx_on_accept() -> axum::http::StatusCode {
        axum::http::StatusCode::OK
    }

    /// The episode-delete `HX-Trigger` listener: one on-disk row for
    /// episode 5 and the empty `series-data` element series.js expects.
    /// The test dispatches `ryokan-episode-deleted` and checks the row turns
    /// missing. Only the listener: the delete handler has its own tests.
    #[derive(Template)]
    #[template(
        source = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Episode-delete listener fixture</title>
<script>window.__ryokanFixtureErrors = []; window.addEventListener("error", function (e) { window.__ryokanFixtureErrors.push(String(e.message || e)); });</script>
<script src="/static/vendor/htmx-4.0.2.min.js" defer></script>
<script src="/static/js/page_lifecycle.js" defer></script>
<script src="/static/js/base.js" defer></script>
</head>
<body>
<!-- series.js's `SD` Proxy reads `series-data`'s dataset on every
     property access; an empty element with no data-* keys returns
     undefined for every key, which the listener tolerates (it
     never calls `SD.id` synchronously — only inside the
     `refreshEpisodeRows` fetch path that we don't exercise). -->
<div id="series-data"></div>
<table class="episode-table">
    <tbody>
        <tr class="ep-row-have" data-test-id="row-5">
            <td class="ep-col-status ep-status-icon ep-have" title="On disk"></td>
            <td class="ep-col-num">5</td>
            <td class="ep-col-quality">
                <span class="tag tag-quality">WEB-1080p</span>
            </td>
        </tr>
    </tbody>
</table>
<div id="ryokan-toast-stack"></div>
<!-- Same module order as templates/series.html: the
     `ryokan-episode-deleted` listener lives in series_episode_modal.js
     and `updateEpisodeRow` in series.js. -->
<script src="/static/js/series_helpers.js" defer></script>
<script src="/static/js/series_config.js" defer></script>
<script src="/static/js/series_episode_actions.js" defer></script>
<script src="/static/js/series_episode_modal.js" defer></script>
<script src="/static/js/series_interactive_search.js" defer></script>
<script src="/static/js/series_lifecycle.js" defer></script>
<script src="/static/js/series.js" defer></script>
</body>
</html>
"##,
        ext = "html"
    )]
    struct EpisodeDeleteListenerFixturePage;

    pub(crate) async fn episode_delete_listener_fixture()
    -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let html = EpisodeDeleteListenerFixturePage
            .render()
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(html))
    }

    pub(crate) async fn fixture_page(
        axum::extract::State(state): axum::extract::State<AppState>,
        Query(q): Query<FixtureQuery>,
    ) -> Result<Html<String>, (axum::http::StatusCode, String)> {
        let monitored = crate::models::monitoring::get_series_states(&state.db, q.series_id)
            .await
            .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .into_iter()
            .find(|row| row.episode_number == q.episode_number)
            .map(|row| row.monitored)
            // A missing row (a test seeding mistake) reads as monitored.
            .unwrap_or(true);
        let page = FixturePage {
            series_id: q.series_id,
            episode_number: q.episode_number,
            monitored,
        }
        .render()
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Html(page))
    }

    /// The browser tests' router: the fixtures and the real routes they
    /// drive, behind `require_auth` so the cookie counts. Keep it to what
    /// the tests use, not the whole app.
    pub fn build(state: AppState) -> Router {
        // From the manifest dir: the working directory varies.
        let static_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static");

        let public = Router::new()
            .route(
                "/login",
                get(crate::handlers::auth::login_page).post(crate::handlers::auth::login_submit),
            )
            // A theme of one's own, served with no session as `main.rs`
            // wires it (`themes.spec.js`).
            .route("/themes/{file}", get(crate::handlers::themes::custom_css));

        let protected = Router::new()
            .route("/__test/episode-monitor-fixture", get(fixture_page))
            .route(
                "/__test/connection-test-fixture",
                get(connection_test_fixture),
            )
            .route(
                "/__test/progress-toast-fixture",
                get(progress_toast_fixture),
            )
            .route("/__test/progress-emit", post(progress_seed_events))
            .route("/__test/hx-on-fixture", get(hx_on_fixture))
            .route("/__test/hx-on-reject", post(hx_on_reject))
            .route("/__test/hx-on-accept", post(hx_on_accept))
            .route(
                "/__test/episode-delete-listener-fixture",
                get(episode_delete_listener_fixture),
            )
            // The real SSE handler.
            .route(
                "/api/progress/{job_id}/stream",
                get(crate::handlers::progress::stream_progress),
            )
            .route(
                "/api/progress/{job_id}",
                get(crate::handlers::progress::poll_progress),
            )
            .route(
                "/api/library/episode-monitoring",
                post(crate::handlers::library::crud::set_episode_monitoring),
            )
            // The series page and the episode list its refresh reads
            // (`tests/browser/series-rows.spec.js`, over
            // `episode_series`).
            .route(
                "/series/{anilist_id}",
                get(crate::handlers::library::pages::series_detail),
            )
            .route(
                "/api/series/{anilist_id}/episodes",
                get(crate::handlers::library::episodes::series_episodes_json),
            )
            .route(
                "/downloads",
                get(crate::handlers::downloads::downloads_page),
            )
            .route(
                "/api/downloads/blocklist/remove",
                post(crate::handlers::downloads::api_blocklist_remove),
            )
            // The library's bulk delete (the dialog's choices) and
            // Refresh selected.
            .route(
                "/api/library/bulk/delete",
                post(crate::handlers::library::bulk::bulk_delete),
            )
            .route(
                "/api/library/bulk/refresh",
                post(crate::handlers::library::bulk::bulk_refresh),
            )
            // The queue's poll and its Pause button.
            .route(
                "/downloads/queue",
                get(crate::handlers::downloads::downloads_queue),
            )
            .route(
                "/api/downloads/pause",
                post(crate::handlers::downloads::api_pause_torrent),
            )
            .route(
                "/api/library/misgrabs/{id}/restore",
                post(crate::handlers::library::misgrabs::restore_misgrab),
            )
            .route(
                "/api/library/misgrabs/{id}/dismiss",
                post(crate::handlers::library::misgrabs::dismiss_misgrab),
            )
            .route(
                "/api/jellyfin/test",
                post(crate::handlers::settings::jellyfin_test),
            )
            .route(
                "/api/jellyfin/refresh",
                post(crate::handlers::settings::jellyfin_refresh),
            )
            .route(
                "/api/download-clients/test",
                post(crate::handlers::settings::download_clients::settings_download_clients_test),
            )
            // The real Settings page, so the tests render the real
            // templates.
            .route("/settings", get(crate::handlers::settings::settings_page))
            // The top-level pages, for the boosted-navigation tests.
            .route("/", get(crate::handlers::library::pages::index))
            // First-run library step
            // (`tests/browser/setup-library.spec.js`).
            .route(
                "/setup/library",
                get(crate::handlers::settings::setup_library::setup_library_page)
                    .post(crate::handlers::settings::setup_library::setup_library_submit),
            )
            // The Add New page and its Monitor Episodes dialog
            // (`tests/browser/add-series-monitor.spec.js`, which answers
            // the add request itself: the real handler starts a metadata
            // fetch).
            .route(
                "/library/add",
                get(crate::handlers::library::shell::add_page),
            )
            // The recycle bin page, over a bin the test fills itself
            // (`tests/browser/recycle.spec.js`).
            .route(
                "/library/recycle",
                get(crate::handlers::library::recycle::page),
            )
            .route(
                "/library/needs-review",
                get(crate::handlers::library::pages::needs_review_page),
            )
            // Library Import's start form and its folder picker
            // (`tests/browser/import-browse.spec.js`).
            .route(
                "/library/import",
                get(crate::handlers::system::manual_import::page),
            )
            .route(
                "/library/import/browse",
                post(crate::handlers::system::manual_import::browse),
            )
            // The review's rows and bar
            // (`tests/browser/import-review.spec.js`, over the preview
            // `import_review_session` builds).
            .route(
                "/library/import/{session_id}/bulk",
                post(crate::handlers::system::manual_import::bulk_action),
            )
            .route(
                "/library/import/{session_id}/group/{idx}",
                post(crate::handlers::system::manual_import::group_action),
            )
            .route(
                "/library/import/{session_id}/group/{idx}/candidates",
                get(crate::handlers::system::manual_import::picker_candidates),
            )
            // The series page's Episode monitoring menu.
            .route(
                "/api/library/monitoring",
                post(crate::handlers::library::crud::set_monitoring),
            )
            // The top bar search box's dropdown
            // (`tests/browser/shell-search.spec.js`).
            .route(
                "/shell/search",
                get(crate::handlers::library::shell::search),
            )
            .route("/search", get(crate::handlers::search::search_page))
            // The Wanted page, for the file picker's menus there
            // (`wanted-picker.spec.js`): its own script closes menus
            // on the same clicks that `base.js` opens the picker's with.
            .route("/wanted", get(crate::handlers::wanted::page))
            // Its search dialog's menu (`request-queues.spec.js`).
            .route(
                "/wanted/search-menu",
                get(crate::handlers::wanted::search_menu),
            )
            .route("/calendar", get(crate::handlers::calendar::page))
            // System → Debug's Save posts here
            // (`system_debug_marks_unsaved_changes_and_asks_before_leaving`).
            .route(
                "/system",
                get(crate::handlers::system::system_page)
                    .post(crate::handlers::system::debug_settings_submit),
            )
            .route(
                "/system/backup/settings",
                post(crate::handlers::system::backup::settings_submit),
            )
            .route(
                "/system/health/check",
                post(crate::handlers::system::health_check_form),
            )
            // The notification dialogs (`notification-kinds.spec.js`).
            .route(
                "/settings/notifications/upsert",
                post(crate::handlers::settings::notifications::notifications_upsert),
            )
            .route(
                "/settings/notifications/{id}/edit-form",
                get(crate::handlers::settings::notifications::notifications_edit_form),
            )
            .route(
                "/settings/notifications/add-form",
                get(crate::handlers::settings::notifications::notifications_add_form),
            )
            // Inside the protected layer, as in `main.rs`: the auth
            // middleware reads the cookie before logout clears it.
            .route("/logout", post(crate::handlers::auth::logout))
            // The Settings tab forms (`settings-subforms.spec.js`).
            .route(
                "/settings/general",
                post(crate::handlers::settings::settings_general_submit),
            )
            .route(
                "/settings/library",
                post(crate::handlers::settings::library::submit),
            )
            .route(
                "/settings/library/media-root/accept",
                post(crate::handlers::settings::library::accept_media_root),
            )
            .route(
                "/settings/grabbing",
                post(crate::handlers::settings::grabbing::submit),
            )
            .route(
                "/settings/groups/preferences",
                post(crate::handlers::settings::release_groups::submit),
            )
            .route(
                "/settings/quality",
                post(crate::handlers::settings::settings_quality_submit),
            )
            .route(
                "/settings/integrations",
                post(crate::handlers::settings::settings_integrations_submit),
            )
            .route(
                "/settings/indexers/delete",
                post(crate::handlers::settings::indexers::settings_indexers_delete),
            )
            .route(
                "/settings/indexers/upsert",
                post(crate::handlers::settings::indexers::settings_indexers_upsert),
            )
            .route(
                "/settings/indexers/add-form",
                axum::routing::get(crate::handlers::settings::indexers::settings_indexers_add_form),
            )
            .route(
                "/settings/indexers/{id}/edit-form",
                axum::routing::get(
                    crate::handlers::settings::indexers::settings_indexers_edit_form,
                ),
            )
            // The Settings dialogs' endpoints (`settings-modals.spec.js`).
            // A missing route is an empty 404, which Firefox renders as
            // a blank plaintext page.
            .route(
                "/api/download-clients/add-form",
                axum::routing::get(
                    crate::handlers::settings::download_clients::settings_download_clients_add_form,
                ),
            )
            .route(
                "/api/indexers/test",
                post(crate::handlers::settings::indexers::settings_indexers_test_stateless),
            )
            // Settings → API Keys: the tab's htmx actions and the
            // reveal endpoint its Show button reads, for
            // `tests/browser/api-keys.spec.js`.
            .route(
                "/settings/api-keys/create",
                post(crate::handlers::api_keys::ui_create),
            )
            .route(
                "/settings/api-keys/{id}/toggle",
                post(crate::handlers::api_keys::ui_toggle),
            )
            .route(
                "/settings/api-keys/{id}/delete",
                post(crate::handlers::api_keys::ui_delete),
            )
            .route(
                "/api/api-keys/{id}/reveal",
                axum::routing::get(crate::handlers::api_keys::reveal),
            )
            .route(
                "/settings/download-clients/delete",
                post(crate::handlers::settings::download_clients::settings_download_clients_delete),
            )
            .route(
                "/settings/custom-formats/delete",
                post(crate::handlers::settings::custom_formats::settings_custom_formats_delete),
            )
            .route(
                "/settings/groups",
                post(crate::handlers::settings::settings_groups_upsert),
            )
            .route(
                "/settings/groups/delete",
                post(crate::handlers::settings::settings_groups_delete),
            )
            .layer(middleware::from_fn_with_state(
                state.clone(),
                crate::handlers::auth::require_auth,
            ));

        // The iCal feed behind its scoped-key check, as `main.rs` wires
        // it: the Calendar's dialog writes its address, and
        // `calendar.spec.js` fetches what that address answers.
        let feed = Router::new()
            .route(
                "/api/calendar.ics",
                get(crate::handlers::calendar::ical_feed),
            )
            .layer(middleware::from_fn_with_state(
                state.clone(),
                crate::handlers::scoped_auth::require_calendar_scope,
            ));

        Router::new()
            .merge(public)
            .merge(protected)
            .merge(feed)
            .nest_service(
                "/static",
                crate::handlers::response_layers::static_files(static_dir),
            )
            .with_state(state)
    }

    /// A library series of `episodes` episodes for
    /// `tests/browser/series-rows.spec.js`, with what its page reads
    /// cached so that it asks no provider: the AniList detail (still
    /// airing) and each episode's title and air date, in the past. The
    /// last episode has neither, so its row reads Unaired and its title
    /// button "Episode N".
    pub async fn episode_series(
        db: &SqlitePool,
        anilist_id: i64,
        title: &str,
        episodes: i32,
    ) -> i64 {
        use crate::models::local_metadata::{CachedEpisodeMetadata, replace_episode_metadata};
        let series_id = seed_series(db, anilist_id, title).await;
        let detail = crate::services::anilist::AnimeDetail {
            is_adult: false,
            id: anilist_id,
            id_mal: None,
            title_romaji: title.to_string(),
            title_english: title.to_string(),
            title_native: String::new(),
            cover_url: String::new(),
            banner_url: String::new(),
            format: "TV".to_string(),
            status: "RELEASING".to_string(),
            status_display: "Releasing".to_string(),
            episodes: Some(episodes),
            duration: Some(24),
            season: String::new(),
            season_year: Some(2020),
            end_year: None,
            description: String::new(),
            genres: Vec::new(),
            average_score: None,
            average_score_display: None,
            score_is_ten_point: false,
            score_class: String::new(),
            next_airing_episode: None,
            next_airing_at: None,
            synonyms: Vec::new(),
            streaming_episodes: Vec::new(),
            relations: Vec::new(),
        };
        crate::models::metadata_cache::upsert(db, series_id, anilist_id, None, &detail)
            .await
            .expect("cache the series detail");
        let rows: Vec<CachedEpisodeMetadata> = (1..episodes)
            .map(|n| CachedEpisodeMetadata {
                episode_number: n,
                title: format!("Chapter {n}"),
                title_romaji: String::new(),
                title_english: format!("Chapter {n}"),
                title_native: String::new(),
                aired: "2020-01-01".to_string(),
                source: "jikan".to_string(),
            })
            .collect();
        replace_episode_metadata(db, series_id, &rows)
            .await
            .expect("cache the episode titles");
        series_id
    }

    /// A finished Library Import preview for
    /// `tests/browser/import-review.spec.js`, as a scan would leave
    /// it: three series read from a folder that is not there (the
    /// review reads nothing from the source). `Alpha` and `Beta` have
    /// a match and would be new series, `Alpha` with a second
    /// candidate to change to; `Gamma` has none. No cover, so the page
    /// asks for nothing outside the app.
    pub fn import_review_session() -> crate::services::manual_import::ImportSession {
        use crate::services::anilist::AnimeEntry;
        use crate::services::manual_import::parse::TitleSource;
        use crate::services::manual_import::{
            CandidateFile, DEFAULT_MONITOR, ImportMode, ImportSession, SeriesGroup, SessionStatus,
            session,
        };
        use std::path::PathBuf;

        fn entry(id: i64, title: &str) -> AnimeEntry {
            AnimeEntry {
                id,
                id_mal: None,
                title_romaji: title.to_string(),
                title_english: title.to_string(),
                title_native: String::new(),
                cover_url: String::new(),
                format: "TV".into(),
                status: "FINISHED".into(),
                status_display: String::new(),
                episodes: Some(12),
                season_year: Some(2020),
                source: "anilist".into(),
                average_score: None,
            }
        }
        fn file(show: &str, episode: i32) -> CandidateFile {
            let name = format!("{show} - {episode:02}.mkv");
            CandidateFile {
                path: PathBuf::from(format!("/src/{show}/{name}")),
                rel_path: format!("{show}/{name}"),
                file_name: name,
                size_bytes: 1024,
                parsed_title: Some(show.to_string()),
                title_source: TitleSource::Filename,
                season: None,
                episode: Some(episode),
                year: None,
                group: None,
                quality_label: "WEB-1080p".into(),
                selected: true,
                unticked_for: None,
                episode_count: 1,
                special: false,
                special_by_place: false,
                source_episode: None,
            }
        }
        fn group(show: &str, files: i32, candidates: Vec<AnimeEntry>) -> SeriesGroup {
            SeriesGroup {
                key: show.to_lowercase(),
                parsed_title: show.to_string(),
                season: None,
                tmdb_season: None,
                year: None,
                query: show.to_string(),
                files: (1..=files).map(|n| file(show, n)).collect(),
                pick: (!candidates.is_empty()).then_some(0),
                candidates,
                picked_by_hand: false,
                low_confidence: false,
                search_error: None,
                skipped: false,
                existing: None,
                resolved_by_id: false,
                mapping_note: None,
                search_results: Vec::new(),
                monitor: DEFAULT_MONITOR.to_string(),
            }
        }

        let mut s = ImportSession::new(
            session::mint_id(),
            PathBuf::from("/src"),
            ImportMode::Hardlink,
            false,
            false,
        );
        s.status = SessionStatus::Ready;
        s.stats.files = 4;
        s.groups = vec![
            group(
                "Alpha",
                2,
                vec![entry(100, "Alpha"), entry(101, "Alpha Returns")],
            ),
            group("Beta", 1, vec![entry(200, "Beta")]),
            group("Gamma", 1, Vec::new()),
        ];
        s
    }
}

#[cfg(feature = "browser-e2e")]
pub use e2e::build as e2e_browser_app;
#[cfg(feature = "browser-e2e")]
pub use e2e::episode_series as e2e_episode_series;
#[cfg(feature = "browser-e2e")]
pub use e2e::import_review_session as e2e_import_review_session;

/// Turn the Sonarr shim on, with `api_key` as its key. The rest of the
/// saved config stays.
pub async fn seed_sonarr_enabled(db: &SqlitePool, api_key: &str) {
    let saved = crate::models::config::get_config(db).await.unwrap();
    let cfg = crate::models::config::Config {
        sonarr_enabled: true,
        sonarr_api_key: api_key.to_string(),
        ..saved.unwrap_or_default()
    };
    crate::models::config::save_config(db, &cfg)
        .await
        .expect("persist Sonarr-enabled config");
}

/// [`seed_sonarr_enabled`] for the Radarr shim.
pub async fn seed_radarr_enabled(db: &SqlitePool, api_key: &str) {
    let saved = crate::models::config::get_config(db).await.unwrap();
    let cfg = crate::models::config::Config {
        radarr_enabled: true,
        radarr_api_key: api_key.to_string(),
        ..saved.unwrap_or_default()
    };
    crate::models::config::save_config(db, &cfg)
        .await
        .expect("persist Radarr-enabled config");
}

/// Save a default config with `api_key` as the autobrr key. An empty key
/// turns the webhook off (503).
pub async fn seed_autobrr_enabled(db: &SqlitePool, api_key: &str) {
    let cfg = crate::models::config::Config {
        autobrr_api_key: api_key.to_string(),
        ..crate::models::config::Config::default()
    };
    crate::models::config::save_config(db, &cfg)
        .await
        .expect("persist autobrr-enabled config");
}

/// A router with the autobrr webhook route alone.
pub fn autobrr_webhook_router(state: AppState) -> Router {
    Router::new()
        .route(
            "/api/webhook/autobrr",
            axum::routing::post(crate::handlers::webhook::autobrr::webhook_autobrr),
        )
        .with_state(state)
}

/// The Sonarr shim, behind the real `require_api_key`.
pub fn sonarr_router(state: AppState) -> Router {
    with_test_peer(handlers::sonarr_compat::routes(state.clone()).with_state(state))
}

/// The Radarr shim, under its `/radarr` prefix.
pub fn radarr_router(state: AppState) -> Router {
    with_test_peer(handlers::radarr_compat::routes(state.clone()).with_state(state))
}

/// Ask a shim as one of the tools does: the answer's status, headers and
/// body (`Null` when it isn't JSON).
pub async fn ask_shim(
    app: &Router,
    key: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (
    axum::http::StatusCode,
    axum::http::HeaderMap,
    serde_json::Value,
) {
    use tower::ServiceExt;
    let mut request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("x-api-key", key);
    if body.is_some() {
        request = request.header("content-type", "application/json");
    }
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let request = request.body(axum::body::Body::from(body)).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (head, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (head.status, head.headers, json)
}

/// Give a test router its own client address, as the real server's TCP
/// peer. The wrong-API-key throttle (`handlers::auth::api_key_throttled`)
/// counts failures per client in a process-wide map, and with no peer
/// every request is one client: under plain `cargo test` (one process)
/// the 401 tests would fill that bucket and later shim tests answer 429.
/// Clones of one router share the address.
fn with_test_peer(router: Router) -> Router {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    // 10.0.0.0/8 by test number; the port is not part of the bucket.
    let ip = Ipv4Addr::from(0x0A00_0000 | (n & 0x00FF_FFFF));
    router.layer(axum::Extension(axum::extract::ConnectInfo(
        SocketAddr::from((ip, 40000)),
    )))
}
