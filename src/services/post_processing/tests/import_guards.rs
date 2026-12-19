//! What an import refuses, and what it leaves alone (bug hunt
//! 2026-12-17). Each test drives `run_once` over a real temp
//! filesystem with only the download client mocked, like
//! `batch_import_live.rs`:
//!
//!   * a misgrab is never imported, whoever stamped the verdict and
//!     whenever;
//!   * an empty file list is walked for a usenet client only;
//!   * a batch import leaves the grab's episode list as it was, and an
//!     upgrade removes an old download only when it replaced all of it;
//!   * a special that failed to import keeps the download;
//!   * an automatic grab does not replace a file it is no upgrade over;
//!   * a decision is never made on a stale client listing or row.

use crate::models::download_clients::{DownloadClientForm, insert as insert_dc};
use crate::models::grabbed_torrents;
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use crate::services::post_processing;
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::POST_PROC_TEST_SERIALIZER;
use super::run_once::{
    ImportFixture, install_pool, seed_import_fixture, state_and_reason, write_sources,
};

/// A client whose answers a test scripts: the items it lists (changed
/// between calls through `set_items`), a file list per hash, and what
/// happens while it answers, so a test can let "something else" write
/// to the database between the pass reading its grabs and acting on
/// one, as the misgrab sweep or a second request does in production.
pub(super) struct ScriptedClient {
    items: Mutex<Vec<DownloadItem>>,
    files: HashMap<String, Vec<DownloadFile>>,
    deleted: Mutex<Vec<String>>,
    lists: Mutex<u32>,
    protocol: &'static str,
    db: Option<sqlx::SqlitePool>,
    /// Run after the first `list_scoped` has its answer.
    after_first_list: Option<String>,
    /// Run when a file list is asked for.
    on_get_files: Option<String>,
    /// How long a file list takes to come back.
    files_delay: Duration,
    /// When set, the first delete says it has been asked for and answers
    /// once it is let go.
    hold_first_delete: Mutex<Option<Held>>,
}

#[derive(Clone, Default)]
struct Held {
    asked: Arc<tokio::sync::Notify>,
    go: Arc<tokio::sync::Notify>,
}

impl ScriptedClient {
    pub(super) fn new(items: Vec<DownloadItem>) -> Self {
        Self {
            items: Mutex::new(items),
            files: HashMap::new(),
            deleted: Mutex::new(Vec::new()),
            lists: Mutex::new(0),
            protocol: "torrent",
            db: None,
            after_first_list: None,
            on_get_files: None,
            files_delay: Duration::ZERO,
            hold_first_delete: Mutex::new(None),
        }
    }

    pub(super) fn with_files(mut self, hash: &str, names: &[&str]) -> Self {
        self.files.insert(
            hash.to_string(),
            names.iter().map(|name| done_file(name)).collect(),
        );
        self
    }

    pub(super) fn deleted(&self) -> Vec<String> {
        self.deleted.lock().unwrap().clone()
    }

    async fn run(&self, sql: &Option<String>) {
        if let (Some(db), Some(sql)) = (&self.db, sql) {
            sqlx::query(sqlx::AssertSqlSafe(sql.clone()))
                .execute(db)
                .await
                .expect("scripted statement");
        }
    }
}

#[async_trait]
impl DownloadClient for ScriptedClient {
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
        let items = self.items.lock().unwrap().clone();
        let first = {
            let mut lists = self.lists.lock().unwrap();
            *lists += 1;
            *lists == 1
        };
        if first {
            self.run(&self.after_first_list).await;
        }
        Ok(items)
    }
    async fn get_files(&self, hash: &str) -> Result<Vec<DownloadFile>, String> {
        self.run(&self.on_get_files).await;
        if !self.files_delay.is_zero() {
            tokio::time::sleep(self.files_delay).await;
        }
        Ok(self.files.get(hash).cloned().unwrap_or_default())
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
        self.deleted.lock().unwrap().push(hash.to_string());
        let held = self.hold_first_delete.lock().unwrap().take();
        if let Some(held) = held {
            held.asked.notify_one();
            held.go.notified().await;
        }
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
        self.protocol
    }
}

pub(super) fn done_file(name: &str) -> DownloadFile {
    DownloadFile {
        name: name.to_string(),
        size: 13,
        progress: 1.0,
        wanted: true,
    }
}

pub(super) fn seeding(hash: &str, save_path: &Path) -> DownloadItem {
    DownloadItem {
        hash: hash.to_string(),
        name: format!("torrent-{hash}"),
        size: 13,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".to_string(),
        category: "anime".to_string(),
        eta: 0,
        save_path: save_path.to_string_lossy().into_owned(),
        content_path: String::new(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    }
}

/// The `.mkv` names under `<media root>/Show Title/Season 01`, sorted.
pub(super) fn landed(fx: &ImportFixture) -> Vec<String> {
    let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
    let mut names: Vec<String> = std::fs::read_dir(season_dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".mkv"))
        .collect();
    names.sort();
    names
}

/// The cached AniList detail the import-time auto-expand retry and the
/// misgrab verdict read for the fixture's series.
pub(super) async fn cache_detail(fx: &ImportFixture, episodes: i32) {
    let detail = crate::services::anilist::AnimeDetail {
        is_adult: false,
        id: 1,
        id_mal: None,
        title_romaji: "Show Title".to_string(),
        title_english: "Show Title".to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        banner_url: String::new(),
        format: "TV".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(episodes),
        duration: Some(24),
        season: String::new(),
        season_year: Some(2020),
        end_year: Some(2020),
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
    crate::models::metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
        .await
        .expect("cache the series detail");
}

async fn verification(fx: &ImportFixture) -> Option<String> {
    grabbed_torrents::get_verification(&fx.db, fx.grab_id).await
}

// ── A misgrab is never imported ──────────────────────────────────────

/// The misgrab sweep ticks at the same moment as post-processing. It
/// stamped a grab `misgrab` after the pass had read its pending list
/// (which leaves misgrabs out), and the pass went on and imported it:
/// the import judged only a grab nobody had judged.
#[tokio::test]
async fn a_grab_stamped_misgrab_after_the_pass_began_is_not_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[X] Another Show Entirely - 01.mkv"];
    let fx = seed_import_fixture("misgrabrace", "[G] Show Title - 01", &[1], false, &files).await;
    write_sources(&fx, &files);
    let mut client = ScriptedClient::new(vec![seeding("misgrabrace", &fx.source_dir)])
        .with_files("misgrabrace", &files);
    client.db = Some(fx.db.clone());
    client.after_first_list = Some(format!(
        "UPDATE grabbed_torrents SET verification = 'misgrab' WHERE id = {}",
        fx.grab_id
    ));
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(landed(&fx), Vec::<String>::new(), "a misgrab was imported");
}

