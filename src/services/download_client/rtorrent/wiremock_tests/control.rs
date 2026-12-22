//! `pause` / `resume` / `delete`. `d.erase` leaves data on disk, so a
//! delete with files reads the paths first and removes them itself.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{calls, install_xmlrpc, int_response, methods, new_fixture};
use crate::services::download_client::DownloadClient;

const HASH_LC: &str = "aabbccddeeff00112233445566778899aabbccdd";
const HASH_UC: &str = "AABBCCDDEEFF00112233445566778899AABBCCDD";

#[tokio::test]
async fn pause_calls_d_pause_with_uppercase_hash() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.pause</methodName>"))
        .and(body_string_contains(HASH_UC))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    client.pause(HASH_LC).await.expect("pause");
}

/// `d.resume` alone does nothing to a download stopped in ruTorrent, and
/// answers 0 all the same.
#[tokio::test]
async fn resume_starts_a_stopped_download_too() {
    let (server, client) = new_fixture().await;
    for step in ["d.open", "d.start", "d.resume"] {
        install_xmlrpc(&server, step, int_response(0)).await;
    }
    client.resume(HASH_LC).await.expect("resume");
    assert_eq!(methods(&server).await, ["d.open", "d.start", "d.resume"]);
    for step in ["d.open", "d.start", "d.resume"] {
        assert!(calls(&server, step).await[0].contains(HASH_UC), "{step}");
    }
}

#[tokio::test]
async fn delete_with_files_false_skips_filesystem_read() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains(
            "<methodName>d.multicall2</methodName>",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.erase</methodName>"))
        .and(body_string_contains(HASH_UC))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    client.delete(HASH_LC, false).await.expect("delete keep");
}

#[tokio::test]
async fn delete_with_files_true_reads_paths_via_multicall_then_erases() {
    let (server, client) = new_fixture().await;
    // A `.meta` base_path, so nothing on disk is touched.
    let row = format!(
        "<array><data>\
            <value><string>{HASH_UC}</string></value>\
            <value><string>/downloads/Pending.meta</string></value>\
            <value><string>/downloads</string></value>\
            <value><string>Pending.meta</string></value>\
        </data></array>"
    );
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(&[row]),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.erase</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    client.delete(HASH_LC, true).await.expect("delete+fs");
}

#[tokio::test]
async fn fault_response_propagates_error_to_caller() {
    let (server, client) = new_fixture().await;
    let fault_body = "<?xml version=\"1.0\"?>\
        <methodResponse><fault><value><struct>\
        <member><name>faultCode</name><value><i4>-501</i4></value></member>\
        <member><name>faultString</name><value><string>Torrent not found</string></value></member>\
        </struct></value></fault></methodResponse>";
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.pause</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(fault_body))
        .mount(&server)
        .await;
    let err = client.pause(HASH_LC).await.unwrap_err();
    assert!(
        err.to_lowercase().contains("not found") || err.contains("-501") || err.contains("fault"),
        "fault should propagate to caller: {err}"
    );
}

/// One row of the delete's lookup: hash, base path, directory, name
/// and whether the item is multi-file.
fn delete_row(base_path: &str, directory: &str, name: &str, multi_file: bool) -> String {
    format!(
        "<array><data>\
            <value><string>{HASH_UC}</string></value>\
            <value><string>{base_path}</string></value>\
            <value><string>{directory}</string></value>\
            <value><string>{name}</string></value>\
            <value><i8>{}</i8></value>\
        </data></array>",
        i64::from(multi_file)
    )
}

async fn erase_ok(server: &wiremock::MockServer) {
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.erase</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .mount(server)
        .await;
}

/// A pack's own folder is both its base path and its directory, and must
/// not read as the save root.
#[tokio::test]
async fn delete_with_files_removes_a_packs_own_folder() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let pack = tmp.path().join("Show Batch");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(pack.join("Show - 01.mkv"), b"x").unwrap();
    std::fs::write(tmp.path().join("Neighbor - 01.mkv"), b"x").unwrap();
    let pack_path = pack.to_string_lossy().into_owned();

    let (server, client) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(&[delete_row(&pack_path, &pack_path, "Show Batch", true)]),
    )
    .await;
    erase_ok(&server).await;
    client.delete(HASH_LC, true).await.expect("delete+fs");

    assert!(!pack.exists(), "the pack's folder goes with it");
    assert!(
        tmp.path().join("Neighbor - 01.mkv").exists(),
        "nothing beside it is touched"
    );
}

/// A multi-file item whose files sit in the save root: nothing is removed.
#[tokio::test]
async fn delete_with_files_leaves_a_save_root_alone() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    std::fs::write(tmp.path().join("Show - 01.mkv"), b"x").unwrap();
    let root = tmp.path().to_string_lossy().into_owned();

    let (server, client) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(&[delete_row(&root, &root, "Show Batch", true)]),
    )
    .await;
    erase_ok(&server).await;
    client.delete(HASH_LC, true).await.expect("delete");

    assert!(tmp.path().join("Show - 01.mkv").exists());
}
