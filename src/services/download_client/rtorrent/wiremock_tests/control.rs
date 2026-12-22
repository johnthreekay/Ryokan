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

/// The pool's client for an rtorrent row with this Download path.
async fn client_with_download_path(
    server: &wiremock::MockServer,
    download_path: &std::path::Path,
) -> std::sync::Arc<dyn DownloadClient> {
    use crate::models::download_clients::{DownloadClientForm, insert};
    let db = crate::test_support::in_memory_pool().await;
    let id = insert(
        &db,
        DownloadClientForm {
            name: "rt",
            kind: "rtorrent",
            url: &server.uri(),
            username: "",
            password: "",
            label: "ryokan-test",
            download_path: &download_path.to_string_lossy(),
            enabled: true,
            is_default: true,
        },
    )
    .await
    .expect("client row");
    let cache = crate::DownloadClientsCache::default();
    crate::services::download_client::rebuild_clients_cache(&cache, &db).await;
    let pool = cache.read().await.clone();
    pool.clients.get(&id).cloned().expect("the row's client")
}

const OTHER_UC: &str = "CD56E76D00112233445566778899AABBCCDDEEFF";

/// A pack in its own folder below `save`.
fn pack_row(hash: &str, save: &str, name: &str) -> String {
    let folder = format!("{save}/{name}");
    delete_row_of(hash, &folder, &folder, name, true)
}

/// Remove `HASH_UC` with its files from an rtorrent that holds `rows`,
/// through the pool's client for a row with this Download path.
async fn delete_through(download_path: &std::path::Path, rows: &[String]) {
    let (server, _) = new_fixture().await;
    install_xmlrpc(
        &server,
        "d.multicall2",
        super::fixture::array_response(rows),
    )
    .await;
    erase_ok(&server).await;
    let client = client_with_download_path(&server, download_path).await;
    client.delete(HASH_LC, true).await.expect("delete+fs");
    assert_eq!(calls(&server, "d.erase").await.len(), 1);
}

/// Write `file` below `folder`, making its folders.
fn write_file(folder: &std::path::Path, file: &str) -> std::path::PathBuf {
    let path = folder.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"x").unwrap();
    path
}

/// rtorrent in its own container saves to `/dl2/temp`, which Ryokan sees
/// below the row's Download path. The delete removes the item there.
#[tokio::test]
async fn delete_with_files_finds_them_through_the_download_path() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let temp = tmp.path().join("temp");
    let pack = "Show (20-21) (BD 1080p)";
    write_file(&temp.join(pack), "Show - 20.mkv");
    let single = write_file(&temp, "Show - 22.mkv");
    let neighbor = write_file(&temp, "Neighbor - 01.mkv");

    delete_through(tmp.path(), &[pack_row(HASH_UC, "/dl2/temp", pack)]).await;
    // Closed: no base path.
    let closed = delete_row("", "/dl2/temp", "Show - 22.mkv", false);
    delete_through(tmp.path(), &[closed]).await;

    assert!(!temp.join(pack).exists(), "the pack's folder goes with it");
    assert!(!single.exists(), "and the single file");
    assert!(neighbor.exists());
}

/// rtorrent's `/downloads` is the Download path itself, under another name.
/// Its torrents lie at the top, others' in folders below, and one has its
/// files in there without a folder of its own.
#[tokio::test]
async fn delete_with_files_removes_an_item_at_the_top_of_the_download_path() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let pack = "Show (01-12) (BD 1080p)";
    write_file(&tmp.path().join(pack), "Show - 01.mkv");
    let single = write_file(tmp.path(), "Show - 13.mkv");
    let others = [
        write_file(tmp.path(), "Neighbor - 01.mkv"),
        write_file(&tmp.path().join("tv/Other Show"), "Other Show - 01.mkv"),
        write_file(tmp.path(), "Loose - 01.mkv"),
    ];
    let other_rows = [
        delete_row_of(
            &"1".repeat(40),
            "/downloads/Neighbor - 01.mkv",
            "/downloads",
            "Neighbor - 01.mkv",
            false,
        ),
        pack_row(&"2".repeat(40), "/downloads/tv", "Other Show"),
        delete_row_of(&"3".repeat(40), "/downloads", "/downloads", "Loose", true),
    ];

    for row in [
        pack_row(HASH_UC, "/downloads", pack),
        delete_row(
            "/downloads/Show - 13.mkv",
            "/downloads",
            "Show - 13.mkv",
            false,
        ),
    ] {
        let rows = [&other_rows[..], &[row][..]].concat();
        delete_through(tmp.path(), &rows).await;
    }

    assert!(!tmp.path().join(pack).exists());
    assert!(!single.exists());
    for other in others {
        assert!(other.exists(), "{}", other.display());
    }
}

