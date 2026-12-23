//! Multi-client fan-out tests for `run_once`: the resolution path between
//! `get_all_pending` and `import_torrent`. A real `AppState` with a pool of
//! `RecordingClient`s, `pending_grabs` rows stamped with a
//! `download_client_id`, then which clients got `list_scoped` and what
//! became of the row.
//!
//! Post-processing is on with a media root, and the mock torrents are
//! mostly `Downloading`, so `run_once` reaches the per-grab match but not
//! `import_torrent`.

use crate::models::download_clients::{DownloadClientForm, insert as insert_dc};
use crate::models::grabbed_torrents;
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use crate::services::notifications::NotificationEvent;
use crate::services::post_processing;
use crate::test_support::{
    NARUTO_SHIPPUDEN, STONE_OCEAN_2, Sequel, TITAN_3_PART_2, build_test_app_state, in_memory_pool,
    record_notifications, seed_sequel, seed_series,
};
use async_trait::async_trait;

use super::POST_PROC_TEST_SERIALIZER;
use std::sync::Arc;
use std::sync::Mutex;

/// Captures `list_scoped` calls and returns canned torrents per client.
pub(super) struct RecordingClient {
    list_calls: Mutex<u32>,
    list_fails: bool,
    /// Every `delete(hash, _)` issued.
    delete_calls: Mutex<Vec<String>>,
    /// Canned `list_scoped` answer: one `DownloadItem` per hash and state.
    canned: Vec<DownloadItem>,
}

impl RecordingClient {
    pub(super) fn new(canned: Vec<DownloadItem>) -> Self {
        Self {
            list_calls: Mutex::new(0),
            list_fails: false,
            delete_calls: Mutex::new(Vec::new()),
            canned,
        }
    }

    pub(super) fn failing() -> Self {
        Self {
            list_calls: Mutex::new(0),
            list_fails: true,
            delete_calls: Mutex::new(Vec::new()),
            canned: Vec::new(),
        }
    }

    fn deleted(&self) -> Vec<String> {
        self.delete_calls.lock().unwrap().clone()
    }

    fn list_call_count(&self) -> u32 {
        *self.list_calls.lock().unwrap()
    }
}

#[async_trait]
impl DownloadClient for RecordingClient {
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
        *self.list_calls.lock().unwrap() += 1;
        if self.list_fails {
            Err("simulated list_scoped failure".into())
        } else {
            Ok(self.canned.clone())
        }
    }
    async fn list_all(&self) -> Result<Vec<DownloadItem>, String> {
        self.list_scoped().await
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
    async fn delete(&self, hash: &str, _delete_files: bool) -> Result<(), String> {
        self.delete_calls.lock().unwrap().push(hash.to_string());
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
}

pub(super) fn fake_torrent(hash: &str, state_kind: DownloadItemState) -> DownloadItem {
    DownloadItem {
        hash: hash.to_string(),
        name: format!("torrent-{hash}"),
        size: 1000,
        progress: 0.5,
        dlspeed: 0,
        state: format!("{state_kind:?}"),
        category: "anime".to_string(),
        eta: 0,
        save_path: String::new(),
        content_path: String::new(),
        state_kind,
        seeding_done: false,
    }
}

/// Config with post-processing on and a media root that exists (a missing
/// one is a wait of its own, not counted by the stall timer). Mock torrents
/// report `Downloading`, so `run_once` never enters `import_torrent`.
async fn seed_config(db: &sqlx::SqlitePool) {
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, auto_redownload_failed) \
         VALUES (1, 1, ?1, 0) \
         ON CONFLICT(id) DO UPDATE SET \
             post_processing_enabled = 1, \
             media_root = ?1, \
             auto_redownload_failed = 0",
    )
    .bind(std::env::temp_dir().to_string_lossy().to_string())
    .execute(db)
    .await
    .expect("seed config row");
}

pub(super) async fn install_pool(
    state: &crate::AppState,
    entries: Vec<(i64, Arc<dyn DownloadClient>, bool)>, // (id, client, is_default)
) {
    let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> =
        std::collections::HashMap::new();
    // The mock clients carry no protocol, so `is_default` pins the torrent
    // default.
    let mut default_torrent_id = None;
    for (id, c, is_default) in entries {
        if is_default {
            default_torrent_id = Some(id);
        }
        clients.insert(id, c);
    }
    let pool = crate::DownloadClientPool {
        clients,
        default_torrent_id,
        default_usenet_id: None,
    };
    *state.download_clients.write().await = Arc::new(pool);
}

#[tokio::test]
async fn run_once_fans_out_list_scoped_per_pinned_client() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Two grabs pinned to two clients: each client gets exactly one
    // `list_scoped`.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show A").await;
    let g1 = grabbed_torrents::record_grab(&db, "deadbeef0", "rel-1", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g1, Some(2))
        .await
        .unwrap();
    let g2 = grabbed_torrents::record_grab(&db, "deadbeef1", "rel-2", series_id, &[2], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g2, Some(3))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default qbit",
            kind: "qbittorrent",
            url: "http://qbit",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "seedbox",
            kind: "deluge",
            url: "http://seedbox",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: false,
        },
    )
    .await
    .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "alt",
            kind: "transmission",
            url: "http://alt",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: false,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(Vec::new()));
    let seedbox = Arc::new(RecordingClient::new(vec![fake_torrent(
        "deadbeef0",
        DownloadItemState::Downloading,
    )]));
    let alt = Arc::new(RecordingClient::new(vec![fake_torrent(
        "deadbeef1",
        DownloadItemState::Downloading,
    )]));
    install_pool(
        &state,
        vec![
            (1, default_client.clone() as Arc<dyn DownloadClient>, true),
            (2, seedbox.clone() as Arc<dyn DownloadClient>, false),
            (3, alt.clone() as Arc<dyn DownloadClient>, false),
        ],
    )
    .await;

    post_processing::run_once(&state).await;

    // The default isn't asked: both grabs carry pins.
    assert_eq!(
        seedbox.list_call_count(),
        1,
        "seedbox (id=2) must receive its single fan-out list_scoped call"
    );
    assert_eq!(
        alt.list_call_count(),
        1,
        "alt (id=3) must receive its single fan-out list_scoped call"
    );
    assert_eq!(
        default_client.list_call_count(),
        0,
        "default (id=1) must NOT see list_scoped — no pending grab references it. \
         Pre-PR-F the fan-out hit only the default; this assertion catches a regression \
         that would silently drop pinned-client grabs back onto the default."
    );
}

#[tokio::test]
async fn run_once_cleans_orphan_stamps_when_no_default_client_exists() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Every pending grab points at a gone client and there is no default: the
    // pre-pass orphan cleanup must NULL the stamp, or the grab never reaches
    // stale-grab pruning. With a default the fan-out's fallback would mask this
    // path.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g =
        grabbed_torrents::record_grab(&db, "all_orphan_no_default", "rel", series_id, &[1], false)
            .await
            .unwrap()
            .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(999))
        .await
        .unwrap();

    let state = build_test_app_state(db.clone(), None);
    install_pool(&state, Vec::new()).await;

    post_processing::run_once(&state).await;

    let stamp_after: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
            .bind(g)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(
        stamp_after.is_none(),
        "stamp must be NULLed even when no default client exists. \
         Without the pre-pass cleanup the fan-out's `clients.is_empty()` \
         early-return would skip the per-loop NULL and orphan the grab forever."
    );
}

#[tokio::test]
async fn run_once_nulls_stamp_when_client_id_no_longer_in_pool() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // A grab stamped with a client id that isn't in the pool: the stamp is
    // NULLed so the next pass falls through to the default or the 60s stale
    // path, instead of skipping the grab forever.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "orphaned", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(999))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(Vec::new()));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let stamp_after: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
            .bind(g)
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(
        stamp_after.is_none(),
        "stamp must be NULLed when the referenced client is gone from the pool. \
         Pre-PR-110 fix: the grab orphaned forever (continue past the stale check)."
    );
}

#[tokio::test]
async fn run_once_does_not_null_stamp_on_transient_list_scoped_failure() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // A stamped client that is in the pool but whose `list_scoped` fails this
    // pass keeps the stamp, so the next pass retries the same client rather
    // than falling back to the default.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "transient", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(2))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "flaky",
            kind: "deluge",
            url: "http://flaky",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: false,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(Vec::new()));
    let flaky = Arc::new(RecordingClient::failing());
    install_pool(
        &state,
        vec![
            (1, default_client.clone() as Arc<dyn DownloadClient>, true),
            (2, flaky.clone() as Arc<dyn DownloadClient>, false),
        ],
    )
    .await;

    post_processing::run_once(&state).await;

    assert_eq!(flaky.list_call_count(), 1);
    let stamp_after: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
            .bind(g)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        stamp_after,
        Some(2),
        "stamp must survive a transient list_scoped failure so the next pass retries \
         the same client. NULLing here would silently fall back to default."
    );
}

/// A pass that can't list a client holding downloads sends "Download client
/// unreachable", not only the Settings page's status pill.
#[tokio::test]
async fn a_client_that_cannot_be_listed_is_reported() {
    use wiremock::matchers::{header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let receiver = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("X-Ryokan-Event", "DownloadClientUnreachable"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&receiver)
        .await;

    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "unlisted", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "down",
            kind: "deluge",
            url: "http://down",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    // An id of its own: the "sent in the last hour" record is per client id for
    // the whole process, and plain `cargo test` shares one process.
    const CLIENT: i64 = 7_701;
    sqlx::query("UPDATE download_clients SET id = ?")
        .bind(CLIENT)
        .execute(&db)
        .await
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(CLIENT))
        .await
        .unwrap();
    let provider_id: i64 = sqlx::query_scalar(
        "INSERT INTO notification_providers (name, kind, enabled, config_json)
         VALUES ('hook', 'webhook', 1, '{}') RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO notification_settings (provider_id, event_kind, enabled)
         VALUES (?, 'DownloadClientUnreachable', 1)",
    )
    .bind(provider_id)
    .execute(&db)
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let down = Arc::new(RecordingClient::failing());
    install_pool(
        &state,
        vec![(CLIENT, down.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    let hook = crate::services::notifications::webhook::WebhookProvider::new(
        provider_id,
        "hook".into(),
        crate::services::notifications::webhook::WebhookConfig {
            url: format!("{}/hook", receiver.uri()),
            secret: None,
            headers: Vec::new(),
        },
    );
    *state.notification_providers.write().await = Arc::new(vec![
        Arc::new(hook) as Arc<dyn crate::services::notifications::NotificationProvider>
    ]);
    crate::services::notifications::reset_dc_unreachable_dedup_for_tests(CLIENT);

    post_processing::run_once(&state).await;
    // A second pass inside the hour says nothing more.
    post_processing::run_once(&state).await;
    assert_eq!(down.list_call_count(), 2);

    // The send runs in a task of its own.
    let mut received = 0;
    for _ in 0..40 {
        received = receiver.received_requests().await.unwrap_or_default().len();
        if received > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let received_after = receiver.received_requests().await.unwrap_or_default().len();
    assert_eq!(
        (received, received_after),
        (1, 1),
        "one notification, not one a pass"
    );
}

/// Run now while the scheduled pass holds the lock: the handler says a pass
/// is running and leaves the task row alone, instead of stamping it `ok`
/// with nothing run.
#[tokio::test]
async fn a_run_now_during_a_pass_says_one_is_running_and_leaves_its_row() {
    use crate::models::scheduled_tasks;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    seed_config(&db).await;
    scheduled_tasks::touch_definition(&db, "post_processing", "Post-processing", "1m", true)
        .await
        .unwrap();
    scheduled_tasks::mark_started(&db, "post_processing", "Checking downloads")
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    // The pass that is running.
    let _held = post_processing::POST_PROC_LOCK.lock().await;

    let axum::Json(answer) =
        crate::handlers::system::api_force_post_processing(axum::extract::State(state))
            .await
            .expect("an answer");
    assert_eq!(answer["ok"], false);
    assert_eq!(answer["message"], "Post-processing is already running");
    let row: (String, String) = sqlx::query_as(
        "SELECT last_status, last_detail FROM scheduled_task_runs WHERE task_key = 'post_processing'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        row,
        ("running".to_string(), "Checking downloads".to_string())
    );
}

/// A pass that starts while another holds the lock does nothing: no client
/// is listed and the download is left alone. Once the lock is free, the
/// same pass fails and removes it, so the setup is one it would act on.
#[tokio::test]
async fn run_once_does_nothing_while_another_pass_holds_the_lock() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "busyhash", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "busyhash",
        DownloadItemState::Errored,
    )]));
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    async fn grab_state(db: &sqlx::SqlitePool, id: i64) -> String {
        sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
            .bind(id)
            .fetch_one(db)
            .await
            .unwrap()
    }

    let running = post_processing::POST_PROC_LOCK.lock().await;
    post_processing::run_once(&state).await;
    assert_eq!(client.list_call_count(), 0, "no client is listed");
    assert!(client.deleted().is_empty(), "nothing is removed");
    assert_eq!(grab_state(&db, g).await, "pending");

    drop(running);
    post_processing::run_once(&state).await;
    assert_eq!(grab_state(&db, g).await, "failed");
    assert_eq!(client.deleted(), vec!["busyhash".to_string()]);
}

#[tokio::test]
async fn run_once_isolates_failures_per_client() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // One client's `list_scoped` fails, the other's succeeds: the failure
    // doesn't stop the other client's grab.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g_ok = grabbed_torrents::record_grab(&db, "okhash", "ok-rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g_ok, Some(2))
        .await
        .unwrap();
    let g_fail = grabbed_torrents::record_grab(&db, "failhash", "fail-rel", series_id, &[2], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g_fail, Some(3))
        .await
        .unwrap();
    for (name, kind, url, is_default) in [
        ("default", "qbittorrent", "http://q", true),
        ("ok-client", "deluge", "http://ok", false),
        ("fail-client", "transmission", "http://fail", false),
    ] {
        insert_dc(
            &db,
            DownloadClientForm {
                name,
                kind,
                url,
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default,
            },
        )
        .await
        .unwrap();
    }

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(Vec::new()));
    let ok_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "okhash",
        DownloadItemState::Downloading,
    )]));
    let fail_client = Arc::new(RecordingClient::failing());
    install_pool(
        &state,
        vec![
            (1, default_client.clone() as Arc<dyn DownloadClient>, true),
            (2, ok_client.clone() as Arc<dyn DownloadClient>, false),
            (3, fail_client.clone() as Arc<dyn DownloadClient>, false),
        ],
    )
    .await;

    post_processing::run_once(&state).await;

    // Both clients were asked. The failing client's grab keeps its stamp (the
    // client is in the pool), and the other grab matched its `Downloading`
    // torrent.
    assert_eq!(ok_client.list_call_count(), 1, "ok client must run");
    assert_eq!(fail_client.list_call_count(), 1, "fail client must run");
    let ok_stamp: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
            .bind(g_ok)
            .fetch_one(&db)
            .await
            .unwrap();
    let fail_stamp: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
            .bind(g_fail)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        ok_stamp,
        Some(2),
        "ok grab stamp survives — its client is healthy"
    );
    assert_eq!(
        fail_stamp,
        Some(3),
        "fail grab stamp survives — transient list_scoped error doesn't NULL"
    );
}

// ─── Disabled / empty-media-root early-return paths ──────────────
//
// With post-processing off or no media root, `run_once` goes to
// `advance_state_without_import`, which still lists the clients (so the
// "Importing" spinner can clear) but moves no files.

#[tokio::test]
async fn run_once_with_post_processing_disabled_leaves_pending_grab_unchanged() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root) VALUES (1, 0, '/tmp/x')",
    )
    .execute(&db)
    .await
    .unwrap();
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "h", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "h",
        DownloadItemState::Downloading,
    )]));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "pending");
}

