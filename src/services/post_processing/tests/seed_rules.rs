//! An indexer's seed rules reach a download the client could not be told
//! about at the grab (`post_processing::seed_rules`), and the
//! finished-seed sweep keeps its hands off until they have.

use crate::models::indexers::{IndexerForm, KIND_TORZNAB, insert as insert_indexer};
use crate::models::{download_clients, grabbed_torrents};
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SeedRules,
    SelectiveOutcome, stamp_seed_rules,
};
use crate::services::post_processing;
use async_trait::async_trait;
use std::sync::{Arc, Mutex};

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::landed;
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, write_sources};

const TITLE: &str = "[Group] Show Title - 01 [1080p HEVC x265 10Bit][AAC]";
const FILE: &str = "[Group] Show Title - 01 [1080p HEVC][FD18CFA0].mkv";
const HASH: &str = "5bbe33b6a751826bae8a8dc267cc4acaeaf5e3b8";

/// A torrent client holding one finished torrent. Until it is given rules
/// of its own the torrent stops at the client's limit, which it is at.
struct OneTorrent {
    save_path: String,
    state: Mutex<TorrentState>,
    /// A client with no per-torrent limits (rTorrent).
    no_limits: bool,
}

#[derive(Default)]
struct TorrentState {
    listed: bool,
    stopped: bool,
    rules: Option<(Option<f64>, Option<u64>)>,
    /// `set_seed_rules` fails while set.
    refuses: bool,
    /// `set_seed_rules` never answers while set.
    hangs: bool,
    calls: Vec<String>,
}

impl OneTorrent {
    fn new(fx: &ImportFixture, stopped: bool) -> Self {
        Self {
            save_path: fx.source_dir.to_string_lossy().into_owned(),
            state: Mutex::new(TorrentState {
                listed: true,
                stopped,
                ..Default::default()
            }),
            no_limits: false,
        }
    }

    fn set(&self, change: impl FnOnce(&mut TorrentState)) {
        change(&mut self.state.lock().unwrap());
    }

    /// Every write since the last look: `rules <hash>`, `resume <hash>`,
    /// `delete <hash>`.
    fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().calls)
    }

    fn rules(&self) -> Option<(Option<f64>, Option<u64>)> {
        self.state.lock().unwrap().rules
    }
}

#[async_trait]
impl DownloadClient for OneTorrent {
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
        let state = self.state.lock().unwrap();
        if !state.listed {
            return Ok(vec![]);
        }
        Ok(vec![DownloadItem {
            hash: HASH.to_string(),
            name: TITLE.to_string(),
            size: 13,
            progress: 1.0,
            dlspeed: 0,
            state: String::new(),
            category: "anime".to_string(),
            eta: 0,
            save_path: self.save_path.clone(),
            content_path: String::new(),
            state_kind: if state.stopped {
                DownloadItemState::PausedComplete
            } else {
                DownloadItemState::Seeding
            },
            seeding_done: state.stopped && state.rules.is_none(),
        }])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(vec![DownloadFile {
            name: FILE.to_string(),
            size: 13,
            progress: 1.0,
            wanted: true,
        }])
    }
    async fn pause(&self, _hash: &str) -> Result<(), String> {
        Ok(())
    }
    async fn resume(&self, hash: &str) -> Result<(), String> {
        self.set(|s| {
            s.stopped = false;
            s.calls.push(format!("resume {hash}"));
        });
        Ok(())
    }
    async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
        self.set(|s| s.calls.push(format!("delete {hash}")));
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
        "torrent"
    }
    async fn set_seed_rules(&self, hash: &str, rules: SeedRules) -> Result<(), String> {
        let hangs = self.state.lock().unwrap().hangs;
        if hangs {
            std::future::pending::<()>().await;
        }
        let mut state = self.state.lock().unwrap();
        state.calls.push(format!("rules {hash}"));
        if state.refuses || self.no_limits {
            return Err("not in the session".to_string());
        }
        // Like the real clients: a hash they don't hold changes nothing.
        if hash == HASH {
            state.rules = Some((rules.ratio, rules.time_minutes));
        }
        Ok(())
    }
    fn takes_seed_rules(&self) -> bool {
        !self.no_limits
    }
}