/// A finished pack nobody had judged yet. The import's own auto-expand
/// retry judged it a misgrab, wrote no route, and the import then
/// filed the other show's episodes under this one.
#[tokio::test]
async fn a_pack_judged_a_misgrab_during_its_own_import_is_not_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[X] Grisaia Phantom Trigger - 07 (BD 1080p).mkv",
        "[X] Grisaia Phantom Trigger - 08 (BD 1080p).mkv",
    ];
    let fx = seed_import_fixture(
        "misgrabpack",
        "[X] Show Title (BD 1080p) Batch",
        &[7, 8],
        true,
        &files,
    )
    .await;
    cache_detail(&fx, 12).await;
    write_sources(&fx, &files);
    assert_eq!(verification(&fx).await, None);

    post_processing::run_once(&fx.state).await;

    assert_eq!(verification(&fx).await.as_deref(), Some("misgrab"));
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(landed(&fx), Vec::<String>::new(), "a misgrab was imported");
}

// ── A batch import and the grab's episode list ───────────────────────

/// An imported grab of the fixture's series that an earlier pass left
/// behind: `episodes` is what its row claims, whatever it really held.
pub(super) async fn seed_imported_grab(
    fx: &ImportFixture,
    hash: &str,
    title: &str,
    episodes: &[i32],
    import_mode: &str,
) -> i64 {
    let id = grabbed_torrents::record_grab(
        &fx.db,
        hash,
        title,
        fx.series_id,
        episodes,
        episodes.len() > 1,
    )
    .await
    .unwrap()
    .unwrap();
    grabbed_torrents::set_download_client(&fx.db, id, Some(1))
        .await
        .unwrap();
    grabbed_torrents::mark_imported(&fx.db, id).await.unwrap();
    grabbed_torrents::stamp_import_mode(&fx.db, id, import_mode)
        .await
        .unwrap();
    id
}

/// Puts a file for `episode` in the fixture's season folder, as an
/// earlier import would have named it.
pub(super) fn write_library_episode(fx: &ImportFixture, episode: i32) -> std::path::PathBuf {
    let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
    std::fs::create_dir_all(&season_dir).unwrap();
    let path = season_dir.join(format!("Show Title - S01E{episode:02}.mkv"));
    std::fs::write(&path, OLD_BODY).unwrap();
    path
}

/// What each `.mkv` in the season folder holds, in name order.
/// `write_sources` writes "video content"; `write_library_episode`
/// writes something else.
pub(super) fn library_bodies(fx: &ImportFixture) -> Vec<String> {
    let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
    landed(fx)
        .iter()
        .map(|name| std::fs::read_to_string(season_dir.join(name)).unwrap())
        .collect()
}

pub(super) const OLD_BODY: &str = "the file an earlier import left";

pub(super) async fn grab_state(fx: &ImportFixture, id: i64) -> String {
    state_and_reason(&fx.db, id).await.0
}

/// Runs one pass with a client that lists the fixture's own download
/// and records what is deleted from it.
pub(super) async fn run_recording_deletes(
    fx: &ImportFixture,
    hash: &str,
    files: &[&str],
) -> Vec<String> {
    let client =
        Arc::new(ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]).with_files(hash, files));
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&fx.state).await;
    client.deleted()
}

/// The import-time auto-expand retry handed the series' whole episode
/// range in as what the grab covers, and the range was written back to
/// the grab's row: a pack of episodes 3 to 6 came out of its import
/// claiming all twelve.
#[tokio::test]
async fn a_batch_import_leaves_the_grabs_episode_list_as_it_was() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - 03.mkv",
        "[G] Show Title - 04.mkv",
        "[G] Show Title - 05.mkv",
        "[G] Show Title - 06.mkv",
    ];
    let fx = seed_import_fixture(
        "packlist",
        "[G] Show Title - 03 ~ 06 [1080p]",
        &[3, 4, 5, 6],
        true,
        &files,
    )
    .await;
    cache_detail(&fx, 12).await;
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 4);
    let grab = grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grab.episode_numbers, vec![3, 4, 5, 6]);
    let for_episode_1 = grabbed_torrents::find_imported_for_episode(&fx.db, fx.series_id, 1)
        .await
        .unwrap();
    assert!(
        for_episode_1.is_empty(),
        "the pack never held episode 1: {for_episode_1:?}"
    );
}

/// A pack that waits (its files are not where Ryokan can see them yet)
/// ran the whole auto-expand retry again on every tick.
#[tokio::test]
async fn a_pack_that_waits_does_not_run_auto_expand() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 03.mkv", "[G] Show Title - 04.mkv"];
    let fx = seed_import_fixture(
        "packwaits",
        "[G] Show Title - 03 ~ 04 [1080p]",
        &[3, 4],
        true,
        &files,
    )
    .await;
    cache_detail(&fx, 12).await;

    post_processing::run_once(&fx.state).await;
    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    let ran: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Auto-expand:%'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert_eq!(ran, 0, "the retry ran for a pack that could not import");
}

async fn count_logs(fx: &ImportFixture, like: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE ?")
        .bind(like)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

/// A pack whose every file is left where it is (a later season's tags,
/// grabbed for a series that can only be a first season) waits from the
/// end of the import, past the retry. No sibling was found, so no route
/// said the retry had run, and it ran again on every pass for as long
/// as the grab waited: a provider request, a rewrite of the grab's
/// list and two log rows a minute.
#[tokio::test]
async fn a_pack_left_whole_does_not_run_auto_expand_on_every_pass() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[Judas] Show Title - S02E01.mkv",
        "[Judas] Show Title - S02E02.mkv",
    ];
    let fx = seed_import_fixture(
        "leftwhole",
        "[Judas] Show Title (Season 2)",
        &[1, 2],
        true,
        &files,
    )
    .await;
    sqlx::query("UPDATE series SET cumulative_offset_known = 1 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);
    cache_detail(&fx, 12).await;

    for _ in 0..3 {
        post_processing::run_once(&fx.state).await;
    }

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending", "it waits");
    assert_eq!(landed(&fx), Vec::<String>::new());
    assert_eq!(
        count_logs(&fx, "Auto-expand: finished batch%").await,
        1,
        "the retry runs once for a grab that waits, not once a pass"
    );
    assert_eq!(
        count_logs(&fx, "Skipping '%later season%").await,
        2,
        "each file is named once"
    );
}

