//! A pending grab with no client stamp: one from before the stamp, or whose
//! client's entry was deleted (`download_clients::delete`), which is how a
//! client is set up again. Only the clients that could hold the download
//! say whether it is gone.

use crate::models::download_clients::{self, DownloadClientForm};
use crate::models::grabbed_torrents;
use crate::services::download_client::{
    AddOutcome, DownloadClient, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use crate::services::post_processing;
use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
use async_trait::async_trait;
use std::sync::Arc;

use super::POST_PROC_TEST_SERIALIZER;

/// A client that is up and holds nothing, or does not answer.
struct Mock {
    protocol: &'static str,
    down: bool,
    /// Hashes it holds, each still downloading.
    holds: Vec<&'static str>,
}

#[async_trait]
impl DownloadClient for Mock {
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
        if self.down {
            Err("connection refused (the client is restarting)".into())
        } else {
            Ok(self
                .holds
                .iter()
                .map(|hash| DownloadItem {
                    hash: hash.to_string(),
                    name: "[Group] Show - 03".to_string(),
                    size: 1000,
                    progress: 0.5,
                    dlspeed: 0,
                    state: "stalledDL".to_string(),
                    category: "anime".to_string(),
                    eta: 0,
                    save_path: String::new(),
                    content_path: String::new(),
                    state_kind: DownloadItemState::DownloadingStalled,
                    seeding_done: false,
                })
                .collect())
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
        if self.protocol == "usenet" {
            "Sabnzbd"
        } else {
            "QBittorrent"
        }
    }
    fn protocol(&self) -> &'static str {
        self.protocol
    }
}

async fn seed_config(db: &sqlx::SqlitePool) {
    sqlx::query(
        "INSERT INTO config (id, post_processing_enabled, media_root, auto_redownload_failed) \
         VALUES (1, 1, ?1, 0) \
         ON CONFLICT(id) DO UPDATE SET \
             post_processing_enabled = 1, media_root = ?1, auto_redownload_failed = 0",
    )
    .bind(std::env::temp_dir().to_string_lossy().to_string())
    .execute(db)
    .await
    .unwrap();
}

fn row<'a>(name: &'a str, kind: &'a str) -> DownloadClientForm<'a> {
    DownloadClientForm {
        name,
        kind,
        url: "http://client",
        username: "",
        password: "",
        label: "",
        download_path: "",
        enabled: true,
        is_default: true,
    }
}

const TORRENT_HASH: &str = "0123456789abcdef0123456789abcdef01234567";

/// A torrent grab sent to the qBittorrent row, ten minutes ago, still
/// downloading. Returns (grab id, qBittorrent row id, SABnzbd row id).
async fn a_torrent_grab_beside_a_usenet_client(db: &sqlx::SqlitePool) -> (i64, i64, i64) {
    seed_config(db).await;
    let series_id = seed_series(db, 1, "Show").await;
    let qbit = download_clients::insert(db, row("qBittorrent", "qbittorrent"))
        .await
        .unwrap();
    let sab = download_clients::insert(db, row("SABnzbd", "sabnzbd"))
        .await
        .unwrap();
    let grab = grabbed_torrents::record_grab(
        db,
        TORRENT_HASH,
        "[Group] Show - 03",
        series_id,
        &[3],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    grabbed_torrents::set_download_client(db, grab, Some(qbit))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-10 minutes') WHERE id = ?",
    )
    .bind(grab)
    .execute(db)
    .await
    .unwrap();
    (grab, qbit, sab)
}

async fn state_of(db: &sqlx::SqlitePool, grab: i64) -> String {
    sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id = ?")
        .bind(grab)
        .fetch_one(db)
        .await
        .unwrap()
}

async fn install(
    state: &crate::AppState,
    torrent: Option<(i64, Mock)>,
    usenet: Option<(i64, Mock)>,
) {
    let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> = Default::default();
    let default_torrent_id = torrent.as_ref().map(|(id, _)| *id);
    let default_usenet_id = usenet.as_ref().map(|(id, _)| *id);
    for (id, mock) in torrent.into_iter().chain(usenet) {
        clients.insert(id, Arc::new(mock));
    }
    *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
        clients,
        default_torrent_id,
        default_usenet_id,
    });
}

