//! `pause` / `resume` / `delete` RPC shapes. `core.pause_torrent` and
//! `core.resume_torrent` take a list of hashes even for one torrent;
//! `core.remove_torrent` (singular) takes `(hash, delete_data)`.

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{install_rpc, methods_called, new_fixture};
use crate::services::download_client::DownloadClient;

const HASH: &str = "aabbcc0011223344";

#[tokio::test]
async fn pause_sends_list_of_hashes_not_single_hash() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.pause_torrent",
            "params": [[HASH]],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.pause(HASH).await.expect("pause");
}

#[tokio::test]
async fn resume_sends_list_of_hashes() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"state": "Downloading", "is_finished": false}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.resume_torrent",
            "params": [[HASH]],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.resume(HASH).await.expect("resume");
}

/// A finished torrent at its stop ratio stays paused whatever it is told,
/// which is no error.
#[tokio::test]
async fn a_resume_that_does_not_take_is_sent_again_and_then_let_be() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"state": "Paused", "is_finished": true}),
    )
    .await;
    install_rpc(&server, "core.resume_torrent", json!(null)).await;
    client.resume(HASH).await.expect("resume");
    let calls = methods_called(&server).await;
    let sent = calls.iter().filter(|m| *m == "core.resume_torrent").count();
    assert_eq!(sent, 3, "{calls:?}");
}

/// The torrent was told to start, so a Deluge that can't say afterwards
/// whether it did doesn't fail the grab.
#[tokio::test]
async fn a_failed_look_after_a_resume_is_no_failed_resume() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(
            json!({"method": "core.get_torrent_status"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": {"state": "Paused", "is_finished": false}, "error": null, "id": 1,
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    super::fixture::install_rpc_error(&server, "core.get_torrent_status", "boom").await;
    install_rpc(&server, "core.resume_torrent", json!(null)).await;
    client.resume(HASH).await.expect("resume");
}

#[tokio::test]
async fn delete_sends_single_hash_and_delete_data_true() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"is_finished": true}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.remove_torrent",
            "params": [HASH, true],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": true,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({"method": "core.remove_torrents"})))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;
    client.delete(HASH, true).await.expect("delete");
}

#[tokio::test]
async fn delete_with_delete_data_false_preserves_data_flag() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        json!({"is_finished": true}),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.remove_torrent",
            "params": [HASH, false],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": true,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.delete(HASH, false).await.expect("delete keep");
}

#[tokio::test]
async fn pause_rpc_error_surfaces_to_caller() {
    let (server, client) = new_fixture().await;
    super::fixture::install_rpc_error(&server, "core.pause_torrent", "Torrent not found").await;
    let err = client.pause("unknown-hash").await.unwrap_err();
    assert!(
        err.to_lowercase().contains("not found") || err.contains("Torrent"),
        "RPC error should bubble: {err}"
    );
}