/// A tracker with a ratio and a seed time.
pub(super) async fn tracker(fx: &ImportFixture) -> i64 {
    insert_indexer(
        &fx.db,
        IndexerForm {
            name: "tracker",
            kind: KIND_TORZNAB,
            url: "http://indexer.test/api",
            api_key: "key",
            priority: 25,
            enabled: true,
            is_private_tracker: true,
            whole_torrents: false,
            seed_ratio: Some(2.0),
            seed_time_minutes: Some(4320),
            min_seeders: 0,
            request_timeout_secs: None,
            download_client_id: None,
            rss_enabled: false,
            categories: "",
        },
    )
    .await
    .unwrap()
}

/// A grab from [`tracker`] under `hash` (`""`: the release was listed
/// without one), as a grab path leaves it, with its file downloaded.
async fn grabbed(hash: &str) -> ImportFixture {
    let fx = seed_import_fixture(hash, TITLE, &[1], false, &[]).await;
    write_sources(&fx, &[FILE]);
    fx
}

async fn stamp(fx: &ImportFixture, client: &OneTorrent, hash: &str) {
    let indexer = tracker(fx).await;
    assert!(
        stamp_seed_rules(&fx.db, client, fx.grab_id, hash, Some(indexer)).await,
        "the row keeps to the tracker's rules either way"
    );
}

async fn install(fx: &ImportFixture, client: &Arc<OneTorrent>) {
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
}

async fn owed(fx: &ImportFixture) -> bool {
    sqlx::query_scalar("SELECT seed_rules_owed FROM grabbed_torrents WHERE id = ?")
        .bind(fx.grab_id)
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

async fn sweep(fx: &ImportFixture) -> post_processing::client_cleanup::SweepReport {
    post_processing::sweep_finished_seeds_now(&fx.state)
        .await
        .unwrap()
}

const RULES: Option<(Option<f64>, Option<u64>)> = Some((Some(2.0), Some(4320)));

/// The usual private tracker: no info-hash in the listing. The rules go
/// out once the download is found.
#[tokio::test]
async fn a_grab_with_no_hash_gets_its_seed_rules_once_its_download_is_found() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed("").await;
    let client = Arc::new(OneTorrent::new(&fx, false));
    stamp(&fx, &client, "").await;
    assert_eq!(
        client.calls(),
        Vec::<String>::new(),
        "no hash to set them by"
    );
    assert!(owed(&fx).await);

    install(&fx, &client).await;
    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx).len(), 1);
    assert_eq!(client.calls(), vec![format!("rules {HASH}")]);
    assert_eq!(client.rules(), RULES);
    assert!(!owed(&fx).await);

    // Once: what a person changes in the client afterwards stands.
    post_processing::run_once(&fx.state).await;
    assert_eq!(client.calls(), Vec::<String>::new());
}

/// The client's own limit came first. The torrent is started again under
/// the tracker's, and the sweep does not take it for finished.
#[tokio::test]
async fn a_torrent_stopped_at_the_clients_own_limit_goes_on_seeding() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed("").await;
    download_clients::set_remove_completed(&fx.db, 1, true)
        .await
        .unwrap();
    let client = Arc::new(OneTorrent::new(&fx, true));
    stamp(&fx, &client, "").await;
    install(&fx, &client).await;

    // The client can't take the rules yet: the torrent stays put.
    client.set(|s| s.refuses = true);
    post_processing::run_once(&fx.state).await;
    let report = sweep(&fx).await;
    assert_eq!((report.removed, report.waiting), (0, 1), "{report:?}");
    assert_eq!(client.calls(), vec![format!("rules {HASH}")]);
    assert!(owed(&fx).await);

    client.set(|s| s.refuses = false);
    post_processing::run_once(&fx.state).await;
    let report = sweep(&fx).await;
    assert_eq!((report.removed, report.waiting), (0, 1), "{report:?}");
    assert_eq!(
        client.calls(),
        vec![
            format!("rules {HASH}"),
            format!("resume {HASH}"),
            format!("rules {HASH}")
        ]
    );
    assert_eq!(client.rules(), RULES);
    assert!(!owed(&fx).await);
}

