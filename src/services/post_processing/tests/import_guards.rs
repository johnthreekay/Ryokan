//! What an import refuses, and what it leaves alone. Each test drives
//! `run_once` over a real temp filesystem with only the download client
//! mocked.

use crate::models::download_clients::{DownloadClientForm, insert as insert_dc};
use crate::models::grabbed_torrents;
use crate::services::download_client::test_helpers::RtorrentItem;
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

/// A scripted client: the items it lists (`set_items`), a file list per
/// hash, and hooks that run while it answers, so a test can write to the
/// database between the pass reading its grabs and acting on one.
pub(super) struct ScriptedClient {
    items: Mutex<Vec<DownloadItem>>,
    files: HashMap<String, Vec<DownloadFile>>,
    /// Each delete it was asked for, and whether the files go too.
    deletes: Mutex<Vec<(String, bool)>>,
    lists: Mutex<u32>,
    pub(super) protocol: &'static str,
    db: Option<sqlx::SqlitePool>,
    /// Run after the first `list_scoped` has its answer.
    after_first_list: Option<String>,
    /// Run when a file list is asked for.
    on_get_files: Option<String>,
    /// How long a file list takes to come back.
    files_delay: Duration,
    /// How many requests for a file list fail before one is answered.
    unanswered_file_lists: Mutex<u32>,
    /// While set, the client does not answer for its downloads.
    pub(super) silent: std::sync::atomic::AtomicBool,
    /// While set, its downloads are filed outside Ryokan's category.
    pub(super) filed_elsewhere: std::sync::atomic::AtomicBool,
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
            deletes: Mutex::new(Vec::new()),
            lists: Mutex::new(0),
            protocol: "torrent",
            db: None,
            after_first_list: None,
            on_get_files: None,
            files_delay: Duration::ZERO,
            unanswered_file_lists: Mutex::new(0),
            silent: std::sync::atomic::AtomicBool::new(false),
            filed_elsewhere: std::sync::atomic::AtomicBool::new(false),
            hold_first_delete: Mutex::new(None),
        }
    }

    pub(super) fn with_files(self, hash: &str, names: &[&str]) -> Self {
        self.with_file_list(hash, names.iter().map(|name| done_file(name)).collect())
    }

    pub(super) fn with_file_list(mut self, hash: &str, files: Vec<DownloadFile>) -> Self {
        self.files.insert(hash.to_string(), files);
        self
    }

    pub(super) fn with_sized_files(mut self, hash: &str, files: &[(&str, i64)]) -> Self {
        let files = files.iter().map(|&(name, size)| DownloadFile {
            size,
            ..done_file(name)
        });
        self.files.insert(hash.to_string(), files.collect());
        self
    }

    /// Leaves only these files of the download ticked.
    pub(super) fn with_only_wanted(mut self, hash: &str, wanted: &[usize]) -> Self {
        for (i, f) in self.files.get_mut(hash).unwrap().iter_mut().enumerate() {
            f.wanted = wanted.contains(&i);
        }
        self
    }

    pub(super) fn set_items(&self, items: Vec<DownloadItem>) {
        *self.items.lock().unwrap() = items;
    }

    pub(super) fn deleted(&self) -> Vec<String> {
        self.deletes().into_iter().map(|(hash, _)| hash).collect()
    }

    pub(super) fn deletes(&self) -> Vec<(String, bool)> {
        self.deletes.lock().unwrap().clone()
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
        if self.silent.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("request failed: error sending request".to_string());
        }
        let items = self.items.lock().unwrap().clone();
        let first = {
            let mut lists = self.lists.lock().unwrap();
            *lists += 1;
            *lists == 1
        };
        if first {
            self.run(&self.after_first_list).await;
        }
        if self
            .filed_elsewhere
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(vec![]);
        }
        Ok(items)
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        if self.silent.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("request failed: error sending request".to_string());
        }
        Ok(self.items.lock().unwrap().clone())
    }
    async fn get_files(&self, hash: &str) -> Result<Vec<DownloadFile>, String> {
        self.run(&self.on_get_files).await;
        if !self.files_delay.is_zero() {
            tokio::time::sleep(self.files_delay).await;
        }
        {
            let mut left = self.unanswered_file_lists.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err("request failed: error sending request for url \
                     (http://qbittorrent:8080/api/v2/torrents/files): Connection refused"
                    .to_string());
            }
        }
        Ok(self.files.get(hash).cloned().unwrap_or_default())
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn delete(&self, hash: &str, delete_files: bool) -> Result<(), String> {
        self.deletes
            .lock()
            .unwrap()
            .push((hash.to_string(), delete_files));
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

/// One import pass over files that all play as long as an episode of
/// [`cache_detail`]'s series.
pub(super) async fn import_whole_episodes(fx: &ImportFixture) {
    use crate::services::source_ffprobe::{program_saying, with_test_program};
    let tools = tempfile::TempDir::new().unwrap();
    let ffprobe = program_saying(tools.path(), 1420);
    with_test_program(&ffprobe, post_processing::run_once(&fx.state)).await;
}

async fn verification(fx: &ImportFixture) -> Option<String> {
    grabbed_torrents::get_verification(&fx.db, fx.grab_id).await
}

// ── A misgrab is never imported ──────────────────────────────────────

/// The misgrab sweep stamps a grab `misgrab` after the pass has read its
/// pending list. The import reads the verdict again and refuses it.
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

/// A finished pack nobody had judged yet, judged a misgrab by the
/// import's own auto-expand retry: nothing is filed.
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

// ── A client that does not answer ────────────────────────────────────

/// The client lists a finished download, then fails the request for its
/// files (its container restarts, a slow disk outlasts the timeout). That
/// says nothing about the release: the next pass asks again, and nothing
/// is on the blocklist.
#[tokio::test]
async fn a_download_whose_file_list_went_unanswered_is_imported_by_a_later_pass() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[Group] Show Title - 01 (1080p).mkv"];
    let title = "[Group] Show Title - 01 (1080p).mkv";
    let fx = seed_import_fixture("nofilelist", title, &[1], false, &files).await;
    fx.seed_grab_tags(title, &[1]).await;
    write_sources(&fx, &files);
    let mut client = ScriptedClient::new(vec![seeding("nofilelist", &fx.source_dir)])
        .with_files("nofilelist", &files);
    client.unanswered_file_lists = Mutex::new(2);
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    for _ in 0..2 {
        post_processing::run_once(&fx.state).await;
        let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
        assert_eq!((state.as_str(), reason.as_str()), ("pending", ""));
        assert_eq!(fx.tag_states().await, [(1, "grabbed".to_string())]);
    }
    let said: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level IN ('warn', 'error') AND category = 'post_process'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(said, 1, "the wait is said once, not every pass");

    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(landed(&fx).len(), 1);
}

/// A client that never gives the file list does not hold the grab for
/// good: the stall timer ends the wait.
#[tokio::test]
async fn a_file_list_that_never_comes_ends_at_the_stall_timer() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[Group] Show Title - 01 (1080p).mkv"];
    let fx = seed_import_fixture("neverfilelist", files[0], &[1], false, &files).await;
    write_sources(&fx, &files);
    let mut client = ScriptedClient::new(vec![seeding("neverfilelist", &fx.source_dir)]);
    client.unanswered_file_lists = Mutex::new(u32::MAX);
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;
    post_processing::run_once(&fx.state).await;
    sqlx::query(
        "UPDATE grabbed_torrents SET completed_seen_at = datetime('now', '-25 hours') WHERE id = ?",
    )
    .bind(fx.grab_id)
    .execute(&fx.db)
    .await
    .unwrap();

    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed");
    assert_eq!(reason, post_processing::IMPORT_STALLED_REASON);
}

// ── A batch import and the grab's episode list ───────────────────────

/// An earlier imported grab of the fixture's series. `episodes` is what
/// its row claims, whatever it really held.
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
    crate::test_support::mark_imported(&fx.db, id)
        .await
        .unwrap();
    crate::test_support::stamp_import_mode(&fx.db, id, import_mode)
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

/// What each `.mkv` in the season folder holds, in name order
/// (`write_sources` writes "video content", `write_library_episode`
/// something else).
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

/// Runs one pass with a client that lists the fixture's own download and
/// every earlier grab's, and records what is deleted from it.
pub(super) async fn run_recording_deletes(
    fx: &ImportFixture,
    hash: &str,
    files: &[&str],
) -> Vec<String> {
    let earlier: Vec<String> =
        sqlx::query_scalar("SELECT hash FROM grabbed_torrents WHERE hash NOT IN ('', ?)")
            .bind(hash)
            .fetch_all(&fx.db)
            .await
            .unwrap();
    let held: Vec<&str> = earlier.iter().map(String::as_str).collect();
    run_with_client_holding(fx, hash, files, &held).await
}