#[tokio::test]
async fn run_once_with_empty_media_root_leaves_pending_grab_unchanged() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // An empty media root is the disabled case even with the toggle on.
    let db = in_memory_pool().await;
    sqlx::query("INSERT INTO config (id, post_processing_enabled, media_root) VALUES (1, 1, '')")
        .execute(&db)
        .await
        .unwrap();
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "h", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "h",
        DownloadItemState::Downloading,
    )]));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "pending");
}

// ─── 60s grace + missing-from-client cleanup ─────────────────────

#[tokio::test]
async fn run_once_marks_grab_removed_when_client_loses_torrent_and_grab_is_stale() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // A pending grab missing from every client for over 60s (the user deleted
    // it there) goes `removed` and its episode tags are cleared, never pending
    // forever.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "h", "rel", series_id, &[3], false)
        .await
        .unwrap()
        .unwrap();
    // Backdated so `grab_is_stale(_, 60)` is true.
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-5 minutes') WHERE id = ?",
    )
    .bind(g)
    .execute(&db)
    .await
    .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(Vec::new()));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        final_state, "removed",
        "stale grab + no matching torrent → mark_removed; not 'pending' (would re-search forever) and not 'failed' (would blocklist)"
    );
}

/// A qBittorrent set to remove torrents at a seeding limit, holding
/// `listed`. The client keeps a list for two seconds, so each pass of a
/// test gets one of its own.
async fn qbittorrent_that_removes(
    listed: serde_json::Value,
) -> (wiremock::MockServer, Arc<dyn DownloadClient>) {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let qbit = MockServer::start().await;
    for (verb, at, answer) in [
        ("POST", "/api/v2/auth/login", "Ok.".to_string()),
        ("GET", "/api/v2/torrents/info", listed.to_string()),
        (
            "GET",
            "/api/v2/app/preferences",
            r#"{"max_ratio_enabled":true,"max_ratio":0,"max_ratio_act":3}"#.to_string(),
        ),
    ] {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_string(answer))
            .mount(&qbit)
            .await;
    }
    let client = crate::services::download_client::qbittorrent::QbitClient::new(
        &qbit.uri(),
        "admin",
        "adminadmin",
        "ryokan",
    );
    (qbit, Arc::new(client))
}

/// qBittorrent set to remove a torrent at a seeding limit takes a finished
/// download before the import sees it. The row ends as for any download
/// that is gone, and the log says what may have taken it, unless the
/// download cannot have been finished: then a person deleted it.
#[tokio::test]
async fn a_download_gone_from_a_qbittorrent_that_removes_torrents_says_why() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let hash = "376e5df8406871656eff027a17d3ada6500fe6c8";
    let release = "[SubsPlease] Sousou no Frieren S2 - 03 (480p) [4ECA7CBD].mkv";
    // What the last pass saw, a minute before the download was gone: size,
    // progress, speed, eta. An episode that took half a minute may have
    // been in none.
    let (gib, mib) = (1_i64 << 30, 1_i64 << 20);
    for (seen, look, named) in [
        ("never listed", None, true),
        (
            "an episode at 81 %",
            Some((20 * mib, 0.812, 800_000, 5)),
            true,
        ),
        ("a finished one", Some((20 * mib, 1.0, 0, 8_640_000)), true),
        (
            "a pack at 0 %",
            Some((35 * gib, 0.0, 5 * mib, 7_168)),
            false,
        ),
        ("a stalled pack", Some((35 * gib, 0.0, 0, 8_640_000)), false),
    ] {
        for importing in [true, false] {
            let db = in_memory_pool().await;
            seed_config(&db).await;
            sqlx::query("UPDATE config SET post_processing_enabled = ?")
                .bind(importing)
                .execute(&db)
                .await
                .unwrap();
            let series_id = seed_series(&db, 1, "Sousou no Frieren 2nd Season").await;
            let g = grabbed_torrents::record_grab(&db, hash, release, series_id, &[3], false)
                .await
                .unwrap()
                .unwrap();
            grabbed_torrents::set_download_client(&db, g, Some(1))
                .await
                .unwrap();
            sqlx::query(
                "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-5 minutes') WHERE id = ?",
            )
            .bind(g)
            .execute(&db)
            .await
            .unwrap();
            let state = build_test_app_state(db.clone(), None);
            // Not a state that imports, for the finished one too: its
            // files are still being moved.
            let last_look = look.map(|(size, progress, speed, eta)| {
                serde_json::json!([{
                    "hash": hash, "name": release, "size": size, "progress": progress,
                    "dlspeed": speed, "eta": eta, "category": "ryokan",
                    "state": if progress < 1.0 { "downloading" } else { "moving" },
                }])
            });
            for listed in last_look.into_iter().chain([serde_json::json!([])]) {
                let (_qbit, client) = qbittorrent_that_removes(listed).await;
                install_pool(&state, vec![(1, client, true)]).await;
                post_processing::run_once(&state).await;
                sqlx::query("UPDATE grabbed_torrents SET whole_by = whole_by - 60")
                    .execute(&db)
                    .await
                    .unwrap();
            }

            let ended: String =
                sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
                    .bind(g)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(ended, "removed", "{seen}");
            let detail: String =
                sqlx::query_scalar("SELECT detail FROM logs WHERE message LIKE 'Item removed%'")
                    .fetch_one(&db)
                    .await
                    .unwrap();
            assert_eq!(
                detail.contains("Seeding Limits"),
                named,
                "{seen}, importing {importing}: {detail}"
            );
        }
    }
}

/// The release's link takes over a minute, and the client is asked all that
/// time. The grab is no download that was removed: when the link fails, its
/// row goes and leaves no trace.
#[tokio::test]
async fn a_grab_whose_client_has_not_answered_yet_is_not_taken_for_a_removed_one() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for refused in [true, false] {
        let db = in_memory_pool().await;
        seed_config(&db).await;
        let series_id = seed_series(&db, 1, "Show").await;
        let ahead = grabbed_torrents::AheadGrab::write(
            &db,
            grabbed_torrents::GrabAhead {
                usenet_post: None,
                hash: "376e5df8406871656eff027a17d3ada6500fe6c8",
                torrent_name: "Show - 03",
                series_id,
                is_batch: false,
                download_client_id: Some(1),
                source_url: "http://indexer.example/1/download",
                automatic: false,
                indexer_id: None,
            },
        )
        .await;
        sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-90 seconds')")
            .execute(&db)
            .await
            .unwrap();
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(RecordingClient::new(Vec::new()));
        install_pool(&state, vec![(1, client as Arc<dyn DownloadClient>, true)]).await;
        let states = || async {
            sqlx::query_scalar::<_, String>("SELECT state FROM grabbed_torrents")
                .fetch_all(&db)
                .await
                .unwrap()
        };

        post_processing::run_once(&state).await;
        assert_eq!(states().await, ["pending"]);

        if refused {
            ahead.refused().await;
            assert_eq!(states().await, Vec::<String>::new());
        } else {
            // The grab was cut off: nobody is waiting for the answer now, and
            // the next pass decides.
            drop(ahead);
            post_processing::run_once(&state).await;
            assert_eq!(states().await, ["removed"]);
        }
    }
}

#[tokio::test]
async fn run_once_does_not_mark_fresh_grab_removed_when_client_has_not_seen_it_yet() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The 60s grace covers a client that hasn't listed a fresh grab yet: it
    // stays pending, never silently removed seconds after the click.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "fresh", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(Vec::new()));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        final_state, "pending",
        "fresh grab missing from client must stay 'pending' — the 60s grace is load-bearing for slow first polls"
    );
}

// ─── Errored / failed torrent state ───────────────────────────────

#[tokio::test]
async fn run_once_marks_grab_failed_when_client_reports_torrent_in_error_state() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // A download the client reports errored (`state_kind.is_errored()`) is
    // marked failed, never left pending.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "errhash", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    // `Errored` (SABnzbd's `Failed`) is the only `is_errored()` state.
    let default_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "errhash",
        DownloadItemState::Errored,
    )]));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        final_state, "failed",
        "errored torrent must transition to 'failed', not stay 'pending' or get marked 'removed'"
    );
    let reason: String = sqlx::query_scalar(
        "SELECT COALESCE(failure_reason, '') FROM grabbed_torrents WHERE id = ?",
    )
    .bind(g)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        reason,
        crate::services::redownload::CLIENT_ERROR_REASON,
        "a client-reported failure carries its reason onto the blocklist row"
    );
    assert_eq!(
        grabbed_torrents::count_recent_failed(&db, series_id, 24)
            .await
            .unwrap(),
        1,
        "the failed grab counts toward the re-search loop breaker"
    );
    assert_eq!(
        default_client.deleted(),
        vec!["errhash".to_string()],
        "with the client's remove-failed switch on (the default) the item is removed"
    );
}

/// A news server that is down fails a whole season's downloads at once.
/// Counted one by one, the third stopped the search for all but two of them.
#[tokio::test]
async fn downloads_that_fail_in_one_pass_are_one_failure_of_the_daily_limit() {
    use crate::services::redownload::may_search_again;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    // One pass of a Ryokan started afresh finds the downloads of `episodes`
    // failed. Which of them may be searched for again?
    let pass = async |post_processing_on: bool, episodes: std::ops::RangeInclusive<i32>| {
        let mut ids = Vec::new();
        let mut listed = Vec::new();
        for episode in episodes {
            let hash = format!("err{episode}");
            let title = format!("rel-{episode}");
            ids.push(
                grabbed_torrents::record_grab(&db, &hash, &title, series_id, &[episode], false)
                    .await
                    .unwrap()
                    .unwrap(),
            );
            listed.push(fake_torrent(&hash, DownloadItemState::Errored));
        }
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(RecordingClient::new(listed)) as Arc<dyn DownloadClient>;
        install_pool(&state, vec![(1, client, true)]).await;
        // The search itself would go out to Nyaa.
        for (on, search_again) in [(post_processing_on, 0), (true, 1)] {
            sqlx::query(
                "UPDATE config SET post_processing_enabled = ?, auto_redownload_failed = ?",
            )
            .bind(on)
            .bind(search_again)
            .execute(&db)
            .await
            .unwrap();
            if search_again == 0 {
                post_processing::run_once(&state).await;
            }
        }
        let mut allowed = 0;
        for id in &ids {
            let grab = grabbed_torrents::get_by_id(&db, *id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(grab.state, "failed");
            allowed += usize::from(may_search_again(&state, &grab, "a failed download").await);
        }
        allowed
    };

    assert_eq!(pass(true, 1..=12).await, 12);
    // With post-processing off as well.
    assert_eq!(pass(false, 13..=24).await, 12);
    // One release after another that fails still ends the search.
    assert_eq!(pass(true, 25..=25).await, 0);
}

#[tokio::test]
async fn run_once_keeps_a_failed_download_when_the_client_switch_is_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The client's "Remove Failed Downloads" off: the grab still fails and
    // blocklists, the item stays in the client.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "keephash", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    let dc_id = insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    crate::models::download_clients::set_remove_failed(&db, dc_id, false)
        .await
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(dc_id))
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "keephash",
        DownloadItemState::Errored,
    )]));
    install_pool(
        &state,
        vec![(
            dc_id,
            default_client.clone() as Arc<dyn DownloadClient>,
            true,
        )],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "failed");
    assert!(
        default_client.deleted().is_empty(),
        "the item stays in the client when its remove-failed switch is off"
    );
}

#[tokio::test]
async fn run_once_falls_back_to_default_for_null_stamps() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // An unstamped grab (`download_client_id` NULL) falls through to the
    // default client.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let _g = grabbed_torrents::record_grab(&db, "legacy", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "legacy",
        DownloadItemState::Downloading,
    )]));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    // The default was asked, and the stamp stays NULL.
    assert_eq!(default_client.list_call_count(), 1);
}

// ─── Path-traversal rejection ────────────────────────────────────
//
// `get_files` reflects torrent metadata, which an attacker controls. An
// entry like `/etc/passwd` or `../../escape.mkv` would resolve outside the
// source base through `Path::join`, and the file op would touch host
// files. This drives `run_once` → `import_torrent` with a mixed file list:
// the legit file imports, each bad entry logs "Rejected suspicious
// file-list entry" under PostProcess, and nothing lands outside. The
// per-input rules are pinned on `validate_relative_path_fragment`.

/// One complete torrent with a canned `get_files` payload.
pub(super) struct ImportingClient {
    pub(super) torrent: DownloadItem,
    pub(super) files: Vec<DownloadFile>,
}

#[async_trait]
impl DownloadClient for ImportingClient {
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
        Ok(vec![self.torrent.clone()])
    }
    async fn get_files(&self, _hash: &str) -> Result<Vec<DownloadFile>, String> {
        Ok(self.files.clone())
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
        "QBittorrent"
    }
}

#[tokio::test]
async fn run_once_rejects_malicious_filelist_entries_but_imports_legit_siblings() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;

    // Both on one filesystem so the default hardlink mode succeeds. The mock
    // torrent's `save_path` and `content_path` are `source_dir`.
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();

    let legit_filename = "Show Title - 01.mkv";
    std::fs::write(source_dir.path().join(legit_filename), b"legit content")
        .expect("write legit file");

    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");

    let series_id = seed_series(&db, 1, "Show Title").await;
    let g =
        grabbed_torrents::record_grab(&db, "deadbeef", "Show Title - 01", series_id, &[1], false)
            .await
            .unwrap()
            .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    // Complete (`Seeding`), so the import branch runs, with paths at the real
    // source dir.
    let torrent = DownloadItem {
        hash: "deadbeef".into(),
        name: "Show Title - 01".into(),
        size: 13,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };

    // Each `.mkv` and done, so it reaches the validator. One per rejection arm:
    // absolute, leading `..`, mid-path `..`, and a Windows absolute path (on
    // Unix `Path::components` reads it as one Normal component, so `\` has its
    // own guard).
    let malicious_entries = [
        "/tmp/ryokan-issue-117-absolute-leak.mkv",
        "../escape-via-parent.mkv",
        "subdir/../../mid-path-escape.mkv",
        "C:\\Windows\\System32\\config\\sam.mkv",
    ];
    let mut files: Vec<DownloadFile> = malicious_entries
        .iter()
        .map(|name| DownloadFile {
            name: (*name).to_string(),
            size: 1,
            progress: 1.0,
            wanted: true,
        })
        .collect();
    files.push(DownloadFile {
        name: legit_filename.to_string(),
        size: 13,
        progress: 1.0,
        wanted: true,
    });

    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient {
        torrent,
        files: files.clone(),
    });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    // ── 1. The legit file landed under media_root/Show Title/Season 01/.
    let season_dir = media_root.path().join("Show Title").join("Season 01");
    assert!(
        season_dir.is_dir(),
        "expected season dir at {} after import",
        season_dir.display()
    );
    let season_entries: Vec<_> = std::fs::read_dir(&season_dir)
        .expect("read season dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .collect();
    let mkv_entries: Vec<String> = season_entries
        .iter()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.to_lowercase().ends_with(".mkv"))
        .collect();
    assert_eq!(
        mkv_entries.len(),
        1,
        "expected exactly one .mkv in {} (just the legit file), found {:?}",
        season_dir.display(),
        mkv_entries
    );

    // ── 2. Each rejected entry logged a PostProcess row naming it. The column
    // holds the slug (`post_process`), not the variant name.
    let log_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT level, message FROM logs WHERE category = 'post_process' ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .expect("query logs");
    for entry in &malicious_entries {
        let hit = log_rows.iter().any(|(_lvl, msg)| {
            msg.contains("Rejected suspicious file-list entry") && msg.contains(entry)
        });
        assert!(
            hit,
            "expected a 'Rejected suspicious file-list entry' log for {entry:?}; \
             got messages: {:?}",
            log_rows.iter().map(|(_, m)| m).collect::<Vec<_>>()
        );
    }

    // ── 3. No malicious entry's basename leaked into the season dir or the
    // source's parent.
    let source_parent = source_dir.path().parent().expect("tempdir has a parent");
    for marker in [
        "ryokan-issue-117-absolute-leak.mkv",
        "escape-via-parent.mkv",
        "mid-path-escape.mkv",
        "sam.mkv",
    ] {
        assert!(
            !source_parent.join(marker).exists(),
            "malicious filename {marker:?} leaked next to source tempdir at {}",
            source_parent.display()
        );
        assert!(
            !season_dir.join(marker).exists(),
            "malicious filename {marker:?} leaked into season dir {}",
            season_dir.display()
        );
    }

    // ── 4. The grab still imported: only the bad entries were skipped.
    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        final_state, "imported",
        "grab should land in 'imported' once the legit sibling completes; \
         a 'pending' or 'failed' here means rejection blocked the legit file too"
    );
}