/// qBittorrent answers an add before it has the `.torrent`, and a link
/// behind a slow proxy outlasts the wait at the grab. The rules follow
/// when the torrent is there, already stopped at a global ratio of 0.
#[tokio::test]
async fn rules_that_failed_at_the_grab_are_set_when_the_torrent_is_there() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed(HASH).await;
    download_clients::set_remove_completed(&fx.db, 1, true)
        .await
        .unwrap();
    let client = Arc::new(OneTorrent::new(&fx, true));
    client.set(|s| {
        s.refuses = true;
        s.listed = false;
    });
    stamp(&fx, &client, HASH).await;
    assert!(owed(&fx).await, "the row says the client has no rules yet");
    install(&fx, &client).await;

    // Still being fetched.
    post_processing::run_once(&fx.state).await;
    assert_eq!(client.calls(), vec![format!("rules {HASH}")]);
    assert!(owed(&fx).await);

    client.set(|s| {
        s.refuses = false;
        s.listed = true;
    });
    post_processing::run_once(&fx.state).await;
    let report = sweep(&fx).await;

    assert_eq!(landed(&fx).len(), 1);
    assert_eq!((report.removed, report.waiting), (0, 1), "{report:?}");
    assert_eq!(
        client.calls(),
        vec![
            format!("rules {HASH}"),
            format!("resume {HASH}"),
            format!("rules {HASH}")
        ]
    );
    assert_eq!(client.rules(), RULES);
    assert!(!owed(&fx).await);
}

/// The page is reloaded, or Ryokan restarted, while the client is still
/// asked: the grab ends there, and its row owes the rules already.
#[tokio::test]
async fn a_grab_cut_off_while_the_client_is_asked_still_owes_the_rules() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed(HASH).await;
    download_clients::set_remove_completed(&fx.db, 1, true)
        .await
        .unwrap();
    let client = Arc::new(OneTorrent::new(&fx, true));
    let indexer = tracker(&fx).await;
    client.set(|s| s.hangs = true);
    let cut_off = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        stamp_seed_rules(&fx.db, &*client, fx.grab_id, HASH, Some(indexer)),
    );
    assert!(cut_off.await.is_err());
    client.set(|s| s.hangs = false);
    install(&fx, &client).await;

    still_seeds_under_the_trackers_rules(&fx, &client, fx.grab_id).await;
}

/// The same while the client is still taking the release: only the row
/// written ahead is there.
#[tokio::test]
async fn a_grab_cut_off_while_it_is_sent_still_owes_the_rules() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed("").await;
    download_clients::set_remove_completed(&fx.db, 1, true)
        .await
        .unwrap();
    let client = Arc::new(OneTorrent::new(&fx, true));
    let grab = written_ahead(&fx).await;
    install(&fx, &client).await;

    still_seeds_under_the_trackers_rules(&fx, &client, grab).await;
}

/// The row of a grab from [`tracker`] whose client has not answered yet,
/// and which nothing follows.
async fn written_ahead(fx: &ImportFixture) -> i64 {
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&fx.db)
        .await
        .unwrap();
    let indexer = tracker(fx).await;
    let ahead = grabbed_torrents::AheadGrab::write(
        &fx.db,
        grabbed_torrents::GrabAhead {
            usenet_post: None,
            hash: HASH,
            torrent_name: TITLE,
            series_id: fx.series_id,
            is_batch: false,
            download_client_id: Some(1),
            source_url: "http://indexer.test/dl/1.torrent",
            chosen_by: grabbed_torrents::ChosenBy::Person,
            indexer_id: Some(indexer),
        },
    )
    .await;
    ahead.id().expect("a row was written ahead")
}

/// The torrent stopped at the client's own limit. A pass and a sweep
/// leave it seeding under the tracker's.
async fn still_seeds_under_the_trackers_rules(fx: &ImportFixture, client: &OneTorrent, grab: i64) {
    let row = grabbed_torrents::get_by_id(&fx.db, grab)
        .await
        .unwrap()
        .unwrap();
    assert!(row.indexer_id.is_some() && row.respect_seed_rules);

    post_processing::run_once(&fx.state).await;
    let report = sweep(fx).await;

    assert_eq!((report.removed, report.waiting), (0, 1), "{report:?}");
    assert_eq!(
        client.calls(),
        vec![
            format!("rules {HASH}"),
            format!("resume {HASH}"),
            format!("rules {HASH}")
        ]
    );
    assert_eq!(client.rules(), RULES);
    let still_owed = grabbed_torrents::list_seed_rules_owed(&fx.db)
        .await
        .unwrap();
    assert!(still_owed.is_empty());
}