/// [`run_recording_deletes`] with the other downloads the client lists.
async fn run_with_client_holding(
    fx: &ImportFixture,
    hash: &str,
    files: &[&str],
    held: &[&str],
) -> Vec<String> {
    let mut items = vec![seeding(hash, &fx.source_dir)];
    items.extend(held.iter().map(|hash| seeding(hash, &fx.source_dir)));
    let client = Arc::new(ScriptedClient::new(items).with_files(hash, files));
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&fx.state).await;
    client.deleted()
}

/// The auto-expand retry is handed the grab's own episode list, not the
/// series' range: a pack of episodes 3 to 6 still claims 3 to 6 after
/// its import.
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

/// A pack that waits (its files not visible yet) runs the auto-expand
/// retry at most once an hour, not every tick.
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

/// A pack whose every file is left where it is (a later season's tags for
/// a series that can only be a first season) waits from the end of the
/// import. With no sibling found, no route records the retry, and it must
/// still not run on every pass.
#[tokio::test]
async fn a_pack_left_whole_does_not_run_auto_expand_on_every_pass() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[Group] Show Title - S02E01.mkv",
        "[Group] Show Title - S02E02.mkv",
    ];
    let fx = seed_import_fixture(
        "leftwhole",
        "[Group] Show Title (Season 2)",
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

/// Two more ways into the same wait: a series folder that cannot be
/// made, and a pack of nothing but extras.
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
    assert_eq!(
        count_logs(
            &fx,
            "Import waiting for '[G] Show Title 01-02': Ryokan can't write to %"
        )
        .await,
        1,
        "the folder keeps the whole pack waiting, and is named once"
    );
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

/// Older packs' rows claim every episode of their series. Upgrading
/// episode 1, which such a pack never held, must not remove the pack from
/// the client.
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

/// The user moved the old torrent to a category of their own to seed it.
/// Ryokan's list no longer has it, but the client would still delete it by
/// hash, files included.
#[tokio::test]
async fn an_upgrade_leaves_a_download_the_user_moved_out_of_the_category() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (1080p).mkv"];
    let fx = seed_import_fixture(
        "newovermoved",
        "[New] Show Title - 01 (1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    write_sources(&fx, &files);
    let old = seed_imported_grab(&fx, "oldmoved", "[Old] Show Title - 01", &[1], "hardlink").await;
    write_library_episode(&fx, 1);

    let deleted = run_with_client_holding(&fx, "newovermoved", &files, &[]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(library_bodies(&fx), vec!["video content"]);
    assert_eq!(deleted, Vec::<String>::new(), "the user's torrent is gone");
    assert_eq!(grab_state(&fx, old).await, "replaced");
    assert_eq!(count_logs(&fx, "Leaving upgraded torrent%").await, 1);
}

/// An old download recorded as gone from its client is never deleted by
/// hash again: whatever sits there under that hash now is someone else's.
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

/// A partially imported pack holds a file that is nowhere else. A later
/// pack replacing the episode that landed must not remove the old
/// download.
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

/// A client that lists the fixture's download with no file list for it:
/// SABnzbd once a job is in its history, or qBittorrent for a torrent it
/// no longer holds (its 404 reads as no files).
async fn run_with_no_file_list(fx: &ImportFixture, hash: &str, protocol: &'static str) {
    let mut client = ScriptedClient::new(vec![seeding(hash, &fx.source_dir)]);
    client.protocol = protocol;
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;
    post_processing::run_once(&fx.state).await;
}

/// A torrent removed between the listing and the file-list request gives
/// an empty list. A torrent client's folder is not walked: a single-file
/// torrent's save path is the folder every download shares.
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

/// A finished SABnzbd job has no file list, and its save path is the
/// job's own folder, so it is walked.
#[tokio::test]
async fn a_usenet_job_with_no_file_list_is_imported_from_its_folder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("SABnzbd_nzo_walk", "[G] Show Title - 01", &[1], false, &[]).await;
    write_sources(&fx, &["[G] Show Title - 01.mkv"]);

    run_with_no_file_list(&fx, "SABnzbd_nzo_walk", "usenet").await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 1);
}

/// A usenet post titled with its file's name (`<name>.mkv`). SABnzbd names
/// the job folder after the title and, for a job of one file, reports that
/// file, so folder and file have one name. The episode is imported from the
/// job's folder, and the job beside it keeps its own.
#[tokio::test]
async fn a_usenet_job_titled_with_its_file_name_is_imported() {
    use crate::services::download_client::sabnzbd::SabClient;
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let hash = "SABnzbd_nzo_mkv";
    let title = "[G] Show Title - 02 (1080p) [A0B0C00B].mkv";
    let neighbor = "[G] Show Title - 03 (1080p) [A0B0C00C].mkv";
    let fx = seed_import_fixture(hash, title, &[2], false, &[]).await;
    // The fixture's download folder is SABnzbd's complete folder.
    for job in [title, neighbor] {
        std::fs::create_dir_all(fx.source_dir.join(job)).unwrap();
        write_sources(&fx, &[&format!("{job}/{job}")]);
    }

    let sab = MockServer::start().await;
    let answers = [
        (
            "queue",
            serde_json::json!({"status": false, "queue": {"slots": []}}),
        ),
        (
            "history",
            serde_json::json!({"status": true, "history": {"slots": [{
                "nzo_id": hash,
                "name": title,
                "category": "anime",
                "status": "Completed",
                "storage": fx.source_dir.join(title).join(title),
                "bytes": 13,
            }]}}),
        ),
        ("get_files", serde_json::json!({"files": []})),
    ];
    for (mode, body) in answers {
        Mock::given(method("GET"))
            .and(query_param("mode", mode))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&sab)
            .await;
    }
    let client = SabClient::new(&sab.uri(), "", "key", "anime");
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx), vec!["Show Title - S01E02.mkv".to_string()]);
    assert!(
        !fx.source_dir.join(title).exists(),
        "the finished job's folder is cleaned up"
    );
    assert!(
        fx.source_dir.join(neighbor).join(neighbor).is_file(),
        "another job's download was touched"
    );
}

/// A SABnzbd job saved in the complete folder every job shares: other
/// jobs' videos are strangers, not files left behind, so the import is
/// whole and the job is removed.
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

/// With post-processing off a finished download's source files are still
/// stamped on its row, for a later delete. A torrent's shared download
/// folder is not walked for them: a delete would unlink other downloads.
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

/// A pack of an episode and an OVA in move mode, where the OVA can't be
/// written (a file holds the Specials folder's name). The import is
/// partial, so the torrent with the OVA's only copy stays.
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
pub(super) async fn worse_release_over_a_better_file(
    hash: &str,
    automatic: bool,
) -> (ImportFixture, i64) {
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

/// An automatic 480p grab is no upgrade over a BluRay file, so it is
/// refused (autobrr judges nothing, and a second grab can be in flight
/// when a better one lands).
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

/// A file can turn up on disk after the grab was decided, so the import too
/// keeps a web release off a BluRay whose name does not say what it is.
#[tokio::test]
async fn an_automatic_web_grab_does_not_replace_a_file_of_unknown_source() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[New] Show Title - 01 [1080p CR WEB-DL AVC AAC]";
    let files = ["[New] Show Title - 01 [1080p CR WEB-DL AVC AAC].mkv"];
    let fx = seed_import_fixture("autounsure", title, &[1], false, &files).await;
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
    // The library scan's row: the file's own name, and all its streams said.
    let mut scanned = crate::services::source::ClassificationResult::unknown();
    scanned.resolution = crate::services::source::Resolution::R1080p;
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &scanned,
        "Show Title - S01E01.mkv",
        "",
        13,
        false,
    )
    .await
    .unwrap();
    crate::models::episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();

    let deleted = run_recording_deletes(&fx, "autounsure", &files).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY], "the file stays");
    assert_eq!(deleted, Vec::<String>::new());
    let (state, reason, detail) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed");
    assert_eq!(reason, post_processing::NOT_AN_UPGRADE_REASON, "{detail:?}");
}

/// The refused grab took the episode's tag row over at grab time.
/// Failing it gives the file its row back.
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

/// A release a person picked lands, lower quality or not.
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
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY], "the pinned file stays");
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed");
    assert_eq!(reason, post_processing::NOT_AN_UPGRADE_REASON);
}

/// An automatic upgrade lands. Its grab-time write has replaced the tag
/// row, so the file on disk is judged by its release from the grab
/// history.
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
    // The earlier import's rows, then the new grab's, which takes the tag
    // row over.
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

