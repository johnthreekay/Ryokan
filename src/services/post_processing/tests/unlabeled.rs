//! A pending grab the client's list lacks: ended as removed, unless the
//! client still has the torrent and only lost Ryokan's label.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{grab_state, landed, seeding};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture};
use super::seed_rules::tracker;
use crate::handlers::grab::{GrabConfirmForm, grab_confirm};
use crate::handlers::library::episodes::episode_download_progress;
use crate::models::{grabbed_torrents, pending_grabs};
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SeedRules,
    SelectiveOutcome, Unlisted,
};
use crate::services::post_processing;

const HASH: &str = "640d6cd00829d60772a57b708e82bde28c955a34";
const RELEASE: &str =
    "[Erai-raws] Sousou no Frieren 2nd Season - 10 [480p CR WEB-DL AVC AAC][MultiSub][CB03FE4F]";

/// Lists its torrent only while that is labeled.
pub(super) struct Restarted {
    pub(super) item: Mutex<DownloadItem>,
    /// What it says of its unlabeled torrent.
    answer: Result<Unlisted, String>,
    /// `None`: it does not say.
    pub(super) up_for_secs: Mutex<Option<i64>>,
    pub(super) labeled: Mutex<bool>,
    pub(super) ratio: Mutex<Option<f64>>,
    pub(super) files: Mutex<Vec<DownloadFile>>,
    /// The grab's `narrowing_owed` when the label was put back.
    owed_at_the_label: Mutex<Option<i64>>,
    db: sqlx::SqlitePool,
    /// The series page to poll once, after a list is taken and before it
    /// is handed over.
    page: Mutex<Option<(crate::AppState, i64)>>,
}

impl Restarted {
    fn new(fx: &ImportFixture, item: DownloadItem, answer: Result<Unlisted, String>) -> Self {
        Self {
            item: Mutex::new(item),
            answer,
            up_for_secs: Mutex::new(Some(60)),
            labeled: Mutex::new(false),
            ratio: Mutex::new(None),
            files: Mutex::new(vec![]),
            owed_at_the_label: Mutex::new(None),
            db: fx.db.clone(),
            page: Mutex::new(None),
        }
    }

    pub(super) fn set_wanted(&self, ids: &[usize], wanted: bool) {
        let mut files = self.files.lock().unwrap();
        for &id in ids {
            files[id].wanted = wanted;
        }
    }
}

#[async_trait]
impl DownloadClient for Restarted {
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
        Ok(SelectiveOutcome::AwaitingFiles)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        let labeled = *self.labeled.lock().unwrap();
        let page = self.page.lock().unwrap().take();
        if let Some((state, series_id)) = page {
            let _ = episode_download_progress(State(state), Path(series_id)).await;
        }
        Ok(labeled
            .then(|| self.item.lock().unwrap().clone())
            .into_iter()
            .collect())
    }
    async fn why_unlisted(&self, hash: &str, grab_age_secs: i64) -> Result<Unlisted, String> {
        assert_eq!(hash, HASH);
        assert!((290..400).contains(&grab_age_secs), "{grab_age_secs}");
        if *self.labeled.lock().unwrap() {
            return Ok(Unlisted::Listed);
        }
        self.answer.clone()
    }
    async fn started_within(&self, secs: i64) -> Result<bool, String> {
        let up_for = self.up_for_secs.lock().unwrap();
        up_for.map(|up| up < secs).ok_or("no answer".to_string())
    }
    async fn label_again(&self, _hash: &str) -> Result<(), String> {
        let owed = sqlx::query_scalar("SELECT narrowing_owed FROM grabbed_torrents")
            .fetch_one(&self.db)
            .await
            .unwrap();
        *self.owed_at_the_label.lock().unwrap() = Some(owed);
        *self.labeled.lock().unwrap() = true;
        Ok(())
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(self.files.lock().unwrap().clone())
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, _hash: &str) -> Result<(), String> {
        let mut item = self.item.lock().unwrap();
        if item.state_kind == DownloadItemState::Paused {
            item.state_kind = DownloadItemState::Downloading;
        }
        Ok(())
    }
    async fn delete(&self, _hash: &str, _delete_files: bool) -> Result<(), String> {
        panic!("nothing is deleted from the client")
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        ids: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        self.set_wanted(ids, wanted);
        Ok(())
    }
    async fn set_seed_rules(&self, _hash: &str, rules: SeedRules) -> Result<(), String> {
        *self.ratio.lock().unwrap() = rules.ratio;
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "Transmission"
    }
}