// ── Import robustness: the stall timer ──────────────────────────────
//
// A complete torrent with an empty file list and no directory Ryokan can
// walk is `ImportOutcome::NotReady` on every tick. Stamped on the first
// complete sighting, failed once the stamp is older than
// `config.import_stall_hours`, never when that is 0.

async fn seed_stalled_grab(db: &sqlx::SqlitePool, hash: &str) -> i64 {
    seed_config(db).await;
    let series_id = seed_series(db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(db, hash, "[G] Show - 01", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    g
}

async fn backdate_completed_seen(db: &sqlx::SqlitePool, id: i64, hours: i64) {
    sqlx::query("UPDATE grabbed_torrents SET completed_seen_at = datetime('now', ?) WHERE id = ?")
        .bind(format!("-{hours} hours"))
        .bind(id)
        .execute(db)
        .await
        .unwrap();
}

pub(super) async fn state_and_reason(
    db: &sqlx::SqlitePool,
    id: i64,
) -> (String, String, Option<String>) {
    sqlx::query_as(
        "SELECT state, failure_reason, completed_seen_at FROM grabbed_torrents WHERE id = ?",
    )
    .bind(id)
    .fetch_one(db)
    .await
    .unwrap()
}

/// One `run_once` tick against a client reporting `hash` complete.
/// `build_test_app_state` pins `start_time` to 2024, so the boot grace
/// never applies; `run_with_complete_torrent_booted_at` opts in.
async fn run_with_complete_torrent(db: &sqlx::SqlitePool, hash: &str) {
    let state = build_test_app_state(db.clone(), None);
    run_tick_with_complete_torrent(&state, hash).await;
}

async fn run_with_complete_torrent_booted_at(
    db: &sqlx::SqlitePool,
    hash: &str,
    start_time: time::UtcDateTime,
) {
    let mut state = build_test_app_state(db.clone(), None);
    state.start_time = start_time;
    run_tick_with_complete_torrent(&state, hash).await;
}

async fn run_tick_with_complete_torrent(state: &crate::AppState, hash: &str) {
    let client = Arc::new(RecordingClient::new(vec![fake_torrent(
        hash,
        DownloadItemState::Seeding,
    )]));
    install_pool(
        state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(state).await;
}

#[tokio::test]
async fn run_once_stamps_completed_seen_and_keeps_a_fresh_not_ready_grab_pending() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    let g = seed_stalled_grab(&db, "stallfresh").await;

    run_with_complete_torrent(&db, "stallfresh").await;

    let (state, reason, seen) = state_and_reason(&db, g).await;
    assert_eq!(state, "pending", "a just-completed grab is not a stall");
    assert_eq!(reason, "");
    assert!(seen.is_some(), "the first complete sighting is stamped");
}

#[tokio::test]
async fn run_once_fails_a_grab_complete_for_longer_than_the_stall_window() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    let g = seed_stalled_grab(&db, "stallold").await;
    backdate_completed_seen(&db, g, 25).await;

    run_with_complete_torrent(&db, "stallold").await;

    let (state, reason, seen) = state_and_reason(&db, g).await;
    assert_eq!(state, "failed", "25h past the 24h default is a stall");
    assert_eq!(reason, post_processing::IMPORT_STALLED_REASON);
    assert!(seen.is_some());
    assert!(
        grabbed_torrents::is_blocklisted(&db, "stallold")
            .await
            .unwrap(),
        "the failed row is the blocklist entry"
    );
    let logged: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message LIKE 'Import gave up on%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(logged, 1, "one PostProcess warn names the reason");
}

#[tokio::test]
async fn run_once_never_escalates_when_the_stall_window_is_zero() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    let g = seed_stalled_grab(&db, "stalloff").await;
    backdate_completed_seen(&db, g, 25).await;
    sqlx::query("UPDATE config SET import_stall_hours = 0 WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();

    run_with_complete_torrent(&db, "stalloff").await;

    let (state, reason, seen) = state_and_reason(&db, g).await;
    assert_eq!(state, "pending", "0 keeps the retry-forever behavior");
    assert_eq!(reason, "");
    let seen = seen.expect("stamp kept");
    assert!(
        crate::services::post_processing::grab_is_stale(&seen, 24 * 3600),
        "the tick must not overwrite the original sighting: {seen}"
    );
}

#[tokio::test]
async fn run_once_measures_the_stall_from_completion_not_from_the_grab() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // A download that took two days is not a stall: grabbed_at is old,
    // completed_seen_at is fresh.
    let db = in_memory_pool().await;
    let g = seed_stalled_grab(&db, "slowdl").await;
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-48 hours') WHERE id = ?",
    )
    .bind(g)
    .execute(&db)
    .await
    .unwrap();

    run_with_complete_torrent(&db, "slowdl").await;

    let (state, _, seen) = state_and_reason(&db, g).await;
    assert_eq!(state, "pending");
    assert!(seen.is_some());
}

#[tokio::test]
async fn run_once_holds_the_stall_timer_during_the_boot_grace() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Ryokan was off for longer than the window: the stamp is 25h old but this
    // process has retried it zero times. The first tick after boot must not
    // fail it.
    let db = in_memory_pool().await;
    let g = seed_stalled_grab(&db, "stallboot").await;
    backdate_completed_seen(&db, g, 25).await;

    run_with_complete_torrent_booted_at(&db, "stallboot", crate::services::datetime::now()).await;

    let (state, reason, _) = state_and_reason(&db, g).await;
    assert_eq!(state, "pending", "no escalation inside the boot grace");
    assert_eq!(reason, "");

    // Once the grace is over the same grab fails on the next tick.
    let booted = crate::services::datetime::now()
        - time::SignedDuration::seconds(post_processing::IMPORT_STALL_BOOT_GRACE_SECS + 1);
    run_with_complete_torrent_booted_at(&db, "stallboot", booted).await;

    let (state, reason, _) = state_and_reason(&db, g).await;
    assert_eq!(state, "failed", "past the grace the 25h stall is judged");
    assert_eq!(reason, post_processing::IMPORT_STALLED_REASON);
}

// ── A complete download Ryokan cannot see ────────────────────────────
//
// qBittorrent always answers `get_files`, so a download whose folder is not
// mounted on Ryokan's side reaches the file ops with a full list, every one
// ENOENT. It must wait on the stall timer like the empty-list case, not
// fail and blocklist on the first tick.

pub(super) struct ImportFixture {
    pub(super) db: sqlx::SqlitePool,
    pub(super) state: crate::AppState,
    pub(super) series_id: i64,
    pub(super) grab_id: i64,
    /// Where the client says the download is. Not created here.
    pub(super) source_dir: std::path::PathBuf,
    pub(super) media_root: tempfile::TempDir,
    _parent: tempfile::TempDir,
}

const UNSEEN_FILE: &str = "Show Title - 01.mkv";

/// One complete grab of `title` for "Show Title" whose client lists
/// `files` (all wanted, all done) under a folder the caller decides
/// whether to create.
pub(super) async fn seed_import_fixture(
    hash: &str,
    title: &str,
    episodes: &[i32],
    is_batch: bool,
    files: &[&str],
) -> ImportFixture {
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let parent = tempfile::TempDir::new().expect("source parent tempdir");
    let source_dir = parent.path().join("download");

    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode, \
         auto_redownload_failed) VALUES (1, 1, ?, 'hardlink', 0)",
    )
    .bind(media_root.path().to_string_lossy().to_string())
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    let grab_id = grabbed_torrents::record_grab(&db, hash, title, series_id, episodes, is_batch)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, grab_id, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    let state = state_listing(
        &db,
        hash,
        &source_dir,
        files,
        DownloadItemState::Seeding,
        1.0,
    )
    .await;
    ImportFixture {
        db,
        state,
        series_id,
        grab_id,
        source_dir,
        media_root,
        _parent: parent,
    }
}

/// A Ryokan just started, whose client lists one download at `source`.
async fn state_listing(
    db: &sqlx::SqlitePool,
    hash: &str,
    source: &std::path::Path,
    files: &[&str],
    state_kind: DownloadItemState,
    progress: f64,
) -> crate::AppState {
    let source = source.to_string_lossy().to_string();
    let client = Arc::new(ImportingClient {
        torrent: DownloadItem {
            hash: hash.into(),
            name: "download".into(),
            size: 13,
            progress,
            dlspeed: 0,
            state: String::new(),
            category: "anime".into(),
            eta: 0,
            save_path: source.clone(),
            content_path: source,
            state_kind,
            seeding_done: false,
        },
        files: files
            .iter()
            .map(|name| DownloadFile {
                name: (*name).to_string(),
                size: 13,
                progress,
                wanted: true,
            })
            .collect(),
    });
    let state = build_test_app_state(db.clone(), None);
    install_pool(&state, vec![(1, client as Arc<dyn DownloadClient>, true)]).await;
    state
}

impl ImportFixture {
    /// Ryokan and its client start again, and the client checks the download:
    /// a move took files out of it, so it is damaged now.
    pub(super) async fn restart_with_a_damaged_download(&mut self, hash: &str, files: &[&str]) {
        self.state = state_listing(
            &self.db,
            hash,
            &self.source_dir,
            files,
            DownloadItemState::Errored,
            0.0,
        )
        .await;
    }
}

async fn seed_unseen_download(hash: &str) -> ImportFixture {
    seed_import_fixture(hash, "Show Title - 01", &[1], false, &[UNSEEN_FILE]).await
}

async fn waiting_warns(db: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message LIKE 'Import waiting for%'",
    )
    .fetch_one(db)
    .await
    .unwrap()
}

#[tokio::test]
async fn run_once_waits_for_a_complete_download_whose_files_it_cannot_see() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_unseen_download("unseenwaits").await;

    post_processing::run_once(&fx.state).await;

    let (state, reason, seen) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        state, "pending",
        "an unmounted download is not a failed one"
    );
    assert_eq!(reason, "");
    assert!(seen.is_some(), "the stall clock starts");
    assert!(
        !grabbed_torrents::is_blocklisted(&fx.db, "unseenwaits")
            .await
            .unwrap(),
        "the release is not blocklisted"
    );
    assert_eq!(
        waiting_warns(&fx.db).await,
        1,
        "the log says what it waits on"
    );

    // The next tick waits again without repeating the line.
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(waiting_warns(&fx.db).await, 1);

    // The mount shows up: the same grab imports, nothing to redo.
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(UNSEEN_FILE), b"video content").unwrap();
    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
    let landed = std::fs::read_dir(&season_dir)
        .expect("season dir exists after the import")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".mkv"))
        .count();
    assert_eq!(landed, 1);
}

#[tokio::test]
async fn a_stop_starts_no_import_and_leaves_the_grab_for_the_next_start() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_unseen_download("stopimport").await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(UNSEEN_FILE), b"video content").unwrap();

    // Ryokan was asked to stop before the pass reached this download.
    let stop = crate::services::shutdown::Shutdown::new();
    stop.request();
    post_processing::run_once_until(&fx.state, &stop).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "pending", "left as it was, not failed");
    assert_eq!(reason, "");
    assert!(
        !fx.media_root.path().join("Show Title").exists(),
        "nothing was placed"
    );
    assert!(
        !grabbed_torrents::is_blocklisted(&fx.db, "stopimport")
            .await
            .unwrap()
    );
    let said: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'info' AND message = 'Import pass stopped'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(said, 1);
    assert!(
        stop.in_progress().is_empty(),
        "nothing is left holding the exit"
    );

    // The next start picks the same grab up and imports it.
    post_processing::run_once(&fx.state).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
}

#[tokio::test]
async fn a_grab_that_died_before_the_client_answered_is_imported_when_the_download_is_there() {
    // `AheadGrab` writes the row before the client is asked. If the process
    // dies while the client answers, the row (no episode list, no tags) must be
    // enough to import the download.
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_unseen_download("diedmidgrab").await;
    sqlx::query("DELETE FROM grabbed_torrents")
        .execute(&fx.db)
        .await
        .unwrap();
    let ahead = grabbed_torrents::AheadGrab::write(
        &fx.db,
        grabbed_torrents::GrabAhead {
            usenet_post: None,
            hash: "diedmidgrab",
            torrent_name: "Show Title - 01",
            series_id: fx.series_id,
            is_batch: false,
            download_client_id: Some(1),
            source_url: "magnet:?xt=urn:btih:diedmidgrab",
            automatic: false,
            indexer_id: None,
        },
    )
    .await;
    let grab_id = ahead.id().expect("a row was written ahead");
    // Neither `sent` nor `refused`: the process is gone.
    drop(ahead);
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    std::fs::write(fx.source_dir.join(UNSEEN_FILE), b"video content").unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, grab_id).await.0, "imported");
    let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
    let landed: Vec<String> = std::fs::read_dir(&season_dir)
        .expect("season dir exists after the import")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".mkv"))
        .collect();
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert!(landed[0].contains("S01E01"), "{landed:?}");

    // The import writes what it landed onto the row, so a later upgrade or
    // delete finds this grab.
    let grab = grabbed_torrents::get_by_id(&fx.db, grab_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(grab.episode_numbers, vec![1]);
    let found = grabbed_torrents::find_imported_for_episode(&fx.db, fx.series_id, 1)
        .await
        .unwrap();
    assert_eq!(
        found.iter().map(|g| g.id).collect::<Vec<_>>(),
        vec![grab_id]
    );
}

#[tokio::test]
async fn run_once_gives_up_on_an_unseen_download_only_after_the_stall_window() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_unseen_download("unseenstalls").await;

    post_processing::run_once(&fx.state).await;
    backdate_completed_seen(&fx.db, fx.grab_id, 23).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(
        state_and_reason(&fx.db, fx.grab_id).await.0,
        "pending",
        "23h is inside the 24h default"
    );

    backdate_completed_seen(&fx.db, fx.grab_id, 25).await;
    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed");
    assert_eq!(reason, post_processing::IMPORT_STALLED_REASON);
}

// ── A failed import fails the grab's tag rows too ────────────────────
//
// `AllFailed` and an import error fail the grab. Its grab-time `grabbed`
// tag rows must fail too, or the card reads "Downloading" with nothing on
// the way.

impl ImportFixture {
    /// The tag and history rows the grab paths write at grab time.
    pub(super) async fn seed_grab_tags(&self, title: &str, episodes: &[i32]) {
        let class = crate::services::source::classify_release_sync(title, Some("1080p"));
        for ep in episodes {
            crate::models::episode_tags::record_grab(
                &self.db,
                self.series_id,
                *ep,
                &class,
                title,
                "Group",
                13,
                episodes.len() > 1,
            )
            .await
            .unwrap();
        }
    }