const OLD_WEB_TITLE: &str = "[Old] Show Title - 01 (1080p WEB-DL)";
const NEW_WEB_TITLE: &str = "[New] Show Title - 01 (1080p WEB-DL)";
const NEW_BD_TITLE: &str = "[New] Show Title - 01 (BD 1080p)";
const FAVORS_NEW: &str = r#"{"name":"New","specifications":[{"name":"group","implementation":"ReleaseGroupSpecification","fields":{"value":"^New$"}}]}"#;

/// Grab `title` for episode 1 as RSS does: a row written ahead, then the
/// client's answer, then the episode's tag.
async fn grab_unattended(fx: &ImportFixture, hash: &str, title: &str) -> i64 {
    let ahead = grabbed_torrents::AheadGrab::write(
        &fx.db,
        grabbed_torrents::GrabAhead {
            hash,
            torrent_name: title,
            series_id: fx.series_id,
            is_batch: false,
            download_client_id: Some(1),
            source_url: "",
            automatic: true,
            indexer_id: None,
            usenet_post: None,
        },
    )
    .await;
    let id = ahead
        .sent(hash, title, fx.series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    fx.seed_grab_tags(title, &[1]).await;
    id
}

/// Episode 1 is on disk as `[Old]`'s 1080p web release, and Ryokan has
/// grabbed `title` as an upgrade over it: by quality (the cutoff is BluRay
/// 1080p) or by a Custom Format that favors `[New]`. The download is
/// complete and waits for its import. Returns the grab's id.
async fn an_upgrade_waiting_for_its_import(hash: &str, title: &str) -> (ImportFixture, i64) {
    let file = format!("{title}.mkv");
    let fx = seed_import_fixture(hash, title, &[1], false, &[&file]).await;
    write_sources(&fx, &[&file]);
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&fx.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080', \
         custom_format_cutoff_score = 1000 WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    let origin = crate::models::custom_formats::ORIGIN_MANUAL;
    crate::models::custom_formats::insert(&fx.db, "New", None, FAVORS_NEW, 1000, origin)
        .await
        .unwrap();
    rebuild_custom_formats(&fx).await;

    seed_imported_grab(&fx, "oldweb", OLD_WEB_TITLE, &[1], "hardlink").await;
    write_library_episode(&fx, 1);
    fx.seed_grab_tags(OLD_WEB_TITLE, &[1]).await;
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
    let id = grab_unattended(&fx, hash, title).await;
    (fx, id)
}

async fn rebuild_custom_formats(fx: &ImportFixture) {
    crate::services::custom_formats::rebuild_cf_cache(&fx.state.custom_formats, &fx.db).await;
}

async fn blocklisted(fx: &ImportFixture, hash: &str, title: &str) -> bool {
    grabbed_torrents::is_blocklisted_release(&fx.db, fx.series_id, hash, title, None).await
}

/// The Custom Format an upgrade was grabbed for is deleted while it waits
/// (for a script, a slow disk). Under the settings of now it is refused,
/// but the release did nothing wrong: with the format back it is wanted
/// again, so it does not go on the blocklist.
#[tokio::test]
async fn a_custom_format_deleted_while_an_upgrade_waits_does_not_blocklist_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let file = format!("{NEW_WEB_TITLE}.mkv");
    let (fx, grab) = an_upgrade_waiting_for_its_import("formatgone", NEW_WEB_TITLE).await;
    sqlx::query("DELETE FROM custom_formats")
        .execute(&fx.db)
        .await
        .unwrap();
    rebuild_custom_formats(&fx).await;

    let deleted = run_recording_deletes(&fx, "formatgone", &[&file]).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY], "still refused");
    assert_eq!(deleted, Vec::<String>::new());
    assert!(fx.source_dir.join(&file).exists());
    let (state, reason, _) = state_and_reason(&fx.db, grab).await;
    assert_eq!((state.as_str(), reason.as_str()), ("removed", "given_up"));
    assert!(!blocklisted(&fx, "formatgone", NEW_WEB_TITLE).await);
    let (tag_state, _, release) = tag_of_episode_1(&fx).await;
    assert_eq!(
        (tag_state.as_str(), release.as_str()),
        ("completed", OLD_WEB_TITLE),
        "the row describes the file on disk again"
    );
    let detail: String =
        sqlx::query_scalar("SELECT detail FROM logs WHERE message LIKE 'Import refused for%'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert!(detail.contains("not on the blocklist"), "{detail}");

    // Pushed again while the format is still gone, by a path that judges
    // nothing (autobrr): refused under the settings it was taken under,
    // so this time it is blocklisted and can't go round.
    let again = grab_unattended(&fx, "formatgone", NEW_WEB_TITLE).await;
    run_recording_deletes(&fx, "formatgone", &[&file]).await;
    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);
    let (state, reason, _) = state_and_reason(&fx.db, again).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("failed", post_processing::NOT_AN_UPGRADE_REASON)
    );
    assert!(blocklisted(&fx, "formatgone", NEW_WEB_TITLE).await);
}

/// With the deleted Custom Format back, the release refused in between
/// is taken and imported.
#[tokio::test]
async fn an_upgrade_refused_after_a_settings_change_lands_once_it_is_changed_back() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let file = format!("{NEW_WEB_TITLE}.mkv");
    let (fx, _) = an_upgrade_waiting_for_its_import("formatback", NEW_WEB_TITLE).await;
    for score in [0, 1000] {
        sqlx::query("UPDATE custom_format_scores SET score = ?")
            .bind(score)
            .execute(&fx.db)
            .await
            .unwrap();
        rebuild_custom_formats(&fx).await;
        if score == 1000 {
            assert!(!blocklisted(&fx, "formatback", NEW_WEB_TITLE).await);
            grab_unattended(&fx, "formatback", NEW_WEB_TITLE).await;
        }
        run_recording_deletes(&fx, "formatback", &[&file]).await;
        let expected = if score == 0 {
            OLD_BODY
        } else {
            "video content"
        };
        assert_eq!(library_bodies(&fx), vec![expected], "score {score}");
    }
}

/// The other things a user can change under a waiting upgrade, each
/// refused at import and none held against the release.
#[tokio::test]
async fn no_setting_changed_while_an_upgrade_waits_blocklists_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let file = format!("{NEW_BD_TITLE}.mkv");
    for (what, change) in [
        (
            "the quality cutoff",
            "UPDATE config SET cutoff_source = 'web'",
        ),
        (
            "the Upgrades switch",
            "UPDATE series SET allow_upgrades = 0",
        ),
        (
            "the pin",
            "UPDATE episode_quality_tags SET manual_override = 1",
        ),
    ] {
        let (fx, grab) = an_upgrade_waiting_for_its_import("changed", NEW_BD_TITLE).await;
        sqlx::query(change).execute(&fx.db).await.unwrap();

        run_recording_deletes(&fx, "changed", &[&file]).await;

        assert_eq!(library_bodies(&fx), vec![OLD_BODY], "{what}");
        assert_eq!(grab_state(&fx, grab).await, "removed", "{what}");
        assert!(!blocklisted(&fx, "changed", NEW_BD_TITLE).await, "{what}");
    }
}

/// Pin episode 1 to `resolution` web, or unpin it with an empty one, as the
/// series page's quality menu does.
async fn pin_episode_1(fx: &ImportFixture, resolution: &str) {
    let source = if resolution.is_empty() { "" } else { "Web" };
    crate::models::episode_tags::set_manual_override(
        &fx.db,
        fx.series_id,
        1,
        source,
        resolution,
        false,
        false,
        "",
    )
    .await
    .unwrap();
}

