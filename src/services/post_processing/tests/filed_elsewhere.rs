//! A running grab whose download the client has under another category or
//! label: the setting was changed, or the label was. It is imported, and
//! nothing else is done to the download.

use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{ScriptedClient, grab_state, landed, seeding};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, write_sources};
use crate::handlers::library::episodes::cancel_pending_episode;
use crate::models::grabbed_torrents::{self, AheadGrab, GrabAhead};
use crate::services::download_client::{DownloadItem, DownloadItemState};
use crate::services::{misgrab, post_processing, redownload};

const HASH: &str = "640d6cd00829d60772a57b708e82bde28c955a34";
const RELEASE: &str = "[Group] Show Title - 01 (480p)";
const FILES: [&str; 1] = ["[Group] Show Title - 01 (480p).mkv"];

/// A grab an hour old, and what its client is.
async fn grab_of(item: impl Fn(&ImportFixture) -> DownloadItem) -> (ImportFixture, ScriptedClient) {
    let fx = seed_import_fixture(HASH, RELEASE, &[1], false, &FILES).await;
    write_sources(&fx, &FILES);
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-1 hour')")
        .execute(&fx.db)
        .await
        .unwrap();
    let client = ScriptedClient::new(vec![item(&fx)]).with_files(HASH, &FILES);
    client.filed_elsewhere.store(true, SeqCst);
    (fx, client)
}

fn finished(fx: &ImportFixture) -> DownloadItem {
    seeding(HASH, &fx.source_dir)
}

fn running(fx: &ImportFixture) -> DownloadItem {
    DownloadItem {
        state_kind: DownloadItemState::Downloading,
        progress: 0.3,
        ..finished(fx)
    }
}

async fn install(fx: &ImportFixture, client: ScriptedClient) -> Arc<ScriptedClient> {
    let client = Arc::new(client);
    install_pool(&fx.state, vec![(1, client.clone(), true)]).await;
    client
}

async fn set(fx: &ImportFixture, sql: &'static str) {
    sqlx::query(sql).execute(&fx.db).await.unwrap();
}

/// How often the log says that a grab is followed there.
async fn said(fx: &ImportFixture) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE '%no longer under Ryokan''s%'")
        .fetch_one(&fx.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_running_download_filed_elsewhere_stays_the_grabs() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for enabled in [
        "UPDATE config SET post_processing_enabled = 1",
        "UPDATE config SET post_processing_enabled = 0",
    ] {
        let (fx, client) = grab_of(running).await;
        set(&fx, enabled).await;
        let client = install(&fx, client).await;

        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, fx.grab_id).await, "pending", "{enabled}");

        // Deleted there, it is gone.
        install(&fx, ScriptedClient::new(vec![])).await;
        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, fx.grab_id).await, "removed", "{enabled}");
        assert!(client.deleted().is_empty());
    }
}

#[tokio::test]
async fn the_log_says_once_that_a_download_is_filed_elsewhere() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = grab_of(running).await;
    // The once goes by the grab, and every fixture's has the same id.
    set(
        &fx,
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-3 hours')",
    )
    .await;
    install(&fx, client).await;

    for _ in 0..3 {
        post_processing::run_once(&fx.state).await;
        assert_eq!(said(&fx).await, 1);
    }
}

/// In every mode: the file lands, and the torrent keeps its own and stays.
#[tokio::test]
async fn a_finished_download_filed_elsewhere_is_imported_and_left_as_it_is() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (mode, recorded) in [
        (
            "UPDATE config SET post_processing_mode = 'hardlink'",
            "hardlink",
        ),
        ("UPDATE config SET post_processing_mode = 'copy'", "copy"),
        (
            "UPDATE config SET post_processing_mode = 'move'",
            "hardlink",
        ),
    ] {
        let (fx, client) = grab_of(|fx| DownloadItem {
            seeding_done: true,
            ..finished(fx)
        })
        .await;
        set(&fx, mode).await;
        let client = install(&fx, client).await;

        post_processing::run_once(&fx.state).await;
        let swept = post_processing::sweep_finished_seeds_now(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "imported", "{mode}");
        assert_eq!(landed(&fx).len(), 1, "{mode}");
        assert!(fx.source_dir.join(FILES[0]).is_file(), "{mode}");
        let used = grabbed_torrents::import_mode(&fx.db, fx.grab_id).await;
        assert_eq!(used.as_deref(), Some(recorded), "{mode}");
        assert_eq!(swept.map(|report| report.removed), Ok(0), "{mode}");
        assert!(client.deleted().is_empty(), "{mode}");
    }
}

/// The label taken off and put back by hand while the download runs: one
/// pass finds it without, the next with it.
#[tokio::test]
async fn a_label_put_back_by_hand_makes_it_ryokans_again() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = grab_of(finished).await;
    set(&fx, "UPDATE config SET post_processing_mode = 'move'").await;
    client.set_items(vec![running(&fx)]);
    let client = install(&fx, client).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    client.set_items(vec![finished(&fx)]);
    client.filed_elsewhere.store(false, SeqCst);
    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert!(!fx.source_dir.join(FILES[0]).exists(), "moved as set");
}

/// A client set up again under another category: its row was deleted, so the
/// grab names none. It is followed, and the row not given to that client.
#[tokio::test]
async fn a_grab_with_no_client_is_followed_too() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = grab_of(running).await;
    set(&fx, "UPDATE grabbed_torrents SET download_client_id = NULL").await;
    install(&fx, client).await;

    post_processing::run_once(&fx.state).await;

    let grab = grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (grab.state.as_str(), grab.download_client_id),
        ("pending", None)
    );
}