/// Two more ways into the same wait, each of which wrote a row for
/// every file on every pass: a series folder that cannot be made, and
/// a pack of nothing but extras.
#[tokio::test]
async fn a_pack_that_waits_names_each_file_once() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01.mkv", "[G] Show Title - 02.mkv"];
    let fx = seed_import_fixture("nofolder", "[G] Show Title 01-02", &[1, 2], true, &files).await;
    write_sources(&fx, &files);
    cache_detail(&fx, 12).await;
    // Something that is no folder sits where the series' folder goes.
    std::fs::write(fx.media_root.path().join("Show Title"), b"not a folder").unwrap();

    for _ in 0..3 {
        post_processing::run_once(&fx.state).await;
    }

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending", "it waits");
    assert_eq!(count_logs(&fx, "Failed to load series context%").await, 2);
    assert_eq!(count_logs(&fx, "Auto-expand: finished batch%").await, 1);

    let extras = ["[G] Show Title - NCOP1.mkv", "[G] Show Title - NCED1.mkv"];
    let fx = seed_import_fixture("allextras", "[G] Show Title Extras", &[1], true, &extras).await;
    write_sources(&fx, &extras);

    for _ in 0..3 {
        post_processing::run_once(&fx.state).await;
    }

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending", "it waits");
    assert_eq!(count_logs(&fx, "Could not parse episode number%").await, 2);
}

// ── What an upgrade removes from the client ──────────────────────────

/// A database from before the fix holds packs whose rows claim every
/// episode of their series. Upgrading episode 1, which such a pack
/// never held, removed the pack from the client with its data.
#[tokio::test]
async fn an_upgrade_keeps_a_pack_whose_other_episodes_it_did_not_replace() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (1080p).mkv"];
    let fx = seed_import_fixture(
        "newsingle",
        "[New] Show Title - 01 (1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    let everything: Vec<i32> = (1..=12).collect();
    let pack = seed_imported_grab(
        &fx,
        "oldpack",
        "[Old] Show Title - 03 ~ 06 [1080p]",
        &everything,
        "hardlink",
    )
    .await;
    write_library_episode(&fx, 1);

    let deleted = run_recording_deletes(&fx, "newsingle", &files).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(
        library_bodies(&fx),
        vec!["video content"],
        "episode 1 was replaced"
    );
    assert_eq!(
        deleted,
        Vec::<String>::new(),
        "the pack still holds other episodes"
    );
    assert_eq!(grab_state(&fx, pack).await, "imported");
}

/// The ordinary upgrade: the old download held that one episode, so it
/// leaves the client and its row says what replaced it.
#[tokio::test]
async fn an_upgrade_removes_the_download_it_replaced_whole() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (1080p).mkv"];
    let fx = seed_import_fixture(
        "newwhole",
        "[New] Show Title - 01 (1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    let old = seed_imported_grab(&fx, "oldsingle", "[Old] Show Title - 01", &[1], "hardlink").await;
    write_library_episode(&fx, 1);

    let deleted = run_recording_deletes(&fx, "newwhole", &files).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(deleted, vec!["oldsingle".to_string()]);
    assert_eq!(grab_state(&fx, old).await, "replaced");
}

/// The old download had left its client and Ryokan had written that
/// down. The upgrade still asked the client to delete its hash, with
/// its data: whatever sat there under that hash by then (the same
/// torrent, added again by hand under another category) went.
#[tokio::test]
async fn an_upgrade_does_not_ask_for_a_download_that_had_left_the_client() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (1080p).mkv"];
    let fx = seed_import_fixture(
        "newoverold",
        "[New] Show Title - 01 (1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    let old =
        seed_imported_grab(&fx, "oldandgone", "[Old] Show Title - 01", &[1], "hardlink").await;
    grabbed_torrents::stamp_client_removed(&fx.db, old)
        .await
        .unwrap();
    write_library_episode(&fx, 1);

    let deleted = run_recording_deletes(&fx, "newoverold", &files).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(library_bodies(&fx), vec!["video content"]);
    assert_eq!(
        deleted,
        Vec::<String>::new(),
        "a hash Ryokan had seen leave the client was deleted from it"
    );
    assert_eq!(
        grab_state(&fx, old).await,
        "replaced",
        "the old grab is still the one this import replaced"
    );
}

/// A pack whose import was partial still holds a file that is nowhere
/// else. A later pack covering both of its episodes replaced the one
/// that had landed, and the old download went with its unimported file.
#[tokio::test]
async fn an_upgrade_never_removes_a_partly_imported_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 04.mkv", "[New] Show Title - 05.mkv"];
    let fx = seed_import_fixture(
        "newpair",
        "[New] Show Title - 04 ~ 05 [1080p]",
        &[4, 5],
        true,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    let partial = seed_imported_grab(
        &fx,
        "oldpartial",
        "[Old] Show Title - 04 ~ 05",
        &[4, 5],
        "partial",
    )
    .await;
    write_library_episode(&fx, 4);

    let deleted = run_recording_deletes(&fx, "newpair", &files).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 2);
    assert_eq!(
        deleted,
        Vec::<String>::new(),
        "episode 5 of the old pack was never imported"
    );
    assert_eq!(grab_state(&fx, partial).await, "imported");
}

// ── The folder walk is for a usenet job ──────────────────────────────

/// A client that lists the fixture's download and has no file list
/// for it: SABnzbd once a job is in its history, or qBittorrent for a
/// torrent it no longer holds (its 404 reads as no files).
async fn run_with_no_file_list(fx: &ImportFixture, hash: &str, protocol: &'static str) {
    let mut client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]);
    client.protocol = protocol;
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;
    post_processing::run_once(&fx.state).await;
}

/// The torrent was removed between the pass listing the client and
/// asking for its files (the misgrab sweep, the user, the seed
/// cleanup). The empty file list was read as "a SABnzbd job, walk the
/// folder", and a single-file torrent's folder is the client's whole
/// download folder: every other download's videos were lined up for
/// import into this grab's series.
#[tokio::test]
async fn a_torrent_with_no_file_list_never_walks_the_download_folder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("gonetorrent", "[G] Show Title - 01", &[1], false, &[]).await;
    // Another download's file, in the folder both share.
    write_sources(&fx, &["[G] Some Other Show - 01.mkv"]);

    run_with_no_file_list(&fx, "gonetorrent", "torrent").await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    assert_eq!(
        landed(&fx),
        Vec::<String>::new(),
        "another download's file was imported"
    );
}