/// A move-mode import took the files, and the client keeps its downloads:
/// the torrent gets the rules but has nothing left to seed.
#[tokio::test]
async fn a_torrent_whose_files_were_moved_out_is_not_started() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed("").await;
    sqlx::query("UPDATE config SET post_processing_mode = 'move'")
        .execute(&fx.db)
        .await
        .unwrap();
    download_clients::set_remove_completed(&fx.db, 1, false)
        .await
        .unwrap();
    let client = Arc::new(OneTorrent::new(&fx, true));
    stamp(&fx, &client, "").await;
    install(&fx, &client).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(landed(&fx).len(), 1);
    assert_eq!(std::fs::read_dir(&fx.source_dir).unwrap().count(), 0);
    assert_eq!(client.calls(), vec![format!("rules {HASH}")]);
    assert_eq!(client.rules(), RULES);
    assert!(!owed(&fx).await);
}

/// Paused by hand, short of any limit: it gets the rules and stays paused.
#[tokio::test]
async fn a_torrent_paused_by_hand_is_not_started() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed("").await;
    let client = Arc::new(OneTorrent::new(&fx, true));
    stamp(&fx, &client, "").await;
    install(&fx, &client).await;
    // `seeding_done` is false for it.
    client.set(|s| s.rules = Some((None, None)));

    post_processing::run_once(&fx.state).await;

    assert_eq!(client.calls(), vec![format!("rules {HASH}")]);
    assert_eq!(client.rules(), RULES);
}

/// With post-processing off the torrent seeds all the same.
#[tokio::test]
async fn seed_rules_are_set_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = grabbed("").await;
    sqlx::query("UPDATE config SET post_processing_enabled = 0")
        .execute(&fx.db)
        .await
        .unwrap();
    let client = Arc::new(OneTorrent::new(&fx, false));
    stamp(&fx, &client, "").await;
    install(&fx, &client).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(client.rules(), RULES);
    assert!(!owed(&fx).await);
}

/// Nothing is owed any more once the indexer is gone, or the torrent.
#[tokio::test]
async fn nothing_is_owed_once_the_indexer_or_the_torrent_is_gone() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for gone in ["indexer", "torrent"] {
        let fx = grabbed(HASH).await;
        let client = Arc::new(OneTorrent::new(&fx, false));
        let indexer = tracker(&fx).await;
        grabbed_torrents::set_indexer_attribution(&fx.db, fx.grab_id, Some(indexer), true, true)
            .await
            .unwrap();
        install(&fx, &client).await;
        client.set(|s| s.listed = false);
        if gone == "indexer" {
            crate::models::indexers::delete(&fx.db, indexer)
                .await
                .unwrap();
        } else {
            // Still pending: it may be on its way.
            post_processing::run_once(&fx.state).await;
            assert!(owed(&fx).await);
            crate::test_support::mark_imported(&fx.db, fx.grab_id)
                .await
                .unwrap();
        }
        post_processing::run_once(&fx.state).await;
        assert!(!owed(&fx).await, "{gone}");
        assert_eq!(client.calls(), Vec::<String>::new());
    }
}

/// rTorrent stops by its own ratio groups. Nothing is owed to it, and a
/// torrent it is done with is removed as ever.
#[tokio::test]
async fn a_client_without_seed_limits_is_owed_nothing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for hash in ["", HASH] {
        let fx = grabbed(hash).await;
        download_clients::set_remove_completed(&fx.db, 1, true)
            .await
            .unwrap();
        let client = Arc::new(OneTorrent {
            no_limits: true,
            ..OneTorrent::new(&fx, true)
        });
        stamp(&fx, &client, hash).await;
        assert!(!owed(&fx).await);
        install(&fx, &client).await;
        client.calls();

        post_processing::run_once(&fx.state).await;
        let report = sweep(&fx).await;

        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(client.calls(), vec![format!("delete {HASH}")]);
    }

    // Nor when the grab was cut off before the client could be asked.
    let fx = grabbed("").await;
    download_clients::set_remove_completed(&fx.db, 1, true)
        .await
        .unwrap();
    let client = Arc::new(OneTorrent {
        no_limits: true,
        ..OneTorrent::new(&fx, true)
    });
    written_ahead(&fx).await;
    install(&fx, &client).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(sweep(&fx).await.removed, 1);
    assert_eq!(client.calls(), vec![format!("delete {HASH}")]);
}
