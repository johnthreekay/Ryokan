//! `pause` / `resume` / `delete` as `torrent-stop` / `torrent-start` /
//! `torrent-remove`. `ids` is a list even for one hash.

use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{TEST_SESSION_ID, calls_to, install_rpc, new_fixture};
use crate::services::download_client::DownloadClient;

const HASH: &str = "aabbcc0011223344";

#[tokio::test]
async fn pause_sends_torrent_stop_with_ids_list() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-stop",
            "arguments": {"ids": [HASH]}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.pause(HASH).await.expect("pause");
}

/// Transmission answers the stop first and does it a moment later. A start
/// sent in between is ignored, so whoever paused must not be told before.
#[tokio::test]
async fn pause_returns_once_the_torrent_has_stopped() {
    let (server, client) = new_fixture().await;
    install_rpc(&server, "torrent-stop", json!({})).await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({"method": "torrent-get"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {"torrents": [{"hashString": HASH, "status": 4}]},
            "tag": 0,
        })))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    install_rpc(
        &server,
        "torrent-get",
        json!({"torrents": [{"hashString": HASH, "status": 0}]}),
    )
    .await;
    client.pause(HASH).await.expect("pause");
    assert_eq!(calls_to(&server, "torrent-get").await.len(), 3);
}

#[tokio::test]
async fn resume_sends_torrent_start_with_ids_list() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-start",
            "arguments": {"ids": [HASH]}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.resume(HASH).await.expect("resume");
}

#[tokio::test]
async fn delete_sends_torrent_remove_with_delete_local_data_true() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-remove",
            "arguments": {
                "ids": [HASH],
                "delete-local-data": true
            }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.delete(HASH, true).await.expect("delete");
}

#[tokio::test]
async fn delete_with_delete_local_data_false_preserves_on_disk_data() {
    // The blocklist flow keeps the files.
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-remove",
            "arguments": {
                "ids": [HASH],
                "delete-local-data": false
            }
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client.delete(HASH, false).await.expect("delete keep");
}

#[tokio::test]
async fn control_rpc_errors_surface_to_caller() {
    let (server, client) = new_fixture().await;
    super::fixture::install_rpc_error(&server, "torrent-stop", "torrent not found").await;
    let err = client.pause(HASH).await.unwrap_err();
    assert!(
        err.contains("not found") || err.to_lowercase().contains("torrent"),
        "RPC error string should propagate: {err}"
    );
}

#[tokio::test]
async fn hash_is_lowercased_before_sending() {
    // Transmission matches `ids` hashes case-sensitively; callers pass any case.
    let (server, client) = new_fixture().await;
    let upper_hash = "AABBCC0011223344";
    Mock::given(method("POST"))
        .and(path("/transmission/rpc"))
        .and(header("x-transmission-session-id", TEST_SESSION_ID))
        .and(body_partial_json(json!({
            "method": "torrent-stop",
            "arguments": {"ids": ["aabbcc0011223344"]}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": "success",
            "arguments": {},
            "tag": 0,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client
        .pause(upper_hash)
        .await
        .expect("pause with upper hash");
}
