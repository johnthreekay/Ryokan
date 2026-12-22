//! `pause` / `resume` / `delete`. `d.erase` leaves data on disk, so a
//! delete with files reads the paths first and removes them itself.

use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, ResponseTemplate};

use super::fixture::{install_xmlrpc, int_response, new_fixture};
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

#[tokio::test]
async fn resume_calls_d_resume_with_uppercase_hash() {
    let (server, client) = new_fixture().await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.resume</methodName>"))
        .and(body_string_contains(HASH_UC))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(1)
        .mount(&server)
        .await;
    client.resume(HASH_LC).await.expect("resume");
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
    let row = delete_row(
        "/downloads/Pending.meta",
        "/downloads",
        "Pending.meta",
        false,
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
    delete_row_of(HASH_UC, base_path, directory, name, multi_file)
}

fn delete_row_of(
    hash: &str,
    base_path: &str,
    directory: &str,
    name: &str,
    multi_file: bool,
) -> String {
    format!(
        "<array><data>\
            <value><string>{hash}</string></value>\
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

/// `f.multicall` for one item: its files, relative to its folder.
async fn install_files(server: &wiremock::MockServer, hash: &str, files: &[&str]) {
    let rows: Vec<String> = files
        .iter()
        .map(|file| {
            format!(
                "<array><data>\
                    <value><string>{file}</string></value>\
                    <value><i8>1</i8></value>\
                    <value><i8>1</i8></value>\
                    <value><i8>1</i8></value>\
                    <value><i8>1</i8></value>\
                </data></array>"
            )
        })
        .collect();
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>f.multicall</methodName>"))
        .and(body_string_contains(hash))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(super::fixture::array_response(&rows)),
        )
        .mount(server)
        .await;
}

/// Write each file below `root`, making its folders.
fn write_files(root: &std::path::Path, files: &[&str]) {
    for file in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"x").unwrap();
    }
}

/// A pack's own folder is both its base path and its directory, and must
/// not read as the save root.
#[tokio::test]
async fn delete_with_files_removes_a_packs_own_folder() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let pack = tmp.path().join("Show Batch");
    let files = ["Show - 01.mkv", "Extras/Fonts/a.ttf"];
    write_files(&pack, &files);
    std::fs::write(tmp.path().join("Neighbor - 01.mkv"), b"x").unwrap();
    let pack_path = pack.to_string_lossy().into_owned();

    let (server, client) = new_fixture().await;
    install_files(&server, HASH_UC, &files).await;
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

const OTHER_UC: &str = "CD56E76D00112233445566778899AABBCCDDEEFF";
const SHARED_FOLDER: &str = "Kaguya-sama wa Kokurasetai Ultra Romantic";
const WEB: [&str; 2] = [
    "[DB]Kaguya-sama wa Kokurasetai Ultra Romantic_-_06_(Dual Audio_10bit_1080p_x265).mkv",
    "Extras/[DB]Kaguya-sama wa Kokurasetai Ultra Romantic_-_NCOP_(10bit_1080p_x265).mkv",
];
const BLU_RAY: [&str; 2] = [
    "[DB]Kaguya-sama wa Kokurasetai Ultra Romantic_-_06_(Dual Audio_10bit_BD1080p_x265).mkv",
    "Extras/[DB]Kaguya-sama wa Kokurasetai Ultra Romantic_-_NCOP_(10bit_BD1080p_x265).mkv",
];

/// Two packs saved under one folder name, the first of them `HASH_UC`.
async fn two_packs_in_one_folder(
    server: &wiremock::MockServer,
    folder: &std::path::Path,
    first: &[&str],
    second: &[&str],
) {
    write_files(folder, first);
    write_files(folder, second);
    let at = folder.to_string_lossy();
    install_xmlrpc(
        server,
        "d.multicall2",
        super::fixture::array_response(&[
            delete_row_of(OTHER_UC, &at, &at, SHARED_FOLDER, true),
            delete_row_of(HASH_UC, &at, &at, SHARED_FOLDER, true),
        ]),
    )
    .await;
    install_files(server, HASH_UC, first).await;
    install_files(server, OTHER_UC, second).await;
    erase_ok(server).await;
}