/// The walk it was written for still runs: a finished SABnzbd job has
/// no file list, and its save path is the job's own folder.
#[tokio::test]
async fn a_usenet_job_with_no_file_list_is_imported_from_its_folder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("SABnzbd_nzo_walk", "[G] Show Title - 01", &[1], false, &[]).await;
    write_sources(&fx, &["[G] Show Title - 01.mkv"]);

    run_with_no_file_list(&fx, "SABnzbd_nzo_walk", "usenet").await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 1);
}

/// A SABnzbd job whose folder is the complete folder every job shares:
/// the walk lists other jobs' videos too. They are strangers to the
/// grab and were skipped, but when they read as a run past this series'
/// last episode they were first counted as files the grab left behind,
/// which made its import partial: the job was never removed from
/// SABnzbd.
#[tokio::test]
async fn other_jobs_files_in_a_shared_usenet_folder_are_not_left_behind_by_the_grab() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let hash = "SABnzbd_nzo_shared";
    let fx = seed_import_fixture(hash, "[G] Show Title - 01", &[1], false, &[]).await;
    sqlx::query("UPDATE series SET episodes = 12 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    // This job's file, and four of another job's in the same folder.
    write_sources(
        &fx,
        &[
            "[G] Show Title - 01.mkv",
            "[X] Long Runner - 20.mkv",
            "[X] Long Runner - 21.mkv",
            "[X] Long Runner - 22.mkv",
            "[X] Long Runner - 23.mkv",
        ],
    );
    let mut client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]);
    client.protocol = "usenet";
    let client = Arc::new(client);
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(
        landed(&fx),
        vec!["Show Title - S01E01.mkv".to_string()],
        "its own file landed, no stranger did"
    );
    assert_eq!(
        grabbed_torrents::import_mode(&fx.db, fx.grab_id)
            .await
            .as_deref(),
        Some("hardlink"),
        "other jobs' files counted as files this grab left behind"
    );
    assert_eq!(
        client.deleted(),
        vec![hash.to_string()],
        "a finished usenet job leaves the client after its import"
    );
}

/// With post-processing off nothing is imported, but a finished
/// download's source files are still written on its row so a later
/// delete can clear a SABnzbd job's folder. For a torrent with no
/// content path that walk started at the shared download folder and
/// wrote every other download's videos on the row as this grab's own,
/// for a later episode delete to unlink.
#[tokio::test]
async fn a_torrent_never_has_the_download_folder_stamped_as_its_sources() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("offtorrent", "[G] Show Title - 01", &[1], false, &[]).await;
    sqlx::query("UPDATE config SET post_processing_enabled = 0 WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &["[G] Some Other Show - 01.mkv"]);

    run_with_no_file_list(&fx, "offtorrent", "torrent").await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(
        grabbed_torrents::get_imported_source_paths(&fx.db, fx.grab_id).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn a_usenet_job_still_has_its_folder_stamped_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("SABnzbd_nzo_off", "[G] Show Title - 01", &[1], false, &[]).await;
    sqlx::query("UPDATE config SET post_processing_enabled = 0 WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &["[G] Show Title - 01.mkv"]);

    run_with_no_file_list(&fx, "SABnzbd_nzo_off", "usenet").await;

    assert_eq!(
        grabbed_torrents::get_imported_source_paths(&fx.db, fx.grab_id)
            .await
            .len(),
        1
    );
}

// ── A special that failed to import ──────────────────────────────────

/// A pack of an episode and an OVA in move mode. The episode landed,
/// the OVA could not be written (here the Specials folder's name is
/// taken by a file), and the import was still counted as whole: the
/// client was told to delete the torrent with its files, the OVA's
/// only copy among them.
#[tokio::test]
async fn a_failed_special_keeps_the_download_in_the_client() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - 03 (BD 1080p).mkv",
        "[G] Show Title - OVA 01 (BD 1080p).mkv",
    ];
    let fx = seed_import_fixture(
        "failedspecial",
        "[G] Show Title (03 + OVA) (BD 1080p)",
        &[3],
        true,
        &files,
    )
    .await;
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query("UPDATE config SET post_processing_mode = 'move' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);
    let series_dir = fx.media_root.path().join("Show Title");
    std::fs::create_dir_all(&series_dir).unwrap();
    std::fs::write(series_dir.join("Specials"), b"not a folder").unwrap();

    let deleted = run_recording_deletes(&fx, "failedspecial", &files).await;

    assert_eq!(landed(&fx).len(), 1, "the episode itself imported");
    assert!(
        fx.source_dir.join(files[1]).exists(),
        "the OVA is still in the download folder"
    );
    assert_eq!(
        deleted,
        Vec::<String>::new(),
        "the torrent still holds the OVA"
    );
    let import_mode = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
    assert_eq!(import_mode.as_deref(), Some("partial"));
    // It said "0 episode(s) failed".
    let (said, detail): (String, String) = sqlx::query_as(
        "SELECT message, detail FROM logs WHERE level = 'error' AND message LIKE 'Partial import%'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert!(said.ends_with(": 1 special(s) failed"), "{said}");
    assert!(detail.contains(files[1]), "{detail}");
}

// ── An automatic grab replaces a file only as an upgrade ─────────────

const BD_TITLE: &str = "[Old] Show Title - 01 (BD 1080p)";
const WEB_480_TITLE: &str = "[New] Show Title - 01 (480p WEB-DL)";

/// The fixture's download is a 480p web release of episode 1, and the
/// library already holds a BluRay 1080p file for it, tagged as its own
/// import left it. `automatic` says who chose the 480p release.
async fn worse_release_over_a_better_file(hash: &str, automatic: bool) -> (ImportFixture, i64) {
    let files = ["[New] Show Title - 01 (480p WEB-DL).mkv"];
    let fx = seed_import_fixture(hash, WEB_480_TITLE, &[1], false, &files).await;
    write_sources(&fx, &files);
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    if automatic {
        grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
            .await
            .unwrap();
    }
    let old = seed_imported_grab(&fx, "oldbd", BD_TITLE, &[1], "hardlink").await;
    write_library_episode(&fx, 1);
    let bd = crate::services::source::classify_release_sync(BD_TITLE, None);
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &bd,
        BD_TITLE,
        "Old",
        13,
        false,
    )
    .await
    .unwrap();
    crate::models::episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();
    (fx, old)
}

pub(super) async fn tag_of_episode_1(fx: &ImportFixture) -> (String, String, String) {
    sqlx::query_as(
        "SELECT state, quality_tag, release_title FROM episode_quality_tags \
         WHERE series_id = ? AND episode_number = 1",
    )
    .bind(fx.series_id)
    .fetch_one(&fx.db)
    .await
    .unwrap()
}

/// Nothing compared qualities at import: whatever finished last took
/// the episode. A 480p release an automatic path had grabbed (autobrr
/// judges nothing, and a second grab can be in flight when a better
/// one lands) replaced a BluRay file and had its torrent deleted.
#[tokio::test]
async fn an_automatic_grab_does_not_replace_a_better_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, old) = worse_release_over_a_better_file("autoworse", true).await;

    let deleted = run_recording_deletes(
        &fx,
        "autoworse",
        &["[New] Show Title - 01 (480p WEB-DL).mkv"],
    )
    .await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY], "the BluRay file stays");
    assert_eq!(deleted, Vec::<String>::new());
    assert_eq!(grab_state(&fx, old).await, "imported");
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed", "the refused grab does not retry");
    assert_eq!(reason, post_processing::NOT_AN_UPGRADE_REASON);
    assert!(
        fx.source_dir
            .join("[New] Show Title - 01 (480p WEB-DL).mkv")
            .exists(),
        "the refused download is still in the download folder"
    );
    let (tag_state, quality, release) = tag_of_episode_1(&fx).await;
    assert_eq!(
        (tag_state.as_str(), release.as_str()),
        ("completed", BD_TITLE),
        "the row still describes the file on disk ({quality})"
    );
    let warned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message LIKE 'Import refused for%'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(warned, 1);
}

