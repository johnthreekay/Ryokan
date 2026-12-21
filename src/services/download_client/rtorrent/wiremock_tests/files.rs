//! `set_file_wanted`. `f.priority.set` only stages a priority; nothing
//! changes until `d.update_priorities` runs.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{install_xmlrpc, int_response, new_fixture};
use crate::services::download_client::DownloadClient;

const HASH_LC: &str = "aabbccddeeff00112233445566778899aabbccdd";
const HASH_UC: &str = "AABBCCDDEEFF00112233445566778899AABBCCDD";

#[tokio::test]
async fn set_file_wanted_true_sends_priority_1_per_file() {
    // Target `<HASH>:fN` is file N; priority 1 is wanted.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>f.priority.set</methodName>",
        ))
        .and(body_string_contains(format!("{HASH_UC}:f0")))
        .and(body_string_contains("<i8>1</i8>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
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
    client
        .set_file_wanted(HASH_LC, &[0], true)
        .await
        .expect("set_file_wanted true");
}

#[tokio::test]
async fn set_file_wanted_false_sends_priority_0_per_file() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>f.priority.set</methodName>",
        ))
        .and(body_string_contains("<i8>0</i8>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    install_xmlrpc(&server, "d.update_priorities", int_response(0)).await;
    client
        .set_file_wanted(HASH_LC, &[0], false)
        .await
        .expect("set_file_wanted false");
}

#[tokio::test]
async fn set_file_wanted_fires_priority_set_once_per_index() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>f.priority.set</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(3)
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
    client
        .set_file_wanted(HASH_LC, &[0, 1, 2], true)
        .await
        .expect("set_file_wanted batch");
}

#[tokio::test]
async fn set_file_wanted_flush_fires_even_with_empty_indices() {
    // Pins current behavior; skipping the flush here would be fine too.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>f.priority.set</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(0)
        .mount(&server)
        .await;
    install_xmlrpc(&server, "d.update_priorities", int_response(0)).await;
    client
        .set_file_wanted(HASH_LC, &[], true)
        .await
        .expect("set_file_wanted empty");
}

#[tokio::test]
async fn set_file_wanted_uses_uppercase_hash_on_wire() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>f.priority.set</methodName>",
        ))
        .and(body_string_contains(HASH_UC))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    install_xmlrpc(&server, "d.update_priorities", int_response(0)).await;
    client
        .set_file_wanted(HASH_LC, &[0], true)
        .await
        .expect("set_file_wanted case check");
}