/// Episode 1 is pinned while its upgrade downloads, and the import refuses
/// the upgrade. The file on disk is still the old release's, so once it is
/// unpinned the upgrade is wanted again.
#[tokio::test]
async fn an_upgrade_refused_for_a_pin_is_wanted_again_once_unpinned() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let file = format!("{NEW_WEB_TITLE}.mkv");
    let (fx, _) = an_upgrade_waiting_for_its_import("pinnedwait", NEW_WEB_TITLE).await;
    pin_episode_1(&fx, "720p").await;

    run_recording_deletes(&fx, "pinnedwait", &[&file]).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY], "the pin is kept");
    assert_eq!(
        tag_of_episode_1(&fx).await,
        (
            "completed".to_string(),
            "WEB-720p".to_string(),
            OLD_WEB_TITLE.to_string()
        ),
        "the row names the refused release"
    );

    pin_episode_1(&fx, "").await;

    let tags = crate::models::episode_tags::get_for_series(&fx.db, fx.series_id)
        .await
        .unwrap();
    let quality = crate::services::source::classify_release_sync;
    let cfg = crate::models::config::get_config(&fx.db)
        .await
        .unwrap()
        .unwrap();
    let verdict = crate::services::upgrade::judge_release_for_episode(
        &crate::services::source::UpgradePolicy::from_config(&cfg),
        &fx.state.custom_formats.read().await.clone(),
        &quality(OLD_WEB_TITLE, None),
        tags.get(&1),
        None,
        &quality(NEW_WEB_TITLE, None),
        &crate::services::custom_formats::test_helpers::candidate(
            NEW_WEB_TITLE,
            "New",
            13,
            "pinnedwait",
        ),
        &crate::services::upgrade::GrabbedReleases::read(&fx.db, fx.series_id).await,
    );
    assert_eq!(
        verdict,
        Ok(crate::services::source::UpgradeKind::FormatScore)
    );
    grab_unattended(&fx, "pinnedwait", NEW_WEB_TITLE).await;
    run_recording_deletes(&fx, "pinnedwait", &[&file]).await;
    assert_eq!(library_bodies(&fx), vec!["video content"]);
}

/// A release picked by hand replaces a pinned file. The quality stays the
/// user's, and the release is the new file's. So is the group in the file's
/// name and the history, also when only the torrent's title names one, but
/// not in the row: the user's quality is no word on that group. Once
/// unpinned the row is the new release's altogether.
#[tokio::test]
async fn a_release_picked_over_a_pinned_file_is_recorded_as_its_own() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let with_group = "[New] Show Title - 01 (480p WEB-DL).mkv";
    for file in [with_group, "Show Title - 01.mkv"] {
        let (fx, _) = worse_release_over_a_better_file("pickedpin", false).await;
        std::fs::rename(fx.source_dir.join(with_group), fx.source_dir.join(file)).unwrap();
        pin_episode_1(&fx, "720p").await;
        sqlx::query(
            "UPDATE config SET episode_file_format = \
             '[{group}] {series.title} - {episode.number:00} [{quality.full}]{ext}'",
        )
        .execute(&fx.db)
        .await
        .unwrap();

        run_recording_deletes(&fx, "pickedpin", &[file]).await;

        assert_eq!(library_bodies(&fx), vec!["video content"], "{file}");
        assert_eq!(
            landed(&fx),
            vec!["[New] Show Title - 01 [720p WEB].mkv"],
            "{file}"
        );
        let expected = |quality: &str| {
            (
                "completed".to_string(),
                quality.to_string(),
                WEB_480_TITLE.to_string(),
            )
        };
        assert_eq!(tag_of_episode_1(&fx).await, expected("WEB-720p"), "{file}");
        let groups = "SELECT t.release_group, h.release_group FROM episode_quality_tags t \
                      JOIN episode_grab_history h ON h.release_title = t.release_title";
        let group_of = || sqlx::query_as::<_, (String, String)>(groups).fetch_one(&fx.db);
        let pinned = group_of().await.unwrap();
        assert_eq!(pinned, (String::new(), "New".to_string()), "{file}");

        pin_episode_1(&fx, "").await;

        let own = crate::services::source::classify_release_sync(WEB_480_TITLE, None).label();
        assert_eq!(tag_of_episode_1(&fx).await, expected(&own), "{file}");
        assert_eq!(group_of().await.unwrap().0, "New", "{file}");
    }
}

/// A `1080p` upgrade whose video is 1600x900 is refused, and no other web
/// release of the episode is believed to be 1080p until that one is taken off
/// the blocklist. A BluRay still is an upgrade.
#[tokio::test]
async fn an_upgrade_that_fell_short_of_its_resolution_is_the_last_of_its_kind() {
    use crate::services::source::{UpgradeKind, UpgradeRejection, classify_release_sync};
    use std::os::unix::fs::PermissionsExt;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let old = "[Old] Show Title - 01 (720p WEB-DL)";
    let file = format!("{NEW_WEB_TITLE}.mkv");
    let (fx, grab) = an_upgrade_waiting_for_its_import("shortfall", NEW_WEB_TITLE).await;
    for sql in [
        "UPDATE config SET custom_format_cutoff_score = 0",
        "UPDATE episode_quality_tags SET displaced_tag = json_set(displaced_tag, \
         '$.quality_tag', 'WEB-720p', '$.resolution', '720p', \
         '$.release_title', '[Old] Show Title - 01 (720p WEB-DL)')",
        "UPDATE episode_grab_history SET quality_tag = 'WEB-720p', \
         release_title = '[Old] Show Title - 01 (720p WEB-DL)' WHERE state = 'completed'",
        "UPDATE grabbed_torrents SET torrent_name = '[Old] Show Title - 01 (720p WEB-DL)' \
         WHERE state = 'imported'",
    ] {
        sqlx::query(sql).execute(&fx.db).await.unwrap();
    }
    // Chosen under the settings as they are now.
    grabbed_torrents::mark_automatic(&fx.db, grab)
        .await
        .unwrap();
    let verdict_on = async |title: &str| {
        let tags = crate::models::episode_tags::get_for_series(&fx.db, fx.series_id)
            .await
            .unwrap();
        let everyone = crate::models::episode_tags::get_for_all_series(&fx.db)
            .await
            .unwrap();
        assert_eq!(everyone[&fx.series_id][&1].fell_short, tags[&1].fell_short);
        let cfg = crate::models::config::get_config(&fx.db)
            .await
            .unwrap()
            .unwrap();
        crate::services::upgrade::judge_release_for_episode(
            &crate::services::source::UpgradePolicy::from_config(&cfg),
            &[],
            &classify_release_sync(old, None),
            tags.get(&1),
            None,
            &classify_release_sync(title, None),
            &crate::services::custom_formats::test_helpers::candidate(title, "Third", 13, "third"),
            &crate::services::upgrade::GrabbedReleases::read(&fx.db, fx.series_id).await,
        )
    };
    let (web, bluray) = (
        "[Third] Show Title - 01 (1080p WEB-DL)",
        "[Third] Show Title - 01 (BD 1080p)",
    );
    assert_eq!(verdict_on(web).await, Ok(UpgradeKind::Quality));

    let tools = tempfile::TempDir::new().unwrap();
    let ffprobe = tools.path().join("fake-ffprobe");
    std::fs::write(
        &ffprobe,
        "#!/bin/sh\necho '{\"streams\": [{\"codec_type\": \"video\", \"codec_name\": \"h264\", \
         \"width\": 1600, \"height\": 900, \"pix_fmt\": \"yuv420p\"}]}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&ffprobe, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::services::source_ffprobe::with_test_program(
        &ffprobe,
        run_recording_deletes(&fx, "shortfall", &[&file]),
    )
    .await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);
    let (state, reason, _) = state_and_reason(&fx.db, grab).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("failed", post_processing::NOT_AN_UPGRADE_REASON)
    );
    assert_eq!(
        verdict_on(web).await,
        Err(UpgradeRejection::ResolutionFellShort)
    );
    assert_eq!(verdict_on(bluray).await, Ok(UpgradeKind::Quality));

    sqlx::query("UPDATE grabbed_torrents SET state = 'replaced' WHERE id = ?")
        .bind(grab)
        .execute(&fx.db)
        .await
        .unwrap();
    assert_eq!(verdict_on(web).await, Ok(UpgradeKind::Quality));
}

/// Nothing changed, or nothing that decides an upgrade did: it lands.
#[tokio::test]
async fn an_upgrade_lands_under_the_settings_it_was_grabbed_under() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for title in [NEW_WEB_TITLE, NEW_BD_TITLE] {
        let file = format!("{title}.mkv");
        let (fx, grab) = an_upgrade_waiting_for_its_import("unchanged", title).await;

        run_recording_deletes(&fx, "unchanged", &[&file]).await;

        assert_eq!(library_bodies(&fx), vec!["video content"], "{title}");
        assert_eq!(grab_state(&fx, grab).await, "imported", "{title}");
    }
}

/// A release that turns out worse than the file is blocklisted whatever
/// the user changed meanwhile: no setting makes it an upgrade.
#[tokio::test]
async fn a_worse_release_is_blocklisted_though_the_settings_changed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (480p WEB-DL).mkv"];
    let (fx, _) = worse_release_over_a_better_file("worsechanged", true).await;
    sqlx::query("UPDATE config SET cutoff_source = 'web', custom_format_cutoff_score = 5")
        .execute(&fx.db)
        .await
        .unwrap();

    run_recording_deletes(&fx, "worsechanged", &files).await;

    assert_eq!(library_bodies(&fx), vec![OLD_BODY]);
    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("failed", post_processing::NOT_AN_UPGRADE_REASON)
    );
}