/// The refused grab had taken the episode's tag row over when it was
/// grabbed. Failing it gives the file its row back, and the import used
/// to delete that row and guess a new one from the file name.
#[tokio::test]
async fn a_refused_grab_leaves_the_tag_it_gave_back_alone() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _old) = worse_release_over_a_better_file("autotag", true).await;
    sqlx::query("UPDATE episode_quality_tags SET classification_confidence = 0.123")
        .execute(&fx.db)
        .await
        .unwrap();
    let web = crate::services::source::classify_release_sync(WEB_480_TITLE, None);
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &web,
        WEB_480_TITLE,
        "New",
        13,
        false,
    )
    .await
    .unwrap();

    run_recording_deletes(&fx, "autotag", &["[New] Show Title - 01 (480p WEB-DL).mkv"]).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);
    let (state, _, release) = tag_of_episode_1(&fx).await;
    assert_eq!((state.as_str(), release.as_str()), ("completed", BD_TITLE));
    let confidence: f64 =
        sqlx::query_scalar("SELECT classification_confidence FROM episode_quality_tags")
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert!((confidence - 0.123).abs() < 1e-6, "{confidence}");
}

/// A release a person picked from a list is their decision, lower
/// quality or not: it lands as it always did.
#[tokio::test]
async fn a_release_picked_by_hand_replaces_a_better_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, old) = worse_release_over_a_better_file("handworse", false).await;

    let deleted = run_recording_deletes(
        &fx,
        "handworse",
        &["[New] Show Title - 01 (480p WEB-DL).mkv"],
    )
    .await;

    assert_eq!(library_bodies(&fx), vec!["video content"]);
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(deleted, vec!["oldbd".to_string()]);
    assert_eq!(grab_state(&fx, old).await, "replaced");
}

/// A pinned episode is never replaced by an automatic grab, whatever
/// its quality.
#[tokio::test]
async fn an_automatic_grab_does_not_replace_a_pinned_episode() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (BD 1080p).mkv"];
    let title = "[New] Show Title - 01 (BD 1080p)";
    let fx = seed_import_fixture("autopinned", title, &[1], false, &files).await;
    write_sources(&fx, &files);
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    write_library_episode(&fx, 1);
    crate::models::episode_tags::set_manual_override(
        &fx.db,
        fx.series_id,
        1,
        "web",
        "720p",
        false,
        false,
        "",
    )
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY], "the pinned file stays");
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed");
    assert_eq!(reason, post_processing::NOT_AN_UPGRADE_REASON);
}

/// The ordinary automatic upgrade still lands. Its own grab-time write
/// has replaced the episode's tag row by then, so the file on disk is
/// judged from the release it came from, read off the grab history.
#[tokio::test]
async fn an_automatic_upgrade_still_replaces_the_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (BD 1080p).mkv"];
    let new_title = "[New] Show Title - 01 (BD 1080p)";
    let old_title = "[Old] Show Title - 01 (720p WEB-DL)";
    let fx = seed_import_fixture("autobetter", new_title, &[1], false, &files).await;
    write_sources(&fx, &files);
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    let old = seed_imported_grab(&fx, "oldweb", old_title, &[1], "hardlink").await;
    write_library_episode(&fx, 1);
    // The earlier import's rows, then the new grab's, which takes the
    // tag row over as every grab path does.
    let web = crate::services::source::classify_release_sync(old_title, None);
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &web,
        old_title,
        "Old",
        13,
        false,
    )
    .await
    .unwrap();
    crate::models::episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();
    crate::models::episode_tags::mark_grab_history_completed(
        &fx.db,
        fx.series_id,
        1,
        "Show Title - S01E01.mkv",
        13,
    )
    .await
    .unwrap();
    fx.seed_grab_tags(new_title, &[1]).await;

    let deleted = run_recording_deletes(&fx, "autobetter", &files).await;

    assert_eq!(library_bodies(&fx), vec!["video content"]);
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(deleted, vec!["oldweb".to_string()]);
    assert_eq!(grab_state(&fx, old).await, "replaced");
}

/// Part of an automatic pack is no upgrade: those files are left out,
/// the rest lands, and the download is kept as any partial import is.
#[tokio::test]
async fn an_automatic_pack_lands_only_the_episodes_it_improves() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[New] Show Title - 01 (480p WEB-DL).mkv",
        "[New] Show Title - 02 (480p WEB-DL).mkv",
    ];
    let title = "[New] Show Title - 01 ~ 02 (480p WEB-DL)";
    let fx = seed_import_fixture("autopack", title, &[1, 2], true, &files).await;
    write_sources(&fx, &files);
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    write_library_episode(&fx, 1);
    let bd = crate::services::source::classify_release_sync(BD_TITLE, None);
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &bd,
        BD_TITLE,
        "Old",
        13,
        false,
    )
    .await
    .unwrap();
    crate::models::episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();

    let deleted = run_recording_deletes(&fx, "autopack", &files).await;

    assert_eq!(
        library_bodies(&fx),
        vec![OLD_BODY, "video content"],
        "episode 1 keeps its BluRay file, episode 2 lands"
    );
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(
        grabbed_torrents::import_mode(&fx.db, fx.grab_id)
            .await
            .as_deref(),
        Some("partial")
    );
    assert_eq!(deleted, Vec::<String>::new());
}

