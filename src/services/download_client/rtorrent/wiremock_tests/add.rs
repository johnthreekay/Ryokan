//! `add_torrent`. `load.*` returns 0 for junk, fresh adds and duplicates
//! alike, so the impl checks the URL and the hash list first, reads a link
//! itself, looks for the hash afterwards, and stamps the label through the
//! load's post-load command.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{
    array_response, calls, hash_row, install_load, install_xmlrpc, int_response, link_server,
    new_fixture, torrent_file,
};
use crate::services::download_client::AddOutcome;
use crate::services::download_client::DownloadClient;

const MAGNET: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HASH_LC: &str = "aabbccddeeff00112233445566778899aabbccdd";
const HASH_UC: &str = "AABBCCDDEEFF00112233445566778899AABBCCDD";

#[tokio::test]
async fn happy_path_returns_added_when_hash_absent_pre_check() {
    let (server, client) = new_fixture().await;
    install_load(&server, "load.start_verbose", vec![hash_row(HASH_LC)]).await;
    let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn silent_0_return_with_existing_hash_reports_already_present() {
    // `load.start_verbose` can't tell a duplicate, so the hash list
    // decides before it is called.
    let (server, client) = new_fixture().await;
    let row = format!("<array><data><value><string>{HASH_UC}</string></value></data></array>");
    install_xmlrpc(&server, "d.multicall2", array_response(&[row])).await;
    install_xmlrpc(&server, "d.custom1.set", int_response(0)).await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>load.start_verbose</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(0)
        .mount(&server)
        .await;
    let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    assert_eq!(outcome, AddOutcome::AlreadyPresent);
}

#[tokio::test]
async fn malformed_url_rejected_before_rpc_fires() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(0)
        .mount(&server)
        .await;
    let err = client.add_torrent("not-a-url", HASH_LC).await.unwrap_err();
    assert!(
        err.to_lowercase().contains("scheme") || err.to_lowercase().contains("reject"),
        "malformed URL should be rejected with a clear reason: {err}"
    );
}