/// A move-mode import took the file, and another torrent's of the same name
/// lies further up the download folder. It is not this torrent's to remove.
#[tokio::test]
async fn delete_with_files_never_settles_on_a_same_named_file_elsewhere() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("ryokan")).unwrap();
    let other = write_file(tmp.path(), "Show - 01.mkv");
    let row = delete_row(
        "/downloads/ryokan/Show - 01.mkv",
        "/downloads/ryokan",
        "Show - 01.mkv",
        false,
    );
    delete_through(tmp.path(), &[row]).await;
    assert!(other.exists());
}

/// Downloads run in `/downloads/temp` and finish in
/// `/downloads/complete/ryokan`, which alone is the Download path. The folder
/// names are a v1 and a v2 batch's, which are the same.
const TEMP: &str = "/downloads/temp";
const DONE: &str = "/downloads/complete/ryokan";
const TWIN: &str = "Show (01-12) (BD 1080p)";

/// Removing the v2 that is still in the folder Ryokan does not see leaves the
/// finished v1, whose folder has the name Ryokan looks for.
#[tokio::test]
async fn delete_with_files_of_an_unseen_folder_leaves_the_finished_twin() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let episode = write_file(&tmp.path().join(TWIN), "Show - 01.mkv");
    delete_through(
        tmp.path(),
        &[
            pack_row(HASH_UC, TEMP, TWIN),
            pack_row(OTHER_UC, DONE, TWIN),
        ],
    )
    .await;
    assert!(episode.exists(), "the finished torrent lost its files");
}

/// The same with the v1 kept on disk after its torrent went. Any other
/// finished torrent shows which folder the Download path is.
#[tokio::test]
async fn delete_with_files_of_an_unseen_folder_leaves_a_twin_without_a_torrent() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let episode = write_file(&tmp.path().join(TWIN), "Show - 01.mkv");
    write_file(tmp.path(), "Other Show - 01.mkv");
    let finished = delete_row_of(
        OTHER_UC,
        &format!("{DONE}/Other Show - 01.mkv"),
        DONE,
        "Other Show - 01.mkv",
        false,
    );
    delete_through(tmp.path(), &[pack_row(HASH_UC, TEMP, TWIN), finished]).await;
    assert!(
        episode.exists(),
        "files Ryokan was not asked about are gone"
    );
}

/// The finished one is still removed, with others on their way in `temp`.
#[tokio::test]
async fn delete_with_files_removes_a_finished_pack_while_others_download() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    write_file(&tmp.path().join(TWIN), "Show - 01.mkv");
    delete_through(
        tmp.path(),
        &[
            pack_row(OTHER_UC, TEMP, "Other Show"),
            pack_row(HASH_UC, DONE, TWIN),
        ],
    )
    .await;
    assert!(!tmp.path().join(TWIN).exists());
}

/// Two torrents saved into one folder: it stays for the one that is left,
/// whether or not the client has a Download path.
#[tokio::test]
async fn delete_with_files_leaves_a_folder_another_torrent_is_in() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let episode = write_file(&tmp.path().join(TWIN), "Show - 01.mkv");
    let same_paths = tmp.path().to_string_lossy().into_owned();
    for (save, download_path) in [
        (DONE, tmp.path()),
        (same_paths.as_str(), std::path::Path::new("")),
    ] {
        delete_through(
            download_path,
            &[
                pack_row(HASH_UC, save, TWIN),
                pack_row(OTHER_UC, save, TWIN),
            ],
        )
        .await;
        assert!(episode.exists(), "{save}");
    }
}

/// Files that were not found are told apart: with no folder where they
/// should be the Download path is wrong, and with one it may be.
#[test]
fn a_delete_that_finds_no_files_says_so() {
    use crate::services::download_client::rtorrent::{DataLeft, remove_data};
    use std::path::Path;

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let root = tmp.path().to_string_lossy().into_owned();
    let remove =
        |target: &str, download_path: &str| remove_data(Path::new(target), &[], download_path);

    let gone = format!("{root}/gone");
    assert_eq!(
        remove("/downloads/x.mkv", &gone),
        Some(DataLeft::NoFolder(Path::new(&gone).join("x.mkv")))
    );
    assert_eq!(
        remove("/no/such/folder/x.mkv", ""),
        Some(DataLeft::NoFolder("/no/such/folder/x.mkv".into()))
    );
    assert_eq!(
        remove("/downloads/temp/x.mkv", &root),
        Some(DataLeft::NotFound(tmp.path().join("x.mkv")))
    );
    // A move-mode import took it from a folder that is really there.
    std::fs::create_dir(tmp.path().join("temp")).unwrap();
    assert_eq!(remove("/downloads/temp/x.mkv", &root), None);
    assert_eq!(remove(&format!("{root}/x.mkv"), ""), None);
}