/// The import tells the two kinds of grab apart by a mark the grab
/// path leaves. Every path where Ryokan picks the release has to leave
/// it, and no path where a person picks one may. The mark is written
/// with the row (`GrabAhead::automatic`), never stamped once the client
/// has answered: a row whose process died in between came back as a
/// release a person picked.
#[test]
fn every_automatic_grab_path_marks_its_grab() {
    let read = |rel: &str| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    };
    for (automatic, mark) in [
        ("src/services/rss/mod.rs", "automatic: true,"),
        ("src/services/upgrade.rs", "automatic: true,"),
        ("src/handlers/webhook/autobrr.rs", "automatic: true,"),
        (
            "src/handlers/library/search/auto_search.rs",
            "let automatic = asked == nyaa::Asked::Automatically || upgrades.ryokans_pick;",
        ),
    ] {
        let source = read(automatic);
        assert!(
            source.contains(mark),
            "{automatic} grabs on its own and does not say so on the row it writes ahead"
        );
        assert!(
            !source.contains("mark_automatic("),
            "{automatic} stamps the mark after the client answered"
        );
    }
    for by_hand in [
        "src/handlers/library/search/grab.rs",
        "src/handlers/library/search/interactive.rs",
        "src/handlers/library/misgrabs.rs",
        "src/handlers/search.rs",
        "src/services/grab_commit.rs",
    ] {
        let source = read(by_hand);
        assert!(
            !source.contains("mark_automatic(") && !source.contains("automatic: true"),
            "{by_hand} records a release a person picked"
        );
    }
}

/// An automatic grab's row says so from the moment it is written. RSS
/// sent a release for a missing episode and Ryokan stopped before the
/// client's answer; the row the reconcile then imported read as a
/// release a person picked, and replaced a file that had arrived and
/// been pinned in the meantime.
#[tokio::test]
async fn an_automatic_grab_cut_off_before_the_clients_answer_keeps_a_pin() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let hash = "aaaabbbbccccddddeeeeffff1111222233334444";
    let title = "[G] Show Title - 01 (BD 1080p)";
    let files = ["[G] Show Title - 01 (BD 1080p).mkv"];
    let fx = seed_import_fixture(hash, title, &[1], false, &files).await;
    write_sources(&fx, &files);
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&fx.db)
        .await
        .unwrap();
    let ahead = grabbed_torrents::AheadGrab::write(
        &fx.db,
        grabbed_torrents::GrabAhead {
            hash,
            torrent_name: title,
            series_id: fx.series_id,
            is_batch: false,
            download_client_id: Some(1),
            source_url: "magnet:?xt=urn:btih:aaaabbbbccccddddeeeeffff1111222233334444",
            automatic: true,
        },
    )
    .await;
    let id = ahead.id().expect("a row written ahead");
    // The process died here: neither `sent` nor `refused` ran.
    drop(ahead);
    assert!(grabbed_torrents::is_automatic(&fx.db, id).await);
    let old = write_library_episode(&fx, 1);
    crate::models::episode_tags::set_manual_override(
        &fx.db,
        fx.series_id,
        1,
        "web",
        "720p",
        false,
        false,
        "",
    )
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(
        std::fs::read_to_string(old).unwrap(),
        OLD_BODY,
        "the interrupted grab went past the pin"
    );
}

// ── A long pass and what it read when it began ───────────────────────

/// A second grab of the fixture's series, for `episode`, on client 1.
async fn seed_second_grab(fx: &ImportFixture, hash: &str, episode: i32) -> i64 {
    let id = grabbed_torrents::record_grab(
        &fx.db,
        hash,
        &format!("[G] Show Title - {episode:02}"),
        fx.series_id,
        &[episode],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    grabbed_torrents::set_download_client(&fx.db, id, Some(1))
        .await
        .unwrap();
    id
}

pub(super) async fn backdate_grab(fx: &ImportFixture, id: i64, seconds: i64) {
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', ?) WHERE id = ?")
        .bind(format!("-{seconds} seconds"))
        .bind(id)
        .execute(&fx.db)
        .await
        .unwrap();
}

/// The pass lists each client once and then imports one grab after
/// another. A grab whose torrent had not reached the client's list yet
/// (its row is written before the client is asked) was looked up in
/// that list minutes later, after a slow import ahead of it, found
/// missing, found "older than a minute" by the clock, and marked
/// removed while it downloaded.
#[tokio::test]
async fn a_grab_younger_than_the_listing_allows_is_not_marked_removed_late() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01.mkv"];
    let fx = seed_import_fixture("slowfirst", "[G] Show Title - 01", &[1], false, &files).await;
    write_sources(&fx, &files);
    // The slow import is the older grab, so it is taken first.
    backdate_grab(&fx, fx.grab_id, 300).await;
    let fresh = seed_second_grab(&fx, "freshgrab", 2).await;
    backdate_grab(&fx, fresh, 58).await;
    let mut client = ScriptedClient::new(vec![seeding("slowfirst", &fx.source_dir)])
        .with_files("slowfirst", &files);
    client.files_delay = Duration::from_millis(2600);
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(
        grab_state(&fx, fresh).await,
        "pending",
        "it was under a minute old when the client was listed"
    );
}

/// The other half of deciding from an old list: the user cancelled a
/// download while an earlier import of the pass ran. The list still
/// called it complete, so it was imported anyway.
#[tokio::test]
async fn a_grab_cancelled_during_the_pass_is_not_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let first = ["[G] Show Title - 01.mkv"];
    let second = ["[G] Show Title - 02.mkv"];
    let fx = seed_import_fixture("passfirst", "[G] Show Title - 01", &[1], false, &first).await;
    write_sources(&fx, &first);
    write_sources(&fx, &second);
    backdate_grab(&fx, fx.grab_id, 300).await;
    let cancelled = seed_second_grab(&fx, "passsecond", 2).await;
    let mut client = ScriptedClient::new(vec![
        seeding("passfirst", &fx.source_dir),
        seeding("passsecond", &fx.source_dir),
    ])
    .with_files("passfirst", &first)
    .with_files("passsecond", &second);
    client.db = Some(fx.db.clone());
    // While the first import asks for its files, the second grab is
    // cancelled, as the series page's Cancel download does it.
    client.on_get_files = Some(format!(
        "UPDATE grabbed_torrents SET state = 'removed' WHERE id = {cancelled}"
    ));
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(grab_state(&fx, cancelled).await, "removed");
    assert_eq!(landed(&fx).len(), 1, "only the first grab's file landed");
}

