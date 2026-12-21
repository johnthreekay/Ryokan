//! `get_files` + `set_file_wanted`. Deluge's priorities are 0 skip,
//! 1 low, 4 normal, 7 high: "wanted" is 4, where qBit's is 1.

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{install_rpc, new_fixture};
use crate::services::download_client::DownloadClient;

const HASH: &str = "aabbcc0011223344";

fn status_with_priorities(prios: &[i32]) -> serde_json::Value {
    let files: Vec<_> = (0..prios.len())
        .map(|i| {
            json!({
                "path": format!("ep_{i:02}.mkv"),
                "size": 1_000_000_000_i64,
                "index": i,
            })
        })
        .collect();
    json!({
        "file_priorities": prios,
        "files": files,
        "file_progress": vec![1.0_f64; prios.len()],
        "hash": HASH,
        "name": "Test Batch",
        "total_size": 1_000_000_000_i64,
        "progress": 100.0,
        "download_payload_rate": 0,
        "state": "Seeding",
        "eta": 0,
        "save_path": "/downloads",
        "is_finished": true,
        "label": "ryokan-test"
    })
}

#[tokio::test]
async fn get_files_maps_priority_0_to_wanted_false() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        status_with_priorities(&[0]),
    )
    .await;
    let files = client.get_files(HASH).await.expect("get_files");
    assert_eq!(files.len(), 1);
    assert!(
        !files[0].wanted,
        "priority 0 (skip) should map to wanted=false"
    );
}

#[tokio::test]
async fn get_files_maps_priority_4_to_wanted_true() {
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        status_with_priorities(&[4]),
    )
    .await;
    let files = client.get_files(HASH).await.expect("get_files");
    assert!(files[0].wanted, "priority 4 (normal) should be wanted=true");
}

#[tokio::test]
async fn get_files_maps_priority_7_to_wanted_true() {
    // Ryokan never writes 7, but a user's High is still wanted.
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        status_with_priorities(&[7]),
    )
    .await;
    let files = client.get_files(HASH).await.expect("get_files");
    assert!(files[0].wanted, "priority 7 (high) should be wanted=true");
}

#[tokio::test]
async fn set_file_wanted_false_writes_full_priority_array_with_zeros_at_requested_indices() {
    // Deluge takes only a full-length array: read, patch, write back.
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        status_with_priorities(&[4, 4, 4, 4, 4]),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.set_torrent_options",
            "params": [[HASH], {"file_priorities": [4, 0, 4, 0, 4]}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client
        .set_file_wanted(HASH, &[1, 3], false)
        .await
        .expect("set_file_wanted skip");
}

#[tokio::test]
async fn set_file_wanted_true_writes_priority_4_not_1() {
    // 1 would be Deluge's Low.
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        status_with_priorities(&[0, 0, 0]),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.set_torrent_options",
            "params": [[HASH], {"file_priorities": [4, 4, 0]}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client
        .set_file_wanted(HASH, &[0, 1], true)
        .await
        .expect("set_file_wanted wanted");
}

#[tokio::test]
async fn set_file_wanted_out_of_range_index_is_silently_dropped() {
    // A stale index past the file count is ignored; the unchanged
    // array is still written back.
    let (server, client) = new_fixture().await;
    install_rpc(
        &server,
        "core.get_torrent_status",
        status_with_priorities(&[4, 4]),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/json"))
        .and(body_partial_json(json!({
            "method": "core.set_torrent_options",
            "params": [[HASH], {"file_priorities": [4, 4]}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "result": null,
            "error": null,
            "id": 1,
        })))
        .expect(1)
        .mount(&server)
        .await;
    client
        .set_file_wanted(HASH, &[99], false)
        .await
        .expect("set_file_wanted stale index");
}