    pub(super) async fn tag_states(&self) -> Vec<(i32, String)> {
        sqlx::query_as(
            "SELECT episode_number, state FROM episode_quality_tags \
             WHERE series_id = ? ORDER BY episode_number",
        )
        .bind(self.series_id)
        .fetch_all(&self.db)
        .await
        .unwrap()
    }

    pub(super) async fn history_states(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT state FROM episode_grab_history WHERE series_id = ? ORDER BY episode_number",
        )
        .bind(self.series_id)
        .fetch_all(&self.db)
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn run_once_fails_the_tags_of_a_grab_whose_every_file_errored() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 01 (1080p)";
    let fx = seed_import_fixture("allfailedtags", title, &[1], false, &[UNSEEN_FILE]).await;
    fx.seed_grab_tags(title, &[1]).await;
    // The source is there but cannot be linked or copied: a folder
    // under the video's name fails the file op for any user.
    std::fs::create_dir_all(fx.source_dir.join(UNSEEN_FILE)).unwrap();
    assert_eq!(fx.tag_states().await, vec![(1, "grabbed".to_string())]);

    post_processing::run_once(&fx.state).await;

    let (state, _, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed", "every file errored");
    assert_eq!(
        fx.tag_states().await,
        vec![(1, "failed".to_string())],
        "the episode no longer reads as downloading"
    );
    assert_eq!(fx.history_states().await, vec!["failed".to_string()]);
}

#[tokio::test]
async fn run_once_fails_the_tags_of_a_grab_whose_import_errored() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Two files of equal version on one slot: the batch preflight
    // refuses the whole grab with an error before anything moves.
    let title = "[Group] Show Title - 01-02 (1080p)";
    let files = ["[Group] Show Title - 01.mkv", "[Other] Show Title - 01.mkv"];
    let fx = seed_import_fixture("importerrtags", title, &[1, 2], true, &files).await;
    fx.seed_grab_tags(title, &[1, 2]).await;
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for name in files {
        std::fs::write(fx.source_dir.join(name), b"video content").unwrap();
    }

    post_processing::run_once(&fx.state).await;

    let (state, _, _) = state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(state, "failed", "the preflight refused the grab");
    assert_eq!(
        fx.tag_states().await,
        vec![(1, "failed".to_string()), (2, "failed".to_string())]
    );
}

#[tokio::test]
async fn run_once_leaves_another_releases_tag_alone_when_a_grab_fails() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The failed grab's rows are found by its release title. Episode 1 was
    // taken over by another release's grab, whose row stays `grabbed`.
    let title = "[Group] Show Title - 01 (1080p)";
    let fx = seed_import_fixture("otherstag", title, &[1], false, &[UNSEEN_FILE]).await;
    fx.seed_grab_tags(title, &[1]).await;
    fx.seed_grab_tags("[Later] Show Title - 01 (1080p)", &[1])
        .await;
    std::fs::create_dir_all(fx.source_dir.join(UNSEEN_FILE)).unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "failed");
    assert_eq!(fx.tag_states().await, vec![(1, "grabbed".to_string())]);
}

// ── An imported grab leaves no `grabbed` row for an episode that did
// not land ──────────────────────────────────────────────────────────
//
// Otherwise Wanted and the upgrade sweep read the episode as downloading
// and never search it.

/// Writes `files` into the fixture's download folder.
pub(super) fn write_sources(fx: &ImportFixture, files: &[&str]) {
    std::fs::create_dir_all(&fx.source_dir).unwrap();
    for name in files {
        std::fs::write(fx.source_dir.join(name), b"video content").unwrap();
    }
}

#[tokio::test]
async fn run_once_fails_the_tag_of_the_episode_a_partial_import_lost() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 01-02 (1080p)";
    let files = ["Show Title - 01.mkv", "Show Title - 02.mkv"];
    let fx = seed_import_fixture("partialtags", title, &[1, 2], true, &files).await;
    fx.seed_grab_tags(title, &[1, 2]).await;
    write_sources(&fx, &files[..1]);
    // Episode 2's source cannot be linked or copied.
    std::fs::create_dir_all(fx.source_dir.join(files[1])).unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    let import_mode: Option<String> =
        sqlx::query_scalar("SELECT import_mode FROM grabbed_torrents WHERE id = ?")
            .bind(fx.grab_id)
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert_eq!(import_mode.as_deref(), Some("partial"));
    assert_eq!(
        fx.tag_states().await,
        vec![(1, "completed".to_string()), (2, "failed".to_string())]
    );
    assert_eq!(
        fx.history_states().await,
        vec!["completed".to_string(), "failed".to_string()]
    );
}

#[tokio::test]
async fn run_once_fails_the_tag_of_an_episode_the_pack_did_not_hold() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 01-03 (1080p)";
    let files = ["Show Title - 01.mkv", "Show Title - 02.mkv"];
    let fx = seed_import_fixture("missingtag", title, &[1, 2, 3], true, &files).await;
    fx.seed_grab_tags(title, &[1, 2, 3]).await;
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        fx.tag_states().await,
        vec![
            (1, "completed".to_string()),
            (2, "completed".to_string()),
            (3, "failed".to_string())
        ]
    );
    assert_eq!(
        fx.history_states().await,
        vec![
            "completed".to_string(),
            "completed".to_string(),
            "failed".to_string()
        ]
    );
}

/// A stand-in ffprobe that logs each file it is run on to `runs.log`
/// beside it and describes the file as holding one video.
fn counting_ffprobe(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = dir.join("fake-ffprobe");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor last; do :; done\necho \"$last\" >> '{}'\n\
             echo '{{\"streams\": [{{\"codec_type\": \"video\", \"codec_name\": \"h264\", \
             \"width\": 1920, \"height\": 1080, \"pix_fmt\": \"yuv420p\"}}]}}'\n",
            dir.join("runs.log").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// The file names [`counting_ffprobe`] was run on, sorted.
fn probed_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_to_string(dir.join("runs.log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| std::path::Path::new(line).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn run_once_probes_nothing_for_a_pack_it_cannot_land() {
    use crate::services::source_ffprobe::with_test_program;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 01-02 (1080p)";
    let files = ["Show Title - 01.mkv", "Show Title - 02.mkv"];
    let fx = seed_import_fixture("stuckprobe", title, &[1, 2], true, &files).await;
    write_sources(&fx, &files);
    let tools = tempfile::TempDir::new().unwrap();
    let ffprobe = counting_ffprobe(tools.path());
    let set_media_root = |root: std::path::PathBuf| {
        let db = fx.db.clone();
        async move {
            sqlx::query("UPDATE config SET media_root = ? WHERE id = 1")
                .bind(root.to_string_lossy().to_string())
                .execute(&db)
                .await
                .unwrap();
        }
    };

    // The media root is a file, so no season folder can be made and every tick
    // is NotReady. Those ticks must not probe the pack.
    let blocked = fx.media_root.path().join("not-a-folder");
    std::fs::write(&blocked, b"").unwrap();
    set_media_root(blocked).await;
    for _ in 0..2 {
        with_test_program(&ffprobe, post_processing::run_once(&fx.state)).await;
    }
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "pending");
    assert_eq!(
        probed_names(tools.path()),
        Vec::<String>::new(),
        "a pass that lands nothing probes nothing"
    );

    // Once the folder can be made, each source is probed once and the landed
    // files are classified from those probes.
    set_media_root(fx.media_root.path().to_path_buf()).await;
    with_test_program(&ffprobe, post_processing::run_once(&fx.state)).await;
    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(probed_names(tools.path()), files);
}

#[tokio::test]
async fn run_once_keeps_both_episodes_of_a_landed_multi_episode_file_completed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let title = "[Group] Show Title - 01-02 (1080p)";
    let files = ["[Group] Show Title - 01-02 (1080p).mkv"];
    let fx = seed_import_fixture("multitags", title, &[1, 2, 3], false, &files).await;
    fx.seed_grab_tags(title, &[1, 2, 3]).await;
    write_sources(&fx, &files);

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        fx.tag_states().await,
        vec![
            (1, "completed".to_string()),
            (2, "completed".to_string()),
            (3, "failed".to_string())
        ]
    );
}

#[tokio::test]
async fn run_once_never_fails_the_tag_of_an_episode_a_file_on_disk_holds() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Episodes 3 and 4 are on disk in one file numbered 3. The pack held only 1
    // and 2. The grab's rows for the other two are undone, episode 4's too
    // although no file is numbered 4, and the library scan reads the file.
    let title = "[Group] Show Title - 01-04 (1080p)";
    let files = ["Show Title - 01.mkv", "Show Title - 02.mkv"];
    let fx = seed_import_fixture("ondisktags", title, &[1, 2, 3, 4], true, &files).await;
    fx.seed_grab_tags(title, &[1, 2, 3, 4]).await;
    write_sources(&fx, &files);
    let season_dir = fx.media_root.path().join("Show Title").join("Season 01");
    std::fs::create_dir_all(&season_dir).unwrap();
    std::fs::write(season_dir.join("Show Title - S01E03-E04.mkv"), b"held").unwrap();

    post_processing::run_once(&fx.state).await;

    assert_eq!(state_and_reason(&fx.db, fx.grab_id).await.0, "imported");
    assert_eq!(
        fx.tag_states().await,
        vec![(1, "completed".to_string()), (2, "completed".to_string()),]
    );
    assert_eq!(
        fx.history_states().await,
        ["completed", "completed", "removed", "removed"]
    );
}

// // ── Multi-episode files: the same-episodes rule at import ───────────

/// A single-episode release for an episode a wider file on disk already
/// holds is refused: the file stays, the grab fails (blocklisted), its rows
/// fail, and the refused episode's tag is rebuilt from the file on disk.
#[tokio::test]
async fn run_once_refuses_a_release_covering_fewer_episodes_than_the_file_on_disk() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;

    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();

    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;

    // The library already holds episodes 1 and 2 in one file, tagged
    // as an earlier import would have tagged them.
    let season_dir = media_root.path().join("Show Title").join("Season 01");
    std::fs::create_dir_all(&season_dir).expect("season dir");
    let existing_name = "Show Title - S01E01-E02 - Two Titles.mkv";
    std::fs::write(season_dir.join(existing_name), b"two episodes in one file")
        .expect("write existing file");
    let earlier = crate::services::source::classify_release_sync(
        "[Group] Show Title - 01-02 (720p WEB-DL)",
        Some("720p"),
    );
    for ep in [1, 2] {
        crate::models::episode_tags::record_grab(
            &db,
            series_id,
            ep,
            &earlier,
            "[Group] Show Title - 01-02 (720p WEB-DL)",
            "Group",
            24,
            false,
        )
        .await
        .unwrap();
    }
    crate::models::episode_tags::mark_completed(&db, series_id, &[1, 2])
        .await
        .unwrap();

    // A single-episode 1080p release for episode 2, grabbed by hand. The
    // grab-time tag write replaced the completed episode-2 row, as the real
    // grab path does.
    let incoming_title = "[Other] Show Title - 02 (1080p WEB-DL)";
    let incoming_file = "[Other] Show Title - 02 (1080p WEB-DL).mkv";
    std::fs::write(source_dir.path().join(incoming_file), b"single").expect("write incoming");
    let g = grabbed_torrents::record_grab(&db, "deadbeef", incoming_title, series_id, &[2], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    let incoming = crate::services::source::classify_release_sync(incoming_title, Some("1080p"));
    crate::models::episode_tags::record_grab(
        &db,
        series_id,
        2,
        &incoming,
        incoming_title,
        "Other",
        6,
        false,
    )
    .await
    .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    let torrent = DownloadItem {
        hash: "deadbeef".into(),
        name: incoming_title.into(),
        size: 6,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let files = vec![DownloadFile {
        name: incoming_file.to_string(),
        size: 6,
        progress: 1.0,
        wanted: true,
    }];
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    // The two-episode file is untouched and nothing new landed.
    let mkvs: Vec<String> = std::fs::read_dir(&season_dir)
        .expect("read season dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".mkv"))
        .collect();
    assert_eq!(
        mkvs,
        vec![existing_name.to_string()],
        "season dir: {mkvs:?}"
    );

    // The grab failed (the blocklist entry) and said why.
    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "failed");
    let warned: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM logs WHERE category = 'post_process' AND level = 'warn' \
         AND message LIKE '%holds E01-E02%'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(warned, "expected the same-episodes warning");

    // The refused release's history row is failed, and episode 2's tag
    // describes the file on disk again.
    let refused_history: String = sqlx::query_scalar(
        "SELECT state FROM episode_grab_history WHERE series_id = ? AND release_title = ?",
    )
    .bind(series_id)
    .bind(incoming_title)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(refused_history, "failed");
    let (tag_state, tag_release): (String, String) = sqlx::query_as(
        "SELECT state, release_title FROM episode_quality_tags WHERE series_id = ? AND episode_number = 2",
    )
    .bind(series_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        tag_state, "completed",
        "episode 2 tag: {tag_state} / {tag_release}"
    );
    assert_ne!(
        tag_release, incoming_title,
        "episode 2 tag still names the refused release"
    );
    let ep1_state: String = sqlx::query_scalar(
        "SELECT state FROM episode_quality_tags WHERE series_id = ? AND episode_number = 1",
    )
    .bind(series_id)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(ep1_state, "completed");
}

/// A range file replacing two singles lands the same way in every import
/// mode: singles retired, the file named with the range, rows for both
/// episodes, and the mode's contract (hardlink shares the inode, copy
/// leaves the source, move takes it and drops the torrent).
#[tokio::test]
async fn run_once_imports_a_multi_episode_file_over_two_singles_in_every_mode() {
    use std::os::unix::fs::MetadataExt;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;

    for mode in ["hardlink", "copy", "move"] {
        let media_root = tempfile::TempDir::new().expect("media_root tempdir");
        let source_dir = tempfile::TempDir::new().expect("source tempdir");
        let media_root_path = media_root.path().to_string_lossy().to_string();
        let source_path = source_dir.path().to_string_lossy().to_string();

        let db = in_memory_pool().await;
        sqlx::query(
            "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
             VALUES (1, 1, ?, ?)",
        )
        .bind(&media_root_path)
        .bind(mode)
        .execute(&db)
        .await
        .expect("seed config row");
        let series_id = seed_series(&db, 1, "Show Title").await;

        // Two singles already in the library.
        let season_dir = media_root.path().join("Show Title").join("Season 01");
        std::fs::create_dir_all(&season_dir).expect("season dir");
        for name in [
            "Show Title - S01E01 - One.mkv",
            "Show Title - S01E02 - Two.mkv",
        ] {
            std::fs::write(season_dir.join(name), b"single").expect("write single");
        }

        // The incoming range file, complete in the client.
        let title = "[Group] Show Title - 01-02 (1080p)";
        let incoming = "[Group] Show Title - 01-02 (1080p).mkv";
        let src = source_dir.path().join(incoming);
        std::fs::write(&src, b"both episodes").expect("write incoming");
        let g = grabbed_torrents::record_grab(&db, "deadbeef", title, series_id, &[1, 2], false)
            .await
            .unwrap()
            .unwrap();
        grabbed_torrents::set_download_client(&db, g, Some(1))
            .await
            .unwrap();
        insert_dc(
            &db,
            DownloadClientForm {
                name: "default",
                kind: "qbittorrent",
                url: "http://q",
                username: "",
                password: "",
                label: "",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        let torrent = DownloadItem {
            hash: "deadbeef".into(),
            name: title.into(),
            size: 13,
            progress: 1.0,
            dlspeed: 0,
            state: "seeding".into(),
            category: "anime".into(),
            eta: 0,
            save_path: source_path.clone(),
            content_path: source_path.clone(),
            state_kind: DownloadItemState::Seeding,
            seeding_done: false,
        };
        let files = vec![DownloadFile {
            name: incoming.to_string(),
            size: 13,
            progress: 1.0,
            wanted: true,
        }];
        let state = build_test_app_state(db.clone(), None);
        let client = Arc::new(ImportingClient { torrent, files });
        install_pool(
            &state,
            vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
        )
        .await;

        post_processing::run_once(&state).await;

        let final_state: String =
            sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
                .bind(g)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(final_state, "imported", "mode {mode}");

        // Only the range file is left, named with the range.
        let mut mkvs: Vec<String> = std::fs::read_dir(&season_dir)
            .expect("read season dir")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".mkv"))
            .collect();
        mkvs.sort();
        assert_eq!(
            mkvs,
            vec!["Show Title - S01E01-E02.mkv".to_string()],
            "mode {mode}: {mkvs:?}"
        );
        let dest = season_dir.join("Show Title - S01E01-E02.mkv");
        assert_eq!(
            std::fs::read(&dest).unwrap(),
            b"both episodes",
            "mode {mode}: wrong bytes at the destination"
        );

        // The mode's own contract.
        let links = std::fs::metadata(&dest).unwrap().nlink();
        match mode {
            "hardlink" => {
                assert_eq!(links, 2, "hardlink mode shares the inode");
                assert!(src.exists());
            }
            "copy" => {
                assert_eq!(links, 1, "copy mode makes a new inode");
                assert!(src.exists(), "copy mode leaves the source");
            }
            _ => {
                assert_eq!(links, 1);
                assert!(!src.exists(), "move mode takes the source");
            }
        }
        let import_mode: Option<String> =
            sqlx::query_scalar("SELECT import_mode FROM grabbed_torrents WHERE id = ?")
                .bind(g)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(import_mode.as_deref(), Some(mode));
        let removed: Option<String> =
            sqlx::query_scalar("SELECT client_removed_at FROM grabbed_torrents WHERE id = ?")
                .bind(g)
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(
            removed.is_some(),
            mode == "move",
            "mode {mode}: only a move-mode import leaves the client at once"
        );

        // Both episodes have completed rows naming the new file.
        let rows: Vec<(i32, String)> = sqlx::query_as(
            "SELECT episode_number, state FROM episode_quality_tags WHERE series_id = ? ORDER BY episode_number",
        )
        .bind(series_id)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(1, "completed".to_string()), (2, "completed".to_string())],
            "mode {mode}"
        );
        let names: Vec<String> = sqlx::query_scalar(
            "SELECT file_name FROM episode_grab_history WHERE series_id = ? AND state = 'completed' ORDER BY episode_number",
        )
        .bind(series_id)
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(
            names,
            vec![
                "Show Title - S01E01-E02.mkv".to_string(),
                "Show Title - S01E01-E02.mkv".to_string()
            ],
            "mode {mode}"
        );
    }
}