/// A torrent that failed ends its grab. It is taken out of the client only
/// where it is Ryokan's.
#[tokio::test]
async fn a_failed_download_filed_elsewhere_ends_the_grab_and_stays() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for (elsewhere, deletes) in [(true, 0), (false, 1)] {
        let (fx, client) = grab_of(|fx| DownloadItem {
            state_kind: DownloadItemState::Errored,
            ..finished(fx)
        })
        .await;
        client.filed_elsewhere.store(elsewhere, SeqCst);
        let client = install(&fx, client).await;

        post_processing::run_once(&fx.state).await;

        assert_eq!(grab_state(&fx, fx.grab_id).await, "failed");
        assert_eq!(client.deleted().len(), deletes, "elsewhere: {elsewhere}");
    }
}

/// A usenet job in another category, as SABnzbd files one whose category it
/// doesn't have.
#[tokio::test]
async fn a_usenet_job_filed_elsewhere_is_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, mut client) = grab_of(finished).await;
    client.protocol = "usenet";
    let client = install(&fx, client).await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 1);
    assert!(fx.source_dir.join(FILES[0]).is_file());
    assert!(client.deleted().is_empty());
}

/// Another app has the torrent, and the add of the same one is about to be
/// refused.
#[tokio::test]
async fn a_grab_still_being_sent_follows_nothing() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let (fx, client) = grab_of(finished).await;
    set(&fx, "DELETE FROM grabbed_torrents").await;
    let client = install(&fx, client).await;
    let ahead = AheadGrab::write(
        &fx.db,
        GrabAhead {
            hash: HASH,
            torrent_name: RELEASE,
            series_id: fx.series_id,
            is_batch: false,
            download_client_id: Some(1),
            source_url: "",
            chosen_by: grabbed_torrents::ChosenBy::Person,
            indexer_id: None,
            usenet_post: None,
        },
    )
    .await;
    let id = ahead.id().expect("written ahead");
    set(
        &fx,
        "UPDATE grabbed_torrents SET grabbed_at = datetime('now', '-2 minutes')",
    )
    .await;

    post_processing::run_once(&fx.state).await;

    assert_eq!(grab_state(&fx, id).await, "pending");
    assert!(landed(&fx).is_empty());
    assert!(client.deleted().is_empty());
}

/// Where the second of two clients has the download of a grab that names
/// neither.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Second {
    Elsewhere,
    Ours,
    Silent,
    Nowhere,
}

/// A grab with no client, and the default client without its download.
async fn unstamped(second: Second) -> (ImportFixture, [Arc<ScriptedClient>; 2]) {
    let (fx, client) = grab_of(running).await;
    set(&fx, "UPDATE grabbed_torrents SET download_client_id = NULL").await;
    client
        .filed_elsewhere
        .store(second == Second::Elsewhere, SeqCst);
    client.silent.store(second == Second::Silent, SeqCst);
    if second == Second::Nowhere {
        client.set_items(vec![]);
    }
    let clients = [Arc::new(ScriptedClient::new(vec![])), Arc::new(client)];
    install_pool(
        &fx.state,
        vec![
            (1, clients[0].clone(), true),
            (2, clients[1].clone(), false),
        ],
    )
    .await;
    (fx, clients)
}

/// The default answers the delete of a hash it never had with success, so
/// the client that has the download is the one to ask.
#[tokio::test]
async fn cancel_of_a_grab_with_no_client_asks_the_one_that_has_it() {
    for (second, failure, deleted) in [
        (Second::Elsewhere, "left alone", 0),
        (Second::Silent, "did not answer", 0),
        (Second::Ours, "", 1),
        (Second::Nowhere, "", 0),
    ] {
        let (fx, clients) = unstamped(second).await;

        let uri = "/?whole_download=true".parse().unwrap();
        let (_, body) = cancel_pending_episode(
            axum::extract::State(fx.state.clone()),
            axum::extract::Path((fx.series_id, 1)),
            axum::extract::Query::try_from_uri(&uri).unwrap(),
        )
        .await;

        assert_eq!(body["cancelled"], 1, "{second:?}");
        let failures = body["torrent_failures"].as_array().unwrap();
        assert_eq!(failures.len(), usize::from(!failure.is_empty()), "{body:?}");
        assert!(body["torrent_failures"].to_string().contains(failure));
        assert_eq!(clients[1].deleted().len(), deleted, "{second:?}");
        assert_eq!(grab_state(&fx, fx.grab_id).await, "removed");
    }
}

/// The same for the two removals Ryokan makes on its own.
#[tokio::test]
async fn a_failed_download_and_a_misgrab_ask_the_client_that_has_them() {
    for (second, deleted) in [
        (Second::Elsewhere, 0),
        (Second::Silent, 0),
        (Second::Ours, 1),
    ] {
        let (fx, clients) = unstamped(second).await;
        let grab = grabbed_torrents::get_by_id(&fx.db, fx.grab_id)
            .await
            .unwrap()
            .unwrap();

        redownload::remove_failed_from_client(&fx.state, &grab).await;
        assert_eq!(clients[1].deleted().len(), deleted, "{second:?}");

        let action =
            misgrab::remove_and_blocklist(&fx.state, &grab, misgrab::RemovedBy::Person).await;
        assert_eq!(clients[1].deleted().len(), 2 * deleted, "{second:?}");
        let expected = if deleted == 1 {
            "removed"
        } else {
            "removed_no_delete"
        };
        assert_eq!(action.map(|action| action.as_str()), Ok(expected));
        assert!(clients[0].deleted().is_empty());
    }
}