/// One automatic grab of `new_title`, a pack or one release, for episode 1 of
/// a show that ended years ago, whose file on disk came from `old_title`,
/// chosen by Ryokan or by a person. The file's body after the import.
async fn import_over(
    hash: &str,
    new_title: &str,
    is_batch: bool,
    old_title: &str,
    old_automatic: bool,
    specials_folder: bool,
    page: &str,
) -> String {
    let files = ["Show Title - 01.mkv"];
    let fx = seed_import_fixture(hash, new_title, &[1], is_batch, &files).await;
    crate::models::nyaa_description_cache::upsert(&fx.db, hash, page).await;
    write_sources(&fx, &files);
    if specials_folder {
        std::fs::create_dir_all(fx.media_root.path().join("Show Title/Specials")).unwrap();
    }
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080', \
         preferred_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    sqlx::query("UPDATE series SET status = 'FINISHED', season_year = 2020, end_year = 2020")
        .execute(&fx.db)
        .await
        .unwrap();
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    let old = seed_imported_grab(&fx, "oldfile", old_title, &[1], "hardlink").await;
    if old_automatic {
        grabbed_torrents::mark_automatic(&fx.db, old).await.unwrap();
    }
    write_library_episode(&fx, 1);
    let quality = crate::services::source::classify_release_sync(old_title, None);
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &quality,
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
    // The new grab takes the tag row over, as at grab time.
    fx.seed_grab_tags(new_title, &[1]).await;

    run_recording_deletes(&fx, hash, &files).await;
    library_bodies(&fx).join(" + ")
}

/// A 2160p release is no upgrade when the settings name 1080p, and the
/// BluRay they ask for replaces a 2160p web file Ryokan chose, not one a
/// person did.
#[tokio::test]
async fn an_automatic_import_keeps_to_the_resolution_the_settings_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    const UHD: &str = "[Other] Show Title - 01 (WEB-DL 2160p)";
    const WEB: &str = "[Old] Show Title - 01 (WEB-DL 1080p)";
    const BD: &str = "[New] Show Title - 01 (BD 1080p)";
    for (hash, new, old, old_automatic, kept) in [
        ("uhdoverweb", UHD, WEB, true, OLD_BODY),
        ("bdoverours", BD, UHD, true, "video content"),
        ("bdovertheirs", BD, UHD, false, OLD_BODY),
    ] {
        let body = import_over(hash, new, false, old, old_automatic, false, "").await;
        assert_eq!(body, kept, "{hash}");
    }
}

/// Sets the file template to one that names a file by its number alone.
async fn name_by_number(fx: &ImportFixture) {
    sqlx::query("UPDATE config SET episode_file_format = '{episode.number:00}{ext}' WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
}

/// `01.mp4` says too little to be read as the episode, but the template
/// gives the new file that name too. The BluRay is judged like any other,
/// whatever its container.
#[tokio::test]
async fn an_automatic_grab_is_judged_against_its_own_name_with_another_extension() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, old) = worse_release_over_a_better_file("otherext", true).await;
    name_by_number(&fx).await;
    let season = fx.media_root.path().join("Show Title/Season 01");
    std::fs::rename(
        season.join("Show Title - S01E01.mkv"),
        season.join("01.mp4"),
    )
    .unwrap();

    run_recording_deletes(
        &fx,
        "otherext",
        &["[New] Show Title - 01 (480p WEB-DL).mkv"],
    )
    .await;

    assert_eq!(landed(&fx), Vec::<String>::new(), "the 480p file landed");
    assert_eq!(
        std::fs::read_to_string(season.join("01.mp4")).unwrap(),
        OLD_BODY
    );
    let (state, _, release) = tag_of_episode_1(&fx).await;
    assert_eq!((state.as_str(), release.as_str()), ("completed", BD_TITLE));
    assert_eq!(grab_state(&fx, fx.grab_id).await, "failed");
    assert_eq!(grab_state(&fx, old).await, "imported");
}

/// A person's pick replaces it, through the recycle bin, and nothing whose
/// name only resembles it.
#[tokio::test]
async fn a_picked_release_replaces_its_own_name_with_another_extension() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, _old) = worse_release_over_a_better_file("pickext", false).await;
    name_by_number(&fx).await;
    let bin = tempfile::TempDir::new().unwrap();
    sqlx::query("UPDATE config SET recycle_bin_path = ? WHERE id = 1")
        .bind(bin.path().to_string_lossy().to_string())
        .execute(&fx.db)
        .await
        .unwrap();
    let season = fx.media_root.path().join("Show Title/Season 01");
    std::fs::rename(
        season.join("Show Title - S01E01.mkv"),
        season.join("01.mp4"),
    )
    .unwrap();
    let neighbors = ["1.mp4", "01.5.mp4", "011.mp4", "02.mp4"];
    for name in neighbors {
        std::fs::write(season.join(name), name).unwrap();
    }

    run_recording_deletes(&fx, "pickext", &["[New] Show Title - 01 (480p WEB-DL).mkv"]).await;

    assert_eq!(landed(&fx), vec!["01.mkv"]);
    assert!(!season.join("01.mp4").exists(), "both files are left");
    let recycled: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Recycled%'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert_eq!(recycled, 1);
    for name in neighbors {
        assert_eq!(std::fs::read_to_string(season.join(name)).unwrap(), name);
    }
    assert_eq!(tag_of_episode_1(&fx).await.2, WEB_480_TITLE);
}

/// The fixture of [`worse_release_over_a_better_file`] under `template`,
/// with the BluRay file named `old_name`. Returns the season folder too.
async fn worse_release_under_a_template(
    hash: &str,
    automatic: bool,
    template: &str,
    old_name: &str,
) -> (ImportFixture, std::path::PathBuf) {
    use crate::services::naming::{TemplateKind, validate};
    validate(TemplateKind::EpisodeFile, template).expect("Settings accepts it");
    let (fx, _old) = worse_release_over_a_better_file(hash, automatic).await;
    sqlx::query("UPDATE config SET episode_file_format = ? WHERE id = 1")
        .bind(template)
        .execute(&fx.db)
        .await
        .unwrap();
    let season = fx.media_root.path().join("Show Title/Season 01");
    std::fs::rename(
        season.join("Show Title - S01E01.mkv"),
        season.join(old_name),
    )
    .unwrap();
    crate::models::episode_tags::mark_grab_history_completed(&fx.db, fx.series_id, 1, old_name, 13)
        .await
        .unwrap();
    (fx, season)
}

/// The videos of a folder, by name.
fn video_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| !name.ends_with(".nfo"))
        .collect();
    names.sort();
    names
}