/// The same cancel, of the very grab whose file list the import is
/// waiting for. The pass had read the row as pending a moment earlier
/// and went on: the cancelled release replaced the file on disk, and
/// the row stayed `removed`. The import asks again once the client has
/// answered, under the gate a cancel takes for its write
/// (`grabbed_torrents::begin_filing`).
#[tokio::test]
async fn a_grab_cancelled_while_its_own_file_list_is_read_is_not_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01v2.mkv"];
    let title = "[G] Show Title - 01v2";
    let fx = seed_import_fixture("incoming", title, &[1], false, &files).await;
    write_sources(&fx, &files);
    let old = write_library_episode(&fx, 1);
    fx.seed_grab_tags(title, &[1]).await;
    let mut client = ScriptedClient::new(vec![seeding("incoming", &fx.source_dir)])
        .with_files("incoming", &files);
    client.db = Some(fx.db.clone());
    client.on_get_files = Some(format!(
        "UPDATE grabbed_torrents SET state = 'removed' WHERE id = {}",
        fx.grab_id
    ));
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(
        std::fs::read_to_string(old).unwrap(),
        OLD_BODY,
        "the cancelled release replaced the file on disk"
    );
    assert_eq!(grab_state(&fx, fx.grab_id).await, "removed");
}

/// With post-processing off a finished download is only marked done.
/// One cancelled after the pass had read its grabs was written back to
/// `imported`, and its episode shown as downloaded.
#[tokio::test]
async fn a_grab_cancelled_during_the_pass_is_not_marked_done_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[G] Show Title - 01";
    let fx = seed_import_fixture("offcancelled", title, &[1], false, &[]).await;
    sqlx::query("UPDATE config SET post_processing_enabled = 0 WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    fx.seed_grab_tags(title, &[1]).await;
    let mut client = ScriptedClient::new(vec![seeding("offcancelled", &fx.source_dir)]);
    client.db = Some(fx.db.clone());
    client.after_first_list = Some(format!(
        "UPDATE grabbed_torrents SET state = 'removed' WHERE id = {}",
        fx.grab_id
    ));
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "removed");
    assert_eq!(fx.tag_states().await, vec![(1, "grabbed".to_string())]);
}

/// The other order: the import has begun placing the grab's files, so
/// a person can no longer end it. Held here after the new file is in
/// place and before the grab's row says so (at the old download's
/// removal): the cancel is told the grab is being imported and changes
/// nothing, and the import ends with the grab `imported`. Marked
/// removed in that moment, the row stayed `removed` over a file that
/// had replaced the old one.
#[tokio::test]
async fn a_grab_being_filed_cannot_be_ended() {
    use grabbed_torrents::{Ended, Ending};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (1080p).mkv"];
    let fx = seed_import_fixture(
        "beingfiled",
        "[New] Show Title - 01 (1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    seed_imported_grab(&fx, "filedover", "[Old] Show Title - 01", &[1], "hardlink").await;
    write_library_episode(&fx, 1);
    let held = Held::default();
    let client = ScriptedClient::new(vec![seeding("beingfiled", &fx.source_dir)])
        .with_files("beingfiled", &files);
    *client.hold_first_delete.lock().unwrap() = Some(held.clone());
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    let state = fx.state.clone();
    let import = tokio::spawn(async move { post_processing::run_once(&state).await });
    held.asked.notified().await;
    assert_eq!(
        library_bodies(&fx),
        vec!["video content"],
        "the file is placed"
    );
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    let cancel = grabbed_torrents::end_unless_filing(&fx.db, fx.grab_id, Ending::Removed)
        .await
        .unwrap();
    let mark_failed = grabbed_torrents::end_unless_filing(&fx.db, fx.grab_id, Ending::Failed)
        .await
        .unwrap();
    held.go.notify_one();
    import.await.unwrap();

    assert_eq!(cancel, Ended::BeingImported);
    assert_eq!(mark_failed, Ended::BeingImported);
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    // Done with, the gate is free again, and the grab is nobody's to end.
    assert_eq!(
        grabbed_torrents::end_unless_filing(&fx.db, fx.grab_id, Ending::Removed)
            .await
            .unwrap(),
        Ended::NotPending
    );
}

// ── A client that is disabled for a while ────────────────────────────

/// Unticking Enabled on a client (to work on that box, or by mistake)
/// cleared the client stamp of every grab still downloading in it. The
/// stamp is the one thing that says which client to ask, so once the
/// client was enabled again the grab was looked for in the default
/// client, not found, and marked removed while it went on downloading.
#[tokio::test]
async fn a_disabled_clients_grab_keeps_its_stamp_and_waits() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("otherclient", "[G] Show Title - 01", &[1], false, &[]).await;
    let second = insert_dc(
        &fx.db,
        DownloadClientForm {
            name: "second",
            kind: "qbittorrent",
            url: "http://q2",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: false,
            is_default: false,
        },
    )
    .await
    .unwrap();
    grabbed_torrents::set_download_client(&fx.db, fx.grab_id, Some(second))
        .await
        .unwrap();
    backdate_grab(&fx, fx.grab_id, 300).await;
    let stamp = || async {
        grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
            .await
            .unwrap()
            .unwrap()
            .download_client_id
    };

    // Disabled: the pool holds the default client only.
    install_pool(
        &fx.state,
        vec![(1, Arc::new(ScriptedClient::new(Vec::new())), true)],
    )
    .await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(stamp().await, Some(second), "the stamp survives");
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    // Enabled again, the download still on its way in it.
    let mut downloading = seeding("otherclient", &fx.source_dir);
    downloading.state_kind = DownloadItemState::Downloading;
    downloading.progress = 0.4;
    install_pool(
        &fx.state,
        vec![
            (1, Arc::new(ScriptedClient::new(Vec::new())), true),
            (
                second,
                Arc::new(ScriptedClient::new(vec![downloading])),
                false,
            ),
        ],
    )
    .await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(stamp().await, Some(second));
    assert_eq!(
        grab_state(&fx, fx.grab_id).await,
        "pending",
        "found in its own client"
    );
}

