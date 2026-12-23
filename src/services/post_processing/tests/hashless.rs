//! A grab recorded with no info-hash (`post_processing::hashless`): it
//! is found by its name or its link, never taken for another grab's
//! download, and not called removed while a listed download may be it.

use crate::models::grabbed_torrents;
use crate::services::download_client::{DownloadClient, DownloadItem, DownloadItemState};
use crate::services::post_processing;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::POST_PROC_TEST_SERIALIZER;
use super::import_guards::{ScriptedClient, backdate_grab, grab_state, landed, seeding};
use super::run_once::{ImportFixture, install_pool, seed_import_fixture, write_sources};

/// The indexer's title, and the torrent's own name.
const TITLE: &str = "[Group] Show Title - 01 [1080p HEVC x265 10Bit][AAC]";
const FILE: &str = "[Group] Show Title - 01 [1080p HEVC][FD18CFA0].mkv";

/// A grab of [`TITLE`] with no hash, five minutes old.
async fn hashless_grab() -> ImportFixture {
    let fx = seed_import_fixture("", TITLE, &[1], false, &[]).await;
    backdate_grab(&fx, fx.grab_id, 300).await;
    fx
}

fn item(fx: &ImportFixture, hash: &str, name: &str) -> DownloadItem {
    DownloadItem {
        name: name.to_string(),
        ..seeding(hash, &fx.source_dir)
    }
}

async fn run_with(fx: &ImportFixture, items: Vec<DownloadItem>) {
    let mut client = ScriptedClient::new(items.clone());
    for listed in &items {
        client = client.with_files(&listed.hash, &[FILE]);
    }
    install_pool(
        &fx.state,
        vec![(1, Arc::new(client) as Arc<dyn DownloadClient>, true)],
    )
    .await;
    post_processing::run_once(&fx.state).await;
}

async fn hash_of(fx: &ImportFixture, id: i64) -> String {
    grabbed_torrents::get_by_id(&fx.db, id)
        .await
        .unwrap()
        .unwrap()
        .hash
}

/// The client lists the torrent under its file's name, not the title. The
/// grab must not be marked removed while the download may be it.
#[tokio::test]
async fn a_grab_with_no_hash_is_not_removed_while_a_download_may_be_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    let mut downloading = item(&fx, "aaaa", FILE);
    downloading.state_kind = DownloadItemState::Downloading;

    run_with(&fx, vec![downloading]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    let said: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM logs WHERE level = 'warn' AND message LIKE 'Cannot tell which download%'",
    )
    .fetch_one(&fx.db)
    .await
    .unwrap();
    assert_eq!(said, 1, "the log says why it is not imported");
}

/// A download in the client that no live grab holds, of another release
/// (one Ryokan left after refusing its import).
async fn a_refused_grabs_download(fx: &ImportFixture) -> DownloadItem {
    let refused = grabbed_torrents::record_grab(
        &fx.db,
        "ffff",
        "[G] Show Title - 02",
        fx.series_id,
        &[2],
        false,
    )
    .await
    .unwrap()
    .unwrap();
    grabbed_torrents::end_pending(
        &fx.db,
        refused,
        grabbed_torrents::End::Failed(post_processing::NOT_AN_UPGRADE_REASON),
    )
    .await
    .unwrap();
    item(fx, "ffff", "[G] Show Title - 02")
}

/// The grab's own download is gone but the client lists one no live grab
/// holds. Past the stall window the wait ends like a download that is gone:
/// nothing is deleted in the client and nothing is blocklisted.
#[tokio::test]
async fn a_grab_with_no_hash_that_is_never_told_apart_ends_after_the_stall_window() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    fx.seed_grab_tags(TITLE, &[1]).await;
    let theirs = a_refused_grabs_download(&fx).await;
    let client = Arc::new(
        ScriptedClient::new(vec![theirs]).with_files("ffff", &["[G] Show Title - 02.mkv"]),
    );
    install_pool(
        &fx.state,
        vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
    )
    .await;

    // Inside the window (24 hours) it waits.
    backdate_grab(&fx, fx.grab_id, 23 * 3600).await;
    post_processing::run_once(&fx.state).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    backdate_grab(&fx, fx.grab_id, 25 * 3600).await;
    post_processing::run_once(&fx.state).await;
    post_processing::run_once(&fx.state).await;

    let (state, reason, _) = super::run_once::state_and_reason(&fx.db, fx.grab_id).await;
    assert_eq!(
        (state.as_str(), reason.as_str()),
        ("removed", ""),
        "ended, and not as a failure: a failed grab is a blocklist entry"
    );
    assert_eq!(
        fx.tag_states().await,
        Vec::<(i32, String)>::new(),
        "the episode no longer reads as downloading"
    );
    assert_eq!(client.deleted(), Vec::<String>::new());
    let said: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM logs WHERE message LIKE 'Gave up on%'")
            .fetch_one(&fx.db)
            .await
            .unwrap();
    assert_eq!(said, 1, "said once");
}

