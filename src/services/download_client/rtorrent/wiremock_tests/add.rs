//! `add_torrent`. `load.start_verbose` returns 0 for junk, fresh adds and
//! duplicates alike, so the impl checks the URL and the hash list first,
//! and stamps the label through the load's post-load command.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{array_response, install_xmlrpc, int_response, new_fixture};
use crate::services::download_client::AddOutcome;
use crate::services::download_client::DownloadClient;

const MAGNET: &str = "magnet:?xt=urn:btih:aabbccddeeff00112233445566778899aabbccdd";
const HASH_LC: &str = "aabbccddeeff00112233445566778899aabbccdd";
const HASH_UC: &str = "AABBCCDDEEFF00112233445566778899AABBCCDD";

#[tokio::test]
async fn happy_path_returns_added_when_hash_absent_pre_check() {
    let (server, client) = new_fixture().await;
    install_xmlrpc(&server, "d.multicall2", array_response(&[])).await;
    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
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
    install_xmlrpc(&server, "d.multicall2", array_response(&[])).await;
    install_xmlrpc(&server, "load.start_verbose", int_response(0)).await;
    let outcome = client
        .add_torrent("HTTP://example.com/file.torrent", HASH_LC)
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
    install_xmlrpc(&server, "d.multicall2", array_response(&[])).await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>load.start_verbose</methodName>",
        ))
        .and(body_string_contains("d.custom1.set"))
        .and(body_string_contains("ryokan-test"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    client.add_torrent(MAGNET, HASH_LC).await.expect("add");
}

#[tokio::test]
async fn refuses_a_non_url_release_before_any_request() {
    let (server, client) = super::fixture::new_fixture().await;
    crate::services::download_client::test_helpers::assert_refuses_non_url_releases(
        &client, &server,
    )
    .await;
}