/// Where the template writes the quality or the group, the two releases'
/// files have different names, and with nothing but a number in front of
/// them neither says which episode it is.
#[tokio::test]
async fn a_worse_automatic_grab_lands_beside_the_file_under_no_template() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let cases = [
        ("{episode.number:00}{ext}", "01.mp4"),
        ("{episode.number:00}{ext}", "01.mkv"),
        (
            "{episode.number:00} [{quality.full}]{ext}",
            "01 [1080p BluRay].mkv",
        ),
        (
            "{episode.number:00} [{quality.full}]{ext}",
            "01 [1080p BluRay].mp4",
        ),
        ("{episode.number:00} [{group}]{ext}", "01 [Old].mkv"),
        (
            "{episode.number:00} [{quality.full}] [{group}]{ext}",
            "01 [1080p BluRay] [Old].mkv",
        ),
        // A quality that reads as another one, two episodes, and one that
        // landed before its title was known.
        (
            "{episode.number:00} [{quality.full}]{ext}",
            "01 [480p BluRay].mkv",
        ),
        (
            "{episode.number:00} [{quality.full}]{ext}",
            "01-02 [1080p BluRay].mkv",
        ),
        (
            "{episode.number:00} - {episode.title} [{quality.full}]{ext}",
            "01 - A Beginning [1080p BluRay].mkv",
        ),
        (
            "{episode.number:00} [{quality.full}] {episode.title}{ext}",
            "01 [1080p BluRay].mkv",
        ),
        (
            "E{episode.number:00} [{quality.full}]{ext}",
            "E01 [1080p BluRay].mkv",
        ),
        (
            "{series.title} - {episode.number:00} [{quality.full}]{ext}",
            "Show Title - 01 [1080p BluRay].mkv",
        ),
    ];
    let mut wrong = Vec::new();
    for (i, (template, old_name)) in cases.into_iter().enumerate() {
        let hash = format!("template{i}");
        let (fx, season) = worse_release_under_a_template(&hash, true, template, old_name).await;
        sqlx::query(
            "INSERT INTO series_episode_metadata (series_id, episode_number, title_english)
             VALUES (?, 1, 'A Beginning')",
        )
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
        run_recording_deletes(&fx, &hash, &["[New] Show Title - 01 (480p WEB-DL).mkv"]).await;
        let (names, tag) = (video_names(&season), tag_of_episode_1(&fx).await);
        if names != [old_name] || tag.2 != BD_TITLE {
            wrong.push(format!("{template}: {names:?} tag={}", tag.1));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A person's pick replaces that file and no other: not one somebody added
/// under a word of their own, on record for the episode by the library
/// scan, and not another episode's.
#[tokio::test]
async fn a_picked_release_replaces_only_the_file_the_template_names() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let quality = "{episode.number:00} [{quality.full}]{ext}";
    let group = "{episode.number:00} [{group}]{ext}";
    for (hash, template, old_name, new_name) in [
        (
            "pickquality",
            quality,
            "01 [1080p BluRay].mkv",
            "01 [480p WEB-DL].mkv",
        ),
        ("pickgroup", group, "01 [Old].mkv", "01 [New].mkv"),
    ] {
        let (fx, season) = worse_release_under_a_template(hash, false, template, old_name).await;
        let others = [
            "01 [Commentary].mkv",
            "01 [1080p BluRay] [Commentary].mkv",
            "OVA 01.mkv",
            "02 [1080p BluRay].mkv",
            "02 [Old].mkv",
        ];
        // The scan files an added file under its own name, or, for an
        // episode it knew nothing of, under the grab that lists it.
        for (name, release) in [
            (others[0], others[0]),
            (others[1], others[1]),
            (others[2], BD_TITLE),
        ] {
            std::fs::write(season.join(name), name).unwrap();
            sqlx::query(
                "INSERT INTO episode_grab_history
                     (series_id, episode_number, quality_tag, release_title, file_name, state)
                 VALUES (?, 1, 'BD-1080p', ?, ?, 'completed')",
            )
            .bind(fx.series_id)
            .bind(release)
            .bind(name)
            .execute(&fx.db)
            .await
            .unwrap();
        }
        for name in &others[3..] {
            std::fs::write(season.join(name), name).unwrap();
        }

        run_recording_deletes(&fx, hash, &["[New] Show Title - 01 (480p WEB-DL).mkv"]).await;

        let mut expected: Vec<String> = others.map(String::from).to_vec();
        expected.push(new_name.to_string());
        expected.sort();
        assert_eq!(video_names(&season), expected, "{template}");
        assert_eq!(tag_of_episode_1(&fx).await.2, WEB_480_TITLE);
    }
}

/// The name of a file the template named is made again from every source
/// it can write and the resolution the name states.
#[test]
fn a_quality_the_template_wrote_is_found_again() {
    use crate::services::naming::{QUALITY_SOURCES, quality_full, quality_source_label};
    for (source, remux, kind) in [
        ("BluRay", false, ""),
        ("BluRay", true, ""),
        ("Web", false, ""),
        ("Web", false, "WEB-DL"),
        ("Web", false, "WEBRip"),
        ("DVD", false, ""),
        ("HDTV", false, ""),
        ("TV", false, ""),
        ("Unknown", false, ""),
    ] {
        let label = quality_source_label(source, remux, kind);
        assert!(QUALITY_SOURCES.contains(&label.as_str()), "{label}");
        for resolution in ["2160p", "1080p", "720p", "576p", "480p", ""] {
            let quality = quality_full(resolution, &label);
            for name in [format!("01 [{quality}].mkv"), format!("01 {quality}.mkv")] {
                assert_eq!(
                    post_processing::quality_from_name(&name).0,
                    resolution,
                    "{name}"
                );
            }
        }
    }
}

/// A file Ryokan only found has no release to score, so a release of its
/// own quality never replaces it for Custom Format score. One it grabbed
/// has.
#[tokio::test]
async fn an_automatic_grab_takes_no_score_upgrade_over_a_file_ryokan_found() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[New] Show Title - 01 (480p WEB-DL).mkv"];
    let title = WEB_480_TITLE;
    for (hash, grabbed) in [("foundfile", false), ("grabbedfile", true)] {
        let fx = seed_import_fixture(hash, title, &[1], false, &files).await;
        write_sources(&fx, &files);
        sqlx::query(
            "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080',
                 custom_format_cutoff_score = 10000 WHERE id = 1",
        )
        .execute(&fx.db)
        .await
        .unwrap();
        let scored = r#"{"name": "New", "specifications": [{"name": "New",
            "implementation": "ReleaseTitleSpecification", "negate": false, "required": false,
            "fields": {"value": "\\[New\\]"}}]}"#;
        *fx.state.custom_formats.write().await = Arc::new(vec![
            crate::services::custom_formats::compile_from_json(scored, 300, 1).unwrap(),
        ]);
        grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
            .await
            .unwrap();
        write_library_episode(&fx, 1);
        // The library scan's row: the file's own name for a release.
        let own_name = "[Old] Show Title - 01 (480p WEB-DL).mkv";
        let web = crate::services::source::classify_release_sync(own_name, None);
        assert!(
            crate::models::episode_tags::record_file_on_disk(
                &fx.db,
                fx.series_id,
                1,
                &web,
                own_name,
                "Show Title - S01E01.mkv",
                13,
                false,
            )
            .await
            .unwrap()
        );
        if grabbed {
            seed_imported_grab(&fx, "oldweb", own_name, &[1], "hardlink").await;
        }

        run_recording_deletes(&fx, hash, &files).await;

        let (body, state) = if grabbed {
            ("video content", "imported")
        } else {
            (OLD_BODY, "failed")
        };
        assert_eq!(library_bodies(&fx), vec![body], "grabbed: {grabbed}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, state);
    }
}

/// The files of an automatic pack that are no upgrade are left out, the
/// rest lands, and the download is kept.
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

/// Every path where Ryokan picks the release marks its grab automatic,
/// and no path where a person picks one may. The mark is written with the
/// row (`GrabAhead::automatic`), never after the client answers, or a
/// process that died in between leaves a person's pick.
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
    for (search, mark) in [
        (
            "src/handlers/library/search/auto_search.rs",
            ".found_by_search()",
        ),
        (
            "src/handlers/library/search/interactive.rs",
            ".found_by_batch_search()",
        ),
    ] {
        assert!(
            read(search).contains(mark),
            "{search} chooses the release a person asked for and does not say so"
        );
    }
}

/// An automatic grab's row says so from the moment it is written, so a
/// row the reconcile imports after a stop before the client answered
/// still can't replace a pinned file.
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
            usenet_post: None,
            hash,
            torrent_name: title,
            series_id: fx.series_id,
            is_batch: false,
            download_client_id: Some(1),
            source_url: "magnet:?xt=urn:btih:aaaabbbbccccddddeeeeffff1111222233334444",
            automatic: true,
            indexer_id: None,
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

/// The pass lists each client once, then imports grab by grab. A grab not
/// yet in that list is judged "over a minute old" by when the list was
/// taken, not by the clock after a slow import ahead of it.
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

/// A download cancelled while an earlier import of the pass ran is not
/// imported, though the list called it complete.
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
    // Cancelled, as Cancel download does, while the first import asks
    // for its files.
    client.on_get_files = Some(format!(
        "UPDATE grabbed_torrents SET state = 'removed' WHERE id = {cancelled}"
    ));
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(grab_state(&fx, cancelled).await, "removed");
    assert_eq!(landed(&fx).len(), 1, "only the first grab's file landed");
}

/// The same cancel, of the grab whose file list the import is waiting
/// for. The import reads the row again once the client has answered,
/// under the gate a cancel takes (`grabbed_torrents::begin_filing`).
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

/// With post-processing off a finished download is only marked done,
/// and one cancelled after the pass read its grabs stays cancelled.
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

/// The other order: once the import is placing files, a person can't end
/// the grab. Held after the new file is in place and before the row says
/// so: the cancel is told the grab is being imported and changes nothing.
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
    let listed = ["beingfiled", "filedover"].map(|hash| seeding(hash, &fx.source_dir));
    let client = ScriptedClient::new(listed.to_vec()).with_files("beingfiled", &files);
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

/// Disabling a client keeps its grabs' client stamp, the one thing that
/// says which client to ask. Once enabled again the grab is found there,
/// not looked for in the default client and marked removed.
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

/// The torrent is saved in a subfolder of the client's download folder (a
/// category with its own save path), and the row has a Download path. The
/// subfolder is kept under the mapped path.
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