/// A folder is named after the torrent, not its hash: removing the web
/// pack leaves every file of the Blu-ray pack beside it.
#[tokio::test]
async fn delete_with_files_leaves_another_torrents_files_in_a_shared_folder() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let folder = tmp.path().join(SHARED_FOLDER);
    let (server, client) = new_fixture().await;
    two_packs_in_one_folder(&server, &folder, &WEB, &BLU_RAY).await;

    client.delete(HASH_LC, true).await.expect("delete+fs");

    for file in WEB {
        assert!(!folder.join(file).exists(), "{file} goes with its torrent");
    }
    for file in BLU_RAY {
        assert!(folder.join(file).exists(), "{file} is the other torrent's");
    }
}

/// A v2 batch keeps its v1's folder and most of its file names. The
/// files both list stay for the torrent that is still there.
#[tokio::test]
async fn delete_with_files_leaves_a_file_another_torrent_lists_too() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let folder = tmp.path().join(SHARED_FOLDER);
    let v1 = ["Season 01/Show - S01E01.mkv", "Season 01/Show - S01E02.mkv"];
    let v2 = [
        "Season 01/Show - S01E01v2.mkv",
        "Season 01/Show - S01E02.mkv",
    ];
    let (server, client) = new_fixture().await;
    two_packs_in_one_folder(&server, &folder, &v1, &v2).await;

    client.delete(HASH_LC, true).await.expect("delete+fs");

    assert!(!folder.join(v1[0]).exists());
    for file in v2 {
        assert!(folder.join(file).exists(), "{file} is still the v2's");
    }
}

/// Files no torrent lists (a person's own notes, another tool's output)
/// are not the pack's to take, so its folder stays with them.
#[tokio::test]
async fn delete_with_files_leaves_what_the_torrent_does_not_list() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let folder = tmp.path().join("Show Batch");
    write_files(&folder, &["Show - 01.mkv", "notes.txt"]);
    // A name that would leave the folder is never followed.
    write_files(tmp.path(), &["outside.mkv"]);
    let at = folder.to_string_lossy().into_owned();
    let (server, client) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(&[delete_row(&at, &at, "Show Batch", true)]),
    )
    .await;
    install_files(&server, HASH_UC, &["Show - 01.mkv", "../outside.mkv"]).await;
    erase_ok(&server).await;

    client.delete(HASH_LC, true).await.expect("delete+fs");

    assert!(!folder.join("Show - 01.mkv").exists());
    assert!(folder.join("notes.txt").exists());
    assert!(tmp.path().join("outside.mkv").exists());
}

/// Two torrents of one single file (the same release from two trackers)
/// are one file on disk, and the one that stays needs it.
#[tokio::test]
async fn delete_with_files_leaves_a_single_file_two_torrents_hold() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    write_files(tmp.path(), &["Show - 01.mkv", "Show - 02.mkv"]);
    let root = tmp.path().to_string_lossy().into_owned();
    let row =
        |hash: &str, file: &str| delete_row_of(hash, &format!("{root}/{file}"), &root, file, false);
    let (server, client) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(&[
            row(HASH_UC, "Show - 01.mkv"),
            row(OTHER_UC, "Show - 01.mkv"),
            row("EE56E76D00112233445566778899AABBCCDDEEFF", "Show - 02.mkv"),
        ]),
    )
    .await;
    erase_ok(&server).await;

    client.delete(HASH_LC, true).await.expect("delete+fs");
    assert!(tmp.path().join("Show - 01.mkv").exists());

    client
        .delete("ee56e76d00112233445566778899aabbccddeeff", true)
        .await
        .expect("delete+fs");
    assert!(!tmp.path().join("Show - 02.mkv").exists());
}

/// Without the file list there is no telling what is the item's, so the
/// delete fails before anything is erased.
#[tokio::test]
async fn delete_with_files_changes_nothing_when_the_file_list_fails() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let folder = tmp.path().join("Show Batch");
    write_files(&folder, &["Show - 01.mkv"]);
    let at = folder.to_string_lossy().into_owned();
    let (server, client) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(&[delete_row(&at, &at, "Show Batch", true)]),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/RPC2"))
        .and(body_string_contains("<methodName>d.erase</methodName>"))
        .respond_with(ResponseTemplate::new(200).set_body_string(int_response(0)))
        .expect(0)
        .mount(&server)
        .await;

    client.delete(HASH_LC, true).await.unwrap_err();
    assert!(folder.join("Show - 01.mkv").exists());
}