/// The qBittorrent entry was deleted and added again (a new row id), which
/// leaves its downloads' grabs with no stamp. Later qBittorrent restarts
/// and one import pass finds it down while SABnzbd answers. The grab's
/// download is still in qBittorrent; nobody has said it is gone.
#[tokio::test]
async fn a_grab_of_a_recreated_client_is_not_removed_while_that_client_is_down() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    let (grab, qbit, sab) = a_torrent_grab_beside_a_usenet_client(&db).await;

    // The user re-creates the qBittorrent entry.
    download_clients::delete(&db, qbit).await.unwrap();
    let qbit_again = download_clients::insert(&db, row("qBittorrent", "qbittorrent"))
        .await
        .unwrap();
    assert_ne!(qbit, qbit_again);
    let stamp: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
            .bind(grab)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(stamp, None, "deleting the row clears the grab's stamp");

    let state = build_test_app_state(db.clone(), None);
    install(
        &state,
        Some((
            qbit_again,
            Mock {
                protocol: "torrent",
                down: true,
                holds: vec![TORRENT_HASH],
            },
        )),
        Some((
            sab,
            Mock {
                protocol: "usenet",
                down: false,
                holds: vec![],
            },
        )),
    )
    .await;

    post_processing::run_once(&state).await;

    assert_eq!(
        state_of(&db, grab).await,
        "pending",
        "the torrent client did not answer, so nothing says the download left it; \
         SABnzbd's list cannot hold a torrent"
    );
}

/// The same grab while the torrent client's row is deleted and not yet
/// added again. With no other client the grab waits (the control below);
/// with a usenet client beside it, it waits all the same.
#[tokio::test]
async fn a_torrent_grab_is_not_ended_by_a_usenet_clients_list() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;

    // Control: no usenet client. The grab waits for a torrent client.
    let db = in_memory_pool().await;
    let (grab, qbit, sab) = a_torrent_grab_beside_a_usenet_client(&db).await;
    download_clients::delete(&db, qbit).await.unwrap();
    download_clients::delete(&db, sab).await.unwrap();
    let state = build_test_app_state(db.clone(), None);
    install(&state, None, None).await;
    post_processing::run_once(&state).await;
    assert_eq!(state_of(&db, grab).await, "pending", "control: it waits");

    // With SABnzbd still configured.
    let db = in_memory_pool().await;
    let (grab, qbit, sab) = a_torrent_grab_beside_a_usenet_client(&db).await;
    download_clients::delete(&db, qbit).await.unwrap();
    let state = build_test_app_state(db.clone(), None);
    install(
        &state,
        None,
        Some((
            sab,
            Mock {
                protocol: "usenet",
                down: false,
                holds: vec![],
            },
        )),
    )
    .await;
    post_processing::run_once(&state).await;
    assert_eq!(
        state_of(&db, grab).await,
        "pending",
        "a 40-hex info-hash missing from SABnzbd's queue says nothing about the torrent"
    );
}

/// Two torrent clients. The grab went to the second one (an indexer or the
/// Nyaa card is pinned to it), whose entry is then deleted and added again.
/// The client is up and holds the download the whole time.
#[tokio::test]
async fn a_grab_of_a_recreated_second_client_is_looked_for_in_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    seed_config(&db).await;
    let series_id = seed_series(&db, 1, "Show").await;
    let main = download_clients::insert(&db, row("qBit main", "qbittorrent"))
        .await
        .unwrap();
    let mut second_row = row("qBit seedbox", "qbittorrent");
    second_row.is_default = false;
    let second = download_clients::insert(&db, second_row).await.unwrap();
    let grab = grabbed_torrents::record_grab(
        &db,
        TORRENT_HASH,
        "[Group] Show - 03",
        series_id,
        &[3],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    grabbed_torrents::set_download_client(&db, grab, Some(second))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-10 minutes') WHERE id = ?",
    )
    .bind(grab)
    .execute(&db)
    .await
    .unwrap();

    // The user re-creates the second client's entry.
    download_clients::delete(&db, second).await.unwrap();
    let mut second_row = row("qBit seedbox", "qbittorrent");
    second_row.is_default = false;
    let second_again = download_clients::insert(&db, second_row).await.unwrap();

    let state = build_test_app_state(db.clone(), None);
    let mut clients: std::collections::HashMap<i64, Arc<dyn DownloadClient>> = Default::default();
    clients.insert(
        main,
        Arc::new(Mock {
            protocol: "torrent",
            down: false,
            holds: vec![],
        }),
    );
    clients.insert(
        second_again,
        Arc::new(Mock {
            protocol: "torrent",
            down: false,
            holds: vec![TORRENT_HASH],
        }),
    );
    *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
        clients,
        default_torrent_id: Some(main),
        default_usenet_id: None,
    });

    post_processing::run_once(&state).await;

    assert_eq!(
        state_of(&db, grab).await,
        "pending",
        "the download is in a client that answered, though not in the default"
    );
    let stamp: Option<i64> =
        sqlx::query_scalar("SELECT download_client_id FROM grabbed_torrents WHERE id = ?")
            .bind(grab)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(
        stamp,
        Some(second_again),
        "found, so the row names it again"
    );
}