/// An rTorrent pack, open or closed (rTorrent then reports no base path),
/// is imported from its own folder below the mapped path.
#[tokio::test]
async fn an_rtorrent_pack_is_imported_from_its_own_folder() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";
    let folder = "[G] Show Title (Season 01) [BD 1080p]";
    let files = ["[G] ShoTai - S01E01.mkv", "[G] ShoTai - S01E02.mkv"];
    for (closed, mapped) in [(false, false), (false, true), (true, false), (true, true)] {
        let fx = seed_import_fixture(HASH, folder, &[1, 2], true, &[]).await;
        cache_detail(&fx, 2).await;
        let pack = fx.source_dir.join("complete").join("ryokan").join(folder);
        std::fs::create_dir_all(&pack).unwrap();
        for file in files {
            std::fs::write(pack.join(file), b"video content").unwrap();
        }
        let local = fx.source_dir.to_string_lossy().to_string();
        let remote = if mapped { "/downloads" } else { &local };
        if mapped {
            sqlx::query("UPDATE download_clients SET download_path = ? WHERE id = 1")
                .bind(&local)
                .execute(&fx.db)
                .await
                .unwrap();
        }
        let mut item =
            RtorrentItem::pack(HASH, &format!("{remote}/complete/ryokan"), folder, &files);
        if closed {
            item.base_path = String::new();
        }
        let (_server, client) = item.serve().await;
        install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

        post_processing::run_once(&fx.state).await;

        let case = format!("closed={closed} mapped={mapped}");
        assert_eq!(
            verification(&fx).await.as_deref(),
            Some("verified"),
            "{case}"
        );
        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{case}");
        assert_eq!(landed(&fx).len(), 2, "{case}");
        let stamped = grabbed_torrents::get_client_content_path(&fx.db, fx.grab_id).await;
        assert_eq!(Path::new(&stamped), pack, "{case}");
    }
}

/// A blank Download path means no mapping, never the legacy
/// `config.<client>_download_path`.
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

/// A cached cover for the fixture's series, which an import copies into
/// the series' folder. Returns the cached file.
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

/// A series' files can't be deleted in the middle of an import into it,
/// or the import would make the folder again for its sidecars. Held where
/// the old download leaves the client, after the file landed and before
/// the sidecars.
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
    let listed = ["deletedmid", "oldheld"].map(|hash| seeding(hash, &fx.source_dir));
    let client = ScriptedClient::new(listed.to_vec()).with_files("deletedmid", &files);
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

// ── A one-film part's own film ───────────────────────────────────────

/// A pack of three films numbered 1 to 3, narrowed for the second: only
/// `S09E02` downloads. The part is one film with one film before it (a
/// relations rule), and the next part, a sequel, is in the library. The
/// import's auto-expand retry used to send the film to the next part,
/// where it replaced that part's film. It lands as the part's episode 1.
#[tokio::test]
async fn a_narrowed_film_pack_lands_the_film_as_its_parts_episode_one() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - S09E01 - First.mkv",
        "[G] Show Title - S09E02 - Second.mkv",
        "[G] Show Title - S09E03 - Third.mkv",
    ];
    let fx = seed_import_fixture(
        "filmpack",
        "[G] Show Title Films (BD 1080p)",
        &[1],
        true,
        &files,
    )
    .await;
    let third = crate::test_support::seed_series(&fx.db, 9003, "Show Title Part 3").await;
    for (id, offset) in [(fx.series_id, 1), (third, 2)] {
        sqlx::query(
            "UPDATE series SET format = 'MOVIE', episodes = 1, cumulative_prior_episodes = ?, \
             cumulative_offset_source = 'rule' WHERE id = ?",
        )
        .bind(offset)
        .bind(id)
        .execute(&fx.db)
        .await
        .unwrap();
    }
    let sequel = crate::services::anilist::RelatedEntry {
        id: 9003,
        id_mal: None,
        title_romaji: "Show Title Part 3: Third".to_string(),
        title_english: "Show Title Part 3: Third".to_string(),
        title_native: String::new(),
        cover_url: String::new(),
        format: "MOVIE".to_string(),
        status: "FINISHED".to_string(),
        status_display: "Finished".to_string(),
        episodes: Some(1),
        relation_type: "SEQUEL".to_string(),
        season_year: Some(2020),
        media_type: "ANIME".to_string(),
    };
    cache_detail(&fx, 1).await;
    let mut detail = crate::models::metadata_cache::get_by_series_id(&fx.db, fx.series_id)
        .await
        .unwrap()
        .unwrap()
        .detail;
    detail.title_english = "Show Title Part 2: Second".to_string();
    detail.title_romaji = "Show Title Part 2: Second".to_string();
    detail.format = "MOVIE".to_string();
    detail.relations = vec![sequel];
    crate::models::metadata_cache::upsert(&fx.db, fx.series_id, 1, None, &detail)
        .await
        .unwrap();
    write_sources(&fx, &files[1..2]);
    let mut client = ScriptedClient::new(vec![seeding("filmpack", &fx.source_dir)])
        .with_files("filmpack", &files);
    for skipped in [0, 2] {
        client.files.get_mut("filmpack").unwrap()[skipped].wanted = false;
    }
    install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

    post_processing::run_once(&fx.state).await;

    let routes = grabbed_torrents::get_series_routes(&fx.db, fx.grab_id)
        .await
        .unwrap();
    assert!(
        routes.iter().all(|r| r.series_id != third),
        "the film was routed to the next part: {:?}",
        routes.iter().map(|r| r.series_id).collect::<Vec<_>>()
    );
    let landed = landed(&fx);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E01"), "{landed:?}");
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
}

// ── A one-episode entry's film ───────────────────────────────────────

/// A film released under its franchise number for a one-episode entry
/// whose offset counts the earlier entries: the lone video is its film,
/// not an episode 3 the grab never claimed, which left the grab waiting
/// until the stall timer failed and blocklisted it.
#[tokio::test]
async fn a_films_lone_video_is_its_episode_one_whatever_its_number() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title Movie 3 - The Film (BD 1080p).mkv"];
    let fx = seed_import_fixture(
        "numberedfilm",
        "[G] Show Title Movie 3 - The Film (BD 1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, cumulative_prior_episodes = 13, \
         cumulative_offset_source = 'walk' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let landed = landed(&fx);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E01"), "{landed:?}");
}

/// EMBER's film (nyaa 1839335): the `10.bits` in its file name read as
/// episode 10, a stranger to the film's grab, which waited until the stall
/// timer failed and blocklisted it.
#[tokio::test]
async fn a_film_whose_name_writes_its_bit_depth_apart_lands() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "Seishun.Buta.Yarou.wa.Randoseru.Girl.no.Yume.wo.Minai.1080p.BDRip.10.bits.DTS.x265-EMBER.mkv",
    ];
    let fx = seed_import_fixture(
        "bitdepthfilm",
        "[EMBER] Seishun Buta Yarou wa Randoseru Girl no Yume wo Minai (2023) (Movie) [BDRip] \
         [1080p HEVC  10 bits DDP] (Rascal Does Not Dream of a Knapsack Kid)",
        &[1],
        false,
        &files,
    )
    .await;
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, \
         title_romaji = 'Seishun Buta Yarou wa Randoseru Girl no Yume wo Minai', \
         title_english = 'Rascal Does Not Dream of a Knapsack Kid' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let landed = landed(&fx);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E01"), "{landed:?}");
}

/// EMBER's film: the height in its file name lost its `p`, and read as
/// episode 1080.
#[tokio::test]
async fn a_film_whose_name_lost_the_p_of_its_height_lands() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["Violet.Evergarden.Gaiden.2019.1080..Dual.Audio.BDRip.10.bits.DD.x265-EMBER.mkv"];
    let fx = seed_import_fixture(
        "heightfilm",
        "[EMBER] Violet Evergarden Gaiden (movie) (2019) [1080p] [Dual-Audio HEVC BDRip]",
        &[1],
        false,
        &files,
    )
    .await;
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, \
         title_romaji = 'Violet Evergarden Gaiden: Eien to Jidou Shuki Ningyou', \
         title_english = 'Violet Evergarden: Eternity and the Auto Memory Doll' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let landed = landed(&fx);
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E01"), "{landed:?}");
}

/// The same name for an entry of several episodes is still a stranger to
/// a grab of episode 1.
#[tokio::test]
async fn a_lone_video_numbered_off_the_grab_is_still_a_stranger_to_a_series() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title Movie 3 - The Film (BD 1080p).mkv"];
    let fx = seed_import_fixture(
        "numberedepisode",
        "[G] Show Title Movie 3 - The Film (BD 1080p)",
        &[1],
        false,
        &files,
    )
    .await;
    sqlx::query("UPDATE series SET format = 'TV', episodes = 12 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(landed(&fx), Vec::<String>::new());
}