/// A stall window of 0 means "keep trying", for this wait as for the
/// stall timer.
#[tokio::test]
async fn a_grab_with_no_hash_keeps_waiting_when_the_stall_window_is_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    sqlx::query("UPDATE config SET import_stall_hours = 0 WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
    let theirs = a_refused_grabs_download(&fx).await;
    backdate_grab(&fx, fx.grab_id, 30 * 86_400).await;

    run_with(&fx, vec![theirs]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
}

/// A download that turns up within the window is still found and
/// imported: the end of the wait is for a grab nothing was found for.
#[tokio::test]
async fn a_grab_with_no_hash_found_late_is_still_imported() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    write_sources(&fx, &[FILE]);
    backdate_grab(&fx, fx.grab_id, 3 * 86_400).await;

    // Old as it is, its download is there under its own title.
    run_with(&fx, vec![item(&fx, "aaaa", TITLE)]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(landed(&fx).len(), 1);
}

/// With every listed download accounted for by another grab, it is gone
/// like any other.
#[tokio::test]
async fn a_grab_with_no_hash_is_removed_when_every_download_is_another_grabs() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    let other = grabbed_torrents::record_grab(&fx.db, "bbbb", "Other", fx.series_id, &[2], false)
        .await
        .unwrap()
        .unwrap();
    grabbed_torrents::set_download_client(&fx.db, other, Some(1))
        .await
        .unwrap();
    let mut theirs = item(&fx, "BBBB", "Other");
    theirs.state_kind = DownloadItemState::Downloading;

    run_with(&fx, vec![theirs]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "removed");
    assert_eq!(grab_state(&fx, other).await, "pending");
}

/// The same release is another series' grab, with its hash: that download
/// is not this grab's, whatever its name.
#[tokio::test]
async fn a_grab_with_no_hash_never_takes_another_grabs_download() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    write_sources(&fx, &[FILE]);
    let other_series = crate::test_support::seed_series(&fx.db, 2, "Other Show").await;
    let other = grabbed_torrents::record_grab(&fx.db, "cccc", TITLE, other_series, &[1], false)
        .await
        .unwrap()
        .unwrap();
    crate::test_support::mark_imported(&fx.db, other)
        .await
        .unwrap();

    run_with(&fx, vec![item(&fx, "cccc", TITLE)]).await;

    assert_eq!(landed(&fx), Vec::<String>::new());
    assert_ne!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(grab_state(&fx, other).await, "imported");
}

/// Two downloads nobody else holds have its name: either may be it.
#[tokio::test]
async fn a_grab_with_no_hash_does_not_choose_between_two_downloads() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    write_sources(&fx, &[FILE]);

    run_with(
        &fx,
        vec![item(&fx, "dddd", TITLE), item(&fx, "eeee", TITLE)],
    )
    .await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");
    assert_eq!(landed(&fx), Vec::<String>::new());
}

/// Found by its name, the grab carries the download's hash from then
/// on, so the client cleanup and a later delete find the torrent.
#[tokio::test]
async fn a_grab_with_no_hash_takes_on_the_hash_of_the_download_with_its_name() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    write_sources(&fx, &[FILE]);

    run_with(&fx, vec![item(&fx, "ffff", TITLE)]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(hash_of(&fx, fx.grab_id).await, "ffff");
    assert_eq!(landed(&fx).len(), 1);
}