/// A grab five minutes old, narrowed and under its tracker's seed rules,
/// whose client answers `answer` when asked for it.
async fn missing_grab(answer: Result<Unlisted, String>) -> (ImportFixture, Arc<Restarted>) {
    let fx = seed_import_fixture(HASH, RELEASE, &[10], false, &[]).await;
    let indexer = tracker(&fx).await;
    grabbed_torrents::set_indexer_attribution(&fx.db, fx.grab_id, Some(indexer), true, false)
        .await
        .unwrap();
    grabbed_five_minutes_ago(&fx).await;
    grabbed_torrents::set_narrowed(&fx.db, fx.grab_id)
        .await
        .unwrap();
    let item = DownloadItem {
        state_kind: DownloadItemState::Downloading,
        progress: 0.3,
        ..seeding(HASH, &fx.source_dir)
    };
    let client = Arc::new(Restarted::new(&fx, item, answer));
    install_pool(&fx.state, vec![(1, client.clone(), true)]).await;
    (fx, client)
}

async fn grabbed_five_minutes_ago(fx: &ImportFixture) {
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-5 minutes'), \
             picked_sent_at = datetime('now', '-5 minutes')",
    )
    .execute(&fx.db)
    .await
    .unwrap();
}

/// The warnings that say a label was lost.
async fn said_lost(fx: &ImportFixture) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT message FROM logs WHERE level = 'warn' AND message LIKE '%lost its label%'",
    )
    .fetch_all(&fx.db)
    .await
    .unwrap()
}

async fn owed(fx: &ImportFixture) -> (i64, i64) {
    sqlx::query_as("SELECT narrowing_owed, seed_rules_owed FROM grabbed_torrents WHERE id = ?")
        .bind(fx.grab_id)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_download_that_only_lost_its_label_stays_the_grabs() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = missing_grab(Ok(Unlisted::LostLabel)).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    // Owed before the label is back: an import never finds the pack
    // labeled and not known to be whole again.
    assert_eq!(*client.owed_at_the_label.lock().unwrap(), Some(1));
    // The files kept and the seed limits went with the label. The limits
    // are back within the pass, the files are for the next one.
    assert_eq!(owed(&fx).await, (1, 0));
    assert_eq!(*client.ratio.lock().unwrap(), Some(2.0));
}

#[tokio::test]
async fn a_download_the_client_does_not_have_is_ended_and_one_it_cannot_say_waits() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (answer, state) in [
        (Ok(Unlisted::NotOurs), "removed"),
        (Err("no answer".to_string()), "pending"),
    ] {
        let (fx, client) = missing_grab(answer).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, state);
        assert_eq!(owed(&fx).await, (2, 0));
        assert_eq!(*client.ratio.lock().unwrap(), None);
    }
}

/// The open series page asks every few seconds, before the import pass.
#[tokio::test]
async fn the_series_page_takes_it_back_too() {
    for (answer, state) in [
        (Unlisted::LostLabel, "pending"),
        (Unlisted::NotOurs, "removed"),
    ] {
        let (fx, _client) = missing_grab(Ok(answer)).await;
        let poll = || episode_download_progress(State(fx.state.clone()), Path(fx.series_id));

        let first = poll().await.expect("poll").0;
        assert!(first.is_empty());

        assert_eq!(grab_state(&fx, fx.grab_id).await, state);
        let shown = poll().await.expect("poll").0;
        assert_eq!(shown.len(), usize::from(answer == Unlisted::LostLabel));
    }
}

/// A pass can work for minutes on the list it took first. The open series
/// page takes the grab back in that time.
#[tokio::test]
async fn a_pass_does_not_end_what_the_series_page_took_back() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = missing_grab(Ok(Unlisted::LostLabel)).await;
    *client.page.lock().unwrap() = Some((fx.state.clone(), fx.series_id));

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    assert_eq!(said_lost(&fx).await.len(), 1);
}