/// A one-episode OVA entry whose grab of `[1]` downloaded a TV single of
/// the same name: a stranger, never the entry's file.
#[tokio::test]
async fn a_tv_single_is_not_a_one_episode_entrys_film() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title - 05 (1080p) [ABCD1234].mkv"];
    let fx = seed_import_fixture("tvsingle", files[0], &[1], false, &files).await;
    sqlx::query("UPDATE series SET format = 'OVA', episodes = 1 WHERE id = ?")
        .bind(fx.series_id)
        .execute(&fx.db)
        .await
        .unwrap();
    write_sources(&fx, &files);
    write_library_episode(&fx, 1);

    post_processing::run_once(&fx.state).await;

    assert_eq!(
        (
            state_and_reason(&fx.db, fx.grab_id).await.0,
            library_bodies(&fx)
        ),
        ("pending".to_string(), vec![OLD_BODY.to_string()]),
        "the TV single replaced the OVA's file"
    );
}

/// Another film of the franchise (`Movie 2`) grabbed for the entry titled
/// as the third: a stranger, the entry's film untouched.
#[tokio::test]
async fn another_film_of_the_franchise_is_not_the_entrys_film() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = ["[G] Show Title Movie 2 - Other Film (BD 1080p).mkv"];
    let fx = seed_import_fixture("otherfilm", files[0], &[1], false, &files).await;
    sqlx::query(
        "UPDATE series SET format = 'MOVIE', episodes = 1, \
         title_english = 'Show Title Movie 3: The Film' WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    write_sources(&fx, &files);
    write_library_episode(&fx, 1);

    post_processing::run_once(&fx.state).await;

    assert_eq!(
        (
            state_and_reason(&fx.db, fx.grab_id).await.0,
            library_bodies(&fx)
        ),
        ("pending".to_string(), vec![OLD_BODY.to_string()]),
        "another film replaced the entry's"
    );
}

/// An untagged pack reads as BluRay when its show ended years ago, and when
/// the library folder holds specials. Neither says what the pack is, so it
/// doesn't replace a 2160p file; one that says BD does, on its page too.
#[tokio::test]
async fn a_pack_that_does_not_say_its_source_replaces_no_2160p_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    const UHD: &str = "[Old] Show Title - 01 (WEB-DL 2160p)";
    const UNTAGGED: &str = "[New] Show Title - 01-06 [1080p AV1]";
    const BD: &str = "[New] Show Title - 01-06 [BD 1080p AV1]";
    const STATES: &str = "Video Source: BDMV";
    const MENTIONS: &str = "### Main account with blu-ray encodes";
    for (hash, pack, specials_folder, page, kept) in [
        ("untagged", UNTAGGED, false, "", OLD_BODY),
        ("untaggedspecials", UNTAGGED, true, "", OLD_BODY),
        ("untaggedmention", UNTAGGED, true, MENTIONS, OLD_BODY),
        ("untaggedpage", UNTAGGED, false, STATES, "video content"),
        (
            "untaggedpagespecials",
            UNTAGGED,
            true,
            STATES,
            "video content",
        ),
        ("bdpack", BD, false, "", "video content"),
    ] {
        let body = import_over(hash, pack, true, UHD, true, specials_folder, page).await;
        assert_eq!(body, kept, "{hash}");
    }
}

/// Episode 1 as WEB-1080p on disk, and a downloaded batch Ryokan chose
/// itself over it: AAC files, no source in the title, `page` read by the
/// search. The answer is the grab's state, the file bodies and the tag row.
async fn import_unnamed_batch_with_page(
    hash: &str,
    page: &str,
) -> (String, Vec<String>, (String, String, String)) {
    const PROBE: &str = r#"{"streams":[{"codec_type":"video","codec_name":"hevc","width":1920,"height":1080,"pix_fmt":"yuv420p10le"},{"codec_type":"audio","codec_name":"aac"}]}"#;
    let title = "[New] Show Title (01-12) [1080p][Batch]";
    let files = ["[New] Show Title - 01 [1080p].mkv"];
    let fx = seed_import_fixture(hash, title, &[1], true, &files).await;
    write_sources(&fx, &files);
    crate::models::nyaa_description_cache::upsert(&fx.db, hash, page).await;
    sqlx::query(
        "UPDATE config SET cutoff_source = 'bluray', cutoff_resolution = '1080' WHERE id = 1",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE series SET status = 'FINISHED', season_year = 2021, end_year = 2021 WHERE id = ?",
    )
    .bind(fx.series_id)
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::mark_automatic(&fx.db, fx.grab_id)
        .await
        .unwrap();
    let library_file = write_library_episode(&fx, 1);
    let web_title = "[Old] Show Title - 01 [1080p WEB-DL]";
    let web = crate::services::source::classify_release_sync(web_title, None);
    crate::models::episode_tags::record_grab(
        &fx.db,
        fx.series_id,
        1,
        &web,
        web_title,
        "Old",
        13,
        false,
    )
    .await
    .unwrap();
    crate::models::episode_tags::mark_completed(&fx.db, fx.series_id, &[1])
        .await
        .unwrap();
    // The cached probe stands in for ffprobe, for the download and for the
    // file it lands as.
    let source = fx.source_dir.join(files[0]);
    let meta = std::fs::metadata(&source).unwrap();
    let mtime = meta
        .modified()
        .unwrap()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    for path in [&source, &library_file] {
        crate::models::media_probe_cache::upsert(
            &fx.db,
            path.to_str().unwrap(),
            mtime,
            meta.len() as i64,
            PROBE,
        )
        .await;
    }

    run_recording_deletes(&fx, hash, &files).await;

    let row = sqlx::query_as(
        "SELECT release_title, quality_tag, classification_evidence \
         FROM episode_quality_tags WHERE series_id = ? AND episode_number = 1",
    )
    .bind(fx.series_id)
    .fetch_one(&fx.db)
    .await
    .unwrap();
    (grab_state(&fx, fx.grab_id).await, library_bodies(&fx), row)
}

/// The search took the batch on what its page said. The import has to know
/// that too, or it refuses and blocklists what was just downloaded; and it
/// has to record it, or the next batch of the kind replaces this one.
#[tokio::test]
async fn an_automatic_batch_whose_page_says_bluray_replaces_a_web_file() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (state, bodies, (release, quality, evidence)) =
        import_unnamed_batch_with_page("pagesaysbd", "Video Source: BDMV").await;
    assert_eq!(state, "imported");
    assert_eq!(bodies, vec!["video content"]);
    assert_eq!(release, "[New] Show Title (01-12) [1080p][Batch]");
    assert_eq!(quality, "BD-1080p", "{evidence}");
    // The files were probed, so they did look like WEB.
    assert!(evidence.contains("AAC audio"), "{evidence}");
}

#[tokio::test]
async fn an_automatic_batch_whose_page_only_mentions_bluray_is_refused() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (state, bodies, (release, quality, evidence)) =
        import_unnamed_batch_with_page("pagementionsbd", "### Main account with blu-ray encodes")
            .await;
    assert_eq!(state, "failed");
    assert_eq!(bodies, vec![OLD_BODY]);
    assert_eq!(release, "[Old] Show Title - 01 [1080p WEB-DL]");
    assert_eq!(quality, "WEB-1080p", "{evidence}");
}

/// A media player with a library of its own is asked to clean it.
#[tokio::test]
async fn an_import_says_whether_it_replaced_a_file() {
    use crate::services::notifications::NotificationEvent;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let files = [
        "[G] Show Title - 01 (1080p).mkv",
        "[G] Show Title - 02 (1080p).mkv",
    ];
    let title = "[G] Show Title - 01-02 (1080p)";
    let fx = seed_import_fixture("replacesone", title, &[1, 2], true, &files).await;
    write_sources(&fx, &files);
    write_library_episode(&fx, 1);
    let events = crate::test_support::record_notifications(&fx.state).await;

    post_processing::run_once(&fx.state).await;
    // Each file is flagged for review too.
    let mut replaced: Vec<(i32, bool)> = events
        .wait_for(4)
        .await
        .iter()
        .filter_map(|event| match event {
            NotificationEvent::Imported {
                episode_number,
                change,
                ..
            } => {
                assert_eq!(change.titles[0], "Show Title");
                Some((*episode_number, change.file_gone))
            }
            _ => None,
        })
        .collect();
    replaced.sort();
    assert_eq!(replaced, [(1, true), (2, false)]);
}