/// Its link says which download it is, whatever the client calls it.
#[tokio::test]
async fn a_grab_with_no_hash_is_found_by_the_torrent_its_link_serves() {
    use sha1_smol::Sha1;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let info = b"d6:lengthi5e4:name5:a.mkv12:piece lengthi16384e6:pieces0:e";
    let torrent = [b"d4:info".as_slice(), info, b"e"].concat();
    let mut hasher = Sha1::new();
    hasher.update(info);
    let hash = hasher.digest().to_string();
    let indexer = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/dl/1.torrent"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(torrent))
        .expect(1)
        .mount(&indexer)
        .await;

    let fx = hashless_grab().await;
    write_sources(&fx, &[FILE]);
    let link = format!("{}/dl/1.torrent", indexer.uri());
    grabbed_torrents::set_source_url(&fx.db, fx.grab_id, &link)
        .await
        .unwrap();

    run_with(
        &fx,
        vec![item(&fx, &hash, FILE), item(&fx, "9999", "Something Else")],
    )
    .await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(hash_of(&fx, fx.grab_id).await, hash);
    assert_eq!(landed(&fx).len(), 1);
}

/// The release again after its first grab was imported: adopting the hash
/// ends the old row, as recording a grab with a hash a second time does.
#[tokio::test]
async fn a_second_grab_found_by_its_link_takes_the_hash_over() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let hash = "c12fe1c06bba254a9dc9f519b335aa7c1367a88a";
    let fx = hashless_grab().await;
    write_sources(&fx, &[FILE]);
    grabbed_torrents::set_source_url(
        &fx.db,
        fx.grab_id,
        &format!("magnet:?xt=urn:btih:{}&dn=x", hash.to_uppercase()),
    )
    .await
    .unwrap();
    let first = grabbed_torrents::record_grab(&fx.db, hash, TITLE, fx.series_id, &[1], false)
        .await
        .unwrap()
        .unwrap();
    crate::test_support::mark_imported(&fx.db, first)
        .await
        .unwrap();

    run_with(&fx, vec![item(&fx, hash, FILE)]).await;

    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
    assert_eq!(hash_of(&fx, fx.grab_id).await, hash);
    assert_eq!(grab_state(&fx, first).await, "replaced");
    assert_eq!(landed(&fx).len(), 1);
}

async fn turn_post_processing_off(fx: &ImportFixture) {
    sqlx::query("UPDATE config SET post_processing_enabled = 0 WHERE id = 1")
        .execute(&fx.db)
        .await
        .unwrap();
}

/// With post-processing off the grab is only marked done when its
/// download is; another grab's download of the same name is not it.
#[tokio::test]
async fn with_post_processing_off_another_grabs_download_does_not_finish_it() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    turn_post_processing_off(&fx).await;
    // Just sent: its download may not be listed yet.
    backdate_grab(&fx, fx.grab_id, 5).await;
    let other = grabbed_torrents::record_grab(&fx.db, "abcd", TITLE, fx.series_id, &[2], false)
        .await
        .unwrap()
        .unwrap();
    crate::test_support::mark_imported(&fx.db, other)
        .await
        .unwrap();

    run_with(&fx, vec![item(&fx, "abcd", TITLE)]).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    run_with(
        &fx,
        vec![item(&fx, "abcd", TITLE), item(&fx, "dcba", TITLE)],
    )
    .await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "imported");
}

/// An expired `.torrent` link, or a download the user deleted: nothing in
/// the client is the grab's. Post-processing off or on, it ends, and its
/// episode no longer reads as downloading. A client that does not answer
/// says nothing about it.
#[tokio::test]
async fn a_grab_whose_download_is_not_in_the_client_ends_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    for hash in ["", "0123456789abcdef0123456789abcdef01234567"] {
        let fx = seed_import_fixture(hash, TITLE, &[1], false, &[]).await;
        turn_post_processing_off(&fx).await;
        fx.seed_grab_tags(TITLE, &[1]).await;
        backdate_grab(&fx, fx.grab_id, 300).await;
        let client = Arc::new(ScriptedClient::new(vec![]));
        install_pool(
            &fx.state,
            vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
        )
        .await;

        client.silent.store(true, Ordering::SeqCst);
        post_processing::run_once(&fx.state).await;
        assert_eq!(grab_state(&fx, fx.grab_id).await, "pending", "{hash:?}");

        client.silent.store(false, Ordering::SeqCst);
        post_processing::run_once(&fx.state).await;
        let (state, reason, _) = super::run_once::state_and_reason(&fx.db, fx.grab_id).await;
        assert_eq!(
            (state.as_str(), reason.as_str()),
            ("removed", ""),
            "{hash:?}: ended, and not on the blocklist"
        );
        assert_eq!(
            fx.tag_states().await,
            Vec::<(i32, String)>::new(),
            "{hash:?}"
        );
        assert_eq!(client.deleted(), Vec::<String>::new());
    }
}