/// A batch that refuses some files doesn't fail the rows of the files that
/// land, and a pinned episode in the wider file keeps its row: singles `01`
/// to `03` beside an `S01E02-E03` file with episode 2 pinned. 1 imports and
/// is completed, 2 keeps its pin, 3 is rebuilt from disk.
#[tokio::test]
async fn run_once_batch_refusal_fails_only_the_refused_episodes_and_keeps_pins() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;

    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();

    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;

    // The library holds episodes 2 and 3 in one file; episode 2 is pinned.
    let season_dir = media_root.path().join("Show Title").join("Season 01");
    std::fs::create_dir_all(&season_dir).expect("season dir");
    let existing_name = "Show Title - S01E02-E03 - Two Titles.mkv";
    std::fs::write(season_dir.join(existing_name), b"two episodes").expect("write existing");
    let earlier = crate::services::source::classify_release_sync(
        "[Group] Show Title - 02-03 (720p WEB-DL)",
        Some("720p"),
    );
    for ep in [2, 3] {
        crate::models::episode_tags::record_grab(
            &db,
            series_id,
            ep,
            &earlier,
            "[Group] Show Title - 02-03 (720p WEB-DL)",
            "Group",
            12,
            false,
        )
        .await
        .unwrap();
    }
    crate::models::episode_tags::mark_completed(&db, series_id, &[2, 3])
        .await
        .unwrap();
    sqlx::query(
        "UPDATE episode_quality_tags SET manual_override = 1 WHERE series_id = ? AND episode_number = 2",
    )
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();

    // A three-file batch, complete, with grab-time tags for the unpinned
    // episodes.
    let title = "[Other] Show Title (01-03) (1080p WEB-DL) [Batch]";
    let names = [
        "[Other] Show Title - 01 (1080p WEB-DL).mkv",
        "[Other] Show Title - 02 (1080p WEB-DL).mkv",
        "[Other] Show Title - 03 (1080p WEB-DL).mkv",
    ];
    for name in names {
        std::fs::write(source_dir.path().join(name), name.as_bytes()).expect("write incoming");
    }
    let g = grabbed_torrents::record_grab(&db, "deadbeef", title, series_id, &[1, 2, 3], true)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    let incoming = crate::services::source::classify_release_sync(title, Some("1080p"));
    for ep in [1, 3] {
        crate::models::episode_tags::record_grab(
            &db, series_id, ep, &incoming, title, "Other", 6, true,
        )
        .await
        .unwrap();
    }
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "deadbeef".into(),
        name: title.into(),
        size: 100,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let files: Vec<DownloadFile> = names
        .iter()
        .map(|n| DownloadFile {
            name: (*n).to_string(),
            size: n.len() as i64,
            progress: 1.0,
            wanted: true,
        })
        .collect();
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    // Episode 1 landed; the range file is untouched.
    let mut mkvs: Vec<String> = std::fs::read_dir(&season_dir)
        .expect("read season dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".mkv"))
        .collect();
    mkvs.sort();
    assert_eq!(
        mkvs,
        vec![
            "Show Title - S01E01.mkv".to_string(),
            existing_name.to_string()
        ],
        "{mkvs:?}"
    );
    let (grab_state, import_mode): (String, Option<String>) =
        sqlx::query_as("SELECT state, import_mode FROM grabbed_torrents WHERE id = ?")
            .bind(g)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        (grab_state.as_str(), import_mode.as_deref()),
        ("imported", Some("partial"))
    );

    // Tags: 1 completed (the batch's own file), 2 still pinned and
    // completed, 3 completed again from the file on disk.
    let tags: Vec<(i32, String, bool, String)> = sqlx::query_as(
        "SELECT episode_number, state, manual_override, release_title FROM episode_quality_tags \
         WHERE series_id = ? ORDER BY episode_number",
    )
    .bind(series_id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(tags.len(), 3, "{tags:?}");
    assert_eq!(
        (tags[0].0, tags[0].1.as_str()),
        (1, "completed"),
        "{tags:?}"
    );
    assert_eq!(
        (tags[1].0, tags[1].1.as_str(), tags[1].2),
        (2, "completed", true),
        "{tags:?}"
    );
    assert_eq!(
        (tags[2].0, tags[2].1.as_str()),
        (3, "completed"),
        "{tags:?}"
    );
    assert_ne!(
        tags[2].3, title,
        "episode 3 tag still names the refused batch"
    );

    // History: episode 1 completed, 3 failed. The batch wrote no row for pinned
    // 2.
    let history: Vec<(i32, String)> = sqlx::query_as(
        "SELECT episode_number, state FROM episode_grab_history \
         WHERE series_id = ? AND release_title = ? ORDER BY episode_number",
    )
    .bind(series_id)
    .bind(title)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        history,
        vec![(1, "completed".to_string()), (3, "failed".to_string())]
    );
}

/// A pack picked by hand for a sequel that has episodes in the library
/// already ([`import_a_picked_pack`]).
struct PickedPack<'a> {
    sequel: &'a Sequel,
    /// The episodes in the library, from an imported grab of `held_title`.
    held: &'a [i32],
    held_title: &'a str,
    title: &'a str,
    /// Every file the client lists, and the ones ticked in the picker.
    files: Vec<String>,
    picked: Vec<usize>,
}

/// What [`import_a_picked_pack`] leaves.
struct PickedPackResult {
    /// Each library file by its episode tag, with what it holds: `the real
    /// 31`, or the incoming file's own name.
    library: Vec<(String, String)>,
    /// The state and the episode list of the two grabs, the older first.
    grabs: Vec<(String, String)>,
    completed: Vec<i32>,
    /// The offset of every route the pack's files got.
    offsets: Vec<i32>,
}

