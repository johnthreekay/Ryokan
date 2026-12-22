//! A pending grab the client's list lacks: ended as removed, unless the
//! client still has the torrent and only lost Ryokan's label.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{grab_state, seeding};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture};
use super::seed_rules::tracker;
use crate::handlers::library::episodes::episode_download_progress;
use crate::models::grabbed_torrents;
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SeedRules,
    SelectiveOutcome,
};
use crate::services::post_processing;

const HASH: &str = "640d6cd00829d60772a57b708e82bde28c955a34";
const RELEASE: &str =
    "[Erai-raws] Sousou no Frieren 2nd Season - 10 [480p CR WEB-DL AVC AAC][MultiSub][CB03FE4F]";

/// Lists its torrent only once it has been taken back.
struct Restarted {
    item: DownloadItem,
    answer: Result<bool, String>,
    labeled: Mutex<bool>,
    ratio: Mutex<Option<f64>>,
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
        Ok(labeled.then(|| self.item.clone()).into_iter().collect())
    }
    async fn reclaim(&self, hash: &str, grab_age_secs: i64) -> Result<bool, String> {
        assert_eq!(hash, HASH);
        assert!((290..400).contains(&grab_age_secs), "{grab_age_secs}");
        if self.answer == Ok(true) {
            *self.labeled.lock().unwrap() = true;
        }
        self.answer.clone()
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
        panic!("nothing is deleted from the client")
    }
    async fn set_file_wanted(
        &self,
        _hash: &str,
        _ids: &[usize],
        _wanted: bool,
    ) -> Result<(), String> {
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
async fn missing_grab(answer: Result<bool, String>) -> (ImportFixture, Arc<Restarted>) {
    let fx = seed_import_fixture(HASH, RELEASE, &[10], false, &[]).await;
    let indexer = tracker(&fx).await;
    grabbed_torrents::set_indexer_attribution(&fx.db, fx.grab_id, Some(indexer), true, false)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-5 minutes') WHERE id = ?",
    )
    .bind(fx.grab_id)
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::set_narrowed(&fx.db, fx.grab_id)
        .await
        .unwrap();
    let client = Arc::new(Restarted {
        item: DownloadItem {
            state_kind: DownloadItemState::Downloading,
            progress: 0.3,
            ..seeding(HASH, &fx.source_dir)
        },
        answer,
        labeled: Mutex::new(false),
        ratio: Mutex::new(None),
    });
    install_pool(&fx.state, vec![(1, client.clone(), true)]).await;
    (fx, client)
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
    let (fx, client) = missing_grab(Ok(true)).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    // The files kept and the seed limits went with the label. The limits
    // are back within the pass, the files are for the next one.
    assert_eq!(owed(&fx).await, (1, 0));
    assert_eq!(*client.ratio.lock().unwrap(), Some(2.0));
}

#[tokio::test]
async fn a_download_the_client_does_not_have_is_ended_and_one_it_cannot_say_waits() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (answer, state) in [
        (Ok(false), "removed"),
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
    for (answer, state) in [(Ok(true), "pending"), (Ok(false), "removed")] {
        let (fx, _client) = missing_grab(answer.clone()).await;
        let poll = || {
            episode_download_progress(
                axum::extract::State(fx.state.clone()),
                axum::extract::Path(fx.series_id),
            )
        };

        let first = poll().await.expect("poll").0;
        assert!(first.is_empty());

        assert_eq!(grab_state(&fx, fx.grab_id).await, state);
        let shown = poll().await.expect("poll").0;
        assert_eq!(shown.len(), usize::from(answer == Ok(true)));
    }
}