/// A download the client gave up on (SABnzbd's Failed). Post-processing
/// off or on, the grab ends with it, its episode no longer reads as
/// downloading, and the item leaves the client. One still at work, or only
/// stuck, is waited for.
#[tokio::test]
async fn a_download_the_client_reports_failed_ends_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let id = "SABnzbd_nzo_abcdefgh";
    let failed = crate::services::redownload::CLIENT_ERROR_REASON;
    for (reported, state, reason) in [
        (DownloadItemState::Errored, "failed", failed),
        (
            DownloadItemState::NotFetched,
            "removed",
            grabbed_torrents::NOT_FETCHED,
        ),
        (DownloadItemState::Downloading, "pending", ""),
        (DownloadItemState::Warning, "pending", ""),
    ] {
        let fx = seed_import_fixture(id, TITLE, &[1], false, &[]).await;
        turn_post_processing_off(&fx).await;
        fx.seed_grab_tags(TITLE, &[1]).await;
        backdate_grab(&fx, fx.grab_id, 300).await;
        let mut client = ScriptedClient::new(vec![DownloadItem {
            state_kind: reported,
            progress: 0.4,
            ..item(&fx, id, TITLE)
        }]);
        client.protocol = "usenet";
        let client = Arc::new(client);
        install_pool(
            &fx.state,
            vec![(1, client.clone() as Arc<dyn DownloadClient>, true)],
        )
        .await;

        post_processing::run_once(&fx.state).await;
        post_processing::run_once(&fx.state).await;
        let ended = super::run_once::state_and_reason(&fx.db, fx.grab_id).await;
        assert_eq!(
            (ended.0.as_str(), ended.1.as_str()),
            (state, reason),
            "{reported:?}"
        );
        let waits = state == "pending";
        assert_eq!(
            fx.tag_states().await,
            [(1, if waits { "grabbed" } else { "failed" }.to_string())],
            "{reported:?}"
        );
        // By the id as the client wrote it: SABnzbd's is case-sensitive.
        let gone: &[&str] = if waits { &[] } else { &[id] };
        assert_eq!(client.deleted(), gone, "{reported:?}");
    }
}

/// The client lists a download that may be the grab's. With
/// post-processing off, too, the wait ends with the stall window.
#[tokio::test]
async fn a_grab_never_told_apart_ends_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = hashless_grab().await;
    turn_post_processing_off(&fx).await;
    fx.seed_grab_tags(TITLE, &[1]).await;
    let theirs = a_refused_grabs_download(&fx).await;

    backdate_grab(&fx, fx.grab_id, 23 * 3600).await;
    run_with(&fx, vec![theirs.clone()]).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    backdate_grab(&fx, fx.grab_id, 25 * 3600).await;
    run_with(&fx, vec![theirs]).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "removed");
    assert_eq!(fx.tag_states().await, Vec::<(i32, String)>::new());
}

/// Its client is switched off: the download is still in it, and the
/// other clients' lists say nothing. One whose client was deleted is
/// looked for in what is left.
#[tokio::test]
async fn a_grab_of_a_client_that_is_switched_off_waits_with_post_processing_off() {
    let _serializer = POST_PROC_TEST_SERIALIZER.lock().await;
    let fx = seed_import_fixture("abcdabcd", TITLE, &[1], false, &[]).await;
    turn_post_processing_off(&fx).await;
    backdate_grab(&fx, fx.grab_id, 300).await;
    sqlx::query(
        "INSERT INTO download_clients (id, name, kind, url, enabled) VALUES (7, 'Off', 'qbittorrent', '', 0)",
    )
    .execute(&fx.db)
    .await
    .unwrap();
    grabbed_torrents::set_download_client(&fx.db, fx.grab_id, Some(7))
        .await
        .unwrap();

    run_with(&fx, vec![]).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "pending");

    sqlx::query("DELETE FROM download_clients WHERE id = 7")
        .execute(&fx.db)
        .await
        .unwrap();
    grabbed_torrents::set_download_client(&fx.db, fx.grab_id, Some(7))
        .await
        .unwrap();
    run_with(&fx, vec![]).await;
    assert_eq!(grab_state(&fx, fx.grab_id).await, "removed");
}