// ── The Download path setting ────────────────────────────────────────

/// The client saves this torrent in a subfolder of its download folder
/// (a qBittorrent category with its own save path), and the client's
/// row has a Download path because Ryokan sees that folder elsewhere.
/// The torrent's whole save path was swapped for the Download path, so
/// the file was looked for one level too high, never found, and the
/// grab failed as a stalled import a day later.
#[tokio::test]
async fn a_download_path_keeps_the_torrents_own_subfolder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let file = "[G] Show Title - 01.mkv";
    let fx = seed_import_fixture("subfolder", "[G] Show Title - 01", &[1], false, &[]).await;
    // Ryokan's view of the client's `/remote/downloads`.
    let local_root = fx.source_dir.clone();
    std::fs::create_dir_all(local_root.join("anime")).unwrap();
    std::fs::write(local_root.join("anime").join(file), b"video content").unwrap();
    sqlx::query("UPDATE download_clients SET download_path = ? WHERE id = 1")
        .bind(local_root.to_string_lossy().to_string())
        .execute(&fx.db)
        .await
        .unwrap();
    let mut item = seeding("subfolder", Path::new("/remote/downloads/anime"));
    item.content_path = format!("/remote/downloads/anime/{file}");
    let client = ScriptedClient::new(vec![item]).with_files("subfolder", &[file]);
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 1);
    let stamped = grabbed_torrents::get_client_content_path(&fx.db, fx.grab_id).await;
    assert_eq!(
        Path::new(&stamped),
        local_root.join("anime").join(file),
        "the row says where Ryokan found the download"
    );
}

/// "Blank when both use the same path", the form says. A blank row was
/// not that: it fell back to a path field from before clients had rows
/// of their own, which Settings keeps in a hidden input, so no client
/// could be given "no mapping" and a second client took the first
/// one's.
#[tokio::test]
async fn a_blank_download_path_is_no_mapping() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 01.mkv"];
    let fx = seed_import_fixture("blankpath", "[G] Show Title - 01", &[1], false, &files).await;
    write_sources(&fx, &files);
    sqlx::query(
        "UPDATE config SET qbit_download_path = '/mnt/from-before-client-rows' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(
        grab_state(&fx, fx.grab_id).await,
        "imported",
        "the files are where the client says they are"
    );
    assert_eq!(landed(&fx).len(), 1);
}

// ── A series removed while its download is being imported ────────────

/// A cover in the artwork cache for the fixture's series, which an
/// import copies into the series' folder. Returns the cached file, for
/// the test to remove.
pub(super) async fn cached_cover(fx: &ImportFixture, name: &str) -> std::path::PathBuf {
    use crate::models::artwork_cache;
    let blobs = crate::services::artwork::media_cache_dir().join("blobs");
    std::fs::create_dir_all(&blobs).unwrap();
    let path = blobs.join(format!("test-{name}-{}.jpg", std::process::id()));
    std::fs::write(&path, b"\xFF\xD8\xFF cover").unwrap();
    artwork_cache::upsert_blob(&fx.db, name, &path.to_string_lossy(), "image/jpeg", 9)
        .await
        .unwrap();
    artwork_cache::upsert_ref(
        &fx.db,
        artwork_cache::RefUpsert {
            cache_key: &format!("series-{}-cover", fx.series_id),
            parent_kind: "series",
            parent_id: Some(fx.series_id),
            image_kind: "cover",
            source_url: "",
            blob_hash: name,
            last_write: 0,
            etag: "",
            last_modified: "",
            unasked_secs: 0,
        },
    )
    .await
    .unwrap();
    path
}

/// A series' files were deleted in the middle of an import into it (a
/// click in another tab, a watch-list sync): the folder went, and the
/// import, working from the folder it had found, made it again for its
/// sidecars. An empty show was left in the media root. Held here at the
/// point where the old download is taken out of the client, after the
/// file landed and before the sidecars.
#[tokio::test]
async fn a_series_files_are_not_deleted_from_under_its_import() {
    use crate::handlers::library::RemoveSeriesForm;
    use crate::handlers::library::cleanup::{IMPORT_RUNNING, cleanup_series_files_keeping_series};
    use crate::handlers::library::crud::remove_series;
    use axum::Json;
    use axum::extract::State;

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (1080p).mkv"];
    let title = "[New] Show Title - 01 (1080p)";
    let fx = seed_import_fixture("deletedmid", title, &[1], false, &files).await;
    write_sources(&fx, &files);
    let old = seed_imported_grab(&fx, "oldheld", "[Old] Show Title - 01", &[1], "hardlink").await;
    write_library_episode(&fx, 1);
    let cover = cached_cover(&fx, "deletedmid").await;
    let held = Held::default();
    let client = ScriptedClient::new(vec![seeding("deletedmid", &fx.source_dir)])
        .with_files("deletedmid", &files);
    *client.hold_first_delete.lock().unwrap() = Some(held.clone());
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    let state = fx.state.clone();
    let import = tokio::spawn(async move { post_processing::run_once(&state).await });
    held.asked.notified().await;

    let media_root = fx.media_root.path().to_string_lossy().to_string();
    let files_only = cleanup_series_files_keeping_series(
        &fx.state,
        fx.series_id,
        "Show Title",
        "Show Title",
        Some(&media_root),
        "",
    )
    .await;
    let remove = || {
        let form: RemoveSeriesForm =
            serde_json::from_value(serde_json::json!({ "id": fx.series_id, "delete_files": true }))
                .unwrap();
        remove_series(State(fx.state.clone()), Json(form))
    };
    let whole = match &files_only {
        Ok(_) => None,
        Err(_) => Some(remove().await.map(|_| ())),
    };
    held.go.notify_one();
    import.await.unwrap();
    let _ = std::fs::remove_file(cover);

    let series_dir = fx.media_root.path().join("Show Title");
    let Err(said) = files_only else {
        let left: Vec<_> = std::fs::read_dir(&series_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        panic!("the deleted folder is back, holding {left:?}");
    };
    assert_eq!(said, IMPORT_RUNNING);
    let (status, _) = whole.unwrap().expect_err("the series was removed");
    assert_eq!(status, axum::http::StatusCode::CONFLICT);
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(grab_state(&fx, old).await, "replaced");
    assert!(series_dir.join("tvshow.nfo").is_file());

    // Asked again once the import is over, it goes whole.
    let _ = remove().await.expect("nothing is in the way now");
    assert!(!series_dir.exists(), "the series folder was left behind");
}