/// Commits the picker's choice and runs the import over it.
async fn import_a_picked_pack(pack: PickedPack<'_>) -> PickedPackResult {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The commit's spawned auto-expand asks a dead address.
    unsafe { std::env::set_var("RYOKAN_ANILIST_API_BASE", "http://127.0.0.1:9") };

    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let source_path = source_dir.path().to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(media_root.path().to_string_lossy().to_string())
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_sequel(&db, pack.sequel).await;
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();

    // The older grab, imported.
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
        .bind(series_id)
        .fetch_one(&db)
        .await
        .unwrap();
    let season_dir = media_root.path().join(folder).join("Season 01");
    std::fs::create_dir_all(&season_dir).expect("season dir");
    let held_grab =
        grabbed_torrents::record_grab(&db, "heldgrab", pack.held_title, series_id, pack.held, true)
            .await
            .unwrap()
            .unwrap();
    sqlx::query(
        "UPDATE grabbed_torrents SET state = 'imported', download_client_id = 1 WHERE id = ?",
    )
    .bind(held_grab)
    .execute(&db)
    .await
    .unwrap();
    let class = crate::services::source::classify_release_sync(pack.held_title, None);
    for ep in pack.held {
        std::fs::write(
            season_dir.join(format!("S01E{ep:02}.mkv")),
            format!("the real {ep}"),
        )
        .expect("write existing");
        crate::models::episode_tags::record_grab(
            &db,
            series_id,
            *ep,
            &class,
            pack.held_title,
            "",
            11,
            true,
        )
        .await
        .unwrap();
    }
    crate::models::episode_tags::mark_completed(&db, series_id, pack.held)
        .await
        .unwrap();

    // The pack, downloaded as far as it was ticked.
    let base_name = |name: &str| name.rsplit('/').next().unwrap().to_string();
    let files: Vec<DownloadFile> = pack
        .files
        .iter()
        .enumerate()
        .map(|(index, name)| DownloadFile {
            name: name.clone(),
            size: 8,
            progress: if pack.picked.contains(&index) {
                1.0
            } else {
                0.0
            },
            wanted: pack.picked.contains(&index),
        })
        .collect();
    for index in &pack.picked {
        let path = source_dir.path().join(&files[*index].name);
        std::fs::create_dir_all(path.parent().unwrap()).expect("pack folder");
        std::fs::write(path, base_name(&files[*index].name)).expect("write incoming");
    }
    let listed: Vec<serde_json::Value> = files
        .iter()
        .map(|f| serde_json::json!({ "name": f.name, "size": f.size }))
        .collect();
    let pending = crate::models::pending_grabs::PendingGrab {
        preview_id: "pv-1".to_string(),
        wanted_indices_json: String::new(),
        info_hash: "pickedpack".to_string(),
        client_kind: "qbittorrent".to_string(),
        indexer_id: None,
        series_id: Some(series_id),
        created_at: 0,
        heartbeat_at: 0,
        file_list_json: serde_json::to_string(&listed).unwrap(),
        release_metadata_json: String::new(),
        error_message: String::new(),
        we_added_torrent: true,
        download_client_id: Some(1),
    };
    let state = build_test_app_state(db.clone(), None);
    let names = crate::services::grab_commit::selected_file_names(
        files.iter().map(|f| f.name.as_str()),
        &pack.picked,
    );
    let picked_grab = crate::services::grab_commit::commit_grab_and_expand(
        &state, &pending, names, pack.title, true,
    )
    .await
    .unwrap()
    .expect("a grab row");
    let torrent = DownloadItem {
        hash: "pickedpack".into(),
        name: pack.title.into(),
        size: 100,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path,
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(&state, vec![(1, client as Arc<dyn DownloadClient>, true)]).await;

    post_processing::run_once(&state).await;

    let mut library: Vec<(String, String)> = std::fs::read_dir(&season_dir)
        .expect("read season dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "mkv"))
        .map(|p| {
            let name = p.file_stem().unwrap().to_string_lossy().into_owned();
            let tag = name[name.find("S01E").expect("an episode tag")..]
                .split(' ')
                .next()
                .unwrap()
                .to_string();
            (tag, std::fs::read_to_string(&p).unwrap())
        })
        .collect();
    library.sort();
    PickedPackResult {
        library,
        grabs: sqlx::query_as("SELECT state, episode_numbers FROM grabbed_torrents ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap(),
        completed: sqlx::query_scalar(
            "SELECT episode_number FROM episode_quality_tags \
             WHERE series_id = ? AND state = 'completed' ORDER BY episode_number",
        )
        .bind(series_id)
        .fetch_all(&db)
        .await
        .unwrap(),
        offsets: grabbed_torrents::get_series_routes(&db, picked_grab)
            .await
            .unwrap()
            .iter()
            .map(|route| route.episode_offset)
            .collect(),
    }
}

/// Naruto: Shippuden, 220 episodes after its prequel and 500 long. The
/// library holds 31 and 32 from the pack's first half, and three files of
/// the second half are picked: `251`, `252` and `254` are those episodes,
/// not 31, 32 and 34, whose files and grab stay as they were.
#[tokio::test]
async fn run_once_files_a_long_sequels_own_numbers_past_the_offset() {
    let incoming = |n: i32| format!("Naruto Shippuden {n} [1080p BD AV1 Dual Audio].mkv");
    let landed = import_a_picked_pack(PickedPack {
        sequel: &NARUTO_SHIPPUDEN,
        held: &[31, 32],
        held_title: "Naruto Shippuden 001-250 1080p AV1 BD+WEB Dual Audio",
        title: "Naruto Shippuden 251-500 1080p AV1 BD+WEB Dual Audio",
        files: (251..=500).map(incoming).collect(),
        picked: vec![0, 1, 3],
    })
    .await;
    assert_eq!(
        landed.library,
        vec![
            ("S01E251".to_string(), incoming(251)),
            ("S01E252".to_string(), incoming(252)),
            ("S01E254".to_string(), incoming(254)),
            ("S01E31".to_string(), "the real 31".to_string()),
            ("S01E32".to_string(), "the real 32".to_string()),
        ]
    );
    assert_eq!(
        landed.grabs,
        vec![
            ("imported".to_string(), "[31,32]".to_string()),
            ("imported".to_string(), "[251,252,254]".to_string()),
        ]
    );
    assert_eq!(landed.completed, vec![31, 32, 251, 252, 254]);
    assert!(
        landed.offsets.iter().all(|offset| *offset == 0),
        "{:?}",
        landed.offsets
    );
}

/// Stone Ocean Part 2, whose packs are called Part 2 and numbered on from
/// the first part: `13` to `24` are its episodes 1 to 12, though it has an
/// episode 24 of its own. The good 13 and 14 in the library stay.
async fn stone_ocean_part_2_counts_on(title: &str, files: Vec<String>) {
    let base_name = |name: &String| name.rsplit('/').next().unwrap().to_string();
    let mut expected: Vec<(String, String)> = (1..=12)
        .zip(&files)
        .map(|(ep, name)| (format!("S01E{ep:02}"), base_name(name)))
        .collect();
    expected.push(("S01E13".to_string(), "the real 13".to_string()));
    expected.push(("S01E14".to_string(), "the real 14".to_string()));
    let landed = import_a_picked_pack(PickedPack {
        sequel: &STONE_OCEAN_2,
        held: &[13, 14],
        held_title: "[Group] JoJo no Kimyou na Bouken - Stone Ocean Part 3 [720p][Batch]",
        title,
        picked: (0..files.len()).collect(),
        files,
    })
    .await;
    assert_eq!(landed.library, expected, "{title}");
    assert_eq!(
        landed.grabs,
        vec![
            ("imported".to_string(), "[13,14]".to_string()),
            (
                "imported".to_string(),
                "[1,2,3,4,5,6,7,8,9,10,11,12]".to_string()
            ),
        ],
        "{title}"
    );
    assert_eq!(landed.completed, (1..=14).collect::<Vec<i32>>(), "{title}");
}

#[tokio::test]
async fn run_once_counts_a_second_part_on_from_the_first() {
    let folder = "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 2) \
                  [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub]";
    stone_ocean_part_2_counts_on(
        &format!("{folder} [Batch]"),
        (13..=24)
            .map(|n| format!("{folder}/JoJo's Bizarre Adventure Part 6 - Stone Ocean - {n}.mkv"))
            .collect(),
    )
    .await;
}

/// The whole show in one run, grabbed for its second part: `01` to `12` are
/// the first part's and stay where they are, and the good 13 and 14 in the
/// library make way for the second part's own. With no group in the title the
/// history has none for the files that landed, and they are the pack's all the
/// same.
#[tokio::test]
async fn run_once_leaves_the_first_part_of_a_pack_of_every_part() {
    use crate::services::release_title::release_fields;
    let files: Vec<String> = (1..=38)
        .map(|n| format!("Stone Ocean/JoJo's Bizarre Adventure Part 6 - Stone Ocean - {n:02}.mkv"))
        .collect();
    let expected: Vec<(String, String)> = (1..=26)
        .map(|ep| {
            (
                format!("S01E{ep:02}"),
                format!(
                    "JoJo's Bizarre Adventure Part 6 - Stone Ocean - {}.mkv",
                    ep + 12
                ),
            )
        })
        .collect();
    for (title, group) in [
        (
            "[Anime Time] JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 1+2+3) \
             [NF][Dual Audio] [1080p][HEVC 10bit x265][Multi Sub] [Batch]",
            "Anime Time",
        ),
        (
            "JoJo's Bizarre Adventure Part 6 - Stone Ocean (Part 1+2+3) (BD 1080p) [Batch]",
            "",
        ),
    ] {
        assert_eq!(release_fields(title).group, group);
        let landed = import_a_picked_pack(PickedPack {
            sequel: &STONE_OCEAN_2,
            held: &[13, 14],
            held_title: "[Group] JoJo no Kimyou na Bouken - Stone Ocean Part 3 [720p][Batch]",
            title,
            picked: (0..files.len()).collect(),
            files: files.clone(),
        })
        .await;
        assert_eq!(landed.library, expected, "{title}");
        assert_eq!(landed.completed, (1..=26).collect::<Vec<i32>>(), "{title}");
    }
}

/// A pack numbered from the first part through the second, for the second:
/// the first part's files stay in the download, and none is an extra past
/// the second's end. Two of them are as few as a season's extras.
#[tokio::test]
async fn run_once_leaves_the_first_part_of_a_season_numbered_through() {
    let file = |n: i32| format!("[MiniMTBB] Shingeki no Kyojin - {n} (BD 1080p).mkv");
    let own: Vec<i32> = (1..=10).collect();
    for first in [38, 48] {
        let files: Vec<String> = (first..=59)
            .map(|n| format!("[MiniMTBB] Shingeki no Kyojin S3 (BD 1080p)/{}", file(n)))
            .collect();
        let landed = import_a_picked_pack(PickedPack {
            sequel: &TITAN_3_PART_2,
            held: &[],
            held_title: "[Group] Shingeki no Kyojin Season 3 Part 2 [720p][Batch]",
            title: "[MiniMTBB] Shingeki no Kyojin S3 (BD 1080p) | Attack on Titan S3",
            picked: (0..files.len()).collect(),
            files,
        })
        .await;
        let expected: Vec<(String, String)> = own
            .iter()
            .map(|ep| (format!("S01E{ep:02}"), file(ep + 49)))
            .collect();
        assert_eq!(landed.library, expected, "from {first}");
        assert_eq!(landed.completed, own, "from {first}");
        let list = serde_json::to_string(&own).unwrap();
        assert_eq!(landed.grabs[1], ("imported".to_string(), list));
    }
}

/// The part in a bracket of its own, and extras numbered `12` to `14`.
#[tokio::test]
async fn run_once_counts_a_bracketed_second_part_on_past_its_extras() {
    let folder = "[DBD-Raws][JOJO的奇妙冒险 石之海][Part.2][13-24TV][1080P][BDRip]\
                  [HEVC-10bit][FLAC][MKV]";
    let file = |sub: &str, what: &str| {
        format!(
            "{folder}/{sub}[DBD-Raws][JOJO的奇妙冒险 石之海]{what}[1080P][BDRip]\
             [HEVC-10bit][FLAC].mkv"
        )
    };
    let mut files: Vec<String> = (13..=24).map(|n| file("", &format!("[{n}]"))).collect();
    files.extend((12..=14).map(|n| file("PV/", &format!("[PV][{n}]"))));
    files.push(file("NCOP/", "[NCOP3]"));
    files.push(file("menu/", "[menu][B2][D1]"));
    stone_ocean_part_2_counts_on(
        "[DBD-Raws][JOJO的奇妙冒险 石之海/JoJo's Bizarre Adventure Stone Ocean/\
         ジョジョの奇妙な冒険 ストーンオーシャン][Part.2/第2クール][13-24TV][1080P][BDRip]\
         [HEVC-10bit][FLAC][MKV]",
        files,
    )
    .await;
}

#[tokio::test]
async fn run_once_files_a_tv_series_special_under_specials_instead_of_failing_the_pack() {
    // A pack with `01` and `OVA 01` for a TV entry: the OVA lands in
    // `Specials/` as S00E01 with no episode row, and `01` imports. They must
    // not tie on one slot and fail the grab.
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let title = "[Group] Show Title (BD 1080p) [Batch]";
    let pack = source_dir.path().join("pack");
    std::fs::create_dir_all(&pack).unwrap();
    for name in [
        "[Group] Show Title - 01 (BD 1080p).mkv",
        "[Group] Show Title - OVA 01 (BD 1080p).mkv",
    ] {
        std::fs::write(pack.join(name), name.as_bytes()).unwrap();
    }
    let g = grabbed_torrents::record_grab(&db, "cafebabe", title, series_id, &[1], true)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "cafebabe".into(),
        name: title.into(),
        size: 80,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: pack.to_string_lossy().to_string(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let files = vec![
        DownloadFile {
            name: "pack/[Group] Show Title - 01 (BD 1080p).mkv".to_string(),
            size: 40,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "pack/[Group] Show Title - OVA 01 (BD 1080p).mkv".to_string(),
            size: 40,
            progress: 1.0,
            wanted: true,
        },
    ];
    let state = build_test_app_state(db.clone(), None);
    let events = record_notifications(&state).await;
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;
    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "imported");
    let series_dir = media_root.path().join("Show Title");
    let list = |dir: &std::path::Path| -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.ends_with(".mkv"))
                    .collect()
            })
            .unwrap_or_default();
        v.sort();
        v
    };
    let season = list(&series_dir.join("Season 01"));
    assert_eq!(season.len(), 1, "{season:?}");
    assert!(season[0].contains("S01E01"), "{season:?}");
    let specials = list(&series_dir.join(post_processing::SPECIALS_FOLDER));
    assert_eq!(specials.len(), 1, "{specials:?}");
    assert!(specials[0].contains("S00E01"), "{specials:?}");
    let rows: Vec<i32> =
        sqlx::query_scalar("SELECT episode_number FROM episode_quality_tags WHERE series_id = ?")
            .bind(series_id)
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(rows, vec![1], "the special gets no episode row");

    // Each file is announced, the special as one: it shares its number with
    // the episode, whose quality is not its own.
    let mut imported: Vec<(bool, i32, String, bool)> = events
        .wait_for(2)
        .await
        .iter()
        .map(|event| match event {
            NotificationEvent::Imported {
                episode_number,
                special,
                dest_path,
                quality_tag,
                ..
            } => (
                *special,
                *episode_number,
                dest_path.clone(),
                quality_tag.is_empty(),
            ),
            other => panic!("not an import: {other:?}"),
        })
        .collect();
    imported.sort();
    let at = |folder: &str, name: &str| series_dir.join(folder).join(name).display().to_string();
    assert_eq!(
        imported,
        vec![
            (false, 1, at("Season 01", &season[0]), false),
            (
                true,
                1,
                at(post_processing::SPECIALS_FOLDER, &specials[0]),
                true
            ),
        ]
    );
}

#[tokio::test]
async fn run_once_imports_the_subtitle_next_to_the_video_when_enabled() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode, \
         import_extra_files, extra_file_extensions, auto_redownload_failed) \
         VALUES (1, 1, ?, 'copy', 1, 'srt,ass', 0)",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    let title = "[Group] Show Title - 01 (1080p)";
    let video = "[Group] Show Title - 01 (1080p).mkv";
    std::fs::write(source_dir.path().join(video), b"video").unwrap();
    std::fs::write(
        source_dir
            .path()
            .join("[Group] Show Title - 01 (1080p).eng.ass"),
        b"subs",
    )
    .unwrap();
    std::fs::write(source_dir.path().join("readme.txt"), b"x").unwrap();
    let g = grabbed_torrents::record_grab(&db, "subhash", title, series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "subhash".into(),
        name: title.into(),
        size: 5,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    // The client lists subtitles too: the import's subtitle candidates come
    // from that list.
    let files = vec![
        DownloadFile {
            name: video.to_string(),
            size: 5,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "[Group] Show Title - 01 (1080p).eng.ass".to_string(),
            size: 4,
            progress: 1.0,
            wanted: true,
        },
    ];
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;
    let season_dir = media_root.path().join("Show Title").join("Season 01");
    let mut names: Vec<String> = std::fs::read_dir(&season_dir)
        .expect("season dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.ends_with(".nfo"))
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    let video_name = names.iter().find(|n| n.ends_with(".mkv")).expect("video");
    let stem = video_name.trim_end_matches(".mkv");
    assert!(
        names.contains(&format!("{stem}.en.ass")),
        "subtitle named after the episode file: {names:?}"
    );
}

// ─── Warning state and the errored branch's boot grace ─────────────

#[tokio::test]
async fn run_once_waits_out_the_boot_grace_before_failing_an_errored_grab() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The errored branch blocklists and removes the item with its data, so a
    // client that came up with Ryokan holding a stale error gets the stall
    // timer's boot grace.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "boothash", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let mut state = build_test_app_state(db.clone(), None);
    state.start_time = crate::services::datetime::now();
    let default_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "boothash",
        DownloadItemState::Errored,
    )]));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        final_state, "pending",
        "an errored item is left alone during the boot grace"
    );
}