/// Every client the download could be in has answered, and none has it: it
/// was removed there, and the grab ends as before.
#[tokio::test]
async fn an_unstamped_grab_no_client_holds_is_marked_removed() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    let (grab, qbit, _) = a_torrent_grab_beside_a_usenet_client(&db).await;
    download_clients::delete(&db, qbit).await.unwrap();
    let qbit_again = download_clients::insert(&db, row("qBittorrent", "qbittorrent"))
        .await
        .unwrap();
    let state = build_test_app_state(db.clone(), None);
    let empty = Mock {
        protocol: "torrent",
        down: false,
        holds: vec![],
    };
    install(&state, Some((qbit_again, empty)), None).await;
    sqlx::query("UPDATE grabbed_torrents SET client_deleted_at = datetime('now', '-2 hours')")
        .execute(&db)
        .await
        .unwrap();

    post_processing::run_once(&state).await;

    assert_eq!(state_of(&db, grab).await, "removed");
}

/// Two torrent clients, and adding the entry again takes a person longer
/// than the minute between two import passes. The client that is left
/// answers without the download, which says nothing about the one that is
/// coming back.
#[tokio::test]
async fn a_grab_waits_while_its_deleted_client_may_be_added_again() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for the_default_goes in [false, true] {
        let db = in_memory_pool().await;
        seed_config(&db).await;
        let series_id = seed_series(&db, 1, "Show").await;
        let main = download_clients::insert(&db, row("qBit main", "qbittorrent"))
            .await
            .unwrap();
        let mut second_row = row("qBit seedbox", "qbittorrent");
        second_row.is_default = false;
        let second = download_clients::insert(&db, second_row).await.unwrap();
        let (goes, stays) = if the_default_goes {
            (main, second)
        } else {
            (second, main)
        };
        let grab = grabbed_torrents::record_grab(
            &db,
            TORRENT_HASH,
            "[Group] Show - 03",
            series_id,
            &[3],
            false,
        )
        .await
        .unwrap()
        .unwrap();
        grabbed_torrents::set_download_client(&db, grab, Some(goes))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-10 minutes') WHERE id = ?",
        )
        .bind(grab)
        .execute(&db)
        .await
        .unwrap();
        let mock = |holds: Vec<&'static str>| Mock {
            protocol: "torrent",
            down: false,
            holds,
        };

        download_clients::delete(&db, goes).await.unwrap();
        let state = build_test_app_state(db.clone(), None);
        install(&state, Some((stays, mock(vec![]))), None).await;
        // A pass while the entry is still being typed in.
        post_processing::run_once(&state).await;
        assert_eq!(
            state_of(&db, grab).await,
            "pending",
            "default deleted: {the_default_goes}"
        );

        let mut again_row = row("qBit again", "qbittorrent");
        again_row.is_default = the_default_goes;
        let again = download_clients::insert(&db, again_row).await.unwrap();
        *state.download_clients.write().await = Arc::new(crate::DownloadClientPool {
            clients: [
                (stays, Arc::new(mock(vec![])) as Arc<dyn DownloadClient>),
                (again, Arc::new(mock(vec![TORRENT_HASH]))),
            ]
            .into(),
            default_torrent_id: Some(if the_default_goes { again } else { stays }),
            default_usenet_id: None,
        });
        post_processing::run_once(&state).await;
        let found = grabbed_torrents::get_by_id(&db, grab)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (found.state.as_str(), found.download_client_id),
            ("pending", Some(again)),
            "default deleted: {the_default_goes}"
        );
    }
}

/// With post-processing off the grab is ended by the same rule: not by a
/// usenet client's list, and not within the hour in which its client may
/// be added again.
#[tokio::test]
async fn with_post_processing_off_only_clients_that_could_hold_a_grab_end_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let db = in_memory_pool().await;
    let (grab, qbit, sab) = a_torrent_grab_beside_a_usenet_client(&db).await;
    sqlx::query("UPDATE config SET post_processing_enabled = 0 WHERE id = 1")
        .execute(&db)
        .await
        .unwrap();
    download_clients::delete(&db, qbit).await.unwrap();
    let state = build_test_app_state(db.clone(), None);
    let empty = |protocol| Mock {
        protocol,
        down: false,
        holds: vec![],
    };
    let hours_later = "UPDATE grabbed_torrents SET client_deleted_at = datetime('now', '-2 hours')";

    // Another torrent client answers, right after the delete.
    install(
        &state,
        Some((9, empty("torrent"))),
        Some((sab, empty("usenet"))),
    )
    .await;
    post_processing::run_once(&state).await;
    assert_eq!(state_of(&db, grab).await, "pending", "within the hour");

    sqlx::query(hours_later).execute(&db).await.unwrap();
    install(&state, None, Some((sab, empty("usenet")))).await;
    post_processing::run_once(&state).await;
    assert_eq!(state_of(&db, grab).await, "pending", "SABnzbd alone");

    install(
        &state,
        Some((9, empty("torrent"))),
        Some((sab, empty("usenet"))),
    )
    .await;
    post_processing::run_once(&state).await;
    assert_eq!(state_of(&db, grab).await, "removed");
}