#[tokio::test]
async fn schemes_are_matched_case_insensitively() {
    // Schemes are case-insensitive (RFC 3986); some indexers send
    // uppercase.
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    install_load(&server, "load.raw_start", vec![hash_row(&hash)]).await;
    let url = link.uri().replacen("http://", "HTTP://", 1);
    let outcome = client
        .add_torrent(&format!("{url}/file.torrent"), &hash)
        .await
        .expect("add uppercase http");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn add_torrent_paused_sets_all_files_skip_flushes_and_pauses() {
    // `d.pause` alone lets chunks keep flowing, so the paused add must
    // skip every file, flush with `d.update_priorities`, then pause.
    let (server, client) = new_fixture().await;

    // The duplicate check sees nothing; later settle-loop checks see the
    // hash.
    let present_row =
        format!("<array><data><value><string>{HASH_UC}</string></value></data></array>");
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.multicall2</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(array_response(&[])))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.multicall2</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(array_response(&[present_row])))
        .mount(&server)
        .await;

    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;

    // First answer is the `<HASH>.meta` placeholder. Stopping the wait
    // on it would skip only the phantom file and let the real ones flow.
    let meta_row = format!(
        "<array><data>\
            <value><string>{HASH_UC}.meta</string></value>\
            <value><i8>1</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><i8>1</i8></value>\
        </data></array>"
    );
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>f.multicall</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(array_response(&[meta_row])))
        .up_to_n_times(1)
        .mount(&server)
        .await;

    let file_row = "<array><data>\
            <value><string>release/file1.mkv</string></value>\
            <value><i8>1000000</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><i8>1000</i8></value>\
        </data></array>"
        .to_string();
    let file_row2 = "<array><data>\
            <value><string>release/file2.mkv</string></value>\
            <value><i8>2000000</i8></value>\
            <value><i8>1</i8></value>\
            <value><i8>0</i8></value>\
            <value><i8>2000</i8></value>\
        </data></array>"
        .to_string();
    install_xmlrpc(
        &server,
        "f.multicall",
        array_response(&[file_row, file_row2]),
    )
    .await;

    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>f.priority.set</methodName>",
        ))
        .and(body_string_contains("<i8>0</i8>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.update_priorities</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.pause</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;

    client
        .add_torrent_paused(MAGNET, HASH_LC)
        .await
        .expect("add paused");
}

#[tokio::test]
async fn label_command_appears_in_load_start_verbose_body() {
    // The post-load command runs before the torrent starts, so it is
    // never listed unlabeled.
    let (server, client) = new_fixture().await;
    install_load(&server, "load.start_verbose", vec![hash_row(HASH_LC)]).await;
    client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    let loads = calls(&server, "load.start_verbose").await;
    assert_eq!(loads.len(), 1);
    assert!(loads[0].contains("d.custom1.set"), "{}", loads[0]);
    assert!(loads[0].contains("ryokan-test"), "{}", loads[0]);
}

/// The link an indexer proxy serves for a release its tracker has only a
/// magnet for. rtorrent answers 0 to such a link and adds nothing.
#[tokio::test]
async fn a_link_that_redirects_to_a_magnet_adds_the_magnet() {
    let (server, client) = new_fixture().await;
    let link = link_server(ResponseTemplate::new(302).insert_header("Location", MAGNET)).await;
    install_load(&server, "load.start_verbose", vec![hash_row(HASH_LC)]).await;
    let outcome = client
        .add_torrent(&format!("{}/dl?file=a", link.uri()), HASH_LC)
        .await
        .expect("add");
    assert_eq!(outcome, AddOutcome::Added);
    let loads = calls(&server, "load.start_verbose").await;
    assert_eq!(loads.len(), 1);
    assert!(loads[0].contains(MAGNET), "{}", loads[0]);
}

/// The answer to a load says nothing, so a release that never shows in the
/// list is a failed add: recorded as a grab, it would be marked removed and
/// taken again by the next search.
#[tokio::test]
async fn a_load_that_never_shows_in_the_list_is_an_error() {
    let (server, client) = new_fixture().await;
    install_load(&server, "load.start_verbose", vec![]).await;
    let err = client.add_torrent(MAGNET, HASH_LC).await.unwrap_err();
    assert!(err.contains("did not add the release"), "{err}");
}

/// A list that can't be read proves nothing: the download may be under way.
#[tokio::test]
async fn a_list_that_cannot_be_read_after_the_load_is_not_a_failed_add() {
    let (server, client) = new_fixture().await;
    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
    let outcome = client.add_torrent(MAGNET, HASH_LC).await.expect("add");
    assert_eq!(outcome, AddOutcome::Added);
}

#[tokio::test]
async fn a_link_with_no_release_behind_it_is_never_loaded() {
    let (server, client) = new_fixture().await;
    let link = link_server(ResponseTemplate::new(404)).await;
    install_load(&server, "load.start_verbose", vec![]).await;
    let err = client
        .add_torrent(&format!("{}/dl?file=a", link.uri()), HASH_LC)
        .await
        .unwrap_err();
    assert!(err.contains("404"), "{err}");
    assert!(calls(&server, "load.start_verbose").await.is_empty());
}

/// A release listed with no hash is followed by the hash its file has.
#[tokio::test]
async fn the_files_own_hash_is_the_id_of_a_release_listed_without_one() {
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    install_load(&server, "load.raw_start", vec![hash_row(&hash)]).await;
    let added = client
        .add_torrent_returning_id(&link.uri(), "")
        .await
        .expect("add");
    assert_eq!(added, (AddOutcome::Added, hash));
}

/// A release listed under a wrong hash, already in rtorrent under its own:
/// "added" would let a cancelled picker delete it.
#[tokio::test]
async fn a_release_held_under_its_real_hash_is_not_loaded_again() {
    let (server, client) = new_fixture().await;
    let (file, hash) = torrent_file("a.mkv");
    let link = link_server(ResponseTemplate::new(200).set_body_bytes(file)).await;
    install_xmlrpc(&server, "d.multicall2", array_response(&[hash_row(&hash)])).await;
    install_xmlrpc(&server, "d.custom1.set", int_response(0)).await;
    let added = client
        .add_torrent_returning_id(&link.uri(), HASH_LC)
        .await
        .expect("add");
    assert_eq!(added, (AddOutcome::AlreadyPresent, hash));
}

#[tokio::test]
async fn refuses_a_non_url_release_before_any_request() {
    let (server, client) = super::fixture::new_fixture().await;
    crate::services::download_client::test_helpers::assert_refuses_non_url_releases(
        &client, &server,
    )
    .await;
}