#[tokio::test]
async fn run_once_leaves_a_warning_item_pending_without_a_stall_clock() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // qBittorrent's missingFiles, a Transmission local error, Deluge's Error:
    // the client may recover, so the grab is neither failed (which deletes the
    // data) nor imported, and the stall clock doesn't start.
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, "warnhash", "rel", series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let default_client = Arc::new(RecordingClient::new(vec![fake_torrent(
        "warnhash",
        DownloadItemState::Warning,
    )]));
    install_pool(
        &state,
        vec![(1, default_client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "pending");
    assert!(
        grabbed_torrents::completed_seen_at(&db, g).await.is_none(),
        "a warning is not a completion; the stall clock stays unset"
    );
}

// ─── Subtitle candidates come from the download only ───────────────

#[tokio::test]
async fn run_once_never_imports_a_subtitle_from_outside_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // Subtitle candidates come from the client's file list. A `../` entry would
    // reach outside the download, and with one video the "every subtitle is
    // its" rule would claim it: the video loop's path-fragment check drops it.
    // An entry not downloaded (`wanted = false`) is no candidate either.
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let outer = tempfile::TempDir::new().expect("outer tempdir");
    let source = outer.path().join("a").join("b");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(outer.path().join("evil.srt"), b"outside").unwrap();
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source.to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode, \
         import_extra_files, extra_file_extensions, auto_redownload_failed) \
         VALUES (1, 1, ?, 'copy', 1, 'srt,ass', 0)",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    let title = "[Group] Show Title - 01 (1080p)";
    let video = "[Group] Show Title - 01 (1080p).mkv";
    std::fs::write(source.join(video), b"video").unwrap();
    std::fs::write(
        source.join("[Group] Show Title - 01 (1080p).eng.ass"),
        b"subs",
    )
    .unwrap();
    let g = grabbed_torrents::record_grab(&db, "evilhash", title, series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "evilhash".into(),
        name: title.into(),
        size: 5,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let files = vec![
        DownloadFile {
            name: video.to_string(),
            size: 5,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "[Group] Show Title - 01 (1080p).eng.ass".to_string(),
            size: 4,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "../../evil.srt".to_string(),
            size: 7,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "[Group] Show Title - 01 (1080p).jpn.ass".to_string(),
            size: 4,
            progress: 0.0,
            wanted: false,
        },
    ];
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;
    let season_dir = media_root.path().join("Show Title").join("Season 01");
    let mut names: Vec<String> = std::fs::read_dir(&season_dir)
        .expect("season dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.ends_with(".nfo"))
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(
        names.iter().all(|n| !n.ends_with(".srt")),
        "the entry outside the download never lands in the library: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with(".en.ass")),
        "the download's own subtitle still imports: {names:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn run_once_never_imports_a_subtitle_symlinked_outside_the_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // A torrent can carry a symlink. A `.srt` inside the download that
    // links to a file outside it (the database, the key) passes the
    // path-fragment check; resolving it must keep it out.
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let outer = tempfile::TempDir::new().expect("outer tempdir");
    let source = outer.path().join("a").join("b");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(outer.path().join("evil.srt"), b"outside").unwrap();
    std::os::unix::fs::symlink(
        outer.path().join("evil.srt"),
        source.join("[Group] Show Title - 01 (1080p).srt"),
    )
    .unwrap();
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source.to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode, \
         import_extra_files, extra_file_extensions, auto_redownload_failed) \
         VALUES (1, 1, ?, 'copy', 1, 'srt,ass', 0)",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    let title = "[Group] Show Title - 01 (1080p)";
    let video = "[Group] Show Title - 01 (1080p).mkv";
    std::fs::write(source.join(video), b"video").unwrap();
    std::fs::write(
        source.join("[Group] Show Title - 01 (1080p).eng.ass"),
        b"subs",
    )
    .unwrap();
    let g = grabbed_torrents::record_grab(&db, "evilhash", title, series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "evilhash".into(),
        name: title.into(),
        size: 5,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let files = vec![
        DownloadFile {
            name: video.to_string(),
            size: 5,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "[Group] Show Title - 01 (1080p).eng.ass".to_string(),
            size: 4,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "[Group] Show Title - 01 (1080p).srt".to_string(),
            size: 7,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "[Group] Show Title - 01 (1080p).jpn.ass".to_string(),
            size: 4,
            progress: 0.0,
            wanted: false,
        },
    ];
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;
    let season_dir = media_root.path().join("Show Title").join("Season 01");
    let mut names: Vec<String> = std::fs::read_dir(&season_dir)
        .expect("season dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| !n.ends_with(".nfo"))
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(
        names.iter().all(|n| !n.ends_with(".srt")),
        "the entry outside the download never lands in the library: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.ends_with(".en.ass")),
        "the download's own subtitle still imports: {names:?}"
    );
}

// ─── Specials respect the grab-ownership rule ──────────────────────

#[tokio::test]
async fn run_once_skips_a_pack_special_inside_a_single_episode_grab() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // A `- 05` grab whose download holds a pack's OVA (the whole BD, or SAB's
    // parent complete dir): the OVA is a stranger to a single-episode grab. The
    // episode imports, nothing lands under Specials.
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let title = "[Group] Show Title - 05 (1080p)";
    let pack = source_dir.path().join("pack");
    std::fs::create_dir_all(&pack).unwrap();
    for name in [
        "[Group] Show Title - 05 (1080p).mkv",
        "[Group] Show Title - OVA 01 (1080p).mkv",
    ] {
        std::fs::write(pack.join(name), name.as_bytes()).unwrap();
    }
    let g = grabbed_torrents::record_grab(&db, "strangerova", title, series_id, &[5], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "strangerova".into(),
        name: title.into(),
        size: 80,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: pack.to_string_lossy().to_string(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let files = vec![
        DownloadFile {
            name: "pack/[Group] Show Title - 05 (1080p).mkv".to_string(),
            size: 40,
            progress: 1.0,
            wanted: true,
        },
        DownloadFile {
            name: "pack/[Group] Show Title - OVA 01 (1080p).mkv".to_string(),
            size: 40,
            progress: 1.0,
            wanted: true,
        },
    ];
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;
    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "imported");
    let series_dir = media_root.path().join("Show Title");
    let season: Vec<String> = std::fs::read_dir(series_dir.join("Season 01"))
        .expect("season dir")
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.ends_with(".mkv"))
        .collect();
    assert_eq!(season.len(), 1, "{season:?}");
    assert!(season[0].contains("S01E05"), "{season:?}");
    assert!(
        !series_dir.join(post_processing::SPECIALS_FOLDER).exists(),
        "the pack's OVA is a stranger to a single-episode grab"
    );
}

#[tokio::test]
async fn run_once_imports_the_special_a_grab_was_for() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    // The other side: a special grabbed from the interactive list (the row
    // records the clicked episode, 3) is claimed by its own release title and
    // lands under Specials.
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    let title = "[Group] Show Title - OVA 01 (1080p)";
    let video = "[Group] Show Title - OVA 01 (1080p).mkv";
    std::fs::write(source_dir.path().join(video), b"ova").unwrap();
    let g = grabbed_torrents::record_grab(&db, "ownova", title, series_id, &[3], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "ownova".into(),
        name: title.into(),
        size: 3,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let files = vec![DownloadFile {
        name: video.to_string(),
        size: 3,
        progress: 1.0,
        wanted: true,
    }];
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;
    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(final_state, "imported");
    let specials: Vec<String> = std::fs::read_dir(
        media_root
            .path()
            .join("Show Title")
            .join(post_processing::SPECIALS_FOLDER),
    )
    .expect("specials dir")
    .filter_map(|e| e.ok())
    .filter_map(|e| e.file_name().into_string().ok())
    .filter(|n| n.ends_with(".mkv"))
    .collect();
    assert_eq!(specials.len(), 1, "{specials:?}");
    assert!(specials[0].contains("S00E01"), "{specials:?}");
}

/// What became of the second of two grabs whose OVA renders the same
/// `S00E01` name, run after the first grab's OVA landed.
struct SecondSpecial {
    state: String,
    download_kept: bool,
    client_removed_at: Option<i64>,
    /// What the second grab's import told the notification providers.
    events: Vec<NotificationEvent>,
}

/// Imports `[Group] Show Title - OVA 01` (body `ova`), then
/// `[Other] Show Title - OVA 01` from its own download with
/// `second_body`, and checks that the Specials folder still holds only
/// the first file, untouched, whatever became of the second grab.
async fn import_second_special_over_first(second_body: &[u8]) -> SecondSpecial {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let first_dir = tempfile::TempDir::new().expect("first source tempdir");
    let second_dir = tempfile::TempDir::new().expect("second source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, "Show Title").await;
    sqlx::query("UPDATE series SET format = 'TV' WHERE id = ?")
        .bind(series_id)
        .execute(&db)
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let item = |hash: &str, title: &str, dir: &std::path::Path| DownloadItem {
        hash: hash.into(),
        name: title.into(),
        size: 3,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: dir.to_string_lossy().to_string(),
        content_path: dir.to_string_lossy().to_string(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let specials_dir = media_root
        .path()
        .join("Show Title")
        .join(post_processing::SPECIALS_FOLDER);
    let list_specials = || -> Vec<String> {
        std::fs::read_dir(&specials_dir)
            .expect("specials dir")
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.ends_with(".mkv"))
            .collect()
    };

    // First grab: the OVA lands as S00E01.
    let first_title = "[Group] Show Title - OVA 01 (1080p)";
    let first_video = "[Group] Show Title - OVA 01 (1080p).mkv";
    std::fs::write(first_dir.path().join(first_video), b"ova").unwrap();
    let g1 = grabbed_torrents::record_grab(&db, "firstova", first_title, series_id, &[3], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g1, Some(1))
        .await
        .unwrap();
    let first_client = Arc::new(ImportingClient {
        torrent: item("firstova", first_title, first_dir.path()),
        files: vec![DownloadFile {
            name: first_video.to_string(),
            size: 3,
            progress: 1.0,
            wanted: true,
        }],
    });
    install_pool(
        &state,
        vec![(1, first_client as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;
    let state_of = |id: i64| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT state FROM grabbed_torrents WHERE id = ?")
                .bind(id)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };
    assert_eq!(state_of(g1).await, "imported");
    let placed = list_specials();
    assert_eq!(placed.len(), 1, "{placed:?}");

    // Second grab: another group's OVA renders the same S00E01 name,
    // from its own download (another inode).
    let second_title = "[Other] Show Title - OVA 01 (1080p)";
    let second_video = "[Other] Show Title - OVA 01 (1080p).mkv";
    std::fs::write(second_dir.path().join(second_video), second_body).unwrap();
    let g2 = grabbed_torrents::record_grab(&db, "otherova", second_title, series_id, &[3], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&db, g2, Some(1))
        .await
        .unwrap();
    let second_client = Arc::new(ImportingClient {
        torrent: item("otherova", second_title, second_dir.path()),
        files: vec![DownloadFile {
            name: second_video.to_string(),
            size: second_body.len() as i64,
            progress: 1.0,
            wanted: true,
        }],
    });
    install_pool(
        &state,
        vec![(1, second_client as Arc<dyn DownloadClient>, true)],
    )
    .await;
    let events = record_notifications(&state).await;
    post_processing::run_once(&state).await;

    assert_eq!(state_of(g1).await, "imported");
    let after = list_specials();
    assert_eq!(after, placed, "the folder keeps the first special only");
    assert_eq!(
        std::fs::read(specials_dir.join(&placed[0])).unwrap(),
        b"ova",
        "the first file is untouched"
    );
    let client_removed_at: Option<i64> =
        sqlx::query_scalar("SELECT client_removed_at FROM grabbed_torrents WHERE id = ?")
            .bind(g2)
            .fetch_one(&db)
            .await
            .unwrap();
    SecondSpecial {
        state: state_of(g2).await,
        download_kept: second_dir.path().join(second_video).exists(),
        client_removed_at,
        // One is expected at most, and `wait_for` gives a second one time.
        events: events.wait_for(usize::from(second_body != b"ova")).await,
    }
}

#[tokio::test]
async fn run_once_fails_a_special_the_folder_already_holds_as_a_different_file() {
    // A special whose S00Exx name is taken by a different file never lands. The
    // grab fails and the download stays in the client, never counted as
    // imported, which would let client cleanup delete the only copy.
    let second = import_second_special_over_first(b"ova-two").await;
    assert_eq!(second.state, "failed", "nothing landed, so the grab fails");
    assert!(
        second.download_kept,
        "the refused download is still where the client left it"
    );
    assert_eq!(
        second.client_removed_at, None,
        "client cleanup never ran for the failed grab"
    );
    let [
        NotificationEvent::ImportFailed {
            episode_number: None,
            source_path,
            reason,
            ..
        },
    ] = &second.events[..]
    else {
        panic!("one failed import: {:?}", second.events);
    };
    assert!(source_path.contains("[Other] Show Title - OVA 01"));
    assert!(reason.contains("S00E01"), "names the file there: {reason}");
}

#[tokio::test]
async fn run_once_fails_a_special_held_as_a_different_file_of_the_same_length() {
    // `OVA` against the placed `ova`: same length, other bytes. A length-only
    // check would count it as placed.
    let second = import_second_special_over_first(b"OVA").await;
    assert_eq!(second.state, "failed", "nothing landed, so the grab fails");
    assert!(
        second.download_kept,
        "the refused download is still where the client left it"
    );
    assert_eq!(
        second.client_removed_at, None,
        "client cleanup never ran for the failed grab"
    );
}

#[tokio::test]
async fn run_once_counts_a_byte_identical_special_as_already_there() {
    // The same bytes from another inode are the special already placed: the
    // grab is done.
    let second = import_second_special_over_first(b"ova").await;
    assert_eq!(second.state, "imported");
    assert_eq!(second.events.len(), 0, "{:?}", second.events);
}

/// One `- {raw}` release of "Long Sequel" (TV, `cumulative` prior
/// episodes, `episodes` long) grabbed with `claimed` as its episode
/// list and imported. With `real_e01` the library already holds E01.
/// Returns the grab's final state, the season folder's file names, and
/// E01's bytes afterwards.
async fn import_sequel_number(
    cumulative: i32,
    episodes: Option<i32>,
    raw: i32,
    claimed: &[i32],
    real_e01: bool,
) -> (String, Vec<String>, Option<Vec<u8>>) {
    import_numbered_file(
        SequelShape {
            name: "Long Sequel",
            format: "TV",
            title_prefix: "[Group] Long Sequel 2nd Season",
            offset_source: "",
            video: None,
            title: None,
            stray: None,
        },
        cumulative,
        episodes,
        raw,
        claimed,
        real_e01,
    )
    .await
}

/// The series [`import_numbered_file`] imports into: its name (and
/// folder), AniList format, the release's title up to its number, and
/// where its offset came from (`series.cumulative_offset_source`).
struct SequelShape {
    name: &'static str,
    format: &'static str,
    title_prefix: &'static str,
    offset_source: &'static str,
    /// The download's one video when its name is not the title's.
    video: Option<&'static str>,
    /// The grab's title when it is not `<title_prefix> - <raw> (1080p)`.
    title: Option<&'static str>,
    /// Another episode's video beside it in the download folder (SAB's
    /// `storage` can be the parent complete dir).
    stray: Option<&'static str>,
}

/// One finished single-file grab `<title_prefix> - <raw> (1080p)`
/// claimed as `claimed`, run through `run_once`. Returns the grab's
/// final state, the season folder's file names, and the bytes of a
/// pre-existing E01 when `real_e01` put one there.
async fn import_numbered_file(
    shape: SequelShape,
    cumulative: i32,
    episodes: Option<i32>,
    raw: i32,
    claimed: &[i32],
    real_e01: bool,
) -> (String, Vec<String>, Option<Vec<u8>>) {
    let (state, names, e01, _) =
        import_numbered_file_with_tags(shape, cumulative, episodes, raw, claimed, real_e01, false)
            .await;
    (state, names, e01)
}

/// [`import_numbered_file`], optionally writing the `grabbed` tag row a
/// grab path writes for each claimed episode. The fourth value is the
/// episodes whose tag row is still `grabbed` after the import.
async fn import_numbered_file_with_tags(
    shape: SequelShape,
    cumulative: i32,
    episodes: Option<i32>,
    raw: i32,
    claimed: &[i32],
    real_e01: bool,
    write_tags: bool,
) -> (String, Vec<String>, Option<Vec<u8>>, Vec<i32>) {
    let SequelShape {
        name,
        format,
        title_prefix,
        offset_source,
        video,
        title: title_override,
        stray,
    } = shape;
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let source_dir = tempfile::TempDir::new().expect("source tempdir");
    let media_root_path = media_root.path().to_string_lossy().to_string();
    let source_path = source_dir.path().to_string_lossy().to_string();
    let db = in_memory_pool().await;
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, post_processing_mode) \
         VALUES (1, 1, ?, 'hardlink')",
    )
    .bind(&media_root_path)
    .execute(&db)
    .await
    .expect("seed config row");
    let series_id = seed_series(&db, 1, name).await;
    sqlx::query(
        "UPDATE series SET format = ?, cumulative_prior_episodes = ?, episodes = ?, \
         cumulative_offset_source = ? WHERE id = ?",
    )
    .bind(format)
    .bind(cumulative)
    .bind(episodes)
    .bind(offset_source)
    .bind(series_id)
    .execute(&db)
    .await
    .unwrap();
    let season_dir = media_root.path().join(name).join("Season 01");
    std::fs::create_dir_all(&season_dir).unwrap();
    let existing_e01 = season_dir.join(format!("{name} - S01E01.mkv"));
    if real_e01 {
        std::fs::write(&existing_e01, b"the real e01").unwrap();
    }

    let title =
        title_override.map_or_else(|| format!("{title_prefix} - {raw} (1080p)"), str::to_string);
    let video = video.map_or_else(|| format!("{title}.mkv"), str::to_string);
    std::fs::write(source_dir.path().join(&video), b"new").unwrap();
    if let Some(stray) = stray {
        std::fs::write(source_dir.path().join(stray), b"stray").unwrap();
    }
    let g = grabbed_torrents::record_grab(&db, "seq12", &title, series_id, claimed, false)
        .await
        .unwrap()
        .unwrap();
    if write_tags {
        let class = crate::services::source::classify_release_sync(&title, Some("1080p"));
        for ep in claimed {
            crate::models::episode_tags::record_grab(
                &db,
                series_id,
                *ep,
                &class,
                &title,
                "Erai-raws",
                3,
                false,
            )
            .await
            .unwrap();
        }
    }
    grabbed_torrents::set_download_client(&db, g, Some(1))
        .await
        .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "qbittorrent",
            url: "http://q",
            username: "",
            password: "",
            label: "",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let torrent = DownloadItem {
        hash: "seq12".into(),
        name: title.clone(),
        size: 3,
        progress: 1.0,
        dlspeed: 0,
        state: "seeding".into(),
        category: "anime".into(),
        eta: 0,
        save_path: source_path.clone(),
        content_path: source_path.clone(),
        state_kind: DownloadItemState::Seeding,
        seeding_done: false,
    };
    let mut files = vec![DownloadFile {
        name: video,
        size: 3,
        progress: 1.0,
        wanted: true,
    }];
    if let Some(stray) = stray {
        files.push(DownloadFile {
            name: stray.to_string(),
            size: 5,
            progress: 1.0,
            wanted: true,
        });
    }
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(ImportingClient { torrent, files });
    install_pool(
        &state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    let names: Vec<String> = std::fs::read_dir(&season_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    let still_grabbed: Vec<i32> = sqlx::query_scalar(
        "SELECT episode_number FROM episode_quality_tags \
         WHERE series_id = ? AND state = 'grabbed' ORDER BY episode_number",
    )
    .bind(series_id)
    .fetch_all(&db)
    .await
    .unwrap();
    (
        final_state,
        names,
        std::fs::read(&existing_e01).ok(),
        still_grabbed,
    )
}

#[tokio::test]
async fn run_once_files_an_ambiguous_sequel_number_where_the_grab_put_it() {
    // An 11-episode first season and a 13-episode sequel: `- 12` is either the
    // sequel's E12 or absolute 12 (its E01). Auto-search grabbed it as E12, so
    // it imports as E12 and leaves the real E01 alone.
    let (state, names, e01) = import_sequel_number(11, Some(13), 12, &[12], true).await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E12")),
        "filed as E12: {names:?}"
    );
    assert_eq!(
        e01.as_deref(),
        Some(&b"the real e01"[..]),
        "E01 is untouched"
    );
}

/// New-raws' `S2 - 12~24` is Oshi no Ko's second season from its first
/// episode. Its `S2 - 13`, the one file kept, is episode 2, whether the grab
/// recorded the season's numbers or, before it was read that way, the title's.
#[tokio::test]
async fn run_once_files_one_kept_file_of_a_range_past_the_seasons_end() {
    let season: Vec<i32> = (1..=13).collect();
    let titles_own: Vec<i32> = (12..=24).collect();
    for claimed in [season, titles_own] {
        let shape = SequelShape {
            name: "Oshi no Ko 2nd Season",
            format: "TV",
            title_prefix: "",
            offset_source: "walk",
            video: Some("[New-raws] Oshi No Ko S2 - 13 [1080p] [AMZN].mkv"),
            title: Some("[New-raws] Oshi No Ko S2 - 12~24 [1080p] [AMZN].mkv"),
            stray: None,
        };
        let (state, names, e01) =
            import_numbered_file(shape, 11, Some(13), 13, &claimed, true).await;
        assert_eq!(state, "imported", "{claimed:?}");
        assert!(
            names.iter().any(|n| n.contains("S01E02")),
            "filed as E02: {names:?}"
        );
        assert!(!names.iter().any(|n| n.contains("S01E13")), "{names:?}");
        assert_eq!(e01.as_deref(), Some(&b"the real e01"[..]));
    }
}

/// Steel Ball Run 2nd - 3rd STAGE, offset 1 from its split, ONA.
fn split_part() -> SequelShape {
    SequelShape {
        name: "Steel Ball Run",
        format: "ONA",
        title_prefix: "[Group] JoJo no Kimyou na Bouken: Steel Ball Run",
        offset_source: "split",
        video: None,
        title: None,
        stray: None,
    }
}

#[tokio::test]
async fn run_once_files_a_split_part_number_absolute_only() {
    // `- 07` grabbed for episode 6 is its episode 6; E01 is untouched.
    let (state, names, e01) = import_numbered_file(split_part(), 1, Some(11), 7, &[6], true).await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E06")),
        "filed as E06: {names:?}"
    );
    assert!(!names.iter().any(|n| n.contains("S01E07")), "{names:?}");
    assert_eq!(e01.as_deref(), Some(&b"the real e01"[..]));
}

#[tokio::test]
async fn run_once_never_files_an_earlier_part_number_into_a_split_part() {
    // `- 01` is 1st STAGE's: no slot, the real E01 stays.
    let (state, names, e01) = import_numbered_file(split_part(), 1, Some(11), 1, &[1], true).await;
    assert_ne!(state, "imported");
    assert_eq!(e01.as_deref(), Some(&b"the real e01"[..]));
    assert_eq!(names.len(), 1, "{names:?}");
}

#[tokio::test]
async fn run_once_imports_a_split_part_grab_recorded_before_its_offset() {
    // A Search-page grab that auto-adds the series records the title's own
    // number (`- 07` as `[7]`) before the refresh stores the split. The file is
    // episode 6, and the grab owns it through its raw number.
    let (state, names, _) = import_numbered_file(split_part(), 1, Some(11), 7, &[7], false).await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E06")),
        "filed as E06: {names:?}"
    );
}

#[tokio::test]
async fn run_once_clears_the_tag_a_pre_split_grab_wrote_for_the_titles_number() {
    // The same grab wrote a `grabbed` tag row for episode 7. Nothing fills it,
    // so it must be cleared, or the real episode 7 stays off Wanted as
    // "downloading".
    let (state, names, _, still_grabbed) =
        import_numbered_file_with_tags(split_part(), 1, Some(11), 7, &[7], false, true).await;
    assert_eq!(state, "imported");
    assert!(names.iter().any(|n| n.contains("S01E06")), "{names:?}");
    assert!(still_grabbed.is_empty(), "stale rows: {still_grabbed:?}");

    // A list in the series' own numbering is filled, not cleared.
    let (state, _, _, still_grabbed) =
        import_numbered_file_with_tags(split_part(), 1, Some(11), 7, &[6], false, true).await;
    assert_eq!(state, "imported");
    assert!(still_grabbed.is_empty(), "{still_grabbed:?}");
}

#[tokio::test]
async fn run_once_never_claims_a_stray_file_by_its_raw_number_under_a_split() {
    // The grab is `- 03` for episode 2 (`[2]`, the series' reading). A stray `-
    // 02` beside it reads as episode 1, and its raw 2 in the list must not
    // claim it over the real E01.
    let (state, names, e01) = import_numbered_file(
        SequelShape {
            stray: Some("[Group] JoJo no Kimyou na Bouken: Steel Ball Run - 02 (1080p).mkv"),
            ..split_part()
        },
        1,
        Some(11),
        3,
        &[2],
        true,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E02")),
        "filed as E02: {names:?}"
    );
    assert_eq!(
        e01.as_deref(),
        Some(&b"the real e01"[..]),
        "the stray never replaced E01"
    );
}

#[tokio::test]
async fn run_once_reads_a_raw_list_of_a_split_part_by_its_raw_numbers_only() {
    // A list recorded before the split was stored (`- 03` as `[3]`): the grab's
    // own file is claimed through its raw 3 and filed as E02. The stray `- 04`
    // reads as episode 3, also in the list, and must not be claimed.
    let (state, names, _) = import_numbered_file(
        SequelShape {
            stray: Some("[Group] JoJo no Kimyou na Bouken: Steel Ball Run - 04 (1080p).mkv"),
            ..split_part()
        },
        1,
        Some(11),
        3,
        &[3],
        false,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E02")),
        "filed as E02: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("S01E03")),
        "the stray is no E03: {names:?}"
    );
}

#[tokio::test]
async fn run_once_claims_a_split_parts_file_when_its_title_names_no_episode() {
    // An unnumbered release grabbed for episode 7 before the split was
    // stored (`[7]`) holds `- 07`, episode 6 now. The title cannot say
    // which numbering the list is in, so both count and the file is the
    // grab's own, filed as E06.
    let (state, names, _) = import_numbered_file(
        SequelShape {
            title: Some("[Group] Steel Ball Run [1080p]"),
            video: Some("[Group] Steel Ball Run - 07 (1080p).mkv"),
            ..split_part()
        },
        1,
        Some(11),
        7,
        &[7],
        false,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E06")),
        "filed as E06: {names:?}"
    );
}

#[tokio::test]
async fn run_once_reads_a_lone_unnumbered_file_of_a_split_part_by_a_raw_list() {
    // The one video names no episode and the list is the title's own
    // `[7]` from before the split was stored: E06, not E07.
    let (state, names, _) = import_numbered_file(
        SequelShape {
            video: Some("Steel Ball Run.mkv"),
            ..split_part()
        },
        1,
        Some(11),
        7,
        &[7],
        false,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E06")),
        "filed as E06: {names:?}"
    );
    assert!(!names.iter().any(|n| n.contains("S01E07")), "{names:?}");
}

#[tokio::test]
async fn run_once_never_claims_a_stray_for_a_title_that_names_no_episode() {
    // An unnumbered release grabbed for episode 2 after the split was
    // stored (`[2]`) holds `- 03`; a stray `- 02` (episode 1) sits beside
    // it. The title cannot say which numbering the list is in, and with
    // two videos only the series' reading counts: E02 lands, E01 stays.
    let (state, names, e01) = import_numbered_file(
        SequelShape {
            title: Some("[Group] Steel Ball Run [1080p]"),
            video: Some("[Group] Steel Ball Run - 03 (1080p).mkv"),
            stray: Some("[Group] Steel Ball Run - 02 (1080p).mkv"),
            ..split_part()
        },
        1,
        Some(11),
        3,
        &[2],
        true,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E02")),
        "filed as E02: {names:?}"
    );
    assert_eq!(
        e01.as_deref(),
        Some(&b"the real e01"[..]),
        "the stray never replaced E01"
    );
}

#[tokio::test]
async fn run_once_reads_an_unnumbered_titles_list_in_the_series_numbering() {
    // The same grab recorded after the split (`[6]`) with only its own
    // `- 07`: the file is episode 6, the list's own number.
    let (state, names, _) = import_numbered_file(
        SequelShape {
            title: Some("[Group] Steel Ball Run [1080p]"),
            video: Some("[Group] Steel Ball Run - 07 (1080p).mkv"),
            ..split_part()
        },
        1,
        Some(11),
        7,
        &[6],
        false,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E06")),
        "filed as E06: {names:?}"
    );
}

#[tokio::test]
async fn run_once_reads_a_lone_unnumbered_file_by_the_claim_rule_under_either() {
    // A TV sequel (offset 47) whose one video names no episode takes its span
    // from the grab list. A list holding the title's absolute number (`[56]`,
    // from before the offset was stored) still reads through the claim rule:
    // E09, not E56.
    let (state, names, _) = import_numbered_file(
        SequelShape {
            name: "Long Sequel",
            format: "TV",
            title_prefix: "[Group] Long Sequel",
            offset_source: "walk",
            video: Some("Long Sequel.mkv"),
            title: None,
            stray: None,
        },
        47,
        Some(12),
        56,
        &[56],
        false,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E09")),
        "filed as E09: {names:?}"
    );
}

#[tokio::test]
async fn run_once_reads_a_lone_unnumbered_file_of_a_split_part_as_its_list() {
    // Under the single absolute reading the grab list is the resolved
    // episode already: `[6]` is E06, not E05.
    let (state, names, _) = import_numbered_file(
        SequelShape {
            video: Some("Steel Ball Run.mkv"),
            ..split_part()
        },
        1,
        Some(11),
        7,
        &[6],
        false,
    )
    .await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E06")),
        "filed as E06: {names:?}"
    );
}

#[tokio::test]
async fn run_once_reads_a_title_claimed_number_past_the_series_as_absolute() {
    // A Search-page grab records the title's own number, so `- 60`
    // after 59 prior episodes is claimed as `[60]`. The sequel has 12
    // episodes: 60 is absolute, its E01.
    let (state, names, _) = import_sequel_number(59, Some(12), 60, &[60], false).await;
    assert_eq!(state, "imported");
    assert!(
        names.iter().any(|n| n.contains("S01E01")),
        "filed as E01: {names:?}"
    );
    assert!(
        !names.iter().any(|n| n.contains("S01E60")),
        "not filed as E60: {names:?}"
    );
}

#[tokio::test]
async fn a_regenerated_series_folder_is_never_another_series_folder() {
    // A legacy row with no folder, titled like a row that has one: the
    // regenerated name must not be the other series' folder, or each scan reads
    // the other's files.
    let media_root = tempfile::TempDir::new().expect("media_root tempdir");
    let db = in_memory_pool().await;
    sqlx::query("INSERT INTO config (id, post_processing_enabled, media_root) VALUES (1, 1, ?)")
        .bind(media_root.path().to_string_lossy().to_string())
        .execute(&db)
        .await
        .expect("seed config row");
    seed_series(&db, 1, "Show Title").await;
    let legacy = seed_series(&db, 2, "Show Title").await;
    sqlx::query("UPDATE series SET folder_name = '' WHERE id = ?")
        .bind(legacy)
        .execute(&db)
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let cfg = crate::models::config::get_config(&db)
        .await
        .unwrap()
        .unwrap();

    let ctx = post_processing::load_series_import_ctx(&state, &cfg, legacy)
        .await
        .expect("context");
    assert_eq!(ctx.folder_name, "Show Title (2)");
    let stored: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id = ?")
        .bind(legacy)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(stored, "Show Title (2)", "persisted");
}

/// Deluge's daemon restarted alone, and accepts calls before it has loaded
/// its torrents: a list in that moment is empty and not an error.
#[tokio::test]
async fn a_deluge_daemon_still_loading_its_torrents_ends_no_grab() {
    use serde_json::{Value, json};
    use std::time::{Duration, Instant};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const HASH: &str = "aabbccddeeff00112233445566778899aabbccdd";
    struct Web {
        connected: bool,
        /// Its torrents are in 400 ms later.
        daemon_started: Instant,
    }
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let web = Arc::new(Mutex::new(Web {
        connected: true,
        daemon_started: Instant::now() - Duration::from_secs(3600),
    }));
    let server = MockServer::start().await;
    let fake = web.clone();
    Mock::given(method("POST"))
        .and(path("/json"))
        .respond_with(move |req: &Request| {
            let body: Value = req.body_json().unwrap();
            let mut web = fake.lock().unwrap();
            let loaded = web.daemon_started.elapsed() >= Duration::from_millis(400);
            let ok = |v: Value| {
                ResponseTemplate::new(200)
                    .set_body_json(json!({"result": v, "error": null, "id": 1}))
            };
            match body["method"].as_str().unwrap() {
                "auth.login" => ok(json!(true)),
                "web.connected" => ok(json!(web.connected)),
                "web.get_hosts" => ok(json!([["host", "127.0.0.1", 58846, "localclient"]])),
                "web.connect" => {
                    // Over a live connection the daemon is not a new one.
                    if !std::mem::replace(&mut web.connected, true) {
                        web.daemon_started = Instant::now();
                    }
                    ok(json!([]))
                }
                _ if !web.connected => ok(Value::Null).set_delay(Duration::from_secs(60)),
                "core.get_enabled_plugins" => ok(json!(["Label"])),
                "label.add" => ResponseTemplate::new(200).set_body_json(
                    json!({"result": null, "error": {"message": "Label already exists"}, "id": 1}),
                ),
                "core.get_session_status" => {
                    let ticks = web.daemon_started.elapsed().as_millis() / 500;
                    ok(json!({"net.on_tick_counter": ticks as i64}))
                }
                "core.get_torrents_status" if loaded => {
                    ok(json!({HASH: {"name": "rel", "state": "Downloading", "progress": 40.0}}))
                }
                "core.get_torrents_status" => ok(json!({})),
                "core.get_session_state" if loaded => ok(json!([HASH])),
                "core.get_session_state" => ok(json!([])),
                _ => ok(Value::Null),
            }
        })
        .mount(&server)
        .await;

    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let g = grabbed_torrents::record_grab(&db, HASH, "rel", series_id, &[3], false)
        .await
        .unwrap()
        .unwrap();
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-5 minutes') WHERE id = ?",
    )
    .bind(g)
    .execute(&db)
    .await
    .unwrap();
    insert_dc(
        &db,
        DownloadClientForm {
            name: "default",
            kind: "deluge",
            url: &server.uri(),
            username: "",
            password: "x",
            label: "ryokan",
            download_path: "",
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let client = Arc::new(crate::services::download_client::deluge::DelugeClient::new(
        &server.uri(),
        "x",
        "ryokan",
    ));
    install_pool(&state, vec![(1, client as Arc<dyn DownloadClient>, true)]).await;

    post_processing::run_once(&state).await;
    // Restarted alone: the web process has no daemon until `web.connect`.
    web.lock().unwrap().connected = false;
    // Past the five seconds one answer vouches for the connection.
    tokio::time::sleep(Duration::from_millis(5100)).await;
    post_processing::run_once(&state).await;

    let final_state: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(g)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(
        final_state, "pending",
        "the torrent is in Deluge a moment later"
    );
    let logged: Vec<String> =
        sqlx::query_scalar("SELECT message FROM logs WHERE category = 'post_process'")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        logged,
        ["Waiting for download client id=1 to finish starting"],
        "a client that answers is not reported as failed"
    );
}