const PACK: &str = "[Group] Show Title (01-03) (480p) [Batch]";
const PACK_FILES: [&str; 3] = [
    "Show Title - 01 (480p).mkv",
    "Show Title - 02 (480p).mkv",
    "Show Title - 03 (480p).mkv",
];

/// [`PACK`] grabbed in the file picker five minutes ago with these of its
/// files ticked, for a library that has better copies of episodes 1 and 2.
/// Every file of it is on disk.
pub(super) async fn picked_grab(ticked: &[usize]) -> (ImportFixture, Restarted) {
    // A confirm starts auto-expand, which asks the metadata providers.
    for base in [
        "RYOKAN_ANILIST_API_BASE",
        "JIKAN_API_BASE",
        "RYOKAN_KITSU_API_BASE",
    ] {
        unsafe { std::env::set_var(base, "http://127.0.0.1:9") };
    }
    let mut fx = seed_import_fixture("other", PACK, &[1], true, &[]).await;
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&fx.db)
        .await
        .unwrap();
    let season = fx.media_root.path().join("Show Title").join("Season 01");
    std::fs::create_dir_all(&season).unwrap();
    for ep in 1..=2 {
        let name = format!("Show Title - S01E0{ep} [Bluray-1080p].mkv");
        std::fs::write(season.join(name), b"my own bluray").unwrap();
    }
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for name in PACK_FILES {
        std::fs::write(fx.source_dir.join(name), b"from the pack").unwrap();
    }
    let client = || {
        let client = Restarted::new(&fx, seeding(HASH, &fx.source_dir), Ok(Unlisted::LostLabel));
        *client.files.lock().unwrap() = PACK_FILES
            .iter()
            .map(|name| DownloadFile {
                name: name.to_string(),
                size: 13,
                progress: 1.0,
                wanted: true,
            })
            .collect();
        client
    };
    install_pool(&fx.state, vec![(1, Arc::new(client()), true)]).await;

    let release = serde_json::json!({"title": PACK, "is_batch": true}).to_string();
    let listed = serde_json::json!(PACK_FILES.map(|name| serde_json::json!({
        "name": name, "size": 13
    })));
    pending_grabs::create(
        &fx.db,
        "picked",
        HASH,
        "Transmission",
        None,
        Some(fx.series_id),
        &release,
        true,
        Some(1),
    )
    .await
    .unwrap();
    pending_grabs::set_file_list(&fx.db, "picked", &listed.to_string())
        .await
        .unwrap();
    let _ = grab_confirm(
        State(fx.state.clone()),
        Json(GrabConfirmForm {
            preview_id: "picked".into(),
            wanted_indices: ticked.to_vec(),
            unblock: false,
        }),
    )
    .await
    .expect("confirm");
    grabbed_five_minutes_ago(&fx).await;
    let restarted = client();
    fx.grab_id = sqlx::query_scalar("SELECT id FROM grabbed_torrents")
        .fetch_one(&fx.db)
        .await
        .unwrap();
    (fx, restarted)
}

/// What each file in the library's season folder holds.
pub(super) fn library(fx: &ImportFixture) -> Vec<String> {
    let season = fx.media_root.path().join("Show Title").join("Season 01");
    landed(fx)
        .iter()
        .map(|name| std::fs::read_to_string(season.join(name)).unwrap())
        .collect()
}

/// The client comes back wanting every file. The ones a person had unticked
/// must not land over the better copies the library has.
#[tokio::test]
async fn files_unticked_in_the_picker_stay_out_after_the_client_forgot_the_choice() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (ticked, state, from_the_pack) in [(vec![2], "removed", 0), (vec![0, 1, 2], "imported", 3)]
    {
        let (fx, client) = picked_grab(&ticked).await;
        install_pool(&fx.state, vec![(1, Arc::new(client), true)]).await;

        for _ in 0..2 {
            post_processing::run_once(&fx.state).await;
        }

        let held = library(&fx);
        let packed = held.iter().filter(|held| *held == "from the pack");
        assert_eq!(
            (
                grab_state(&fx, fx.grab_id).await.as_str(),
                packed.count(),
                held.len()
            ),
            (state, from_the_pack, from_the_pack.max(2)),
            "{ticked:?} {held:?}"
        );
        assert_eq!(
            said_lost(&fx).await.len(),
            1,
            "the log says what became of it"
        );
    }
}
